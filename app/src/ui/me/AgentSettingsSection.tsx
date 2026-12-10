import { bindStyles } from "../../styles/cx";
import styles from "./MePanel.module.css";
import { Suspense, useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import { acp, isDesktopShell, supervisors } from "../../api";

declare const __CHAT_DEV_API_TARGET__: string | undefined;
import {
  getHostPairStatus,
  getLocalPolicy,
  isLocalAcpHost,
  pairLocalHost,
  renameHostLocalFirst,
  setCloudControlEnabled,
  setLocalAllowAll,
  unpairLocalHost,
} from "../../acpHost";
import { createHostControl, hostBridge } from "../../hostBridge";
import { useShallow } from "zustand/react/shallow";
import { resolveEffectiveHostRoleInfo, setState, useAppStore } from "../../store";
import type {
  AcpHost,
  AcpPermissionPolicy,
  HostPairStatus,
  LocalAgent,
} from "../../types";
import { openConversation, refreshAcpBootstrap, refreshSupervisors } from "../../ws";
import InteractiveRow from "../InteractiveRow";
import {
  ChevronDownIcon,
  ChevronRightIcon,
  CpuIcon,
  EditIcon,
  KeyIcon,
  PlusIcon,
  RefreshIcon,
  TrashIcon,
  UsersIcon,
  XIcon,
} from "../icons";
import { LazyFallback } from "../ChunkErrorBoundary";
import { LazyErrorBoundary, retryableLazy } from "../LazyErrorBoundary";
import { confirmDialog } from "../Modal";
import {
  hostRoleLabel,
  hostRoleRank,
  isPiPreset,
  LOCAL_PRESET_DEFAULTS,
  mergeProbedAgentMetadata,
  presetMeta,
  resolveAgentThinkingOptions,
} from "../supervisor/supervisorMeta";

const cx = bindStyles(styles);

const HostGrantsModal = retryableLazy(() => import("../supervisor/HostGrantsModal"));
const SupervisorConfigModal = retryableLazy(() => import("../supervisor/SupervisorConfigModal"));

const GLOBAL_POLICIES: {
  v: AcpPermissionPolicy;
  title: string;
  desc: string;
}[] = [
  {
    v: "ask",
    title: "每次询问 (Ask)",
    desc: "所有读写与终端命令均需手动审批，最稳妥",
  },
  {
    v: "auto_read",
    title: "自动允许只读 (Auto Safe)",
    desc: "自动放行目录读取与检索，写入和命令需审批",
  },
  {
    v: "allow_all",
    title: "完全自动执行 (Full Auto)",
    desc: "工作目录内读写与终端命令自动放行，慎选",
  },
];

function parseEnvLines(raw: string): Record<string, string> {
  const out: Record<string, string> = {};
  for (const line of raw.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith("#")) continue;
    const eq = trimmed.indexOf("=");
    if (eq <= 0) continue;
    const key = trimmed.slice(0, eq).trim();
    const val = trimmed.slice(eq + 1).trim();
    if (key) out[key] = val;
  }
  return out;
}

function formatEnvLines(env?: Record<string, string> | null): string {
  if (!env) return "";
  return Object.entries(env)
    .map(([k, v]) => `${k}=${v}`)
    .join("\n");
}

export default function AgentSettingsSection() {
  const s = useAppStore(
    useShallow((st) => ({
      acpHosts: st.acpHosts,
      acpLoaded: st.acpLoaded,
      acpSettings: st.acpSettings,
      localAgents: st.localAgents,
      localProjects: st.localProjects,
      subagentIdentities: st.subagentIdentities,
    })),
  );
  const idPrefix = useId();
  const desktop = isDesktopShell();

  const [collapsedHosts, setCollapsedHosts] = useState<Set<string>>(() => new Set());
  const [customInputs, setCustomInputs] = useState<Record<string, string>>({});
  const [renamingHostId, setRenamingHostId] = useState<string | null>(null);
  const [hostNameDraft, setHostNameDraft] = useState("");
  const [err, setErr] = useState("");
  const [infoMsg, setInfoMsg] = useState("");
  const [probingAgents, setProbingAgents] = useState<Record<string, boolean>>({});
  const [localAllowAll, setLocalAllowAllState] = useState(false);
  const [cloudControl, setCloudControlState] = useState(true);
  const [localPolicyBusy, setLocalPolicyBusy] = useState(false);
  const [cloudControlBusy, setCloudControlBusy] = useState(false);
  const [pairStatus, setPairStatus] = useState<HostPairStatus | null>(null);
  const [pairBusy, setPairBusy] = useState(false);
  const [grantsHost, setGrantsHost] = useState<AcpHost | null>(null);
  const [supHost, setSupHost] = useState<AcpHost | null>(null);
  const liveGrantsHost = grantsHost
    ? (s.acpHosts.find((x) => x.id === grantsHost.id) ?? null)
    : null;
  const liveSupHost = supHost
    ? (s.acpHosts.find((x) => x.id === supHost.id) ?? null)
    : null;

  useEffect(() => {
    if (grantsHost && !liveGrantsHost) setGrantsHost(null);
  }, [grantsHost, liveGrantsHost]);

  useEffect(() => {
    if (supHost && !liveSupHost) setSupHost(null);
  }, [supHost, liveSupHost]);

  // 宿主机 Agent 管理目标（桌面端默认本机，Web/Android 默认首个在线 Owner 宿主）
  const hostRoles = useAppStore(
    useShallow((st) => Object.fromEntries(
      st.acpHosts.map((h) => [h.id, resolveEffectiveHostRoleInfo(st, h).role]),
    )),
  );
  const ownedHosts = useAppStore(
    useShallow((st) => st.acpHosts.filter((h) => {
      const { role, version, grantsKnown } = resolveEffectiveHostRoleInfo(st, h);
      return role === "owner" || (
        role === undefined && version === null && !grantsKnown &&
        h.owner_count === undefined && h.is_team === undefined
      );
    })),
  );
  const [selectedHostId, setSelectedHostId] = useState<string>("");
  const effectiveHostId = useMemo(() => {
    if (selectedHostId && ownedHosts.some((h) => h.id === selectedHostId)) {
      return selectedHostId;
    }
    if (desktop) {
      const localHost = ownedHosts.find((h) => isLocalAcpHost(h.id));
      if (localHost) return localHost.id;
      return "__local__";
    }
    const online = ownedHosts.find((h) => h.online);
    return online?.id ?? ownedHosts[0]?.id ?? "";
  }, [selectedHostId, ownedHosts, desktop]);
  const selectedHost = useMemo(
    () => ownedHosts.find((h) => h.id === effectiveHostId) ?? null,
    [ownedHosts, effectiveHostId],
  );
  const targetIsLocal =
    desktop && (effectiveHostId === "__local__" || !selectedHost || isLocalAcpHost(selectedHost.id));
  const targetOnline = targetIsLocal || Boolean(selectedHost?.online);
  const showAgentSection = desktop || ownedHosts.length > 0;
  const hostControl = useMemo(
    () =>
      createHostControl({
        hostId: selectedHost?.id ?? "",
        isLocal: targetIsLocal,
      }),
    [selectedHost?.id, targetIsLocal],
  );
  const [remoteAgents, setRemoteAgents] = useState<LocalAgent[]>([]);
  const [remoteAgentsLoading, setRemoteAgentsLoading] = useState(false);
  const displayedAgents = targetIsLocal ? s.localAgents : remoteAgents;

  const activeTargetKey = targetIsLocal ? "__local__" : effectiveHostId;
  const activeTargetKeyRef = useRef(activeTargetKey);
  activeTargetKeyRef.current = activeTargetKey;
  const reloadSeqRef = useRef(0);

  // 添加/编辑 Agent 表单（本机直写 SQLite，远端通过安全 RPC 写入宿主 SQLite；打开时固定目标宿主）
  const [showAddAgent, setShowAddAgent] = useState(false);
  const [editingAgentId, setEditingAgentId] = useState<string | null>(null);
  const [draftTarget, setDraftTarget] = useState<{
    hostId: string;
    isLocal: boolean;
    hostName: string;
  } | null>(null);
  const [draftBaseAgent, setDraftBaseAgent] = useState<LocalAgent | null>(null);
  const [newPreset, setNewPreset] = useState("codex");
  const [newName, setNewName] = useState("Codex CLI");
  const [newCmd, setNewCmd] = useState(() => presetMeta("codex").cmd);
  const [newModel, setNewModel] = useState("");
  const [newEnvText, setNewEnvText] = useState("");
  const [addingAgent, setAddingAgent] = useState(false);

  const draftHostOnline = draftTarget
    ? draftTarget.isLocal || ownedHosts.some((h) => h.id === draftTarget.hostId && h.online)
    : targetOnline;

  // 一次性配对码（供无头 CLI / 远端桌面端接入）
  const [pairCode, setPairCode] = useState<{
    code: string;
    expiresIn: number;
    baseHostIds: string[];
    pairedHostName?: string;
  } | null>(null);
  const [pairCodeBusy, setPairCodeBusy] = useState(false);
  const [copiedPairCmd, setCopiedPairCmd] = useState(false);

  const reloadLocalAgents = useCallback(async () => {
    const reqSeq = ++reloadSeqRef.current;
    const reqTargetKey = targetIsLocal ? "__local__" : effectiveHostId;
    if (targetIsLocal) {
      if (!desktop) return;
      try {
        const list = await hostBridge.listAgents();
        if (reloadSeqRef.current !== reqSeq || activeTargetKeyRef.current !== reqTargetKey) return;
        setState({ localAgents: list });
      } catch {}
      return;
    }
    if (!selectedHost || !selectedHost.online) {
      setRemoteAgents([]);
      setRemoteAgentsLoading(false);
      return;
    }
    setRemoteAgentsLoading(true);
    try {
      const list = await hostControl.listAgents();
      if (reloadSeqRef.current !== reqSeq || activeTargetKeyRef.current !== reqTargetKey) return;
      setRemoteAgents(list);
    } catch (e) {
      if (reloadSeqRef.current !== reqSeq || activeTargetKeyRef.current !== reqTargetKey) return;
      setErr(e instanceof Error ? e.message : "读取远端宿主 Agent 失败");
      setRemoteAgents([]);
    } finally {
      if (reloadSeqRef.current === reqSeq && activeTargetKeyRef.current === reqTargetKey) {
        setRemoteAgentsLoading(false);
      }
    }
  }, [targetIsLocal, effectiveHostId, desktop, selectedHost, hostControl]);

  useEffect(() => {
    if (desktop) {
      void getLocalPolicy().then((p) => {
        setLocalAllowAllState(p.allow_all_local);
        setCloudControlState(p.cloud_control_enabled);
      });
      void getHostPairStatus()
        .then(setPairStatus)
        .catch(() => {});
    }
  }, [desktop]);

  useEffect(() => {
    if (!showAgentSection) return;
    void reloadLocalAgents();
  }, [showAgentSection, reloadLocalAgents]);

  useEffect(() => {
    if (!s.acpLoaded) {
      void refreshAcpBootstrap().catch(() => {});
    }
    void refreshSupervisors().catch(() => {});
  }, [s.acpLoaded]);

  const setPolicy = async (policy: AcpPermissionPolicy) => {
    setErr("");
    setInfoMsg("");
    if (desktop && policy === "allow_all" && !localAllowAll) {
      const ok = await confirmDialog(
        "开启「完全自动执行 (Full Auto)」将同时打开本机全局放行 (allow_all)，允许自动执行工作目录内的读写与终端命令，确定继续？",
        { danger: true, okText: "确认开启" },
      );
      if (!ok) return;
      setLocalPolicyBusy(true);
      try {
        const pol = await setLocalAllowAll(true);
        setLocalAllowAllState(pol.allow_all_local);
      } catch (e) {
        setErr(e instanceof Error ? e.message : "开启本机放行失败");
        setLocalPolicyBusy(false);
        return;
      } finally {
        setLocalPolicyBusy(false);
      }
    }
    setState({ acpSettings: { default_permission: policy } });
    try {
      const saved = await acp.updateSettings(policy);
      setState({ acpSettings: saved });
    } catch (e) {
      setErr(e instanceof Error ? e.message : "保存默认策略失败");
    }
  };

  useEffect(() => {
    if (!pairCode || pairCode.pairedHostName) return;
    const base = new Set(pairCode.baseHostIds);
    const added = s.acpHosts.find((h) => !base.has(h.id));
    if (!added) return;
    setPairCode((prev) =>
      prev && prev.code === pairCode.code ? { ...prev, pairedHostName: added.name } : prev,
    );
  }, [s.acpHosts, pairCode]);

  useEffect(() => {
    if (!pairCode?.pairedHostName) return;
    const code = pairCode.code;
    const timer = window.setTimeout(() => {
      setPairCode((prev) => (prev && prev.code === code ? null : prev));
    }, 6000);
    return () => window.clearTimeout(timer);
  }, [pairCode]);

  const handleCreatePairCode = async () => {
    setPairCodeBusy(true);
    setErr("");
    setCopiedPairCmd(false);
    try {
      const res = await acp.createPairCode();
      setPairCode({
        code: res.code,
        expiresIn: res.expires_in,
        baseHostIds: s.acpHosts.map((h) => h.id),
      });
    } catch (e) {
      setErr(e instanceof Error ? e.message : "生成配对码失败");
    } finally {
      setPairCodeBusy(false);
    }
  };

  const toggleHost = (id: string) => {
    setCollapsedHosts((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const handlePresetChange = (preset: string) => {
    const prevDefault = LOCAL_PRESET_DEFAULTS.find((x) => x.preset === newPreset);
    setNewPreset(preset);
    const d = LOCAL_PRESET_DEFAULTS.find((x) => x.preset === preset);
    if (d) {
      if (!editingAgentId || !newName.trim() || newName === prevDefault?.name) {
        setNewName(d.name);
      }
      if (!editingAgentId || !newCmd.trim() || newCmd === prevDefault?.cmd) {
        setNewCmd(d.cmd);
      }
    }
  };

  const openAddAgentForm = () => {
    if (showAddAgent && !editingAgentId) {
      setShowAddAgent(false);
      setDraftTarget(null);
      setDraftBaseAgent(null);
      return;
    }
    setEditingAgentId(null);
    setDraftBaseAgent(null);
    setDraftTarget({
      hostId: selectedHost?.id ?? "",
      isLocal: targetIsLocal,
      hostName: selectedHost?.name ?? (targetIsLocal ? "本机" : "远端"),
    });
    setNewPreset("codex");
    setNewName("Codex CLI");
    setNewCmd(presetMeta("codex").cmd);
    setNewModel("");
    setNewEnvText("");
    setShowAddAgent(true);
  };

  const openEditAgentForm = (ag: LocalAgent) => {
    setEditingAgentId(ag.id);
    setDraftBaseAgent(ag);
    setDraftTarget({
      hostId: selectedHost?.id ?? "",
      isLocal: targetIsLocal,
      hostName: selectedHost?.name ?? (targetIsLocal ? "本机" : "远端"),
    });
    setNewPreset(ag.preset || "custom");
    setNewName(ag.name);
    setNewCmd(ag.cmd);
    setNewModel(ag.default_model ?? "");
    setNewEnvText(formatEnvLines(ag.env));
    setShowAddAgent(true);
    setErr("");
    setInfoMsg("");
  };

  const handleSaveLocalAgent = async () => {
    const pinned = draftTarget ?? {
      hostId: selectedHost?.id ?? "",
      isLocal: targetIsLocal,
      hostName: selectedHost?.name ?? (targetIsLocal ? "本机" : "远端"),
    };
    const pinnedOnline =
      pinned.isLocal || ownedHosts.some((h) => h.id === pinned.hostId && h.online);
    if (!pinnedOnline) {
      setErr(`目标宿主机 @${pinned.hostName} 当前离线，无法保存 Agent`);
      return;
    }
    if (!newName.trim() || !newCmd.trim()) {
      setErr("请填写 Agent 名称与启动命令");
      return;
    }
    const pinnedTargetKey = pinned.isLocal ? "__local__" : pinned.hostId;
    const pinnedControl = createHostControl({
      hostId: pinned.hostId,
      isLocal: pinned.isLocal,
    });
    setAddingAgent(true);
    setErr("");
    try {
      const prev = editingAgentId
        ? draftBaseAgent ?? displayedAgents.find((a) => a.id === editingAgentId) ?? null
        : null;
      const pi = isPiPreset(newPreset, newCmd);
      const trimmedModel = newModel.trim();
      const modelOptions = Array.from(
        new Set([...(prev?.model_options ?? []), ...(trimmedModel ? [trimmedModel] : [])]),
      );
      const parsedEnv = parseEnvLines(newEnvText);
      const payload: Partial<LocalAgent> & { preset: string; name: string; cmd: string } = {
        ...(prev ? { id: prev.id } : {}),
        preset: newPreset,
        name: newName.trim(),
        cmd: newCmd.trim(),
        default_model: trimmedModel || null,
        model_options: modelOptions,
        supports_mcp: !pi,
        supports_supervisor: !pi,
      };
      if (pinned.isLocal || !prev || newEnvText.trim() !== "") {
        payload.env = parsedEnv;
      }
      const saved = await pinnedControl.upsertAgent(payload, {
        onPending: () => {
          if (activeTargetKeyRef.current === pinnedTargetKey) {
            setInfoMsg(`正在等待 @${pinned.hostName} 桌面端安全确认…`);
          }
        },
      });
      if (pinned.isLocal) {
        setState((cur) => ({
          localAgents: prev
            ? cur.localAgents.map((a) => (a.id === saved.id ? saved : a))
            : [...cur.localAgents.filter((a) => a.id !== saved.id), saved],
        }));
      } else if (activeTargetKeyRef.current === pinnedTargetKey) {
        setRemoteAgents((cur) =>
          prev
            ? cur.map((a) => (a.id === saved.id ? saved : a))
            : [...cur.filter((a) => a.id !== saved.id), saved],
        );
      }
      setShowAddAgent(false);
      setEditingAgentId(null);
      setDraftTarget(null);
      setDraftBaseAgent(null);
      setNewModel("");
      setNewEnvText("");
      setInfoMsg(
        prev
          ? `已更新${pinned.isLocal ? "本机" : ` @${pinned.hostName} `} Agent「${saved.name}」`
          : `已保存${pinned.isLocal ? "本机" : ` @${pinned.hostName} `} Agent「${saved.name}」（写入宿主 SQLite）`,
      );
    } catch (e) {
      setErr(e instanceof Error ? e.message : "保存 Agent 失败");
    } finally {
      setAddingAgent(false);
    }
  };

  const handleProbeLocalAgent = async (ag: LocalAgent) => {
    if (probingAgents[ag.id] || !targetOnline) return;
    const reqHostId = selectedHost?.id ?? "";
    const reqIsLocal = targetIsLocal;
    const reqTargetKey = reqIsLocal ? "__local__" : reqHostId;
    const reqControl = createHostControl({ hostId: reqHostId, isLocal: reqIsLocal });
    setErr("");
    setInfoMsg("");
    setProbingAgents((m) => ({ ...m, [ag.id]: true }));
    try {
      const probed = await reqControl.probeAgent({
        agentId: ag.id,
        preset: ag.preset,
        cmd: ag.cmd,
        env: ag.env,
      });
      if (probed.error) {
        if (activeTargetKeyRef.current === reqTargetKey) setErr(probed.error);
        return;
      }
      const merged = mergeProbedAgentMetadata(ag, probed);
      const saved = await reqControl.upsertAgent({
        ...ag,
        env: reqIsLocal ? ag.env : undefined,
        ...merged,
      });
      if (reqIsLocal) {
        setState((cur) => ({
          localAgents: cur.localAgents.map((a) => (a.id === saved.id ? saved : a)),
        }));
      } else if (activeTargetKeyRef.current === reqTargetKey) {
        setRemoteAgents((cur) => cur.map((a) => (a.id === saved.id ? saved : a)));
      }
      if (activeTargetKeyRef.current === reqTargetKey) {
        const thinkCount = merged.thinking_options.length;
        const modelCount = merged.model_options.length;
        setInfoMsg(
          modelCount > 0
            ? `探测完成：${saved.name} 发现 ${modelCount} 个模型${thinkCount > 0 ? `、${thinkCount} 个思考档位` : ""}`
            : thinkCount > 0
              ? `探测完成：${saved.name} 发现 ${thinkCount} 个思考档位`
              : `探测完成：${saved.name} 已就绪（可手动添加自定义模型名）`,
        );
      }
    } catch (e) {
      if (activeTargetKeyRef.current === reqTargetKey) {
        setErr(e instanceof Error ? e.message : "探测模型失败");
      }
    } finally {
      setProbingAgents((m) => ({ ...m, [ag.id]: false }));
    }
  };

  const updateLocalAgentModels = async (
    ag: LocalAgent,
    modelOptions: string[],
    defaultModel: string | null,
  ) => {
    if (!targetOnline) return;
    const reqHostId = selectedHost?.id ?? "";
    const reqIsLocal = targetIsLocal;
    const reqTargetKey = reqIsLocal ? "__local__" : reqHostId;
    const reqControl = createHostControl({ hostId: reqHostId, isLocal: reqIsLocal });
    setErr("");
    try {
      const saved = await reqControl.upsertAgent({
        ...ag,
        env: reqIsLocal ? ag.env : undefined,
        model_options: modelOptions,
        default_model: defaultModel,
      });
      if (reqIsLocal) {
        setState((cur) => ({
          localAgents: cur.localAgents.map((a) => (a.id === saved.id ? saved : a)),
        }));
      } else if (activeTargetKeyRef.current === reqTargetKey) {
        setRemoteAgents((cur) => cur.map((a) => (a.id === saved.id ? saved : a)));
      }
    } catch (e) {
      if (activeTargetKeyRef.current === reqTargetKey) {
        setErr(e instanceof Error ? e.message : "更新模型列表失败");
      }
    }
  };

  const addModelOption = (ag: LocalAgent) => {
    const val = (customInputs[ag.id] ?? "").trim();
    if (!val || ag.model_options.includes(val)) return;
    setCustomInputs((m) => ({ ...m, [ag.id]: "" }));
    void updateLocalAgentModels(ag, [...ag.model_options, val], ag.default_model || val);
  };

  const removeModelOption = (ag: LocalAgent, target: string) => {
    const next = ag.model_options.filter((m) => m !== target);
    const nextDefault =
      ag.default_model && next.includes(ag.default_model) ? ag.default_model : (next[0] ?? null);
    void updateLocalAgentModels(ag, next, nextDefault);
  };

  const removeLocalAgent = async (ag: LocalAgent) => {
    if (!targetOnline) return;
    const reqHostId = selectedHost?.id ?? "";
    const reqIsLocal = targetIsLocal;
    const reqTargetKey = reqIsLocal ? "__local__" : reqHostId;
    const reqControl = createHostControl({ hostId: reqHostId, isLocal: reqIsLocal });
    if (
      !(await confirmDialog(`确定移除 Agent「${ag.name}」？`, {
        danger: true,
        okText: "移除",
      }))
    ) {
      return;
    }
    try {
      await reqControl.deleteAgent(ag.id);
      if (reqIsLocal) {
        setState((cur) => ({
          localAgents: cur.localAgents.filter((a) => a.id !== ag.id),
        }));
      } else if (activeTargetKeyRef.current === reqTargetKey) {
        setRemoteAgents((cur) => cur.filter((a) => a.id !== ag.id));
      }
    } catch (e) {
      if (activeTargetKeyRef.current === reqTargetKey) {
        setErr(e instanceof Error ? e.message : "移除失败");
      }
    }
  };

  const removeHost = async (hostId: string, name: string) => {
    if (
      !(await confirmDialog(`确定解绑机器「@${name}」？本机 SQLite 中的数据不会被删除。`, {
        danger: true,
        okText: "解绑",
      }))
    ) {
      return;
    }
    try {
      await acp.deleteHost(hostId);
      setState((cur) => ({
        acpHosts: cur.acpHosts.filter((h) => h.id !== hostId),
        supervisors: cur.supervisors.filter((x) => x.host_id !== hostId),
      }));
    } catch (e) {
      setErr(e instanceof Error ? e.message : "解绑失败");
    }
  };

  const handlePairLocal = async () => {
    setPairBusy(true);
    setErr("");
    setInfoMsg("");
    try {
      const next = await pairLocalHost();
      setPairStatus(next);
      setInfoMsg("本机已配对独立宿主凭据，切换聊天账号不会断开连接。");
      await refreshAcpBootstrap().catch(() => null);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "配对本机宿主失败");
    } finally {
      setPairBusy(false);
    }
  };

  const handleUnpairLocal = async () => {
    if (
      !(await confirmDialog("确定清除本机独立宿主凭据？本机将停止连接云端中继。", {
        danger: true,
        okText: "清除配对",
      }))
    ) {
      return;
    }
    setPairBusy(true);
    setErr("");
    setInfoMsg("");
    try {
      const next = await unpairLocalHost();
      setPairStatus(next);
      setInfoMsg("已解除本机独立配对凭据（本地 SQLite 配置与记录已保留）。");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "解除配对失败");
    } finally {
      setPairBusy(false);
    }
  };

  const handleRotateHostToken = async (host: AcpHost) => {
    if (
      !(await confirmDialog(
        `确定轮换「@${host.name}」的宿主凭据？仅该节点旧凭据立即失效，其他节点不受影响。`,
        { danger: true, okText: "轮换凭据" },
      ))
    ) {
      return;
    }
    setErr("");
    setInfoMsg("");
    try {
      const bundle = await acp.rotateHostToken(host.id);
      setInfoMsg(`已轮换 @${host.name} 凭据，新 token 前缀：${bundle.host_token.slice(0, 12)}…`);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "轮换宿主凭据失败");
    }
  };

  const handleOpenSupervisorDm = async (botUserId: string) => {
    setErr("");
    try {
      const { conversation_id } = await supervisors.openDm(botUserId);
      setState({ tab: "chats" });
      openConversation(conversation_id);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "打开主管私聊失败");
    }
  };

  return (
    <div className={cx("st-container")}>
      {err && <div className={cx("auth-err")} role="alert">{err}</div>}
      {infoMsg && <div className={cx("sup-notice-ok")}>{infoMsg}</div>}

      <section className={cx("st-card")}>
        <div className={cx("st-card-head")}>
          <div>
            <h3>{desktop ? "全局权限策略与本机宿主" : "全局权限策略"}</h3>
            <div className={cx("st-card-sub")}>
              {desktop
                ? "Host-First 架构：Agent、子代理身份、常用项目与完整输出均保存在本机 SQLite"
                : "Agent、子代理身份与完整输出保存在各自宿主机本地 SQLite；此处设置你的默认审批策略"}
            </div>
          </div>
        </div>

        <div className={cx("agent-policy-grid")}>
          {GLOBAL_POLICIES.map((p) => {
            const isActive = s.acpSettings.default_permission === p.v;
            const degraded = desktop && p.v === "allow_all" && !localAllowAll;
            return (
              <button
                key={p.v}
                type="button"
                className={cx(`agent-policy-card${isActive ? " on" : ""}`)}
                onClick={() => void setPolicy(p.v)}
              >
                <div className={cx("row between")} style={{ gap: 6, width: "100%" }}>
                  <strong>{p.title}</strong>
                  {desktop && p.v === "allow_all" && (
                    <span className={cx(`acp-chip${degraded ? " is-warn" : ""}`)}>
                      {localAllowAll ? "本机已放行" : "需本机放行"}
                    </span>
                  )}
                </div>
                <span>
                  {p.desc}
                  {isActive && degraded ? "（当前未放行，实际将降级为 Auto Safe）" : ""}
                </span>
              </button>
            );
          })}
        </div>

        {desktop && (
          <>
            <div
              className={cx("row between")}
              style={{
                marginTop: 12,
                paddingTop: 12,
                borderTop: "1px solid var(--border-subtle, rgba(0,0,0,0.08))",
                gap: 12,
              }}
            >
              <label htmlFor={`${idPrefix}-cloud`} style={{ cursor: "pointer" }}>
                <div style={{ fontSize: 13.5, fontWeight: 600 }}>
                  本机允许被云端中继控制
                </div>
                <div className={cx("muted")} style={{ fontSize: 12 }}>
                  开启时手机与网页端可向本机主管发消息并在线查看子代理实时流；关闭后立即断开内嵌 WS，本机数据永驻本地 SQLite（无需搬迁快照，私聊仍可离线使用）。
                </div>
              </label>
              <input
                id={`${idPrefix}-cloud`}
                type="checkbox"
                checked={cloudControl}
                disabled={cloudControlBusy}
                onChange={(e) => {
                  const next = e.target.checked;
                  setErr("");
                  setCloudControlBusy(true);
                  void setCloudControlEnabled(next)
                    .then((v) => setCloudControlState(v.cloud_control_enabled))
                    .catch((ex) =>
                      setErr(ex instanceof Error ? ex.message : "切换云端控制状态失败"),
                    )
                    .finally(() => setCloudControlBusy(false));
                }}
              />
            </div>

            <div
              className={cx("row between")}
              style={{
                marginTop: 12,
                paddingTop: 12,
                borderTop: "1px solid var(--border-subtle, rgba(0,0,0,0.08))",
                gap: 12,
              }}
            >
              <label htmlFor={`${idPrefix}-allowall`} style={{ cursor: "pointer" }}>
                <div style={{ fontSize: 13.5, fontWeight: 600 }}>
                  本机允许完全自动执行 (allow_all)
                </div>
                <div className={cx("muted")} style={{ fontSize: 12 }}>
                  与上方「完全自动执行」联动：关闭时会自动将全局默认策略降回 Auto Safe，并对子代理的 allow_all 生效降级保护。
                </div>
              </label>
              <input
                id={`${idPrefix}-allowall`}
                type="checkbox"
                checked={localAllowAll}
                disabled={localPolicyBusy}
                onChange={(e) => {
                  const next = e.target.checked;
                  setErr("");
                  setLocalPolicyBusy(true);
                  void setLocalAllowAll(next)
                    .then(async (v) => {
                      setLocalAllowAllState(v.allow_all_local);
                      if (!v.allow_all_local && s.acpSettings.default_permission === "allow_all") {
                        setState({ acpSettings: { default_permission: "auto_read" } });
                        const saved = await acp.updateSettings("auto_read").catch(() => null);
                        if (saved) setState({ acpSettings: saved });
                        setInfoMsg("已关闭本机全局放行，默认策略已同步切回 Auto Safe。");
                      }
                    })
                    .catch((ex) => setErr(ex instanceof Error ? ex.message : "更新本机策略失败"))
                    .finally(() => setLocalPolicyBusy(false));
                }}
              />
            </div>

            <div
              className={cx("row between")}
              style={{
                marginTop: 12,
                paddingTop: 12,
                borderTop: "1px solid var(--border-subtle, rgba(0,0,0,0.08))",
                gap: 12,
              }}
            >
              <div style={{ minWidth: 0 }}>
                <div style={{ fontSize: 13.5, fontWeight: 600 }}>
                  本机独立宿主配对（切换账号不断线）
                </div>
                <div className={cx("muted")} style={{ fontSize: 12 }}>
                  {pairStatus?.paired
                    ? `已配对 @${pairStatus.host_name || "本机"}（${pairStatus.online ? "在线" : "离线"}）· 独立宿主凭据与聊天账号隔离`
                    : "未配对独立凭据；配对后可创建机器主管并支持远程按需查看。"}
                </div>
                {pairStatus?.paired && !pairStatus.online && pairStatus.last_error && (
                  <div className={cx("sup-notice-err")} style={{ marginTop: 6, fontSize: 12 }} role="status">
                    最近连接异常：{pairStatus.last_error}
                  </div>
                )}
              </div>
              <div className={cx("row")} style={{ gap: 6, flexShrink: 0 }}>
                <button
                  type="button"
                  className={cx("icon-btn")}
                  title="刷新连接状态"
                  aria-label="刷新连接状态"
                  onClick={() =>
                    void getHostPairStatus()
                      .then(setPairStatus)
                      .catch(() => {})
                  }
                >
                  <RefreshIcon size={13} />
                </button>
                {pairStatus?.paired ? (
                  <button
                    type="button"
                    className={cx("btn-ghost")}
                    style={{ padding: "4px 10px", fontSize: 12 }}
                    disabled={pairBusy}
                    onClick={() => void handleUnpairLocal()}
                  >
                    {pairBusy ? "处理中…" : "解除配对"}
                  </button>
                ) : (
                  <button
                    type="button"
                    className={cx("btn-accent")}
                    style={{ padding: "4px 10px", fontSize: 12 }}
                    disabled={pairBusy || !cloudControl}
                    onClick={() => void handlePairLocal()}
                  >
                    {pairBusy ? "配对中…" : "配对本机"}
                  </button>
                )}
              </div>
            </div>
          </>
        )}
      </section>

      {showAgentSection && (
        <section className={cx("st-card")} data-testid="host-agents-section">
          <div className={cx("st-card-head")}>
            <div>
              <div className={cx("row")} style={{ gap: 8, flexWrap: "wrap" }}>
                <h3>{targetIsLocal ? "本机 ACP / CLI Agent（SQLite）" : "宿主 ACP / CLI Agent（Live RPC）"}</h3>
                {!targetIsLocal && selectedHost && (
                  <span
                    className={cx(`sup-rpc-badge ${selectedHost.online ? "is-online" : "is-offline"}`)}
                    data-testid="agent-rpc-status-badge"
                  >
                    <span className={cx("sup-rpc-dot")} aria-hidden="true" />
                    {selectedHost.online ? "在线 · 安全 RPC 直连" : "离线 · 只读"}
                  </span>
                )}
              </div>
              <div className={cx("st-card-sub")}>
                {targetIsLocal
                  ? "仅保存在本机，修改启动命令会触发原生执行确认；供机器主管、子代理身份与桌面直连页复用"
                  : `通过安全 RPC 实时读写宿主 @${selectedHost?.name ?? ""} SQLite；环境变量仅支持覆写，不回传明文密钥`}
              </div>
            </div>
            <div className={cx("row")} style={{ gap: 6, flexWrap: "wrap" }}>
              {(ownedHosts.length > 1 || (!desktop && ownedHosts.length > 0)) && (
                <select
                  aria-label="选择目标宿主机"
                  data-testid="agent-target-host-select"
                  className={cx("acp-select")}
                  value={effectiveHostId}
                  onChange={(e) => {
                    setSelectedHostId(e.target.value);
                    setShowAddAgent(false);
                    setEditingAgentId(null);
                    setDraftTarget(null);
                    setDraftBaseAgent(null);
                    setErr("");
                    setInfoMsg("");
                  }}
                >
                  {desktop && !ownedHosts.some((h) => isLocalAcpHost(h.id)) && (
                    <option value="__local__">本机宿主（SQLite）</option>
                  )}
                  {ownedHosts.map((h) => (
                    <option key={h.id} value={h.id}>
                      @{h.name} {isLocalAcpHost(h.id) ? "（本机）" : h.online ? "（在线）" : "（离线）"}
                    </option>
                  ))}
                </select>
              )}
              <button
                type="button"
                className={cx("btn-accent sup-nowrap-btn")}
                disabled={!targetOnline}
                onClick={openAddAgentForm}
              >
                <PlusIcon size={14} />{" "}
                {showAddAgent && !editingAgentId
                  ? "收起"
                  : targetIsLocal
                    ? "添加本机 Agent"
                    : "添加 Agent"}
              </button>
            </div>
          </div>

          {!targetIsLocal && selectedHost && !selectedHost.online && (
            <div className={cx("host-target-offline")} style={{ margin: "0 0 12px" }} role="status">
              宿主机 <strong>@{selectedHost.name}</strong> 当前离线；待宿主重新上线后即可远程增删 Agent 或探测模型。
            </div>
          )}

          {showAddAgent && (
            <div className={cx("sup-fieldset")} style={{ marginBottom: 12 }} data-testid="local-agent-form">
              <div className={cx("row between")} style={{ marginBottom: 8 }}>
                <strong style={{ fontSize: 13 }}>
                  {editingAgentId
                    ? `编辑${(draftTarget?.isLocal ?? targetIsLocal) ? "本机" : ` @${draftTarget?.hostName ?? selectedHost?.name ?? "宿主"}`} Agent：${newName || "未命名"}`
                    : (draftTarget?.isLocal ?? targetIsLocal)
                      ? "添加本机 Agent"
                      : `添加到 @${draftTarget?.hostName ?? selectedHost?.name ?? "宿主"}`}
                </strong>
                {editingAgentId && (
                  <span className={cx("muted")} style={{ fontSize: 11.5 }}>
                    {(draftTarget?.isLocal ?? targetIsLocal)
                      ? "修改启动命令或环境变量时将触发本机安全确认"
                      : "环境变量留空将保留宿主机原有密钥"}
                  </span>
                )}
              </div>
              {draftTarget && !draftHostOnline && (
                <div className={cx("host-target-offline")} style={{ marginBottom: 8 }} role="status">
                  草稿绑定的目标宿主机 <strong>@{draftTarget.hostName}</strong> 已离线，保存已禁用以防误写入其他宿主机。
                </div>
              )}
              <div className={cx("sup-form-grid")}>
                <div className={cx("sup-field")}>
                  <label htmlFor={`${idPrefix}-preset`}>预设协议</label>
                  <select
                    id={`${idPrefix}-preset`}
                    className={cx("acp-select")}
                    value={newPreset}
                    onChange={(e) => handlePresetChange(e.target.value)}
                  >
                    <option value="codex">Codex CLI (codex-acp)</option>
                    <option value="antigravity">Antigravity (agy acp)</option>
                    <option value="claude">Claude Code (ACP)</option>
                    <option value="gemini">Gemini CLI (ACP)</option>
                    <option value="opencode">OpenCode (ACP)</option>
                    <option value="pi">Pi (pi --mode rpc · 不支持 MCP/主管)</option>
                    <option value="custom">自定义 ACP 命令</option>
                  </select>
                </div>
                <div className={cx("sup-field")}>
                  <label htmlFor={`${idPrefix}-name`}>显示名称</label>
                  <input
                    id={`${idPrefix}-name`}
                    value={newName}
                    onChange={(e) => setNewName(e.target.value)}
                    placeholder="如 Codex CLI"
                  />
                </div>
                <div className={cx("sup-field")} style={{ gridColumn: "1 / -1" }}>
                  <label htmlFor={`${idPrefix}-cmd`}>启动命令</label>
                  <input
                    id={`${idPrefix}-cmd`}
                    className={cx("sup-mono")}
                    value={newCmd}
                    onChange={(e) => setNewCmd(e.target.value)}
                    placeholder="如 codex-acp 或 agy acp"
                  />
                </div>
                <div className={cx("sup-field")}>
                  <label htmlFor={`${idPrefix}-model`}>默认模型（可选，保存后可探测）</label>
                  <input
                    id={`${idPrefix}-model`}
                    value={newModel}
                    onChange={(e) => setNewModel(e.target.value)}
                    placeholder="如 xy-openai/gpt-6.2-astra"
                  />
                </div>
                <div className={cx("sup-field")} style={{ gridColumn: "1 / -1" }}>
                  <label htmlFor={`${idPrefix}-env`}>
                    环境变量（可选，每行一条 <code className={cx("sup-mono")}>KEY=VALUE</code>）
                  </label>
                  <textarea
                    id={`${idPrefix}-env`}
                    className={cx("sup-mono")}
                    rows={2}
                    value={newEnvText}
                    onChange={(e) => setNewEnvText(e.target.value)}
                    placeholder={
                      !targetIsLocal && editingAgentId
                        ? "已配置（留空则保持不变）\n如需覆写，每行输入 KEY=VALUE"
                        : "HTTP_PROXY=http://127.0.0.1:7890"
                    }
                  />
                </div>
              </div>
              {isPiPreset(newPreset, newCmd) && (
                <div className={cx("muted")} style={{ fontSize: 12, marginTop: 6 }}>
                  注意：Pi (<code className={cx("sup-mono")}>pi --mode rpc</code>) 协议不支持 MCP 注入与主管模式，仅可用于直连会话或无 MCP 子代理。
                </div>
              )}
              <div className={cx("row")} style={{ gap: 8, marginTop: 10 }}>
                <button
                  type="button"
                  className={cx("btn-primary")}
                  disabled={addingAgent || !draftHostOnline}
                  data-testid="save-local-agent-btn"
                  onClick={() => void handleSaveLocalAgent()}
                >
                  {addingAgent
                    ? "保存中…"
                    : editingAgentId
                      ? "保存修改"
                      : (draftTarget?.isLocal ?? targetIsLocal)
                        ? "保存到本机"
                        : "保存到宿主"}
                </button>
                <button
                  type="button"
                  className={cx("btn-ghost")}
                  onClick={() => {
                    setShowAddAgent(false);
                    setEditingAgentId(null);
                    setDraftTarget(null);
                    setDraftBaseAgent(null);
                  }}
                >
                  取消
                </button>
              </div>
            </div>
          )}

          {remoteAgentsLoading && !targetIsLocal ? (
            <div className={cx("muted sup-empty-pad")}>正在通过安全 RPC 拉取宿主 Agent 列表…</div>
          ) : displayedAgents.length === 0 ? (
            <div className={cx("empty-state")} style={{ padding: "20px 16px" }}>
              <CpuIcon size={26} />
              <div className={cx("empty-title")}>
                {targetIsLocal ? "尚未配置本机 Agent" : "该宿主机尚未配置 Agent"}
              </div>
              <div className={cx("empty-hint-sm")}>
                点击右上角添加 Antigravity (`agy acp`) 或 Codex CLI (`codex-acp`) 后，即可在主管配置中绑定与创建子代理身份。
              </div>
            </div>
          ) : (
            <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
              {displayedAgents.map((ag) => {
                const pm = presetMeta(ag.preset);
                const pi = !ag.supports_mcp || isPiPreset(ag.preset);
                const envCount =
                  Object.keys(ag.env ?? {}).length || (ag.env_keys?.length ?? 0);
                return (
                  <div key={ag.id} className={cx("agent-item-card")}>
                    <div className={cx("row between")}>
                      <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
                        <span className={cx("acp-chip")} style={{ background: pm.badgeBg, color: "#fff" }}>
                          {pm.shortTag}
                        </span>
                        <b>{ag.name}</b>
                        {pi && <span className={cx("acp-chip")}>仅直连（无 MCP）</span>}
                        <code className={cx("muted sup-mono")} style={{ fontSize: 12 }}>
                          {ag.cmd}
                        </code>
                        {(envCount > 0 || ag.has_env_secrets) && (
                          <span className={cx("acp-chip")}>
                            {envCount > 0 ? `env ${envCount}` : "env 已脱敏"}
                          </span>
                        )}
                      </div>
                      <div className={cx("row")} style={{ gap: 4, flexShrink: 0 }}>
                        <button
                          type="button"
                          className={cx("btn-ghost sup-mini-btn")}
                          title="编辑 Agent"
                          aria-label={`编辑 Agent ${ag.name}`}
                          disabled={!targetOnline}
                          onClick={() => openEditAgentForm(ag)}
                        >
                          <EditIcon /> 编辑
                        </button>
                        <button
                          type="button"
                          className={cx("icon-btn")}
                          title="移除 Agent"
                          aria-label={`移除 Agent ${ag.name}`}
                          disabled={!targetOnline}
                          onClick={() => void removeLocalAgent(ag)}
                        >
                          <TrashIcon size={14} />
                        </button>
                      </div>
                    </div>

                    <div className={cx("row")} style={{ flexWrap: "wrap", gap: 10, marginTop: 8 }}>
                      <label htmlFor={`${idPrefix}-dm-${ag.id}`} className={cx("muted")} style={{ fontSize: 12.5 }}>
                        默认模型
                      </label>
                      <select
                        id={`${idPrefix}-dm-${ag.id}`}
                        className={cx("acp-select")}
                        disabled={!targetOnline}
                        value={ag.default_model ?? ""}
                        onChange={(e) =>
                          void updateLocalAgentModels(ag, ag.model_options, e.target.value || null)
                        }
                      >
                        <option value="">(跟随 CLI 默认)</option>
                        {ag.model_options.map((m) => (
                          <option key={m} value={m}>
                            {m}
                          </option>
                        ))}
                      </select>
                      <button
                        type="button"
                        className={cx("btn-ghost")}
                        style={{ padding: "4px 8px", fontSize: 12 }}
                        disabled={Boolean(probingAgents[ag.id]) || !targetOnline}
                        onClick={() => void handleProbeLocalAgent(ag)}
                      >
                        <RefreshIcon size={12} />{" "}
                        {probingAgents[ag.id] ? "探测中…" : "探测模型与思考"}
                      </button>
                    </div>
                    {(() => {
                      const thinkCatalog = resolveAgentThinkingOptions(ag, ag.default_model);
                      if (!thinkCatalog.probed) return null;
                      return (
                        <div className={cx("muted")} style={{ fontSize: 11.5, marginTop: 4 }}>
                          {thinkCatalog.unsupportedForModel
                            ? "当前默认模型未提供可调思考档位"
                            : `已探测思考档位：${thinkCatalog.options.map((o) => o.value).join(" / ")}${thinkCatalog.defaultThinking ? `（默认：${thinkCatalog.defaultThinking}）` : ""}`}
                        </div>
                      );
                    })()}

                    <div className={cx("acp-composer-pills")} style={{ marginTop: 8 }}>
                      {ag.model_options.map((m) => (
                        <span key={m} className={cx("acp-chip")}>
                          <span>{m}</span>
                          <button
                            type="button"
                            style={{ border: "none", background: "none", cursor: "pointer", padding: 0 }}
                            title="移除模型选项"
                            aria-label={`移除模型 ${m}`}
                            disabled={!targetOnline}
                            onClick={() => removeModelOption(ag, m)}
                          >
                            <XIcon size={11} />
                          </button>
                        </span>
                      ))}
                      <div className={cx("row")} style={{ gap: 6 }}>
                        <label htmlFor={`${idPrefix}-addm-${ag.id}`} className={cx("visually-hidden")}>
                          自定义模型名
                        </label>
                        <input
                          id={`${idPrefix}-addm-${ag.id}`}
                          style={{ width: 170, height: 28, fontSize: 12, padding: "0 8px" }}
                          disabled={!targetOnline}
                          value={customInputs[ag.id] ?? ""}
                          onChange={(e) =>
                            setCustomInputs((map) => ({ ...map, [ag.id]: e.target.value }))
                          }
                          placeholder="自定义模型名…"
                          onKeyDown={(e) => e.key === "Enter" && addModelOption(ag)}
                        />
                        <button
                          type="button"
                          className={cx("btn-ghost")}
                          style={{ padding: "4px 8px", fontSize: 12 }}
                          disabled={!targetOnline}
                          onClick={() => addModelOption(ag)}
                        >
                          添加模型
                        </button>
                      </div>
                    </div>
                  </div>
                );
              })}
            </div>
          )}
        </section>
      )}

      <section className={cx("st-card")}>
        <div className={cx("st-card-head")}>
          <div>
            <h3>已接入宿主节点 (@Host) 与机器主管</h3>
            <div className={cx("st-card-sub")}>
              管理宿主配对、团队授权、凭据轮换与机器主管（子代理身份与常用项目可在宿主机桌面端或{" "}
              <code className={cx("sup-mono")}>chat-host</code> CLI 中修改）
            </div>
          </div>
          <button
            type="button"
            className={cx("btn-ghost sup-nowrap-btn")}
            disabled={pairCodeBusy}
            data-testid="generate-pair-code-btn"
            onClick={() => void handleCreatePairCode()}
          >
            <KeyIcon size={13} /> {pairCodeBusy ? "生成中…" : "生成配对码"}
          </button>
        </div>

        {pairCode && (() => {
          if (pairCode.pairedHostName) {
            return (
              <div
                className={cx("sup-notice-ok")}
                style={{ marginBottom: 12 }}
                data-testid="pair-code-consumed"
              >
                <div className={cx("row between")} style={{ gap: 8 }}>
                  <span>
                    <strong>配对完成：</strong>@{pairCode.pairedHostName} 已接入上线，一次性配对码已失效。
                  </span>
                  <button
                    type="button"
                    className={cx("icon-btn")}
                    aria-label="关闭提示"
                    onClick={() => setPairCode(null)}
                  >
                    <XIcon size={13} />
                  </button>
                </div>
              </div>
            );
          }
          const origin = typeof window !== "undefined" ? window.location.origin : "";
          const devBackend =
            typeof __CHAT_DEV_API_TARGET__ === "string" ? __CHAT_DEV_API_TARGET__.trim() : "";
          const usedDevBackend = Boolean(!pairStatus?.server_url && devBackend && devBackend !== origin);
          const srv = pairStatus?.server_url || devBackend || origin;
          const cli = `chat-host pair --server ${srv} --code ${pairCode.code}`;
          return (
            <div className={cx("sup-notice-ok")} style={{ marginBottom: 12 }} data-testid="pair-code-box">
              <div className={cx("row between")} style={{ gap: 8, flexWrap: "wrap" }}>
                <div>
                  <strong>一次性配对码：</strong>
                  <code className={cx("sup-mono")} style={{ fontSize: 14, fontWeight: 700 }}>
                    {pairCode.code}
                  </code>{" "}
                  <span className={cx("muted")} style={{ fontSize: 12 }}>
                    （{Math.max(1, Math.round(pairCode.expiresIn / 60))} 分钟内有效，配对成功后自动失效）
                  </span>
                </div>
                <div className={cx("row")} style={{ gap: 6 }}>
                  <button
                    type="button"
                    className={cx("btn-ghost sup-mini-btn")}
                    onClick={() => {
                      try {
                        void navigator.clipboard?.writeText(cli);
                      } catch {}
                      setCopiedPairCmd(true);
                      window.setTimeout(() => setCopiedPairCmd(false), 1500);
                    }}
                  >
                    {copiedPairCmd ? "已复制命令" : "复制配对命令"}
                  </button>
                  <button
                    type="button"
                    className={cx("icon-btn")}
                    aria-label="关闭配对码"
                    onClick={() => setPairCode(null)}
                  >
                    <XIcon size={13} />
                  </button>
                </div>
              </div>
              <pre
                className={cx("sup-pre sup-mono")}
                style={{ marginTop: 6, whiteSpace: "pre", overflowX: "auto" }}
              >
                {cli}
              </pre>
              {usedDevBackend && (
                <div className={cx("muted")} style={{ marginTop: 4, fontSize: 11.5 }}>
                  开发模式提示：<code className={cx("sup-mono")}>--server</code> 已自动指向后端地址{" "}
                  <code className={cx("sup-mono")}>{srv}</code>（而非 Vite 代理{" "}
                  <code className={cx("sup-mono")}>{origin}</code>），避免前端重启导致宿主断连。
                </div>
              )}
              <div className={cx("muted")} style={{ marginTop: 6, fontSize: 12 }}>
                无头服务器首次接入前（或另开终端），可运行{" "}
                <code className={cx("sup-mono")}>
                  chat-host init --with-defaults --allow-cwd &lt;项目目录&gt;
                </code>{" "}
                自动探测本机 Agent 并初始化默认子代理身份。
              </div>
            </div>
          );
        })()}

        {s.acpHosts.length === 0 ? (
          <div className={cx("empty-state")} style={{ padding: "24px 16px" }}>
            <CpuIcon size={28} />
            <div className={cx("empty-title")}>还没有已接入的机器节点</div>
            <div className={cx("empty-hint-sm")}>
              {desktop
                ? "点击上方「配对本机」接入本机，或点右上角「生成配对码」通过 chat-host CLI 接入无头服务器。"
                : "点击右上角「生成配对码」通过 chat-host CLI 接入无头服务器，或在桌面端配对宿主并开启机器主管。"}
            </div>
          </div>
        ) : (
          <div style={{ display: "flex", flexDirection: "column", gap: 10 }}>
            {s.acpHosts.map((h) => {
              const open = !collapsedHosts.has(h.id);
              const effectiveRole = hostRoles[h.id];
              const isOwner = hostRoleRank(effectiveRole) >= 3;
              const isLocal = isLocalAcpHost(h.id);
              return (
                <div key={h.id} className={cx("host-group-card")}>
                  <InteractiveRow
                    className={cx("host-group-head")}
                    triggerClassName={cx("host-group-trigger")}
                    ariaExpanded={open}
                    triggerLabel={
                      renamingHostId === h.id
                        ? `${open ? "折叠" : "展开"}主机 @${h.name}`
                        : undefined
                    }
                    onActivate={() => toggleHost(h.id)}
                    actions={
                      <>
                        {renamingHostId === h.id && (
                          <div className={cx("row host-rename-inline")}>
                            <label htmlFor={`${idPrefix}-rn-${h.id}`} className={cx("visually-hidden")}>
                              新主机名
                            </label>
                            <input
                              id={`${idPrefix}-rn-${h.id}`}
                              value={hostNameDraft}
                              onChange={(e) => setHostNameDraft(e.target.value)}
                            />
                            <button
                              type="button"
                              className={cx("btn-accent")}
                              onClick={() => {
                                setErr("");
                                void renameHostLocalFirst(h.id, hostNameDraft.trim())
                                  .then(() => setRenamingHostId(null))
                                  .catch((e) =>
                                    setErr(e instanceof Error ? e.message : "重命名主机失败"),
                                  );
                              }}
                            >
                              保存
                            </button>
                          </div>
                        )}
                        <div className={cx("row host-group-actions")}>
                          {h.supervisor && (
                            <button
                              type="button"
                              className={cx("btn-ghost")}
                              style={{ padding: "4px 8px", fontSize: 12 }}
                              onClick={() => void handleOpenSupervisorDm(h.supervisor!.bot_user_id)}
                            >
                              发消息
                            </button>
                          )}
                          {(isOwner || h.supervisor) && (
                            <button
                              type="button"
                              className={cx("btn-ghost")}
                              style={{ padding: "4px 8px", fontSize: 12 }}
                              onClick={() => setSupHost(h)}
                            >
                              <CpuIcon size={12} /> {h.supervisor ? "主管配置" : "开启主管"}
                            </button>
                          )}
                          <button
                            type="button"
                            className={cx("btn-ghost sup-inline-btn")}
                            style={{ padding: "4px 8px", fontSize: 12 }}
                            onClick={() => setGrantsHost(h)}
                          >
                            <UsersIcon /> 团队授权
                          </button>
                          {isOwner && (
                            <>
                              <button
                                type="button"
                                className={cx("btn-ghost")}
                                style={{ padding: "4px 8px", fontSize: 12 }}
                                onClick={() => {
                                  setHostNameDraft(h.name);
                                  setRenamingHostId(h.id);
                                }}
                              >
                                重命名
                              </button>
                              <button
                                type="button"
                                className={cx("icon-btn")}
                                title="轮换宿主凭据"
                                aria-label="轮换宿主凭据"
                                onClick={() => void handleRotateHostToken(h)}
                              >
                                <KeyIcon size={14} />
                              </button>
                              <button
                                type="button"
                                className={cx("icon-btn")}
                                title="解绑节点"
                                aria-label="解绑节点"
                                onClick={() => void removeHost(h.id, h.name)}
                              >
                                <TrashIcon size={14} />
                              </button>
                            </>
                          )}
                        </div>
                      </>
                    }
                  >
                    {open ? <ChevronDownIcon size={15} /> : <ChevronRightIcon size={15} />}
                    <span
                      className={cx("dot")}
                      style={{ background: h.online ? "var(--ok)" : "var(--text-muted)" }}
                    />
                    {renamingHostId !== h.id && <span>@{h.name}</span>}
                    {isLocal && <span className={cx("acp-chip")}>本机</span>}
                    <span className={cx("acp-chip")}>{h.os}</span>
                    <span className={cx("acp-chip")}>
                      {h.online ? `${h.latency_ms}ms` : "离线"}
                    </span>
                    {effectiveRole && (
                      <span className={cx(`acp-chip sup-role-${effectiveRole}`)}>
                        {hostRoleLabel(effectiveRole)}
                      </span>
                    )}
                    {h.is_team && <span className={cx("acp-chip")}>团队</span>}
                    {h.supervisor && (
                      <span
                        className={cx("acp-chip sup-brief-chip")}
                        title={`机器主管 @${h.supervisor.username}`}
                      >
                        <CpuIcon size={11} /> {h.supervisor.display_name}
                        {h.supervisor.disabled ? "（已停用）" : ""}
                      </span>
                    )}
                  </InteractiveRow>

                  {open && (
                    <div className={cx("host-group-body")}>
                      <div className={cx("muted")} style={{ paddingTop: 8, fontSize: 12.5 }}>
                        {isLocal
                          ? `本机 SQLite 已登记 ${s.localAgents.length} 个 Agent、${s.subagentIdentities.length} 个子代理身份、${s.localProjects.length} 个项目。点击「${h.supervisor ? "主管配置" : "开启主管"}」管理身份、常用项目、定时巡检与审批规则。`
                          : "远端宿主节点的 Agent 命令、子代理身份与输出仅存储在该宿主的本地 SQLite 中；请直接与其机器主管对话或在对应桌面端配置。"}
                      </div>
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        )}
      </section>

      {liveGrantsHost && (
        <LazyErrorBoundary label="团队授权" onDismiss={() => setGrantsHost(null)}>
          <Suspense fallback={<LazyFallback label="正在加载权限配置…" />}>
            <HostGrantsModal
              host={liveGrantsHost}
              onClose={() => setGrantsHost(null)}
            />
          </Suspense>
        </LazyErrorBoundary>
      )}
      {liveSupHost && (
        <LazyErrorBoundary label="主管配置" onDismiss={() => setSupHost(null)}>
          <Suspense fallback={<LazyFallback label="正在加载主管配置…" />}>
            <SupervisorConfigModal
              host={liveSupHost}
              onClose={() => setSupHost(null)}
            />
          </Suspense>
        </LazyErrorBoundary>
      )}
    </div>
  );
}
