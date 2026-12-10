import { bindStyles } from "../../styles/cx";
import styles from "./supervisor.module.css";
import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import { supervisors as supervisorsApi } from "../../api";
import { isLocalAcpHost } from "../../acpHost";
import { createHostControl, hostBridge } from "../../hostBridge";
import { useShallow } from "zustand/react/shallow";
import { resolveEffectiveHostRoleInfo, setState, useAppStore } from "../../store";
import type {
  AcpHost,
  AcpPermissionPolicy,
  CustomMcpServer,
  IdentityProfileBinding,
  LocalAgent,
  LocalProject,
  LocalScheduleView,
  ModelProfile,
  PermissionRuleView,
  ProjectCandidate,
  ScanRoot,
  SubagentIdentity,
  SupervisorDriverKind,
  SupervisorLocalConfig,
  SupervisorLocalConfigPatch,
  SupervisorSummaryView,
  SupervisorTriggerPolicy,
  SupervisorView,
  UserPublic,
} from "../../types";
import { openConversation, refreshHostGrants } from "../../ws";
import { CpuIcon, FolderIcon, PlusIcon, RefreshIcon, TrashIcon, XIcon } from "../icons";
import { confirmDialog } from "../Modal";
import DirPickerModal from "./DirPickerModal";
import IdentityProfileBinder from "./IdentityProfileBinder";
import ModelProfileManager, { type ModelProfileDraft } from "./ModelProfileManager";
import {
  DIRECT_API_THINKING_LEVEL_OPTIONS,
  driverKindLabel,
  hasProbedThinking,
  isPiPreset,
  mergeProbedAgentMetadata,
  resolveAgentThinkingOptions,
} from "./supervisorMeta";
import { LIGHT_DISMISS_PROPS, useLightDismissDialog } from "../useLightDismissDialog";

const cx = bindStyles(styles);

const MIN_SCHEDULE_INTERVAL_SECS = 60;
const MAX_SCHEDULE_INTERVAL_SECS = 30 * 86_400;

function formatScheduleInterval(intervalSecs?: number | null): string {
  const raw = intervalSecs ?? MIN_SCHEDULE_INTERVAL_SECS;
  const effective = Math.max(MIN_SCHEDULE_INTERVAL_SECS, raw);
  return raw < MIN_SCHEDULE_INTERVAL_SECS
    ? `每 ${effective}s（原 ${raw}s 已按最低 ${MIN_SCHEDULE_INTERVAL_SECS}s 执行）`
    : `每 ${effective}s`;
}

type TabKey = "general" | "profiles" | "identities" | "projects" | "schedules" | "rules";

export interface SupervisorConfigModalProps {
  host: AcpHost;
  initialTab?: TabKey;
  onClose: () => void;
}

const DEFAULT_LOCAL_CFG: SupervisorLocalConfig = {
  driver_kind: "acp_cli",
  agent_id: null,
  model: "",
  thinking_level: "high",
  profile_md: "",
  allowed_global_mcp_prefixes: [],
  isolate_default_customizations: true,
  warm_ttl_secs: 900,
  warm_max_turns: 20,
  max_parallel_subagents: 3,
  max_blocked_tool_calls: 5,
  approval_timeout_secs: 600,
  api_base_url: "",
  api_key: "",
};

function normalizeLocalConfig(cfg: Partial<SupervisorLocalConfig>): SupervisorLocalConfig {
  const driverKind: SupervisorDriverKind =
    cfg.driver_kind === "builtin_api" ? "builtin_api" : "acp_cli";
  return {
    driver_kind: driverKind,
    agent_id: cfg.agent_id ?? null,
    model: cfg.model ?? "",
    thinking_level:
      cfg.thinking_level ??
      (driverKind === "builtin_api" ? "" : DEFAULT_LOCAL_CFG.thinking_level),
    profile_md: cfg.profile_md ?? "",
    allowed_global_mcp_prefixes: Array.isArray(cfg.allowed_global_mcp_prefixes)
      ? [...cfg.allowed_global_mcp_prefixes]
      : [],
    isolate_default_customizations:
      cfg.isolate_default_customizations ?? DEFAULT_LOCAL_CFG.isolate_default_customizations,
    warm_ttl_secs: cfg.warm_ttl_secs ?? DEFAULT_LOCAL_CFG.warm_ttl_secs,
    warm_max_turns: cfg.warm_max_turns ?? DEFAULT_LOCAL_CFG.warm_max_turns,
    max_parallel_subagents:
      cfg.max_parallel_subagents ?? DEFAULT_LOCAL_CFG.max_parallel_subagents,
    max_blocked_tool_calls:
      cfg.max_blocked_tool_calls ?? DEFAULT_LOCAL_CFG.max_blocked_tool_calls,
    approval_timeout_secs:
      cfg.approval_timeout_secs ?? DEFAULT_LOCAL_CFG.approval_timeout_secs,
    api_base_url: cfg.api_base_url ?? "",
    api_key: cfg.api_key ?? "",
    has_api_key: cfg.has_api_key ?? Boolean(cfg.api_key?.trim()),
    api_timeout_secs:
      typeof cfg.api_timeout_secs === "number" && Number.isFinite(cfg.api_timeout_secs)
        ? cfg.api_timeout_secs
        : undefined,
    api_max_steps:
      typeof cfg.api_max_steps === "number" && Number.isFinite(cfg.api_max_steps)
        ? cfg.api_max_steps
        : undefined,
    config_version:
      typeof cfg.config_version === "number" && Number.isFinite(cfg.config_version)
        ? Math.max(0, Math.floor(cfg.config_version))
        : 0,
  };
}

function isValidHttpUrl(raw: string): boolean {
  try {
    const parsed = new URL(raw);
    return parsed.protocol === "http:" || parsed.protocol === "https:";
  } catch {
    return false;
  }
}

function formatLocalConfigSummary(cfg: SupervisorLocalConfig): string {
  const parts = [`驱动=${driverKindLabel(cfg.driver_kind)}`, `模型=${cfg.model?.trim() || "默认"}`];
  if (cfg.driver_kind === "builtin_api" && cfg.api_base_url?.trim()) {
    parts.push(`API=${cfg.api_base_url.trim()}`);
  }
  return parts.join("，");
}

function formatServerConfigSummary(sup: SupervisorView | null): string {
  if (!sup) return "尚未创建主管";
  return `驱动=${driverKindLabel(sup.driver_kind)}，名称=${sup.display_name}`;
}

interface IdentityDraft {
  id?: string;
  name: string;
  description: string;
  profiles: IdentityProfileBinding[];
  permission_policy: AcpPermissionPolicy;
  mode: "read" | "write";
  use_worktree: boolean;
  system_prompt: string;
  builtin_tools: string[];
  custom_mcp_servers: CustomMcpServer[];
}

function emptyIdentityDraft(defaultProfileId = ""): IdentityDraft {
  return {
    name: "",
    description: "",
    profiles: defaultProfileId ? [{ profile_id: defaultProfileId, preference: "" }] : [],
    permission_policy: "auto_read",
    mode: "read",
    use_worktree: false,
    system_prompt: "",
    builtin_tools: ["report_progress"],
    custom_mcp_servers: [],
  };
}

export default function SupervisorConfigModal({
  host,
  initialTab = "general",
  onClose,
}: SupervisorConfigModalProps) {
  const s = useAppStore(
    useShallow((st) => ({
      storeHost: st.acpHosts.find((x) => x.id === host.id) ?? null,
      existing: st.supervisors.find((x) => x.host_id === host.id) ?? null,
      hostGrants: st.hostGrants[host.id],
      friends: st.friends,
      activeConv: st.activeConv,
    })),
  );
  const titleId = useId();
  const rawIdPrefix = useId();
  const idPrefix = rawIdPrefix.replace(/[^a-zA-Z0-9_-]/g, "");
  const dialogRef = useLightDismissDialog(onClose);

  const isLocal = isLocalAcpHost(host.id);
  const { storeHost, existing } = s;
  const liveHost = storeHost ?? host;
  const accessTrackRef = useRef({
    hostId: host.id,
    sawHostInStore: Boolean(storeHost),
    sawRole: Boolean(liveHost.my_role),
  });
  if (accessTrackRef.current.hostId !== host.id) {
    accessTrackRef.current = {
      hostId: host.id,
      sawHostInStore: Boolean(storeHost),
      sawRole: Boolean(liveHost.my_role),
    };
  } else {
    if (storeHost) accessTrackRef.current.sawHostInStore = true;
    if (liveHost.my_role) accessTrackRef.current.sawRole = true;
  }
  const hostRemovedFromStore = accessTrackRef.current.sawHostInStore && !storeHost;
  const {
    role: effectiveRole,
    version: bestVersion,
    grantsKnown,
    pairedGrantsVer,
    myGrantRole,
  } = useAppStore(useShallow((st) => resolveEffectiveHostRoleInfo(st, host)));

  const grantsCanJudgeAccess =
    !effectiveRole ||
    (pairedGrantsVer !== null && (bestVersion === null || pairedGrantsVer >= bestVersion));
  const grantsOmitMe = Boolean(
    grantsKnown && grantsCanJudgeAccess && myGrantRole === undefined,
  );
  const protocolConfirmedNoRole =
    !effectiveRole &&
    (bestVersion !== null ||
      liveHost.owner_count !== undefined ||
      liveHost.is_team !== undefined ||
      accessTrackRef.current.sawRole);
  const isAccessRevoked = hostRemovedFromStore || grantsOmitMe || protocolConfirmedNoRole;
  const isLegacyNoRole = !isAccessRevoked && !effectiveRole;
  const isOwner = !isAccessRevoked && (effectiveRole === "owner" || isLegacyNoRole);
  const canEditLocal = isLocal && !isAccessRevoked;
  const canManageHost = canEditLocal || (isOwner && liveHost.online);
  const hostControl = useMemo(
    () =>
      createHostControl({
        hostId: host.id,
        isLocal,
        supervisorBotId: existing?.bot_user_id,
      }),
    [host.id, isLocal, existing?.bot_user_id],
  );

  const [tab, setTab] = useState<TabKey>(initialTab);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  const [loadWarn, setLoadWarn] = useState("");
  const [notice, setNotice] = useState("");
  const [dirPickerTarget, setDirPickerTarget] = useState<null | "scan_root" | "project">(null);
  const [remoteSummary, setRemoteSummary] = useState<SupervisorSummaryView | null>(null);
  const [summaryLoading, setSummaryLoading] = useState(false);
  const [supModelCustom, setSupModelCustom] = useState(false);
  const [supThinkCustom, setSupThinkCustom] = useState(false);
  const [probingCliAgentId, setProbingCliAgentId] = useState<string | null>(null);
  const [cliProbeError, setCliProbeError] = useState("");
  const probedCliAgentsRef = useRef<Set<string>>(new Set());
  const cliProbeSeqRef = useRef(0);

  // ---- Server-side routing / identity fields ----
  const [username, setUsername] = useState(
    () =>
      existing?.username ??
      `sup_${host.name.toLowerCase().replace(/[^a-z0-9_]/g, "").slice(0, 12) || "host"}`,
  );
  const [displayName, setDisplayName] = useState(
    () => existing?.display_name ?? `${host.name} 主管`,
  );
  const [driverKind, setDriverKind] = useState<SupervisorDriverKind>(
    () => (existing?.driver_kind === "builtin_api" ? "builtin_api" : "acp_cli"),
  );
  const [triggerPolicy, setTriggerPolicy] = useState<SupervisorTriggerPolicy>(
    () => existing?.trigger_policy ?? "owner_only",
  );
  const [allowedSenders, setAllowedSenders] = useState<string[]>(
    () => existing?.allowed_sender_ids ?? [],
  );
  const [maxHopDepth, setMaxHopDepth] = useState(() => existing?.max_hop_depth ?? 3);
  const [profileMd, setProfileMd] = useState(() => existing?.profile_md ?? "");
  const [disabled, setDisabled] = useState(() => Boolean(existing?.disabled_at));
  const [billingMode, setBillingMode] = useState<"me" | "team">(
    () => (host.is_team ? "team" : "me"),
  );

  // ---- Local SQLite states (local desktop or online remote owner via Live RPC) ----
  const [localCfg, setLocalCfg] = useState<SupervisorLocalConfig>(DEFAULT_LOCAL_CFG);
  const [localCfgLoaded, setLocalCfgLoaded] = useState(false);
  const persistedLocalCfgRef = useRef<SupervisorLocalConfig | null>(null);
  const [showApiKey, setShowApiKey] = useState(false);
  const [apiModels, setApiModels] = useState<string[]>([]);
  const [apiEnvModel, setApiEnvModel] = useState<string | null>(null);
  const [apiModelsLoading, setApiModelsLoading] = useState(false);
  const [apiModelsError, setApiModelsError] = useState("");
  const [apiModelsFetched, setApiModelsFetched] = useState(false);
  const [apiModelCustom, setApiModelCustom] = useState(false);
  const apiModelsFetchSeqRef = useRef(0);
  const lastAutoFetchKeyRef = useRef<string | null>(null);
  const apiModelsEndpointKeyRef = useRef<string | null>(null);
  const apiModelsTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const apiKeyInputRef = useRef<HTMLInputElement | null>(null);
  const apiModelInputRef = useRef<HTMLInputElement | null>(null);
  const apiModelSelectRef = useRef<HTMLSelectElement | null>(null);
  const apiModelCustomInputRef = useRef<HTMLInputElement | null>(null);
  const restoreApiModelFocusRef = useRef<"select" | "custom" | null>(null);
  const mountedRef = useRef(true);
  const localCfgModelRef = useRef(localCfg.model);
  localCfgModelRef.current = localCfg.model;
  const localCfgApiRef = useRef({
    baseUrl: localCfg.api_base_url ?? "",
    apiKey: localCfg.api_key ?? "",
  });
  localCfgApiRef.current = {
    baseUrl: localCfg.api_base_url ?? "",
    apiKey: localCfg.api_key ?? "",
  };
  const [loadedLocalCfg, setLoadedLocalCfg] = useState<SupervisorLocalConfig | null>(null);
  const [localCfgState, setLocalCfgState] = useState<"idle" | "loading" | "loaded" | "error">(
    "idle",
  );
  const loadSeqRef = useRef(0);
  const activeHostIdRef = useRef(host.id);
  activeHostIdRef.current = host.id;
  const [mcpPrefixInput, setMcpPrefixInput] = useState("");
  const [agents, setAgents] = useState<LocalAgent[]>([]);
  const [profiles, setProfiles] = useState<ModelProfile[]>([]);
  const [identities, setIdentities] = useState<SubagentIdentity[]>([]);
  const [editingIdent, setEditingIdent] = useState<IdentityDraft | null>(null);
  const [mcpDraftName, setMcpDraftName] = useState("");
  const [mcpDraftTransport, setMcpDraftTransport] = useState<"stdio" | "http">("stdio");
  const [mcpDraftCmd, setMcpDraftCmd] = useState("");
  const [mcpDraftArgs, setMcpDraftArgs] = useState("");
  const [mcpDraftUrl, setMcpDraftUrl] = useState("");

  const [scanRoots, setScanRoots] = useState<ScanRoot[]>([]);
  const [newRootPath, setNewRootPath] = useState("");
  const [newRootLabel, setNewRootLabel] = useState("");
  const [projects, setProjects] = useState<LocalProject[]>([]);
  const [newProjName, setNewProjName] = useState("");
  const [newProjPath, setNewProjPath] = useState("");
  const [newProjDesc, setNewProjDesc] = useState("");
  const [probeQuery, setProbeQuery] = useState("");
  const [probeHits, setProbeHits] = useState<ProjectCandidate[] | null>(null);

  const [schedules, setSchedules] = useState<LocalScheduleView[]>([]);
  const [schedName, setSchedName] = useState("");
  const [schedKind, setSchedKind] = useState<"cron" | "interval" | "once">("cron");
  const [schedExpr, setSchedExpr] = useState("0 9 * * *");
  const [schedInterval, setSchedInterval] = useState(3600);
  const [schedPrompt, setSchedPrompt] = useState("");

  const [rules, setRules] = useState<PermissionRuleView[]>([]);

  useEffect(() => {
    if (!existing) return;
    setUsername(existing.username);
    setDisplayName(existing.display_name);
    setDriverKind(existing.driver_kind === "builtin_api" ? "builtin_api" : "acp_cli");
    setTriggerPolicy(existing.trigger_policy);
    setAllowedSenders(existing.allowed_sender_ids ?? []);
    setMaxHopDepth(existing.max_hop_depth ?? 3);
    setProfileMd(existing.profile_md ?? "");
    setDisabled(Boolean(existing.disabled_at));
  }, [existing]);

  const loadLocalData = useCallback(async () => {
    const reqSeq = ++loadSeqRef.current;
    const reqHostId = host.id;
    lastAutoFetchKeyRef.current = null;
    probedCliAgentsRef.current.clear();
    if (!canManageHost) {
      setLocalCfgState("idle");
      setLoadedLocalCfg(null);
      return;
    }
    setLoadWarn("");
    setLocalCfgState("loading");
    const labels = [
      "主管运行配置",
      "宿主 Agent",
      "模型档位",
      "子代理",
      "扫描根目录",
      "常用项目",
      "定时巡检",
      "审批规则",
    ] as const;
    const results = await Promise.allSettled([
      hostControl.getSupervisorConfig(),
      hostControl.listAgents(),
      hostControl.listModelProfiles(),
      hostControl.listIdentities(),
      hostControl.listScanRoots(),
      hostControl.listProjects(),
      hostControl.listSchedules(),
      hostControl.listPermissionRules(),
    ]);
    if (loadSeqRef.current !== reqSeq || activeHostIdRef.current !== reqHostId) return;
    const failed: string[] = [];
    const pick = <T,>(idx: number, fallback: T): T => {
      const r = results[idx];
      if (r.status === "fulfilled") return r.value as T;
      const reason = r.reason instanceof Error ? r.reason.message : String(r.reason ?? "未知错误");
      failed.push(`${labels[idx]}（${reason}）`);
      return fallback;
    };
    const cfg = pick<SupervisorLocalConfig>(0, DEFAULT_LOCAL_CFG);
    const ags = pick<LocalAgent[]>(1, []);
    const profs = pick<ModelProfile[]>(2, []);
    const idents = pick<SubagentIdentity[]>(3, []);
    const roots = pick<ScanRoot[]>(4, []);
    const projs = pick<LocalProject[]>(5, []);
    const scheds = pick<LocalScheduleView[]>(6, []);
    const perms = pick<PermissionRuleView[]>(7, []);

    if (results[0].status === "fulfilled") {
      const mergedCfg = normalizeLocalConfig(cfg);
      if (isLocal) {
        persistedLocalCfgRef.current = mergedCfg;
        setLocalCfgLoaded(true);
      }
      setLocalCfg(mergedCfg);
      setLoadedLocalCfg(mergedCfg);
      setLocalCfgState("loaded");
      setMcpPrefixInput((mergedCfg.allowed_global_mcp_prefixes ?? []).join(", "));
    } else {
      if (isLocal) {
        persistedLocalCfgRef.current = null;
        setLocalCfgLoaded(false);
      }
      setLoadedLocalCfg(null);
      setLocalCfgState("error");
    }
    if (results[1].status === "fulfilled") setAgents(ags);
    if (results[2].status === "fulfilled") setProfiles(profs);
    if (results[3].status === "fulfilled") setIdentities(idents);
    if (results[4].status === "fulfilled") setScanRoots(roots);
    if (results[5].status === "fulfilled") setProjects(projs);
    if (results[6].status === "fulfilled") setSchedules(scheds);
    if (results[7].status === "fulfilled") setRules(perms);
    if (isLocal) {
      setState({
        ...(results[1].status === "fulfilled" ? { localAgents: ags } : {}),
        ...(results[2].status === "fulfilled" ? { modelProfiles: profs } : {}),
        ...(results[3].status === "fulfilled" ? { subagentIdentities: idents } : {}),
        ...(results[5].status === "fulfilled" ? { localProjects: projs } : {}),
        ...(results[4].status === "fulfilled" ? { scanRoots: roots } : {}),
      });
    }
    if (failed.length > 0) {
      setLoadWarn(`部分宿主配置读取失败：${failed.join("；")}`);
    }
  }, [canManageHost, host.id, hostControl, isLocal]);

  const loadRemoteSummary = useCallback(async () => {
    if (isAccessRevoked || canManageHost || !existing) return;
    setSummaryLoading(true);
    try {
      const sum = await supervisorsApi.summary(existing.bot_user_id);
      setRemoteSummary(sum);
    } catch {
      setRemoteSummary(null);
    } finally {
      setSummaryLoading(false);
    }
  }, [isAccessRevoked, canManageHost, existing]);

  useEffect(() => {
    void loadLocalData();
  }, [loadLocalData]);

  useEffect(() => {
    void loadRemoteSummary();
  }, [loadRemoteSummary]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      apiModelsFetchSeqRef.current += 1;
      if (apiModelsTimerRef.current !== null) {
        clearTimeout(apiModelsTimerRef.current);
        apiModelsTimerRef.current = null;
      }
    };
  }, []);

  useEffect(() => {
    apiModelsFetchSeqRef.current += 1;
    cliProbeSeqRef.current += 1;
    lastAutoFetchKeyRef.current = null;
    apiModelsEndpointKeyRef.current = null;
    probedCliAgentsRef.current.clear();
    if (apiModelsTimerRef.current !== null) {
      clearTimeout(apiModelsTimerRef.current);
      apiModelsTimerRef.current = null;
    }
    setApiModels([]);
    setApiEnvModel(null);
    setApiModelsLoading(false);
    setApiModelsError("");
    setApiModelsFetched(false);
    setApiModelCustom(false);
    setProbingCliAgentId(null);
    setCliProbeError("");
  }, [host.id]);

  const handleProbeCliAgent = useCallback(
    async (ag: LocalAgent, opts?: { manual?: boolean }) => {
      if (!canManageHost) return;
      const key = `${host.id}|${ag.id}`;
      if (!opts?.manual && probedCliAgentsRef.current.has(key)) return;
      probedCliAgentsRef.current.add(key);

      const seq = ++cliProbeSeqRef.current;
      const reqHostId = host.id;
      setProbingCliAgentId(ag.id);
      setCliProbeError("");
      try {
        const probed = await hostControl.probeAgent({
          agentId: ag.id,
          preset: ag.preset,
          cmd: ag.cmd,
          env: ag.env,
        });
        if (
          !mountedRef.current ||
          cliProbeSeqRef.current !== seq ||
          activeHostIdRef.current !== reqHostId
        ) {
          return;
        }
        if (!probed || typeof probed !== "object" || Array.isArray(probed)) {
          return;
        }
        if (probed.error) {
          setCliProbeError(probed.error);
          return;
        }
        if (probed.installed === false) {
          setCliProbeError(`未检测到 ${ag.name} 可执行文件，无法探测思考档位`);
          return;
        }
        const merged = mergeProbedAgentMetadata(ag, probed);
        const optimistic: LocalAgent = { ...ag, ...merged };
        setAgents((cur) => cur.map((a) => (a.id === ag.id ? optimistic : a)));
        if (isLocal) {
          setState((cur) => ({
            localAgents: cur.localAgents.map((a) => (a.id === ag.id ? optimistic : a)),
          }));
        }
        try {
          const saved = await hostControl.upsertAgent({
            ...ag,
            env: isLocal ? ag.env : undefined,
            ...merged,
          });
          if (
            mountedRef.current &&
            activeHostIdRef.current === reqHostId &&
            saved &&
            typeof saved === "object" &&
            "id" in saved
          ) {
            setAgents((cur) => cur.map((a) => (a.id === saved.id ? saved : a)));
            if (isLocal) {
              setState((cur) => ({
                localAgents: cur.localAgents.map((a) => (a.id === saved.id ? saved : a)),
              }));
            }
          }
        } catch {
          // 即使远端云控关闭导致无法回写 SQLite，本次弹窗内仍保留已探测到的真实选项。
        }
      } catch (e) {
        if (
          !mountedRef.current ||
          cliProbeSeqRef.current !== seq ||
          activeHostIdRef.current !== reqHostId
        ) {
          return;
        }
        setCliProbeError(e instanceof Error ? e.message : "探测 CLI 思考档位失败");
      } finally {
        if (
          mountedRef.current &&
          cliProbeSeqRef.current === seq &&
          activeHostIdRef.current === reqHostId
        ) {
          setProbingCliAgentId((cur) => (cur === ag.id ? null : cur));
        }
      }
    },
    [canManageHost, host.id, hostControl, isLocal],
  );

  const fetchDirectApiModels = useCallback(
    async (opts?: { manual?: boolean; baseUrl?: string; apiKey?: string }) => {
      if (!canManageHost || localCfgState !== "loaded") return;
      const trimmedBaseUrl = (opts?.baseUrl ?? localCfgApiRef.current.baseUrl).trim();
      const trimmedApiKey = (opts?.apiKey ?? localCfgApiRef.current.apiKey).trim();
      if (trimmedBaseUrl && !isValidHttpUrl(trimmedBaseUrl)) {
        if (opts?.manual) {
          setApiModelsError("模型 API Base URL 必须以 http:// 或 https:// 开头");
        }
        return;
      }
      const savedBaseUrl = (loadedLocalCfg?.api_base_url ?? "").trim();
      if (!isLocal && trimmedBaseUrl !== savedBaseUrl) {
        if (opts?.manual) {
          setApiModelsError("修改远端 API Base URL 后请先保存配置，再获取模型列表");
        }
        return;
      }
      if (apiModelsTimerRef.current !== null) {
        clearTimeout(apiModelsTimerRef.current);
        apiModelsTimerRef.current = null;
      }
      const fetchKey = isLocal
        ? `${host.id}|local|${trimmedBaseUrl}|${trimmedApiKey}`
        : `${host.id}|remote|${savedBaseUrl}|${loadedLocalCfg?.has_api_key ? "1" : "0"}|${loadedLocalCfg?.config_version ?? 0}`;
      if (!opts?.manual && lastAutoFetchKeyRef.current === fetchKey) return;
      lastAutoFetchKeyRef.current = fetchKey;

      const seq = ++apiModelsFetchSeqRef.current;
      const reqHostId = host.id;
      setApiModelsLoading(true);
      setApiModelsError("");
      try {
        const raw = await hostControl.listDirectApiModels(
          isLocal
            ? { apiBaseUrl: trimmedBaseUrl, apiKey: trimmedApiKey }
            : undefined,
        );
        if (
          !mountedRef.current ||
          apiModelsFetchSeqRef.current !== seq ||
          activeHostIdRef.current !== reqHostId
        ) {
          return;
        }
        const models = Array.isArray(raw)
          ? raw.filter((x): x is string => typeof x === "string" && x.trim().length > 0)
          : Array.isArray(raw?.models)
            ? raw.models.filter((x): x is string => typeof x === "string" && x.trim().length > 0)
            : [];
        const envModel =
          !Array.isArray(raw) && typeof raw?.default_model === "string" && raw.default_model.trim()
            ? raw.default_model.trim()
            : null;
        const wasModelInputFocused =
          typeof document !== "undefined" &&
          apiModelInputRef.current !== null &&
          document.activeElement === apiModelInputRef.current;
        const curModel = localCfgModelRef.current;
        if (wasModelInputFocused && models.length > 0) {
          restoreApiModelFocusRef.current =
            curModel && !models.includes(curModel) ? "custom" : "select";
        }
        apiModelsEndpointKeyRef.current = fetchKey;
        setApiModels(models);
        setApiEnvModel(envModel);
        setApiModelsFetched(true);
        if (models.length > 0 && curModel && models.includes(curModel)) {
          setApiModelCustom(false);
        }
      } catch (e) {
        if (
          !mountedRef.current ||
          apiModelsFetchSeqRef.current !== seq ||
          activeHostIdRef.current !== reqHostId
        ) {
          return;
        }
        if (apiModelsEndpointKeyRef.current !== fetchKey) {
          apiModelsEndpointKeyRef.current = null;
          setApiModels([]);
          setApiEnvModel(null);
          setApiModelsFetched(false);
        }
        setApiModelsError(e instanceof Error ? e.message : "获取模型列表失败");
      } finally {
        if (
          mountedRef.current &&
          apiModelsFetchSeqRef.current === seq &&
          activeHostIdRef.current === reqHostId
        ) {
          setApiModelsLoading(false);
        }
      }
    },
    [
      canManageHost,
      host.id,
      hostControl,
      isLocal,
      loadedLocalCfg?.api_base_url,
      loadedLocalCfg?.config_version,
      loadedLocalCfg?.has_api_key,
      localCfgState,
    ],
  );

  useEffect(() => {
    if (apiModelsTimerRef.current !== null) {
      clearTimeout(apiModelsTimerRef.current);
      apiModelsTimerRef.current = null;
    }
    if (!canManageHost || driverKind !== "builtin_api" || localCfgState !== "loaded") {
      return;
    }
    const trimmedBaseUrl = (localCfg.api_base_url ?? "").trim();
    const trimmedApiKey = (localCfg.api_key ?? "").trim();
    if (isLocal) {
      if (!trimmedBaseUrl && !trimmedApiKey) return;
      if (trimmedBaseUrl && !isValidHttpUrl(trimmedBaseUrl)) return;
      const isInitialPersisted =
        persistedLocalCfgRef.current !== null &&
        trimmedBaseUrl === (persistedLocalCfgRef.current.api_base_url ?? "").trim() &&
        trimmedApiKey === (persistedLocalCfgRef.current.api_key ?? "").trim();
      if (isInitialPersisted) {
        void fetchDirectApiModels({ baseUrl: trimmedBaseUrl, apiKey: trimmedApiKey });
      } else {
        apiModelsTimerRef.current = setTimeout(() => {
          apiModelsTimerRef.current = null;
          void fetchDirectApiModels({ baseUrl: trimmedBaseUrl, apiKey: trimmedApiKey });
        }, 500);
      }
    } else {
      const savedBaseUrl = (loadedLocalCfg?.api_base_url ?? "").trim();
      const hasRemoteCreds = Boolean(savedBaseUrl || loadedLocalCfg?.has_api_key);
      if (!hasRemoteCreds || trimmedBaseUrl !== savedBaseUrl) return;
      void fetchDirectApiModels({ baseUrl: trimmedBaseUrl });
    }
    return () => {
      if (apiModelsTimerRef.current !== null) {
        clearTimeout(apiModelsTimerRef.current);
        apiModelsTimerRef.current = null;
      }
    };
  }, [
    canManageHost,
    driverKind,
    localCfgState,
    isLocal,
    localCfg.api_base_url,
    localCfg.api_key,
    loadedLocalCfg?.api_base_url,
    loadedLocalCfg?.has_api_key,
    loadedLocalCfg?.config_version,
    fetchDirectApiModels,
  ]);

  useEffect(() => {
    const target = restoreApiModelFocusRef.current;
    if (!target || apiModels.length === 0) return;
    restoreApiModelFocusRef.current = null;
    if (target === "custom") {
      const el = apiModelCustomInputRef.current;
      if (el) {
        el.focus();
        const len = el.value.length;
        try {
          el.setSelectionRange(len, len);
        } catch {
          // ignore non-selectable input types
        }
      }
    } else {
      apiModelSelectRef.current?.focus();
    }
  }, [apiModels.length, apiModelCustom]);

  // 白名单选择器：加载主机授权成员，与好友列表合并去重
  useEffect(() => {
    if (triggerPolicy !== "allowlist" || !isOwner) return;
    if (s.hostGrants?.length) return;
    void refreshHostGrants(host.id).catch(() => {});
  }, [triggerPolicy, isOwner, host.id, s.hostGrants]);

  const allowlistCandidates = useMemo<UserPublic[]>(() => {
    const map = new Map<string, UserPublic>();
    for (const g of s.hostGrants ?? []) {
      if (!g.user.is_bot && g.user.account_kind !== "supervisor") {
        map.set(g.user.id, g.user);
      }
    }
    for (const f of s.friends ?? []) {
      if (!f.user.is_bot && f.user.account_kind !== "supervisor" && !map.has(f.user.id)) {
        map.set(f.user.id, f.user);
      }
    }
    return Array.from(map.values()).sort((a, b) =>
      a.display_name.localeCompare(b.display_name, "zh-CN"),
    );
  }, [s.hostGrants, host.id, s.friends]);

  const closeDialog = useCallback(() => {
    const el = dialogRef.current;
    if (el && typeof el.close === "function" && el.open) el.close();
    else onClose();
  }, [dialogRef, onClose]);

  useEffect(() => {
    if (isAccessRevoked) {
      closeDialog();
    }
  }, [isAccessRevoked, closeDialog]);

  const upsertSupInStore = (item: SupervisorView) => {
    setState((cur) => {
      const idx = cur.supervisors.findIndex((x) => x.bot_user_id === item.bot_user_id);
      const next =
        idx >= 0
          ? cur.supervisors.map((x, i) => (i === idx ? item : x))
          : [...cur.supervisors, item];
      return { supervisors: next };
    });
  };

  const resolveServerStateText = async (
    fallbackSup: SupervisorView | null,
    targetHostId: string,
  ): Promise<string> => {
    try {
      if (fallbackSup) {
        const latest = await supervisorsApi.get(fallbackSup.bot_user_id);
        upsertSupInStore(latest);
        return `服务端当前：${formatServerConfigSummary(latest)}`;
      }
      const list = await supervisorsApi.list();
      const latest = list.find((x) => x.host_id === targetHostId) ?? null;
      if (latest) upsertSupInStore(latest);
      return `服务端当前：${formatServerConfigSummary(latest)}`;
    } catch {
      return `服务端（保存前已知状态）：${formatServerConfigSummary(fallbackSup)}`;
    }
  };

  const handleSaveGeneral = async () => {
    if (isAccessRevoked || (!isOwner && !canEditLocal)) return;
    setErr("");
    setNotice("");
    if (isLocal && (!localCfgLoaded || !persistedLocalCfgRef.current)) {
      setErr("尚未成功读取本机主管配置快照，已禁止写入本机配置，请先点击「重试」重新加载。");
      return;
    }
    const trimmedBaseUrl = (localCfg.api_base_url ?? "").trim();
    if (canManageHost && driverKind === "builtin_api" && trimmedBaseUrl) {
      if (!isValidHttpUrl(trimmedBaseUrl)) {
        setErr("模型 API Base URL 必须以 http:// 或 https:// 开头");
        return;
      }
    }
    setBusy(true);
    try {
      let prevPersistedLocal: SupervisorLocalConfig | null = null;
      let savedLocal: SupervisorLocalConfig | null = null;
      const normalizedApiTimeout =
        typeof localCfg.api_timeout_secs === "number" && Number.isFinite(localCfg.api_timeout_secs)
          ? Math.min(600, Math.max(10, Math.round(localCfg.api_timeout_secs)))
          : undefined;
      const normalizedApiMaxSteps =
        typeof localCfg.api_max_steps === "number" && Number.isFinite(localCfg.api_max_steps)
          ? Math.min(64, Math.max(1, Math.round(localCfg.api_max_steps)))
          : undefined;
      if (isLocal) {
        const baseVersion = persistedLocalCfgRef.current!.config_version ?? 0;
        const prefixes = mcpPrefixInput
          .split(",")
          .map((x) => x.trim())
          .filter(Boolean);
        const nextLocal: SupervisorLocalConfig = {
          ...localCfg,
          driver_kind: driverKind,
          thinking_level: (localCfg.thinking_level ?? "").trim(),
          profile_md: profileMd,
          allowed_global_mcp_prefixes: prefixes,
          api_base_url: trimmedBaseUrl,
          api_key: (localCfg.api_key ?? "").trim(),
          api_timeout_secs: normalizedApiTimeout,
          api_max_steps: normalizedApiMaxSteps,
        };
        const casRes = await hostBridge.compareAndSwapSupervisorConfig(baseVersion, nextLocal);
        if (casRes.status === "conflict") {
          const currentLocal = normalizeLocalConfig(casRes.current);
          throw new Error(
            `本机主管配置已被其他窗口修改，已保留对方改动并取消本次保存；` +
              `本机当前：${formatLocalConfigSummary(currentLocal)}。请刷新或重新打开弹窗后重试。`,
          );
        }
        savedLocal = normalizeLocalConfig(casRes.config);
        prevPersistedLocal = normalizeLocalConfig(casRes.previous);
      }
      let savedSup: SupervisorView | null = existing;
      if (isOwner) {
        try {
          if (!existing) {
            savedSup = await supervisorsApi.create(host.id, {
              username: username.trim(),
              display_name: displayName.trim() || `${host.name} 主管`,
              driver_kind: driverKind,
              trigger_policy: triggerPolicy,
              profile_md: profileMd,
              billing_mode: billingMode,
            });
            upsertSupInStore(savedSup);
          } else {
            savedSup = await supervisorsApi.update(existing.bot_user_id, {
              display_name: displayName.trim() || existing.display_name,
              driver_kind: driverKind,
              trigger_policy: triggerPolicy,
              allowed_sender_ids: allowedSenders,
              max_hop_depth: maxHopDepth,
              profile_md: profileMd,
              disabled,
            });
            upsertSupInStore(savedSup);
          }
        } catch (serverErr) {
          const serverMsg = serverErr instanceof Error ? serverErr.message : String(serverErr ?? "保存失败");
          if (savedLocal && prevPersistedLocal) {
            const expectedVersion = savedLocal.config_version ?? 0;
            try {
              const rollbackRes = await hostBridge.compareAndSwapSupervisorConfig(
                expectedVersion,
                prevPersistedLocal,
              );
              if (rollbackRes.status === "conflict") {
                const currentLocal = normalizeLocalConfig(rollbackRes.current);
                const serverStateText = await resolveServerStateText(existing, host.id);
                throw new Error(
                  `${serverMsg}。检测到本机配置在等待期间已被其他窗口修改，已跳过自动回滚以保留对方改动；` +
                    `本机当前：${formatLocalConfigSummary(currentLocal)}；` +
                    `${serverStateText}。请刷新后核对。`,
                );
              }
              persistedLocalCfgRef.current = normalizeLocalConfig(rollbackRes.config);
            } catch (rollbackErr) {
              if (rollbackErr instanceof Error && rollbackErr.message.startsWith(`${serverMsg}。`)) {
                throw rollbackErr;
              }
              const rollbackMsg =
                rollbackErr instanceof Error ? rollbackErr.message : String(rollbackErr ?? "未知错误");
              const serverStateText = await resolveServerStateText(existing, host.id);
              throw new Error(
                `${serverMsg}。本机配置回滚失败（${rollbackMsg}）；` +
                  `本机上次写入：${formatLocalConfigSummary(savedLocal)}；` +
                  `${serverStateText}。请刷新后核对。`,
              );
            }
          }
          throw serverErr;
        }
      }
      if (savedLocal) {
        persistedLocalCfgRef.current = savedLocal;
        setLocalCfg(savedLocal);
      }
      let skippedHostWrite = false;
      if (!isLocal && canManageHost) {
        if (localCfgState !== "loaded" || !loadedLocalCfg) {
          skippedHostWrite = true;
        } else {
          const prefixes = mcpPrefixInput
            .split(",")
            .map((x) => x.trim())
            .filter(Boolean);
          const nextLocal: SupervisorLocalConfig = {
            ...localCfg,
            driver_kind: driverKind,
            thinking_level: (localCfg.thinking_level ?? "").trim(),
            profile_md: profileMd,
            allowed_global_mcp_prefixes: prefixes,
            api_base_url: trimmedBaseUrl,
            api_timeout_secs: normalizedApiTimeout,
            api_max_steps: normalizedApiMaxSteps,
            ...(isLocal ? { api_key: (localCfg.api_key ?? "").trim() } : {}),
          };
          {
            const patch: SupervisorLocalConfigPatch = {};
            let hasDiff = false;
            const eqArr = (a: string[] = [], b: string[] = []) =>
              a.length === b.length && a.every((v, i) => v === b[i]);
            if (nextLocal.driver_kind !== loadedLocalCfg.driver_kind) {
              patch.driver_kind = nextLocal.driver_kind;
              hasDiff = true;
            }
            if ((nextLocal.agent_id ?? null) !== (loadedLocalCfg.agent_id ?? null)) {
              patch.agent_id = nextLocal.agent_id ?? null;
              hasDiff = true;
            }
            if (nextLocal.model !== loadedLocalCfg.model) {
              patch.model = nextLocal.model;
              hasDiff = true;
            }
            if (nextLocal.thinking_level !== loadedLocalCfg.thinking_level) {
              patch.thinking_level = nextLocal.thinking_level;
              hasDiff = true;
            }
            if (nextLocal.profile_md !== loadedLocalCfg.profile_md) {
              patch.profile_md = nextLocal.profile_md;
              hasDiff = true;
            }
            if (
              !eqArr(
                nextLocal.allowed_global_mcp_prefixes,
                loadedLocalCfg.allowed_global_mcp_prefixes,
              )
            ) {
              patch.allowed_global_mcp_prefixes = nextLocal.allowed_global_mcp_prefixes;
              hasDiff = true;
            }
            if (
              nextLocal.isolate_default_customizations !==
              loadedLocalCfg.isolate_default_customizations
            ) {
              patch.isolate_default_customizations = nextLocal.isolate_default_customizations;
              hasDiff = true;
            }
            if (nextLocal.warm_ttl_secs !== loadedLocalCfg.warm_ttl_secs) {
              patch.warm_ttl_secs = nextLocal.warm_ttl_secs;
              hasDiff = true;
            }
            if (nextLocal.warm_max_turns !== loadedLocalCfg.warm_max_turns) {
              patch.warm_max_turns = nextLocal.warm_max_turns;
              hasDiff = true;
            }
            if (nextLocal.max_parallel_subagents !== loadedLocalCfg.max_parallel_subagents) {
              patch.max_parallel_subagents = nextLocal.max_parallel_subagents;
              hasDiff = true;
            }
            if (nextLocal.max_blocked_tool_calls !== loadedLocalCfg.max_blocked_tool_calls) {
              patch.max_blocked_tool_calls = nextLocal.max_blocked_tool_calls;
              hasDiff = true;
            }
            if (nextLocal.approval_timeout_secs !== loadedLocalCfg.approval_timeout_secs) {
              patch.approval_timeout_secs = nextLocal.approval_timeout_secs;
              hasDiff = true;
            }
            if ((nextLocal.api_base_url ?? "") !== (loadedLocalCfg.api_base_url ?? "")) {
              patch.api_base_url = nextLocal.api_base_url ?? "";
              hasDiff = true;
            }
            // Omit untouched limits; only an explicit clear should remove a host override.
            if (
              localCfg.api_timeout_secs !== loadedLocalCfg.api_timeout_secs &&
              nextLocal.api_timeout_secs !== loadedLocalCfg.api_timeout_secs
            ) {
              patch.api_timeout_secs = nextLocal.api_timeout_secs ?? null;
              hasDiff = true;
            }
            if (
              localCfg.api_max_steps !== loadedLocalCfg.api_max_steps &&
              nextLocal.api_max_steps !== loadedLocalCfg.api_max_steps
            ) {
              patch.api_max_steps = nextLocal.api_max_steps ?? null;
              hasDiff = true;
            }
            if (hasDiff) {
              if (typeof loadedLocalCfg.config_version === "number") {
                patch.expected_version = loadedLocalCfg.config_version;
              }
              const saved = await hostControl.setSupervisorConfig(patch);
              // The host echoes unset options as JSON null; keep the editor's empty baseline.
              const mergedSaved = normalizeLocalConfig({
                ...saved,
                api_timeout_secs: saved.api_timeout_secs ?? undefined,
                api_max_steps: saved.api_max_steps ?? undefined,
              });
              setLocalCfg(mergedSaved);
              setLoadedLocalCfg(mergedSaved);
            }
          }
        }
      }
      if (skippedHostWrite) {
        setNotice("云端主管配置已保存；宿主机运行配置尚未成功加载，已跳过宿主写入以避免覆盖默认配置");
      } else {
        setNotice("主管配置已保存");
      }
    } catch (e) {
      setErr(e instanceof Error ? e.message : "保存失败");
    } finally {
      setBusy(false);
    }
  };

  const handleDeleteSupervisor = async () => {
    if (!existing || !isOwner || isAccessRevoked) return;
    if (
      !(await confirmDialog(
        `确定删除「${existing.display_name}」？删除后其账号将停用并退出群聊，聊天历史保留。`,
        { danger: true, okText: "删除主管" },
      ))
    ) {
      return;
    }
    setBusy(true);
    setErr("");
    try {
      await supervisorsApi.remove(existing.bot_user_id);
      setState((cur) => ({
        supervisors: cur.supervisors.filter((x) => x.bot_user_id !== existing.bot_user_id),
      }));
      closeDialog();
    } catch (e) {
      setErr(e instanceof Error ? e.message : "删除主管失败");
    } finally {
      setBusy(false);
    }
  };

  const handleOpenDm = async () => {
    if (!existing) return;
    try {
      const res = await supervisorsApi.openDm(existing.bot_user_id);
      setState({ tab: "chats" });
      openConversation(res.conversation_id);
      closeDialog();
    } catch (e) {
      setErr(e instanceof Error ? e.message : "打开私聊失败");
    }
  };

  const handleSaveProfile = async (draft: ModelProfileDraft, saveAsNew: boolean) => {
    setBusy(true);
    setErr("");
    setNotice("");
    try {
      await hostControl.upsertModelProfile({
        id: saveAsNew ? undefined : draft.id,
        name: draft.name.trim(),
        description: draft.description.trim(),
        agent_id: draft.agent_id,
        model: draft.model.trim(),
        thinking_level: draft.thinking_level.trim(),
      });
      await loadLocalData();
      setNotice(saveAsNew ? "已另存为新模型档位" : "模型档位已保存");
    } catch (e) {
      const msg = e instanceof Error ? e.message : "保存模型档位失败";
      setErr(msg);
      throw new Error(msg);
    } finally {
      setBusy(false);
    }
  };

  const handleCreateInlineProfile = async (draft: ModelProfileDraft): Promise<ModelProfile> => {
    setErr("");
    setNotice("");
    const saved = await hostControl.upsertModelProfile({
      name: draft.name.trim(),
      description: draft.description.trim(),
      agent_id: draft.agent_id,
      model: draft.model.trim(),
      thinking_level: draft.thinking_level.trim(),
    });
    const nextProfiles = [...profiles.filter((p) => p.id !== saved.id), saved];
    setProfiles(nextProfiles);
    if (isLocal) setState({ modelProfiles: nextProfiles });
    setNotice(`已新建并绑定模型档位「${saved.name}」`);
    return saved;
  };

  const handleDeleteProfile = async (prof: ModelProfile, refNames: string[]) => {
    if (refNames.length > 0) {
      setErr(`模型档位「${prof.name}」仍被以下子代理引用，无法删除：${refNames.join("、")}`);
      return;
    }
    if (
      !(await confirmDialog(`确定删除模型档位「${prof.name}」？`, {
        danger: true,
        okText: "删除",
      }))
    ) {
      return;
    }
    setBusy(true);
    setErr("");
    try {
      await hostControl.deleteModelProfile(prof.id);
      await loadLocalData();
      setNotice(`已删除模型档位「${prof.name}」`);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "删除模型档位失败");
    } finally {
      setBusy(false);
    }
  };

  const handleSaveIdentity = async () => {
    if (!editingIdent) return;
    if (!editingIdent.name.trim()) {
      setErr("请填写子代理名称（如：开发 / 代码审查官）");
      return;
    }
    if (editingIdent.profiles.length === 0) {
      setErr("请至少为子代理绑定 1 个模型档位");
      return;
    }
    setBusy(true);
    setErr("");
    setNotice("");
    try {
      // 不再因绑定 Pi 档位而清空 builtin_tools / custom_mcp_servers；MCP 归属身份，运行时按 attempt 跳过。
      await hostControl.upsertIdentity(
        {
          id: editingIdent.id,
          name: editingIdent.name.trim(),
          description: editingIdent.description.trim(),
          profiles: editingIdent.profiles.map((b) => ({
            profile_id: b.profile_id,
            preference: b.preference.trim(),
          })),
          permission_policy: editingIdent.permission_policy,
          mode: editingIdent.mode,
          use_worktree: editingIdent.mode === "write" ? editingIdent.use_worktree : false,
          system_prompt: editingIdent.system_prompt,
          builtin_tools: editingIdent.builtin_tools,
          custom_mcp_servers: editingIdent.custom_mcp_servers,
        },
        {
          onPending: () => setNotice("正在等待宿主机桌面端安全确认…"),
        },
      );
      setEditingIdent(null);
      await loadLocalData();
      setNotice("子代理已保存");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "保存子代理失败");
    } finally {
      setBusy(false);
    }
  };

  const handleDeleteIdentity = async (ident: SubagentIdentity) => {
    if (!(await confirmDialog(`确定删除身份「${ident.name}」？`, { danger: true, okText: "删除" }))) {
      return;
    }
    setBusy(true);
    setErr("");
    try {
      await hostControl.deleteIdentity(ident.id);
      await loadLocalData();
    } catch (e) {
      setErr(e instanceof Error ? e.message : "删除身份失败");
    } finally {
      setBusy(false);
    }
  };

  const addCustomMcpToDraft = () => {
    if (!editingIdent) return;
    const name = mcpDraftName.trim();
    if (!name) return;
    const next: CustomMcpServer =
      mcpDraftTransport === "stdio"
        ? {
            name,
            transport: "stdio",
            command: mcpDraftCmd.trim() || null,
            args: mcpDraftArgs
              .trim()
              .split(/\s+/)
              .filter(Boolean),
            env: {},
            url: null,
            headers: {},
          }
        : {
            name,
            transport: "http",
            command: null,
            args: [],
            env: {},
            url: mcpDraftUrl.trim() || null,
            headers: {},
          };
    setEditingIdent({
      ...editingIdent,
      custom_mcp_servers: [...editingIdent.custom_mcp_servers, next],
    });
    setMcpDraftName("");
    setMcpDraftCmd("");
    setMcpDraftArgs("");
    setMcpDraftUrl("");
  };

  const handleAddScanRoot = async () => {
    if (!newRootPath.trim()) return;
    setBusy(true);
    setErr("");
    try {
      await hostControl.upsertScanRoot({
        path: newRootPath.trim(),
        label: newRootLabel.trim() || newRootPath.trim().split(/[\\/]/).pop() || "",
      });
      setNewRootPath("");
      setNewRootLabel("");
      await loadLocalData();
    } catch (e) {
      setErr(e instanceof Error ? e.message : "添加扫描根目录失败");
    } finally {
      setBusy(false);
    }
  };

  const handleAddProject = async () => {
    if (!newProjName.trim() || !newProjPath.trim()) return;
    setBusy(true);
    setErr("");
    try {
      await hostControl.upsertProject({
        name: newProjName.trim(),
        path: newProjPath.trim(),
        description: newProjDesc.trim(),
        is_favorite: true,
      });
      setNewProjName("");
      setNewProjPath("");
      setNewProjDesc("");
      await loadLocalData();
    } catch (e) {
      setErr(e instanceof Error ? e.message : "添加常用项目失败");
    } finally {
      setBusy(false);
    }
  };

  const handleProbeProjects = async () => {
    setErr("");
    try {
      const hits = await hostControl.findProjects(probeQuery, true);
      setProbeHits(hits);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "检索项目失败");
    }
  };

  const handleAddSchedule = async () => {
    if (!schedName.trim() || !schedPrompt.trim()) return;
    const convId = existing?.dm_conversation_id ?? s.activeConv ?? "";
    if (!convId) {
      setErr("请先打开与主管的私聊会话后再创建定时任务");
      return;
    }
    if (schedKind === "interval") {
      if (
        !Number.isFinite(schedInterval) ||
        schedInterval < MIN_SCHEDULE_INTERVAL_SECS ||
        schedInterval > MAX_SCHEDULE_INTERVAL_SECS
      ) {
        setErr(
          `间隔秒数必须在 ${MIN_SCHEDULE_INTERVAL_SECS}～${MAX_SCHEDULE_INTERVAL_SECS} 之间`,
        );
        return;
      }
    }
    setBusy(true);
    setErr("");
    try {
      await hostControl.upsertSchedule({
        conversation_id: convId,
        name: schedName.trim(),
        schedule_kind: schedKind,
        cron_expr: schedKind === "cron" ? schedExpr.trim() : null,
        interval_secs: schedKind === "interval" ? Math.trunc(schedInterval) : null,
        prompt: schedPrompt.trim(),
        enabled: true,
      });
      setSchedName("");
      setSchedPrompt("");
      await loadLocalData();
      setNotice("定时巡检已保存（本机宿主时钟驱动）");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "保存定时任务失败");
    } finally {
      setBusy(false);
    }
  };

  const supervisorAgents = useMemo(
    () => agents.filter((a) => a.supports_supervisor && !isPiPreset(a.preset, a.cmd)),
    [agents],
  );
  const selectedSupAgent = agents.find((a) => a.id === localCfg.agent_id) ?? null;
  const effectiveSupAgent = selectedSupAgent ?? supervisorAgents[0] ?? null;
  const supModelOpts = effectiveSupAgent?.model_options ?? [];
  const supThinkingCatalog = useMemo(
    () => resolveAgentThinkingOptions(effectiveSupAgent, localCfg.model),
    [effectiveSupAgent, localCfg.model],
  );
  const thinkValues = useMemo(
    () => new Set(supThinkingCatalog.options.map((o) => o.value)),
    [supThinkingCatalog.options],
  );
  const isProbingSupAgent = Boolean(
    effectiveSupAgent && probingCliAgentId === effectiveSupAgent.id,
  );
  const supThinkHintId = `${idPrefix}-think-hint`;
  const hasSupThinkHint = Boolean(
    cliProbeError ||
      isProbingSupAgent ||
      supThinkingCatalog.probed ||
      supThinkingCatalog.probedEmpty,
  );

  useEffect(() => {
    if (!canManageHost || driverKind !== "acp_cli" || localCfgState !== "loaded") return;
    if (!effectiveSupAgent || hasProbedThinking(effectiveSupAgent)) return;
    void handleProbeCliAgent(effectiveSupAgent, { manual: false });
  }, [canManageHost, driverKind, localCfgState, effectiveSupAgent, handleProbeCliAgent]);

  const isRemoteUrlDirty =
    !isLocal &&
    localCfgState === "loaded" &&
    (localCfg.api_base_url ?? "").trim() !== (loadedLocalCfg?.api_base_url ?? "").trim();
  const apiModelHintId = `${idPrefix}-api-model-hint`;
  const hasApiModelHint = Boolean(
    apiModelsError || isRemoteUrlDirty || apiModelsLoading || apiModelsFetched,
  );
  const directApiThinkValues = useMemo(
    () => new Set(DIRECT_API_THINKING_LEVEL_OPTIONS.map((o) => o.value)),
    [],
  );
  const remoteOnline = !canManageHost && Boolean(remoteSummary?.host_online);
  const profCount = canManageHost
    ? profiles.length
    : remoteOnline && remoteSummary?.model_profiles
      ? remoteSummary.model_profiles.length
      : null;
  const identCount = canManageHost ? identities.length : remoteOnline ? remoteSummary!.identities.length : null;
  const projCount = canManageHost ? projects.length : remoteOnline ? remoteSummary!.projects.length : null;
  const schedCount = canManageHost ? schedules.length : remoteOnline ? remoteSummary!.schedules.length : null;
  const ruleCount = canManageHost
    ? rules.length
    : remoteOnline
      ? remoteSummary!.permission_rules.length
      : null;

  return (
    <dialog
      ref={dialogRef}
      {...LIGHT_DISMISS_PROPS}
      className={cx("sup-modal-dialog")}
      aria-labelledby={titleId}
      data-testid="supervisor-config-modal"
    >
      <div className={cx("sup-modal-panel")}>
        <header className={cx("sup-drawer-head")}>
          <div className={cx("row")} style={{ gap: 8 }}>
            <CpuIcon size={16} />
            <h2 id={titleId} className={cx("sup-drawer-title")}>
              {existing ? `主管设置 · ${existing.display_name}` : `为 @${host.name} 启用主管`}
            </h2>
            {isLocal ? (
              <span className={cx("sup-local-tag")}>本机 SQLite</span>
            ) : isOwner && liveHost.online ? (
              <span className={cx("sup-rpc-badge is-online")} data-testid="sup-rpc-status-badge">
                <span className={cx("sup-rpc-dot")} aria-hidden="true" />
                在线 · 安全 RPC 直连
              </span>
            ) : !host.online ? (
              <span className={cx("sup-rpc-badge is-offline")} data-testid="sup-rpc-status-badge">
                <span className={cx("sup-rpc-dot")} aria-hidden="true" />
                离线 · 只读
              </span>
            ) : null}
          </div>
          <div className={cx("row")} style={{ gap: 6 }}>
            {existing && (
              <button
                type="button"
                className={cx("btn-ghost sup-mini-btn")}
                onClick={() => void handleOpenDm()}
              >
                去对话
              </button>
            )}
            {(canManageHost || existing) && (
              <button
                type="button"
                className={cx("icon-btn")}
                aria-label={canManageHost ? "刷新宿主配置" : "刷新只读摘要"}
                title={canManageHost ? "刷新宿主配置" : "刷新只读摘要"}
                disabled={summaryLoading}
                onClick={() => void (canManageHost ? loadLocalData() : loadRemoteSummary())}
              >
                <RefreshIcon size={14} />
              </button>
            )}
            <button
              type="button"
              className={cx("icon-btn")}
              aria-label="关闭"
              title="关闭"
              onClick={closeDialog}
            >
              <XIcon size={16} />
            </button>
          </div>
        </header>

        <div className={cx("sup-top-tabs")} role="tablist" aria-label="主管配置分区">
          {(
            [
              ["general", "基础与路由"],
              ["profiles", profCount === null ? "模型档位" : `模型档位 (${profCount})`],
              ["identities", identCount === null ? "子代理" : `子代理 (${identCount})`],
              ["projects", projCount === null ? "常用项目" : `常用项目 (${projCount})`],
              ["schedules", schedCount === null ? "定时巡检" : `定时巡检 (${schedCount})`],
              ["rules", ruleCount === null ? "审批规则" : `审批规则 (${ruleCount})`],
            ] as const
          ).map(([k, label]) => (
            <button
              key={k}
              type="button"
              role="tab"
              aria-selected={tab === k}
              className={cx(`sup-tab-btn${tab === k ? " on" : ""}`)}
              data-testid={`sup-cfg-tab-${k}`}
              onClick={() => {
                setTab(k);
                setErr("");
                setNotice("");
              }}
            >
              {label}
            </button>
          ))}
        </div>

        {!isLocal && canManageHost && (
          <div className={cx("sup-rpc-infobar")} role="status" data-testid="sup-rpc-infobar">
            <span>
              已直连远端宿主 <strong>@{host.name}</strong>，修改将实时写入宿主 SQLite。命令环境变量与 MCP 密钥保持脱敏，仅支持覆写。
            </span>
          </div>
        )}

        {!canManageHost && tab !== "general" && (
          <div className={cx("sup-offline-banner")} role="status">
            {!host.online ? (
              <>
                宿主机 <strong>@{host.name}</strong> 当前离线或未连线；待宿主重新上线后即可直接远程编辑模型档位、子代理、项目、定时与审批规则。
              </>
            ) : !existing ? (
              <>
                宿主机 <strong>@{host.name}</strong> 当前在线；请先在「基础与路由」中创建主管。
              </>
            ) : (
              <>
                <strong>只读预览</strong> · 已通过安全 RPC 拉取 <strong>@{host.name}</strong> 的脱敏摘要（仅宿主 Owner 可修改配置）。
              </>
            )}
          </div>
        )}

        {loadWarn && (
          <div style={{ padding: "8px 16px 0" }}>
            <div className={cx("sup-notice-err row between")} role="alert" style={{ gap: 8 }}>
              <span style={{ wordBreak: "break-word" }}>{loadWarn}</span>
              <button
                type="button"
                className={cx("btn-ghost sup-mini-btn")}
                onClick={() => void loadLocalData()}
              >
                重试
              </button>
            </div>
          </div>
        )}

        {err && (
          <div style={{ padding: "8px 16px 0" }}>
            <div className={cx("auth-err")} role="alert">
              {err}
            </div>
          </div>
        )}
        {notice && (
          <div style={{ padding: "8px 16px 0" }}>
            <div className={cx("sup-notice-ok")} role="status">
              {notice}
            </div>
          </div>
        )}

        <div className={cx("sup-modal-body")}>
          {/* ===== Tab 1: 基础与路由 ===== */}
          {tab === "general" && (
            <div className={cx("sup-form-stack")}>
              {isAccessRevoked ? (
                <div className={cx("sup-offline-banner")} role="alert">
                  你对该主机的访问权限已被撤销，当前配置仅只读查看。
                </div>
              ) : !isOwner ? (
                <div className={cx("sup-offline-banner")}>
                  你当前角色为 <strong>{effectiveRole}</strong>，仅主机 Owner 可修改服务端路由策略；敏感命令与环境变量已脱敏。
                </div>
              ) : null}

              <div className={cx("sup-form-grid")}>
                <div className={cx("sup-field")}>
                  <label htmlFor={`${idPrefix}-uname`}>主管用户名（@）</label>
                  <input
                    id={`${idPrefix}-uname`}
                    value={username}
                    disabled={Boolean(existing) || !isOwner}
                    onChange={(e) => setUsername(e.target.value)}
                    placeholder="如 sup_14x"
                  />
                </div>
                <div className={cx("sup-field")}>
                  <label htmlFor={`${idPrefix}-dname`}>展示名称</label>
                  <input
                    id={`${idPrefix}-dname`}
                    value={displayName}
                    disabled={!isOwner}
                    onChange={(e) => setDisplayName(e.target.value)}
                    placeholder="如 14X 主管"
                  />
                </div>
                <div className={cx("sup-field")}>
                  <label htmlFor={`${idPrefix}-driver`}>主管驱动</label>
                  <select
                    id={`${idPrefix}-driver`}
                    value={driverKind}
                    disabled={!isOwner}
                    onChange={(e) => {
                      setDriverKind(e.target.value as SupervisorDriverKind);
                      setSupThinkCustom(false);
                    }}
                  >
                    <option value="acp_cli">{driverKindLabel("acp_cli")}</option>
                    <option value="builtin_api">{driverKindLabel("builtin_api")}</option>
                  </select>
                </div>
                <div className={cx("sup-field")}>
                  <label htmlFor={`${idPrefix}-policy`}>群聊 @ 触发策略</label>
                  <select
                    id={`${idPrefix}-policy`}
                    value={triggerPolicy}
                    disabled={!isOwner}
                    onChange={(e) => setTriggerPolicy(e.target.value as SupervisorTriggerPolicy)}
                  >
                    <option value="owner_only">仅主机 Owner</option>
                    <option value="allowlist">指定白名单成员</option>
                    <option value="group_any">群内所有人类成员</option>
                  </select>
                </div>
              </div>

              {!existing ? (
                <div className={cx("sup-field")}>
                  <label htmlFor={`${idPrefix}-billing`}>配额归属</label>
                  <select
                    id={`${idPrefix}-billing`}
                    value={billingMode}
                    onChange={(e) => setBillingMode(e.target.value as "me" | "team")}
                  >
                    <option value="me">个人主机（计入我的配额）</option>
                    <option value="team">团队主机（无单人归属）</option>
                  </select>
                </div>
              ) : (
                <div className={cx("sup-field-row")}>
                  <div className={cx("sup-field")}>
                    <span className={cx("sup-label-txt")}>配额归属</span>
                    <div className={cx("row")} style={{ gap: 6, flexWrap: "wrap", paddingTop: 4 }}>
                      <span className={cx("acp-chip")} data-testid="supervisor-billing-readonly">
                        {existing.billing_user_id
                          ? "个人主机（计入归属人配额）"
                          : "团队主机（无单人归属）"}
                      </span>
                    </div>
                  </div>
                  {!canManageHost && remoteSummary?.host_online && remoteSummary.supervisor_agent_name && (
                    <div className={cx("sup-field")}>
                      <span className={cx("sup-label-txt")}>宿主机主管 Agent（只读摘要）</span>
                      <div className={cx("row")} style={{ gap: 6, flexWrap: "wrap", paddingTop: 4 }}>
                        <span className={cx("acp-chip")}>{remoteSummary.supervisor_agent_name}</span>
                        <span className={cx("acp-chip")}>
                          {remoteSummary.supervisor_model?.trim() || "默认模型"}
                        </span>
                        {remoteSummary.supervisor_thinking_level && (
                          <span className={cx("acp-chip")}>
                            思考: {remoteSummary.supervisor_thinking_level}
                          </span>
                        )}
                      </div>
                    </div>
                  )}
                </div>
              )}

              {triggerPolicy === "allowlist" && isOwner && (
                <div className={cx("sup-field")}>
                  <span className={cx("sup-label-txt")}>允许在群聊 @ 触发的成员</span>
                  {allowlistCandidates.length > 0 ? (
                    <div className={cx("sup-member-pick-grid")} data-testid="allowlist-picker">
                      {allowlistCandidates.map((u) => {
                        const checked = allowedSenders.includes(u.id);
                        return (
                          <label key={u.id} className={cx(`sup-member-chip${checked ? " on" : ""}`)}>
                            <input
                              type="checkbox"
                              checked={checked}
                              onChange={(e) =>
                                setAllowedSenders((prev) =>
                                  e.target.checked
                                    ? Array.from(new Set([...prev, u.id]))
                                    : prev.filter((id) => id !== u.id),
                                )
                              }
                            />
                            <span>{u.display_name}</span>
                            <span className={cx("muted")}>@{u.username}</span>
                          </label>
                        );
                      })}
                    </div>
                  ) : (
                    <div className={cx("muted")} style={{ fontSize: 12 }}>
                      暂无可选好友或主机授权成员，可先添加好友或在下方手动填入用户 ID。
                    </div>
                  )}
                  <details className={cx("sup-details")} style={{ marginTop: 6 }}>
                    <summary className={cx("sup-sec-summary")} style={{ fontSize: 12 }}>
                      手动输入用户 ID（高级 · 已选 {allowedSenders.length} 人）
                    </summary>
                    <div style={{ padding: "8px 10px" }}>
                      <label htmlFor={`${idPrefix}-allow`} className={cx("visually-hidden")}>
                        白名单用户 ID（逗号分隔）
                      </label>
                      <input
                        id={`${idPrefix}-allow`}
                        className={cx("sup-mono")}
                        value={allowedSenders.join(", ")}
                        onChange={(e) =>
                          setAllowedSenders(
                            e.target.value
                              .split(",")
                              .map((x) => x.trim())
                              .filter(Boolean),
                          )
                        }
                        placeholder="uuid1, uuid2"
                      />
                    </div>
                  </details>
                </div>
              )}

              {canManageHost && (
                <fieldset
                  className={cx("sup-fieldset")}
                  disabled={localCfgState !== "loaded"}
                  data-testid="sup-runtime-fieldset"
                >
                  <legend>
                    {driverKind === "builtin_api"
                      ? isLocal
                        ? "直连模型 API 设置（仅存本机）"
                        : "直连模型 API 设置（宿主机）"
                      : isLocal
                        ? "本机运行时设置"
                        : "宿主运行时设置"}
                  </legend>
                  {localCfgState === "loading" && (
                    <div className={cx("muted")} style={{ fontSize: 12, marginBottom: 8 }}>
                      正在加载宿主机运行时配置…
                    </div>
                  )}
                  {localCfgState === "error" && (
                    <div
                      className={cx("sup-offline-banner")}
                      style={{ marginBottom: 8 }}
                      role="status"
                      data-testid="sup-local-cfg-load-error"
                    >
                      宿主机运行时配置加载失败，已锁定写入以防默认配置覆盖原设置。请点击右上角刷新重试。
                    </div>
                  )}
                  {driverKind === "builtin_api" ? (
                    <>
                      <div className={cx("muted")} style={{ fontSize: 12, marginBottom: 8 }}>
                        API Key 仅保存在宿主机 SQLite，绝不上传至中心服务器或经远端返回；留空时自动回退至宿主机环境变量（
                        <code className={cx("sup-mono")}>OPENAI_BASE_URL</code> /{" "}
                        <code className={cx("sup-mono")}>OPENAI_API_KEY</code> /{" "}
                        <code className={cx("sup-mono")}>OPENAI_MODEL</code>）。
                      </div>
                      <div className={cx("sup-form-grid")}>
                        <div className={cx("sup-field")}>
                          <label htmlFor={`${idPrefix}-api-url`}>API Base URL（OpenAI 兼容）</label>
                          <input
                            id={`${idPrefix}-api-url`}
                            className={cx("sup-mono")}
                            autoCorrect="off"
                            autoCapitalize="none"
                            spellCheck={false}
                            value={localCfg.api_base_url ?? ""}
                            onChange={(e) => {
                              setApiModelsError("");
                              setLocalCfg({ ...localCfg, api_base_url: e.target.value });
                            }}
                            onBlur={(e) => {
                              if (!isLocal || localCfgState !== "loaded") return;
                              const nextUrl = e.currentTarget.value.trim();
                              const curKey = localCfgApiRef.current.apiKey.trim();
                              if (!nextUrl && !curKey) return;
                              if (nextUrl && !isValidHttpUrl(nextUrl)) return;
                              if (!curKey && e.relatedTarget === apiKeyInputRef.current) return;
                              void fetchDirectApiModels({ baseUrl: nextUrl, apiKey: curKey });
                            }}
                            placeholder="https://api.openai.com/v1"
                          />
                        </div>
                        <div className={cx("sup-field")}>
                          <label htmlFor={`${idPrefix}-api-key`}>API Key（仅存本机）</label>
                          {isLocal ? (
                            <div className={cx("row")} style={{ gap: 6 }}>
                              <input
                                ref={apiKeyInputRef}
                                id={`${idPrefix}-api-key`}
                                className={cx("sup-mono")}
                                style={{ flex: 1, minWidth: 0 }}
                                type={showApiKey ? "text" : "password"}
                                autoComplete="off"
                                autoCorrect="off"
                                autoCapitalize="none"
                                spellCheck={false}
                                value={localCfg.api_key ?? ""}
                                onChange={(e) => {
                                  setApiModelsError("");
                                  setLocalCfg({ ...localCfg, api_key: e.target.value });
                                }}
                                onBlur={(e) => {
                                  if (!isLocal || localCfgState !== "loaded") return;
                                  const nextKey = e.currentTarget.value.trim();
                                  const curUrl = localCfgApiRef.current.baseUrl.trim();
                                  if (!curUrl && !nextKey) return;
                                  if (curUrl && !isValidHttpUrl(curUrl)) return;
                                  void fetchDirectApiModels({ baseUrl: curUrl, apiKey: nextKey });
                                }}
                                placeholder="sk-...（留空则读取环境变量）"
                              />
                              <button
                                type="button"
                                className={cx("btn-ghost sup-mini-btn")}
                                aria-pressed={showApiKey}
                                onClick={() => setShowApiKey((v) => !v)}
                              >
                                {showApiKey ? "隐藏" : "显示"}
                              </button>
                            </div>
                          ) : (
                            <input
                              id={`${idPrefix}-api-key`}
                              className={cx("sup-mono")}
                              disabled
                              value={localCfg.has_api_key ? "已在宿主机配置（仅本机可修改）" : "未配置（仅本机或环境变量可设置）"}
                              readOnly
                            />
                          )}
                        </div>
                        <div className={cx("sup-field")}>
                          <label htmlFor={`${idPrefix}-api-model`}>主管模型</label>
                          <div className={cx("row")} style={{ gap: 6 }}>
                            {apiModels.length > 0 ? (
                              <select
                                ref={apiModelSelectRef}
                                id={`${idPrefix}-api-model`}
                                className={cx("sup-mono")}
                                style={{ flex: 1, minWidth: 0 }}
                                aria-describedby={hasApiModelHint ? apiModelHintId : undefined}
                                value={
                                  apiModelCustom ||
                                  (localCfg.model && !apiModels.includes(localCfg.model))
                                    ? "__custom__"
                                    : localCfg.model
                                }
                                onChange={(e) => {
                                  if (e.target.value === "__custom__") {
                                    setApiModelCustom(true);
                                  } else {
                                    setApiModelCustom(false);
                                    setLocalCfg({ ...localCfg, model: e.target.value });
                                  }
                                }}
                              >
                                <option value="">
                                  （留空读环境变量
                                  {apiEnvModel ? `：${apiEnvModel}` : ""}）
                                </option>
                                {apiModels.map((m) => (
                                  <option key={m} value={m}>
                                    {m}
                                  </option>
                                ))}
                                <option value="__custom__">自定义模型…</option>
                              </select>
                            ) : (
                              <input
                                ref={apiModelInputRef}
                                id={`${idPrefix}-api-model`}
                                className={cx("sup-mono")}
                                style={{ flex: 1, minWidth: 0 }}
                                autoCorrect="off"
                                autoCapitalize="none"
                                spellCheck={false}
                                aria-describedby={hasApiModelHint ? apiModelHintId : undefined}
                                value={localCfg.model}
                                onChange={(e) => setLocalCfg({ ...localCfg, model: e.target.value })}
                                placeholder={
                                  apiEnvModel
                                    ? `${apiEnvModel}（留空读环境变量）`
                                    : "如 gpt-4o、deepseek-chat、claude-sonnet-4"
                                }
                              />
                            )}
                            <button
                              type="button"
                              className={cx("btn-ghost sup-mini-btn")}
                              data-testid="fetch-api-models-btn"
                              disabled={apiModelsLoading}
                              aria-label={
                                apiModelsLoading
                                  ? "获取中…"
                                  : apiModels.length > 0
                                    ? "刷新模型列表"
                                    : "获取模型列表"
                              }
                              onClick={() => void fetchDirectApiModels({ manual: true })}
                            >
                              <RefreshIcon size={12} />
                              {apiModelsLoading
                                ? "获取中…"
                                : apiModels.length > 0
                                  ? "刷新"
                                  : "获取模型"}
                            </button>
                          </div>
                          {apiModels.length > 0 &&
                            (apiModelCustom ||
                              (localCfg.model && !apiModels.includes(localCfg.model))) && (
                              <>
                                <input
                                  ref={apiModelCustomInputRef}
                                  aria-label="自定义主管模型"
                                  className={cx("sup-mono")}
                                  list={`${idPrefix}-api-models-datalist`}
                                  autoCorrect="off"
                                  autoCapitalize="none"
                                  spellCheck={false}
                                  value={localCfg.model}
                                  onChange={(e) =>
                                    setLocalCfg({ ...localCfg, model: e.target.value })
                                  }
                                  placeholder="输入模型 ID…"
                                />
                                <datalist id={`${idPrefix}-api-models-datalist`}>
                                  {apiModels.map((m) => (
                                    <option key={m} value={m} />
                                  ))}
                                </datalist>
                              </>
                            )}
                          {apiModelsError ? (
                            <div
                              id={apiModelHintId}
                              className={cx("sup-field-err")}
                              role="alert"
                              data-testid="api-models-error"
                            >
                              {apiModelsError}（仍可手动输入模型 ID）
                            </div>
                          ) : isRemoteUrlDirty ? (
                            <div
                              id={apiModelHintId}
                              className={cx("sup-field-hint")}
                              data-testid="api-models-hint"
                            >
                              API Base URL 已修改，保存后将自动获取模型列表
                            </div>
                          ) : apiModelsLoading ? (
                            <div
                              id={apiModelHintId}
                              className={cx("sup-field-hint")}
                              data-testid="api-models-hint"
                            >
                              正在获取模型列表…
                            </div>
                          ) : apiModelsFetched ? (
                            <div
                              id={apiModelHintId}
                              className={cx("sup-field-hint")}
                              role="status"
                              data-testid="api-models-hint"
                            >
                              {apiModels.length > 0
                                ? `已获取 ${apiModels.length} 个模型${apiEnvModel ? `（环境变量默认：${apiEnvModel}）` : ""}`
                                : "接口未返回可用模型，可手动输入模型 ID"}
                            </div>
                          ) : null}
                        </div>
                        <div className={cx("sup-field")}>
                          <label htmlFor={`${idPrefix}-think`}>思考强度（reasoning_effort）</label>
                          <select
                            id={`${idPrefix}-think`}
                            value={
                              supThinkCustom ||
                              (localCfg.thinking_level &&
                                !directApiThinkValues.has(localCfg.thinking_level))
                                ? "__custom__"
                                : localCfg.thinking_level
                            }
                            onChange={(e) => {
                              if (e.target.value === "__custom__") {
                                setSupThinkCustom(true);
                              } else {
                                setSupThinkCustom(false);
                                setLocalCfg({ ...localCfg, thinking_level: e.target.value });
                              }
                            }}
                          >
                            <option value="">（跟随默认 / 不传）</option>
                            {DIRECT_API_THINKING_LEVEL_OPTIONS.map((o) => (
                              <option key={o.value} value={o.value}>
                                {o.label}
                              </option>
                            ))}
                            <option value="__custom__">自定义…</option>
                          </select>
                          {(supThinkCustom ||
                            (localCfg.thinking_level &&
                              !directApiThinkValues.has(localCfg.thinking_level))) && (
                            <input
                              aria-label="自定义思考强度"
                              value={localCfg.thinking_level}
                              onChange={(e) =>
                                setLocalCfg({ ...localCfg, thinking_level: e.target.value })
                              }
                              placeholder="如 low、medium、high、xhigh…"
                            />
                          )}
                        </div>
                      </div>
                      <div className={cx("sup-form-grid sup-grid-4")}>
                        <div className={cx("sup-field")}>
                          <label htmlFor={`${idPrefix}-api-timeout`}>单轮超时 (秒)</label>
                          <input
                            id={`${idPrefix}-api-timeout`}
                            type="number"
                            min={10}
                            max={600}
                            placeholder="120（留空读环境变量）"
                            value={localCfg.api_timeout_secs ?? ""}
                            onChange={(e) => {
                              const raw = e.target.value.trim();
                              setLocalCfg({
                                ...localCfg,
                                api_timeout_secs: raw === "" ? undefined : Number(raw),
                              });
                            }}
                          />
                        </div>
                        <div className={cx("sup-field")}>
                          <label htmlFor={`${idPrefix}-api-steps`}>最大工具步数</label>
                          <input
                            id={`${idPrefix}-api-steps`}
                            type="number"
                            min={1}
                            max={64}
                            placeholder="16（留空读环境变量）"
                            value={localCfg.api_max_steps ?? ""}
                            onChange={(e) => {
                              const raw = e.target.value.trim();
                              setLocalCfg({
                                ...localCfg,
                                api_max_steps: raw === "" ? undefined : Number(raw),
                              });
                            }}
                          />
                        </div>
                        <div className={cx("sup-field")}>
                          <label htmlFor={`${idPrefix}-par`}>最大并行子代理</label>
                          <input
                            id={`${idPrefix}-par`}
                            type="number"
                            min={1}
                            max={8}
                            value={localCfg.max_parallel_subagents}
                            onChange={(e) =>
                              setLocalCfg({
                                ...localCfg,
                                max_parallel_subagents: Number(e.target.value) || 3,
                              })
                            }
                          />
                        </div>
                        <div className={cx("sup-field")}>
                          <label htmlFor={`${idPrefix}-hop`}>跨机最大跳数</label>
                          <input
                            id={`${idPrefix}-hop`}
                            type="number"
                            min={1}
                            max={8}
                            disabled={!isOwner}
                            value={maxHopDepth}
                            onChange={(e) => setMaxHopDepth(Number(e.target.value) || 3)}
                          />
                        </div>
                      </div>
                    </>
                  ) : (
                    <>
                  <div className={cx("sup-form-grid")}>
                    <div className={cx("sup-field")}>
                      <label htmlFor={`${idPrefix}-agent`}>主管 Agent（Pi 不可用）</label>
                      <select
                        id={`${idPrefix}-agent`}
                        value={localCfg.agent_id ?? ""}
                        onChange={(e) => {
                          const ag = agents.find((x) => x.id === e.target.value);
                          setSupModelCustom(false);
                          setLocalCfg({
                            ...localCfg,
                            agent_id: e.target.value || null,
                            model: localCfg.model || ag?.default_model || "",
                          });
                        }}
                      >
                        <option value="">自动选择首个支持 MCP 的 Agent</option>
                        {supervisorAgents.map((a) => (
                          <option key={a.id} value={a.id}>
                            {a.name} ({a.preset})
                          </option>
                        ))}
                      </select>
                    </div>
                    <div className={cx("sup-field")}>
                      <label htmlFor={`${idPrefix}-model`}>主管模型</label>
                      {supModelOpts.length > 0 ? (
                        <>
                          <select
                            id={`${idPrefix}-model`}
                            value={
                              supModelCustom ||
                              (localCfg.model && !supModelOpts.includes(localCfg.model))
                                ? "__custom__"
                                : localCfg.model
                            }
                            onChange={(e) => {
                              if (e.target.value === "__custom__") {
                                setSupModelCustom(true);
                              } else {
                                setSupModelCustom(false);
                                setLocalCfg({ ...localCfg, model: e.target.value });
                              }
                            }}
                          >
                            <option value="">
                              （跟随 Agent 默认
                              {effectiveSupAgent?.default_model
                                ? `：${effectiveSupAgent.default_model}`
                                : ""}
                              ）
                            </option>
                            {supModelOpts.map((m) => (
                              <option key={m} value={m}>
                                {m}
                              </option>
                            ))}
                            <option value="__custom__">自定义模型…</option>
                          </select>
                          {(supModelCustom ||
                            (localCfg.model && !supModelOpts.includes(localCfg.model))) && (
                            <input
                              aria-label="自定义主管模型"
                              autoCorrect="off"
                              autoCapitalize="none"
                              spellCheck={false}
                              value={localCfg.model}
                              onChange={(e) =>
                                setLocalCfg({ ...localCfg, model: e.target.value })
                              }
                              placeholder="输入模型 ID…"
                            />
                          )}
                        </>
                      ) : (
                        <input
                          id={`${idPrefix}-model`}
                          autoCorrect="off"
                          autoCapitalize="none"
                          spellCheck={false}
                          value={localCfg.model}
                          onChange={(e) => setLocalCfg({ ...localCfg, model: e.target.value })}
                          placeholder={
                            effectiveSupAgent?.default_model || "可在右侧探测模型，或手动输入"
                          }
                        />
                      )}
                    </div>
                    <div className={cx("sup-field")}>
                      <label htmlFor={`${idPrefix}-think`}>思考强度</label>
                      <div className={cx("row")} style={{ gap: 6 }}>
                        <select
                          id={`${idPrefix}-think`}
                          style={{ flex: 1, minWidth: 0 }}
                          aria-describedby={hasSupThinkHint ? supThinkHintId : undefined}
                          value={
                            supThinkCustom ||
                            (localCfg.thinking_level && !thinkValues.has(localCfg.thinking_level))
                              ? "__custom__"
                              : localCfg.thinking_level
                          }
                          onChange={(e) => {
                            if (e.target.value === "__custom__") {
                              setSupThinkCustom(true);
                            } else {
                              setSupThinkCustom(false);
                              setLocalCfg({ ...localCfg, thinking_level: e.target.value });
                            }
                          }}
                        >
                          <option value="">
                            {supThinkingCatalog.unsupportedForModel
                              ? "（当前模型不支持思考）"
                              : `（跟随默认${supThinkingCatalog.defaultThinking ? `：${supThinkingCatalog.defaultThinking}` : ""}）`}
                          </option>
                          {supThinkingCatalog.options.map((o) => (
                            <option key={o.value} value={o.value}>
                              {o.label}
                            </option>
                          ))}
                          <option value="__custom__">自定义…</option>
                        </select>
                        {effectiveSupAgent && (
                          <button
                            type="button"
                            className={cx("btn-ghost sup-mini-btn")}
                            data-testid="probe-sup-thinking-btn"
                            disabled={isProbingSupAgent}
                            aria-label={isProbingSupAgent ? "探测中…" : "探测模型与思考档位"}
                            onClick={() =>
                              void handleProbeCliAgent(effectiveSupAgent, { manual: true })
                            }
                          >
                            <RefreshIcon size={12} />
                            {isProbingSupAgent ? "探测中…" : "探测"}
                          </button>
                        )}
                      </div>
                      {(supThinkCustom ||
                        (localCfg.thinking_level &&
                          !thinkValues.has(localCfg.thinking_level))) && (
                        <input
                          aria-label="自定义思考强度"
                          autoCorrect="off"
                          autoCapitalize="none"
                          spellCheck={false}
                          value={localCfg.thinking_level}
                          onChange={(e) =>
                            setLocalCfg({ ...localCfg, thinking_level: e.target.value })
                          }
                          placeholder="输入自定义思考档位…"
                        />
                      )}
                      {cliProbeError ? (
                        <div
                          id={supThinkHintId}
                          className={cx("sup-field-err")}
                          role="alert"
                          data-testid="sup-think-error"
                        >
                          {cliProbeError}
                        </div>
                      ) : isProbingSupAgent ? (
                        <div
                          id={supThinkHintId}
                          className={cx("sup-field-hint")}
                          data-testid="sup-think-hint"
                        >
                          正在探测 CLI 模型与思考档位…
                        </div>
                      ) : supThinkingCatalog.unsupportedForModel ? (
                        <div
                          id={supThinkHintId}
                          className={cx("sup-field-hint")}
                          role="status"
                          data-testid="sup-think-hint"
                        >
                          已探测：当前模型未提供可调思考档位
                        </div>
                      ) : supThinkingCatalog.probed ? (
                        <div
                          id={supThinkHintId}
                          className={cx("sup-field-hint")}
                          role="status"
                          data-testid="sup-think-hint"
                        >
                          已从 {effectiveSupAgent?.name} 获取 {supThinkingCatalog.options.length} 个真实思考档位
                        </div>
                      ) : supThinkingCatalog.probedEmpty ? (
                        <div
                          id={supThinkHintId}
                          className={cx("sup-field-hint")}
                          data-testid="sup-think-hint"
                        >
                          该 CLI 未上报思考档位，已显示通用预设
                        </div>
                      ) : null}
                    </div>
                    <div className={cx("sup-field")}>
                      <label htmlFor={`${idPrefix}-mcp-allow`}>允许放行的全局 MCP 前缀</label>
                      <input
                        id={`${idPrefix}-mcp-allow`}
                        value={mcpPrefixInput}
                        onChange={(e) => setMcpPrefixInput(e.target.value)}
                        placeholder="留空则仅放行 chat-supervisor（如 ai-memory）"
                      />
                    </div>
                  </div>

                  <label className={cx("sup-check-row")} htmlFor={`${idPrefix}-iso`}>
                    <input
                      id={`${idPrefix}-iso`}
                      type="checkbox"
                      checked={localCfg.isolate_default_customizations}
                      onChange={(e) =>
                        setLocalCfg({
                          ...localCfg,
                          isolate_default_customizations: e.target.checked,
                        })
                      }
                    />
                    <span>
                      主管模式自动隔离全局默认插件（对 Antigravity 追加{" "}
                      <code className={cx("sup-mono")}>--include-default-customizations=false</code>，保留登录态且防第三方 MCP 误触发）
                    </span>
                  </label>

                  <div className={cx("sup-form-grid sup-grid-4")}>
                    <div className={cx("sup-field")}>
                      <label htmlFor={`${idPrefix}-ttl`}>热会话 TTL (秒)</label>
                      <input
                        id={`${idPrefix}-ttl`}
                        type="number"
                        min={60}
                        max={7200}
                        value={localCfg.warm_ttl_secs}
                        onChange={(e) =>
                          setLocalCfg({ ...localCfg, warm_ttl_secs: Number(e.target.value) || 900 })
                        }
                      />
                    </div>
                    <div className={cx("sup-field")}>
                      <label htmlFor={`${idPrefix}-turns`}>滚动轮次上限</label>
                      <input
                        id={`${idPrefix}-turns`}
                        type="number"
                        min={1}
                        max={200}
                        value={localCfg.warm_max_turns}
                        onChange={(e) =>
                          setLocalCfg({ ...localCfg, warm_max_turns: Number(e.target.value) || 20 })
                        }
                      />
                    </div>
                    <div className={cx("sup-field")}>
                      <label htmlFor={`${idPrefix}-par`}>最大并行子代理</label>
                      <input
                        id={`${idPrefix}-par`}
                        type="number"
                        min={1}
                        max={8}
                        value={localCfg.max_parallel_subagents}
                        onChange={(e) =>
                          setLocalCfg({
                            ...localCfg,
                            max_parallel_subagents: Number(e.target.value) || 3,
                          })
                        }
                      />
                    </div>
                    <div className={cx("sup-field")}>
                      <label htmlFor={`${idPrefix}-hop`}>跨机最大跳数</label>
                      <input
                        id={`${idPrefix}-hop`}
                        type="number"
                        min={1}
                        max={8}
                        disabled={!isOwner}
                        value={maxHopDepth}
                        onChange={(e) => setMaxHopDepth(Number(e.target.value) || 3)}
                      />
                    </div>
                  </div>
                    </>
                  )}
                </fieldset>
              )}

              <div className={cx("sup-field")}>
                <label htmlFor={`${idPrefix}-profile`}>机器档案（HOST.md / 主管偏好）</label>
                <textarea
                  id={`${idPrefix}-profile`}
                  rows={5}
                  disabled={!isOwner && !canEditLocal}
                  value={profileMd}
                  onChange={(e) => setProfileMd(e.target.value)}
                  placeholder="例如：默认代码审查使用「代码审查官」身份；常用项目位于 D:\projects 或 ~/projects 下。"
                />
              </div>

              {existing && isOwner && (
                <label className={cx("sup-check-row")} htmlFor={`${idPrefix}-dis`}>
                  <input
                    id={`${idPrefix}-dis`}
                    type="checkbox"
                    checked={disabled}
                    onChange={(e) => setDisabled(e.target.checked)}
                  />
                  <span>暂停接收消息（禁用该主管）</span>
                </label>
              )}
            </div>
          )}

          {/* ===== Tab 1.5: 模型档位（ModelProfile） ===== */}
          {tab === "profiles" && canManageHost && (
            <ModelProfileManager
              agents={agents}
              profiles={profiles}
              identities={identities}
              busy={busy}
              probingAgentId={probingCliAgentId}
              probeError={cliProbeError}
              onProbeAgent={handleProbeCliAgent}
              onSaveProfile={handleSaveProfile}
              onDeleteProfile={handleDeleteProfile}
            />
          )}

          {/* ===== Tab 2: 子代理 / 身份（Subagent Identity） ===== */}
          {tab === "identities" && canManageHost && (
            <div className={cx("sup-form-stack")}>
              <div className={cx("row between")}>
                <span className={cx("muted")} style={{ fontSize: 12.5 }}>
                  身份即子代理本身：权限、读写模式、提示词与 MCP 固定归属子代理，可按主备顺序挂载多个模型档位并填写偏好，主管通过 <code>list_identities</code> 实时查询选路。
                </span>
                {!editingIdent && (
                  <button
                    type="button"
                    className={cx("btn-primary sup-mini-btn")}
                    data-testid="new-identity-btn"
                    onClick={() => {
                      setEditingIdent(emptyIdentityDraft(profiles[0]?.id ?? ""));
                    }}
                  >
                    <PlusIcon size={13} /> 新建子代理
                  </button>
                )}
              </div>

              {editingIdent ? (
                <div className={cx("sup-fieldset sup-identity-form")}>
                  <div className={cx("sup-form-grid")}>
                    <div className={cx("sup-field")}>
                      <label htmlFor={`${idPrefix}-iname`}>子代理名称 *</label>
                      <input
                        id={`${idPrefix}-iname`}
                        value={editingIdent.name}
                        onChange={(e) =>
                          setEditingIdent({ ...editingIdent, name: e.target.value })
                        }
                        placeholder="如：开发 / 代码审查官"
                      />
                    </div>
                    <div className={cx("sup-field")}>
                      <label htmlFor={`${idPrefix}-idesc`}>适用场景说明</label>
                      <input
                        id={`${idPrefix}-idesc`}
                        value={editingIdent.description}
                        onChange={(e) =>
                          setEditingIdent({ ...editingIdent, description: e.target.value })
                        }
                        placeholder="如：功能开发与单元测试"
                      />
                    </div>
                    <div className={cx("sup-field")}>
                      <label htmlFor={`${idPrefix}-imode`}>读写模式</label>
                      <select
                        id={`${idPrefix}-imode`}
                        value={editingIdent.mode}
                        onChange={(e) =>
                          setEditingIdent({
                            ...editingIdent,
                            mode: e.target.value as "read" | "write",
                          })
                        }
                      >
                        <option value="read">只读（同目录可自由并发，失败一律自动回退）</option>
                        <option value="write">读写（默认同目录写锁，无副作用前自动回退）</option>
                      </select>
                    </div>
                    <div className={cx("sup-field")}>
                      <label htmlFor={`${idPrefix}-iperm`}>默认权限策略</label>
                      <select
                        id={`${idPrefix}-iperm`}
                        value={editingIdent.permission_policy}
                        onChange={(e) =>
                          setEditingIdent({
                            ...editingIdent,
                            permission_policy: e.target.value as AcpPermissionPolicy,
                          })
                        }
                      >
                        <option value="auto_read">自动放行只读（推荐）</option>
                        <option value="ask">每次询问</option>
                        <option value="allow_all">全部允许（需本机开启全局放行）</option>
                      </select>
                    </div>
                  </div>

                  {editingIdent.mode === "write" && (
                    <label className={cx("sup-check-row")} htmlFor={`${idPrefix}-iwt`}>
                      <input
                        id={`${idPrefix}-iwt`}
                        type="checkbox"
                        checked={editingIdent.use_worktree}
                        onChange={(e) =>
                          setEditingIdent({ ...editingIdent, use_worktree: e.target.checked })
                        }
                      />
                      <span>
                        显式使用独立 <code>git worktree</code>（不含未提交改动与 <code>.env</code>；默认关闭，改用同目录写锁）
                      </span>
                    </label>
                  )}

                  <IdentityProfileBinder
                    agents={agents}
                    profiles={profiles}
                    otherIdentities={identities.filter((it) => it.id !== editingIdent.id)}
                    bindings={editingIdent.profiles}
                    hasCustomMcp={editingIdent.custom_mcp_servers.length > 0}
                    busy={busy}
                    onChange={(next) =>
                      setEditingIdent((prev) => (prev ? { ...prev, profiles: next } : prev))
                    }
                    onCreateInlineProfile={handleCreateInlineProfile}
                  />

                  <div className={cx("sup-field sup-form-section")}>
                    <label htmlFor={`${idPrefix}-isys`}>角色提示词模板</label>
                    <textarea
                      id={`${idPrefix}-isys`}
                      rows={4}
                      value={editingIdent.system_prompt}
                      onChange={(e) =>
                        setEditingIdent({ ...editingIdent, system_prompt: e.target.value })
                      }
                      placeholder="例如：你是资深代码审查官，按 P0/P1/P2 输出真实缺陷、回归风险与缺测，每条必须给出文件路径与行号。"
                    />
                  </div>

                  <div className={cx("sup-field sup-form-section")}>
                    <span className={cx("sup-label-txt")}>ACP 工具 / MCP 注入（归属子代理，跨模型共用）</span>
                    <label className={cx("sup-check-row")} htmlFor={`${idPrefix}-tool-prog`}>
                      <input
                        id={`${idPrefix}-tool-prog`}
                        type="checkbox"
                        checked={editingIdent.builtin_tools.includes("report_progress")}
                        onChange={(e) =>
                          setEditingIdent({
                            ...editingIdent,
                            builtin_tools: e.target.checked
                              ? Array.from(
                                  new Set([...editingIdent.builtin_tools, "report_progress"]),
                                )
                              : editingIdent.builtin_tools.filter(
                                  (x) => x !== "report_progress",
                                ),
                          })
                        }
                      />
                      <span>
                        注入内置协作工具 <code>report_progress</code>（里程碑 / 提问 / 阻塞实时汇报）
                      </span>
                    </label>

                    {editingIdent.custom_mcp_servers.length > 0 && (
                      <ul className={cx("sup-mini-list")} role="list">
                        {editingIdent.custom_mcp_servers.map((m, idx) => (
                          <li key={`${m.name}-${idx}`} className={cx("row between")}>
                            <span>
                              <strong>{m.name}</strong> ({m.transport}) ·{" "}
                              <code>
                                {m.transport === "stdio"
                                  ? `${m.command ?? ""} ${m.args.join(" ")}`.trim()
                                  : m.url ?? ""}
                              </code>
                            </span>
                            <button
                              type="button"
                              className={cx("icon-btn")}
                              aria-label={`移除 MCP ${m.name}`}
                              onClick={() =>
                                setEditingIdent({
                                  ...editingIdent,
                                  custom_mcp_servers: editingIdent.custom_mcp_servers.filter(
                                    (_, i) => i !== idx,
                                  ),
                                })
                              }
                            >
                              <TrashIcon size={13} />
                            </button>
                          </li>
                        ))}
                      </ul>
                    )}

                    <div className={cx("sup-inline-add")}>
                      <input
                        aria-label="自定义 MCP 名称"
                        value={mcpDraftName}
                        onChange={(e) => setMcpDraftName(e.target.value)}
                        placeholder="MCP 名称"
                        style={{ width: 110 }}
                      />
                      <select
                        aria-label="MCP 传输类型"
                        value={mcpDraftTransport}
                        onChange={(e) =>
                          setMcpDraftTransport(e.target.value as "stdio" | "http")
                        }
                        style={{ width: 84 }}
                      >
                        <option value="stdio">stdio</option>
                        <option value="http">http</option>
                      </select>
                      {mcpDraftTransport === "stdio" ? (
                        <>
                          <input
                            aria-label="MCP 命令"
                            value={mcpDraftCmd}
                            onChange={(e) => setMcpDraftCmd(e.target.value)}
                            placeholder="命令（如 npx）"
                          />
                          <input
                            aria-label="MCP 参数"
                            value={mcpDraftArgs}
                            onChange={(e) => setMcpDraftArgs(e.target.value)}
                            placeholder="参数（空格分隔）"
                          />
                        </>
                      ) : (
                        <input
                          aria-label="MCP URL"
                          value={mcpDraftUrl}
                          onChange={(e) => setMcpDraftUrl(e.target.value)}
                          placeholder="https://..."
                        />
                      )}
                      <button
                        type="button"
                        className={cx("btn-ghost sup-mini-btn")}
                        onClick={addCustomMcpToDraft}
                      >
                        添加 MCP
                      </button>
                    </div>
                    <span className={cx("muted")} style={{ fontSize: 11.5 }}>
                      修改自定义 MCP 可执行命令时将触发本机安全确认弹窗。
                    </span>
                  </div>
                </div>
              ) : identities.length === 0 ? (
                <div className={cx("muted sup-empty-pad")}>
                  还没有子代理。点击「新建子代理」创建例如「开发」并按主备顺序挂载 Codex / Antigravity 档位。
                </div>
              ) : (
                <ul className={cx("sup-task-list")} role="list">
                  {identities.map((ident) => {
                    const bound = ident.profiles ?? [];
                    const legacyAg = agents.find((a) => a.id === ident.agent_id);
                    return (
                      <li key={ident.id} className={cx("sup-brain-item")}>
                        <div className={cx("row between")} style={{ gap: 8 }}>
                          <div>
                            <strong>{ident.name}</strong>
                            {ident.description && (
                              <span className={cx("muted")} style={{ marginLeft: 8, fontSize: 12 }}>
                                {ident.description}
                              </span>
                            )}
                          </div>
                          <div className={cx("sup-card-actions")}>
                            <button
                              type="button"
                              className={cx("btn-ghost sup-mini-btn")}
                              onClick={() => {
                                const rawBindings = (ident.profiles ?? []).map((b) => ({
                                  profile_id: b.profile_id,
                                  preference: b.preference ?? "",
                                }));
                                let initialBindings = rawBindings;
                                if (rawBindings.length === 0 && ident.agent_id) {
                                  const matched = profiles.find(
                                    (p) =>
                                      p.agent_id === ident.agent_id &&
                                      p.model.trim() === (ident.model ?? "").trim() &&
                                      p.thinking_level.trim().toLowerCase() ===
                                        (ident.thinking_level ?? "").trim().toLowerCase(),
                                  );
                                  if (matched) {
                                    initialBindings = [{ profile_id: matched.id, preference: "" }];
                                    setNotice(
                                      `已为旧子代理「${ident.name}」自动预填匹配档位「${matched.name}」，保存后生效。`,
                                    );
                                    setErr("");
                                  } else {
                                    setErr(
                                      `旧子代理「${ident.name}」尚未迁移到模型档位，请先选择或点击「+ 新建档位」绑定至少 1 个档位后保存。`,
                                    );
                                  }
                                } else {
                                  setErr("");
                                }
                                setEditingIdent({
                                  id: ident.id,
                                  name: ident.name,
                                  description: ident.description,
                                  profiles: initialBindings,
                                  permission_policy: ident.permission_policy,
                                  mode: ident.mode,
                                  use_worktree: ident.use_worktree,
                                  system_prompt: ident.system_prompt,
                                  builtin_tools: ident.builtin_tools ?? [],
                                  custom_mcp_servers: ident.custom_mcp_servers ?? [],
                                });
                              }}
                            >
                              编辑
                            </button>
                            <button
                              type="button"
                              className={cx("icon-btn")}
                              aria-label={`删除身份 ${ident.name}`}
                              onClick={() => void handleDeleteIdentity(ident)}
                            >
                              <TrashIcon size={13} />
                            </button>
                          </div>
                        </div>
                        <div className={cx("row")} style={{ gap: 6, marginTop: 6, flexWrap: "wrap" }}>
                          <span className={cx("acp-chip")}>
                            {ident.mode === "write"
                              ? ident.use_worktree
                                ? "读写 · worktree"
                                : "读写 · 写锁"
                              : "只读"}
                          </span>
                          <span className={cx("acp-chip")}>权限: {ident.permission_policy}</span>
                          {ident.custom_mcp_servers.length > 0 && (
                            <span className={cx("acp-chip")}>
                              MCP +{ident.custom_mcp_servers.length}
                            </span>
                          )}
                          {bound.length === 0 && legacyAg && (
                            <span className={cx("acp-chip is-warn")}>
                              旧配置: {legacyAg.name}
                              {ident.model ? ` · ${ident.model}` : ""}
                            </span>
                          )}
                        </div>
                        {bound.length > 0 && (
                          <div className={cx("sup-profile-chain")}>
                            {bound.map((b, idx) => {
                              const p = profiles.find((x) => x.id === b.profile_id);
                              const ag = p ? agents.find((a) => a.id === p.agent_id) : undefined;
                              const titleParts = p
                                ? [
                                    ag?.name ?? "Agent 缺失",
                                    p.model || ag?.default_model || "默认模型",
                                    `思考:${p.thinking_level || "默认"}`,
                                  ].join(" · ")
                                : "档位缺失";
                              return (
                                <span key={`${b.profile_id}-${idx}`} className={cx("sup-chain-step")}>
                                  {idx > 0 && (
                                    <span className={cx("sup-chain-arrow")} aria-hidden="true">
                                      →
                                    </span>
                                  )}
                                  <span
                                    className={cx(`sup-chain-chip${!p || !ag ? " is-warn" : ""}`)}
                                    title={titleParts}
                                  >
                                    <span
                                      className={cx(`sup-rank-mini${idx === 0 ? " is-primary" : ""}`)}
                                    >
                                      {idx === 0 ? "主" : `备${idx}`}
                                    </span>
                                    <span className={cx("sup-chain-name")}>
                                      {p?.name ?? b.profile_id.slice(0, 8)}
                                    </span>
                                    {b.preference && (
                                      <span className={cx("sup-chain-pref")}>· {b.preference}</span>
                                    )}
                                  </span>
                                </span>
                              );
                            })}
                          </div>
                        )}
                      </li>
                    );
                  })}
                </ul>
              )}
            </div>
          )}

          {/* ===== Tab 3: 常用项目与扫描根目录 ===== */}
          {tab === "projects" && canManageHost && (
            <div className={cx("sup-form-stack")}>
              <fieldset className={cx("sup-fieldset")}>
                <legend>扫描根目录（主管可自动查找其下项目，跳过点目录与 .chat-worktrees）</legend>
                <div className={cx("sup-inline-add")}>
                  <input
                    aria-label="扫描根目录路径"
                    className={cx("sup-mono")}
                    value={newRootPath}
                    onChange={(e) => setNewRootPath(e.target.value)}
                    placeholder="如 D:\projects 或 /path/to/projects"
                  />
                  <button
                    type="button"
                    className={cx("btn-ghost sup-mini-btn")}
                    onClick={() => setDirPickerTarget("scan_root")}
                  >
                    <FolderIcon size={12} /> 浏览…
                  </button>
                  <input
                    aria-label="根目录备注"
                    value={newRootLabel}
                    onChange={(e) => setNewRootLabel(e.target.value)}
                    placeholder="备注（可选）"
                    style={{ width: 110 }}
                  />
                  <button
                    type="button"
                    className={cx("btn-primary sup-mini-btn")}
                    disabled={busy || !newRootPath.trim()}
                    onClick={() => void handleAddScanRoot()}
                  >
                    添加根目录
                  </button>
                </div>
                {scanRoots.length > 0 && (
                  <ul className={cx("sup-mini-list")} role="list">
                    {scanRoots.map((r) => (
                      <li key={r.id} className={cx("row between")}>
                        <span>
                          <strong>{r.label || "根目录"}</strong> ·{" "}
                          <code className={cx("sup-mono")}>{r.path}</code>
                        </span>
                        <button
                          type="button"
                          className={cx("icon-btn")}
                          aria-label={`删除根目录 ${r.path}`}
                          onClick={() =>
                            void hostControl.deleteScanRoot(r.id).then(loadLocalData)
                          }
                        >
                          <TrashIcon size={13} />
                        </button>
                      </li>
                    ))}
                  </ul>
                )}
              </fieldset>

              <fieldset className={cx("sup-fieldset")}>
                <legend>常用收藏项目（唯一命中直接开跑，写入无需首次目录确认）</legend>
                <div className={cx("sup-inline-add")}>
                  <input
                    aria-label="项目名称"
                    value={newProjName}
                    onChange={(e) => setNewProjName(e.target.value)}
                    placeholder="名称（如 my-app）"
                    style={{ width: 110 }}
                  />
                  <input
                    aria-label="项目路径"
                    className={cx("sup-mono")}
                    value={newProjPath}
                    onChange={(e) => setNewProjPath(e.target.value)}
                    placeholder="绝对路径（如 D:\projects\my-app）"
                  />
                  <button
                    type="button"
                    className={cx("btn-ghost sup-mini-btn")}
                    onClick={() => setDirPickerTarget("project")}
                  >
                    <FolderIcon size={12} /> 浏览…
                  </button>
                  <input
                    aria-label="项目说明"
                    value={newProjDesc}
                    onChange={(e) => setNewProjDesc(e.target.value)}
                    placeholder="简介（可选）"
                    style={{ width: 120 }}
                  />
                  <button
                    type="button"
                    className={cx("btn-primary sup-mini-btn")}
                    disabled={busy || !newProjName.trim() || !newProjPath.trim()}
                    onClick={() => void handleAddProject()}
                  >
                    添加项目
                  </button>
                </div>
                {projects.length > 0 && (
                  <ul className={cx("sup-mini-list")} role="list">
                    {projects.map((p) => (
                      <li key={p.id} className={cx("row between")}>
                        <span>
                          <strong>{p.name}</strong> · <code className={cx("sup-mono")}>{p.path}</code>
                          {p.description && (
                            <span className={cx("muted")} style={{ marginLeft: 6 }}>
                              {p.description}
                            </span>
                          )}
                        </span>
                        <button
                          type="button"
                          className={cx("icon-btn")}
                          aria-label={`删除项目 ${p.name}`}
                          onClick={() =>
                            void hostControl.deleteProject(p.id).then(loadLocalData)
                          }
                        >
                          <TrashIcon size={13} />
                        </button>
                      </li>
                    ))}
                  </ul>
                )}
              </fieldset>

              <div className={cx("sup-inline-add")}>
                <input
                  aria-label="测试查找项目关键词"
                  value={probeQuery}
                  onChange={(e) => setProbeQuery(e.target.value)}
                  placeholder="测试主管查找项目（如输入 chat）"
                />
                <button
                  type="button"
                  className={cx("btn-ghost sup-mini-btn")}
                  onClick={() => void handleProbeProjects()}
                >
                  测试查找
                </button>
              </div>
              {probeHits && (
                <ul className={cx("sup-mini-list")} role="list">
                  {probeHits.length === 0 ? (
                    <li className={cx("muted")}>未命中任何项目</li>
                  ) : (
                    probeHits.slice(0, 10).map((h) => (
                      <li key={h.path}>
                        <strong>{h.name}</strong>{" "}
                        <span className={cx("acp-chip")}>
                          {h.is_registered ? "已登记" : "扫描发现"} · {h.match_score}
                        </span>{" "}
                        <code>{h.path}</code>
                      </li>
                    ))
                  )}
                </ul>
              )}
            </div>
          )}

          {/* ===== Tab 4: 本地定时巡检 ===== */}
          {tab === "schedules" && canManageHost && (
            <div className={cx("sup-form-stack")}>
              <div className={cx("sup-fieldset")}>
                <div className={cx("sup-form-grid")}>
                  <div className={cx("sup-field")}>
                    <label htmlFor={`${idPrefix}-sname`}>任务名</label>
                    <input
                      id={`${idPrefix}-sname`}
                      value={schedName}
                      onChange={(e) => setSchedName(e.target.value)}
                      placeholder="如：每日仓库健康巡检"
                    />
                  </div>
                  <div className={cx("sup-field")}>
                    <label htmlFor={`${idPrefix}-skind`}>触发方式</label>
                    <select
                      id={`${idPrefix}-skind`}
                      value={schedKind}
                      onChange={(e) =>
                        setSchedKind(e.target.value as "cron" | "interval" | "once")
                      }
                    >
                      <option value="cron">Cron（5 字段 UTC）</option>
                      <option value="interval">固定间隔（秒）</option>
                      <option value="once">单次</option>
                    </select>
                  </div>
                  {schedKind === "cron" && (
                    <div className={cx("sup-field")}>
                      <label htmlFor={`${idPrefix}-sexpr`}>Cron 表达式</label>
                      <input
                        id={`${idPrefix}-sexpr`}
                        value={schedExpr}
                        onChange={(e) => setSchedExpr(e.target.value)}
                        placeholder="0 9 * * *"
                      />
                    </div>
                  )}
                  {schedKind === "interval" && (
                    <div className={cx("sup-field")}>
                      <label htmlFor={`${idPrefix}-sint`}>间隔秒数（≥ 60）</label>
                      <input
                        id={`${idPrefix}-sint`}
                        type="number"
                        min={MIN_SCHEDULE_INTERVAL_SECS}
                        max={MAX_SCHEDULE_INTERVAL_SECS}
                        value={schedInterval}
                        onChange={(e) => setSchedInterval(Number(e.target.value) || 3600)}
                      />
                    </div>
                  )}
                </div>
                <div className={cx("sup-field")}>
                  <label htmlFor={`${idPrefix}-sprompt`}>巡检提示词（无异常时静默完成）</label>
                  <textarea
                    id={`${idPrefix}-sprompt`}
                    rows={2}
                    value={schedPrompt}
                    onChange={(e) => setSchedPrompt(e.target.value)}
                    placeholder="检查 chat 仓库测试是否通过，有异常再通过 post_message 通知我。"
                  />
                </div>
                <div className={cx("row")} style={{ justifyContent: "flex-end" }}>
                  <button
                    type="button"
                    className={cx("btn-primary sup-mini-btn")}
                    disabled={busy || !schedName.trim() || !schedPrompt.trim()}
                    onClick={() => void handleAddSchedule()}
                  >
                    添加定时巡检
                  </button>
                </div>
              </div>

              {schedules.length === 0 ? (
                <div className={cx("muted sup-empty-pad")}>暂无本地定时巡检任务</div>
              ) : (
                <ul className={cx("sup-mini-list")} role="list">
                  {schedules.map((sc) => (
                    <li key={sc.id} className={cx("row between")}>
                      <div>
                        <strong>{sc.name}</strong>{" "}
                        <span className={cx("acp-chip")}>
                          {sc.schedule_kind === "cron"
                            ? sc.cron_expr
                            : sc.schedule_kind === "interval"
                              ? formatScheduleInterval(sc.interval_secs)
                              : "单次"}
                        </span>{" "}
                        <span className={cx("muted")} style={{ fontSize: 11.5 }}>
                          已跑 {sc.run_count} 次 · 下次 {sc.next_run_at.slice(0, 16)}
                        </span>
                      </div>
                      <button
                        type="button"
                        className={cx("icon-btn")}
                        aria-label={`删除定时任务 ${sc.name}`}
                        onClick={() =>
                          void hostControl.deleteSchedule(sc.id).then(loadLocalData)
                        }
                      >
                        <TrashIcon size={13} />
                      </button>
                    </li>
                  ))}
                </ul>
              )}
            </div>
          )}

          {/* ===== Tab 5: 持久化审批规则 ===== */}
          {tab === "rules" && canManageHost && (
            <div className={cx("sup-form-stack")}>
              <span className={cx("muted")} style={{ fontSize: 12.5 }}>
                点击「始终允许」后按（身份 × 项目 × 归一化命令）持久化在本机，可随时撤销。
              </span>
              {rules.length === 0 ? (
                <div className={cx("muted sup-empty-pad")}>暂无已保存的「始终允许」规则</div>
              ) : (
                <ul className={cx("sup-mini-list")} role="list">
                  {rules.map((r) => (
                    <li key={r.id} className={cx("row between")}>
                      <div>
                        <span className={cx("acp-chip")}>{r.decision}</span>{" "}
                        <code className={cx("sup-mono")}>{r.normalized_cmd}</code>{" "}
                        <span className={cx("muted sup-mono")} style={{ fontSize: 11.5 }}>
                          · {r.project_cwd}
                        </span>
                      </div>
                      <button
                        type="button"
                        className={cx("btn-ghost sup-mini-btn")}
                        onClick={() =>
                          void hostControl.deletePermissionRule(r.id).then(loadLocalData)
                        }
                      >
                        撤销
                      </button>
                    </li>
                  ))}
                </ul>
              )}
            </div>
          )}

          {/* ===== 离线或非 Owner 只读脱敏摘要 ===== */}
          {!canManageHost && tab !== "general" && (
            <div className={cx("sup-form-stack")} data-testid={`sup-remote-summary-${tab}`}>
              {summaryLoading && !remoteSummary ? (
                <div className={cx("muted sup-empty-pad")}>正在从宿主机拉取只读摘要…</div>
              ) : !existing ? (
                <div className={cx("muted sup-empty-pad")}>
                  尚未启用主管，请先在「基础与路由」标签页点击「创建主管」。
                </div>
              ) : !remoteOnline ? (
                <div className={cx("muted sup-empty-pad")}>
                  宿主机当前离线，暂无可预览的配置摘要。
                </div>
              ) : tab === "profiles" ? (
                !remoteSummary!.model_profiles || remoteSummary!.model_profiles.length === 0 ? (
                  <div className={cx("muted sup-empty-pad")}>宿主机暂未配置模型档位（或宿主为旧版本）</div>
                ) : (
                  <ul className={cx("sup-task-list")} role="list">
                    {remoteSummary!.model_profiles.map((p) => (
                      <li key={p.id} className={cx("sup-brain-item")}>
                        <div>
                          <strong>{p.name}</strong>
                          {p.description && (
                            <span className={cx("muted")} style={{ marginLeft: 8, fontSize: 12 }}>
                              {p.description}
                            </span>
                          )}
                        </div>
                        <div className={cx("row")} style={{ gap: 6, marginTop: 6, flexWrap: "wrap" }}>
                          {(p.agent_name || p.agent_preset) && (
                            <span className={cx("acp-chip")}>
                              Agent: {p.agent_name || p.agent_preset}
                            </span>
                          )}
                          <span className={cx("acp-chip")}>
                            模型: {p.model?.trim() ? p.model : "默认"}
                          </span>
                          <span className={cx("acp-chip")}>思考: {p.thinking_level || "默认"}</span>
                          {p.supports_mcp === false && (
                            <span className={cx("acp-chip is-warn")}>不支持 MCP</span>
                          )}
                        </div>
                      </li>
                    ))}
                  </ul>
                )
              ) : tab === "identities" ? (
                remoteSummary!.identities.length === 0 ? (
                  <div className={cx("muted sup-empty-pad")}>宿主机暂未配置子代理</div>
                ) : (
                  <ul className={cx("sup-task-list")} role="list">
                    {remoteSummary!.identities.map((it) => (
                      <li key={it.id} className={cx("sup-brain-item")}>
                        <div>
                          <strong>{it.name}</strong>
                          {it.description && (
                            <span className={cx("muted")} style={{ marginLeft: 8, fontSize: 12 }}>
                              {it.description}
                            </span>
                          )}
                        </div>
                        <div className={cx("row")} style={{ gap: 6, marginTop: 6, flexWrap: "wrap" }}>
                          <span className={cx("acp-chip")}>
                            {it.mode === "write"
                              ? it.use_worktree
                                ? "读写 · worktree"
                                : "读写 · 写锁"
                              : "只读"}
                          </span>
                          {it.mcp_count > 0 && (
                            <span className={cx("acp-chip")}>MCP +{it.mcp_count}</span>
                          )}
                          {(!it.profiles || it.profiles.length === 0) && (
                            <>
                              {(it.agent_name || it.agent_preset) && (
                                <span className={cx("acp-chip")}>
                                  Agent: {it.agent_name || it.agent_preset}
                                </span>
                              )}
                              <span className={cx("acp-chip")}>
                                模型: {it.model?.trim() ? it.model : "默认"}
                              </span>
                              <span className={cx("acp-chip")}>思考: {it.thinking_level || "默认"}</span>
                            </>
                          )}
                        </div>
                        {it.profiles && it.profiles.length > 0 && (
                          <div className={cx("sup-profile-chain")}>
                            {it.profiles.map((p, idx) => (
                              <span
                                key={`${p.profile_id || p.profile_name}-${idx}`}
                                className={cx("sup-chain-step")}
                              >
                                {idx > 0 && (
                                  <span className={cx("sup-chain-arrow")} aria-hidden="true">
                                    →
                                  </span>
                                )}
                                <span
                                  className={cx("sup-chain-chip")}
                                  title={`${p.agent_name || p.agent_preset || "Agent"} · ${p.model || "默认"} · 思考:${p.thinking_level || "默认"}`}
                                >
                                  <span
                                    className={cx(`sup-rank-mini${idx === 0 ? " is-primary" : ""}`)}
                                  >
                                    {idx === 0 ? "主" : `备${idx}`}
                                  </span>
                                  <span className={cx("sup-chain-name")}>{p.profile_name}</span>
                                  {p.preference && (
                                    <span className={cx("sup-chain-pref")}>· {p.preference}</span>
                                  )}
                                </span>
                              </span>
                            ))}
                          </div>
                        )}
                      </li>
                    ))}
                  </ul>
                )
              ) : tab === "projects" ? (
                <>
                  <div className={cx("muted")} style={{ fontSize: 12.5 }}>
                    已登记本机 Agent：{remoteSummary!.agent_count} 个
                    {remoteSummary!.agents && remoteSummary!.agents.length > 0
                      ? `（${remoteSummary!.agents.map((a) => a.name).join("、")}）`
                      : ""}{" "}
                    · 扫描根目录：{remoteSummary!.scan_roots_count} 个（绝对路径已脱敏）
                  </div>
                  {remoteSummary!.projects.length === 0 ? (
                    <div className={cx("muted sup-empty-pad")}>宿主机暂未收藏常用项目</div>
                  ) : (
                    <ul className={cx("sup-mini-list")} role="list">
                      {remoteSummary!.projects.map((p) => (
                        <li key={p.id}>
                          <strong>{p.name}</strong>
                          {p.is_favorite && (
                            <span className={cx("acp-chip")} style={{ marginLeft: 6 }}>
                              收藏
                            </span>
                          )}
                          {p.description && (
                            <span className={cx("muted")} style={{ marginLeft: 8, fontSize: 12 }}>
                              {p.description}
                            </span>
                          )}
                        </li>
                      ))}
                    </ul>
                  )}
                </>
              ) : tab === "schedules" ? (
                remoteSummary!.schedules.length === 0 ? (
                  <div className={cx("muted sup-empty-pad")}>宿主机暂无定时巡检任务</div>
                ) : (
                  <ul className={cx("sup-mini-list")} role="list">
                    {remoteSummary!.schedules.map((sc) => (
                      <li key={sc.id} className={cx("row between")}>
                        <div>
                          <strong>{sc.name}</strong>{" "}
                          <span className={cx("acp-chip")}>
                            {sc.schedule_kind === "cron"
                              ? sc.cron_expr
                              : sc.schedule_kind === "interval"
                                ? formatScheduleInterval(sc.interval_secs)
                                : "单次"}
                          </span>{" "}
                          <span className={cx("acp-chip")}>{sc.enabled ? "启用" : "暂停"}</span>{" "}
                          <span className={cx("muted")} style={{ fontSize: 11.5 }}>
                            已跑 {sc.run_count} 次 · 下次 {sc.next_run_at.slice(0, 16)}
                          </span>
                        </div>
                      </li>
                    ))}
                  </ul>
                )
              ) : remoteSummary!.permission_rules.length === 0 ? (
                <div className={cx("muted sup-empty-pad")}>宿主机暂无已保存的审批规则</div>
              ) : (
                <ul className={cx("sup-mini-list")} role="list">
                  {remoteSummary!.permission_rules.map((r) => (
                    <li key={r.id}>
                      <span className={cx("acp-chip")}>{r.decision}</span>{" "}
                      <code className={cx("sup-mono")}>{r.normalized_cmd}</code>
                    </li>
                  ))}
                </ul>
              )}
            </div>
          )}
        </div>

        {/* Sticky 底部操作栏：避免长表单滚动到底才找到保存按钮 */}
        {tab === "general" && (isOwner || canEditLocal) && (
          <footer className={cx("sup-modal-footer")}>
            <div className={cx("row")} style={{ gap: 8 }}>
              {existing && isOwner ? (
                <button
                  type="button"
                  className={cx("danger sup-mini-btn")}
                  disabled={busy}
                  onClick={() => void handleDeleteSupervisor()}
                >
                  删除主管
                </button>
              ) : null}
              {!isLocal && canManageHost && (
                <span className={cx("muted")} style={{ fontSize: 12 }}>
                  所有远端变更受 Owner 权限校验
                </span>
              )}
            </div>
            <div className={cx("row")} style={{ gap: 8 }}>
              <button type="button" className={cx("btn-ghost")} onClick={closeDialog}>
                关闭
              </button>
              <button
                type="button"
                className={cx("btn-primary")}
                disabled={busy || (isLocal && !localCfgLoaded)}
                title={
                  isLocal && !localCfgLoaded
                    ? "尚未成功读取本机主管配置快照，请先重试加载后再保存"
                    : undefined
                }
                data-testid="sup-cfg-save"
                onClick={() => void handleSaveGeneral()}
              >
                {busy
                  ? "保存中…"
                  : existing
                    ? !isLocal && canManageHost
                      ? "保存到宿主"
                      : "保存设置"
                    : "创建主管"}
              </button>
            </div>
          </footer>
        )}

        {tab === "identities" && canManageHost && editingIdent && (
          <footer className={cx("sup-modal-footer")}>
            <span className={cx("muted")} style={{ fontSize: 12 }}>
              {editingIdent.id ? `正在编辑「${editingIdent.name || "未命名"}」` : "正在新建子代理"}
            </span>
            <div className={cx("row")} style={{ gap: 8 }}>
              <button
                type="button"
                className={cx("btn-ghost")}
                onClick={() => setEditingIdent(null)}
              >
                取消
              </button>
              <button
                type="button"
                className={cx("btn-primary")}
                disabled={busy}
                data-testid="save-identity-btn"
                onClick={() => void handleSaveIdentity()}
              >
                {busy ? "保存中…" : "保存子代理"}
              </button>
            </div>
          </footer>
        )}
      </div>

      {dirPickerTarget && (
        <DirPickerModal
          title={dirPickerTarget === "scan_root" ? "选择扫描根目录" : "选择常用项目目录"}
          initialPath={dirPickerTarget === "scan_root" ? newRootPath : newProjPath}
          hostId={host.id}
          isLocal={isLocal}
          favorites={projects}
          onSelect={(chosen) => {
            const base = chosen.replace(/[\\/]+$/, "").split(/[\\/]/).pop() || "";
            if (dirPickerTarget === "scan_root") {
              setNewRootPath(chosen);
              if (!newRootLabel.trim() && base) setNewRootLabel(base);
            } else {
              setNewProjPath(chosen);
              if (!newProjName.trim() && base) setNewProjName(base);
            }
          }}
          onClose={() => setDirPickerTarget(null)}
        />
      )}
    </dialog>
  );
}
