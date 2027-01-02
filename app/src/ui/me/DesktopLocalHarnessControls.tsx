import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  bindPersonalAgentMachine,
  getHostPairStatus,
  getLocalPolicy,
  getPersonalAgentLocalSettings,
  pairLocalHost,
  setCloudControlEnabled,
  subscribeLocalHostEvents,
  unbindPersonalAgentMachine,
  unpairLocalHost,
  updatePersonalAgentLocalSettings,
} from "../../acpHost";
import { getServer, harnessApi, normalizeServerUrl, session } from "../../api";
import { localMcpApi } from "../../localMcp";
import {
  getState,
  personalAgentAccountKeyOf,
  useAppSelector,
} from "../../store";
import { accountBinding } from "../../stores/harnessSlice";
import { bindStyles } from "../../styles/cx";
import type {
  AntigravitySidecarStatus,
  HarnessHookStatus,
  HookUpgradeResult,
  HostPairStatus,
  LocalMcpState,
  PersonalAgentApprovalMode,
  PersonalAgentDefaultHarness,
  PersonalAgentHarnessId,
  PersonalAgentHostView,
  PersonalAgentLocalSettingsPatch,
  PersonalAgentLocalSettingsView,
  PersonalAgentProject,
} from "../../types";
import {
  refreshAcpBootstrap,
  refreshHarnessMachines,
  refreshSupervisors,
} from "../../ws";
import { CheckIcon, CopyIcon, PlusIcon, TrashIcon } from "../icons";
import { confirmDialog } from "../Modal";
import DesktopHarnessList from "./DesktopHarnessList";
import DesktopProjectsCard from "./DesktopProjectsCard";
import {
  APPROVAL_MODE_OPTIONS,
  dedupeDirList,
  isFatalHostError,
  LOCAL_DIRECT_TOOLS,
  resolveLocalHostConnection,
} from "./localHarnessMeta";
import styles from "./LocalHarnessSettings.module.css";

const cx = bindStyles(styles);

const MCP_RULES_SNIPPET = [
  "已配置自动通知 Hook 时，普通任务完成由 Hook 通知，避免重复发送 done。没有对应 Hook 的 Harness 可调用一次 chat_notify 发送 done 或 approval。",
  "发送本机附件（file_path）或任务中途需要确认（kind: question）时调用 chat_notify。仅当用户明确要求始终通知时传 force: true。",
  "通知为单向，发送后正常结束。收到 skipped: true 时停止重试，无需等待 Chat 回复。",
].join("\n");

function LocalMcpSnippets({ local }: { local: LocalMcpState }) {
  const [copiedKey, setCopiedKey] = useState<string | null>(null);
  const base = `http://127.0.0.1:${local.port}`;
  const mcpJson = JSON.stringify(
    {
      mcpServers: {
        chat: {
          type: "http",
          url: `${base}/mcp`,
          headers: { Authorization: `Bearer ${local.local_secret}` },
        },
      },
    },
    null,
    2,
  );

  const copyText = async (key: string, text: string) => {
    try {
      await navigator.clipboard?.writeText(text);
      setCopiedKey(key);
      setTimeout(() => setCopiedKey((cur) => (cur === key ? null : cur)), 1800);
    } catch {
      // ignore clipboard errors
    }
  };

  return (
    <div className={cx("lh-divider-list")} style={{ gap: 8 }}>
      <details className={cx("lh-details")}>
        <summary>本机 MCP 配置 JSON（仅本机 127.0.0.1 访问）</summary>
        <div style={{ marginTop: 8 }}>
          <button
            type="button"
            className={cx("lh-btn-sm")}
            onClick={() => void copyText("mcp", mcpJson)}
          >
            {copiedKey === "mcp" ? <CheckIcon size={14} /> : <CopyIcon />}
            <span>{copiedKey === "mcp" ? "已复制" : "复制 JSON"}</span>
          </button>
          <pre className={cx("lh-pre")}>{mcpJson}</pre>
        </div>
      </details>

      <details className={cx("lh-details")}>
        <summary>通用 Rules 模板</summary>
        <div style={{ marginTop: 8 }}>
          <button
            type="button"
            className={cx("lh-btn-sm")}
            onClick={() => void copyText("rules", MCP_RULES_SNIPPET)}
          >
            {copiedKey === "rules" ? <CheckIcon size={14} /> : <CopyIcon />}
            <span>{copiedKey === "rules" ? "已复制" : "复制模板"}</span>
          </button>
          <pre className={cx("lh-pre")}>{MCP_RULES_SNIPPET}</pre>
        </div>
      </details>
    </div>
  );
}

export interface DesktopLocalHarnessControlsProps {
  serverHost: PersonalAgentHostView | null;
  onLocalHostIdChange: (hostId: string | null) => void;
  onRefreshHosts: () => Promise<void>;
}

export default function DesktopLocalHarnessControls({
  serverHost,
  onLocalHostIdChange,
  onRefreshHosts,
}: DesktopLocalHarnessControlsProps) {
  const me = useAppSelector((s) => s.me);
  const localMcp = useAppSelector((s) => s.localMcp);
  const localMcpError = useAppSelector((s) => s.localMcpError);
  const serverUrl = getServer();
  const normServer = normalizeServerUrl(serverUrl) ?? serverUrl;
  const accountKey = personalAgentAccountKeyOf(serverUrl, me?.id);
  const activeBinding = accountBinding(localMcp, serverUrl, me?.id);

  const [pairStatus, setPairStatus] = useState<HostPairStatus | null>(null);
  const [cloudControl, setCloudControl] = useState(true);
  const [settings, setSettings] = useState<PersonalAgentLocalSettingsView | null>(null);
  const [hooks, setHooks] = useState<HarnessHookStatus[] | null>(null);
  const [hooksErr, setHooksErr] = useState("");
  const [sidecar, setSidecar] = useState<AntigravitySidecarStatus | null>(null);
  const [sidecarErr, setSidecarErr] = useState("");
  const [hookUpgrades, setHookUpgrades] = useState<HookUpgradeResult[]>([]);
  const [enableLocalOnFirstHarness, setEnableLocalOnFirstHarness] = useState(true);

  const [hostNameDraft, setHostNameDraft] = useState("");
  const [newRootDraft, setNewRootDraft] = useState("");
  const [portDraft, setPortDraft] = useState("");
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  const [info, setInfo] = useState("");

  const mountedRef = useRef(true);
  const loadGenRef = useRef(0);
  const prevAccountRef = useRef<string | null>(accountKey);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    if (localMcp?.port) setPortDraft(String(localMcp.port));
  }, [localMcp?.port]);

  useEffect(() => {
    setHostNameDraft((cur) => cur || activeBinding?.machine_name || localMcp?.hostname || "");
  }, [activeBinding?.machine_name, localMcp?.hostname]);

  const pairedForAccount = useMemo(() => {
    if (!pairStatus?.paired || !pairStatus.host_id) return false;
    const statusServer = pairStatus.server_url
      ? (normalizeServerUrl(pairStatus.server_url) ?? pairStatus.server_url)
      : null;
    return !statusServer || statusServer === normServer;
  }, [pairStatus, normServer]);

  const currentLocalHostId = pairedForAccount ? (pairStatus?.host_id ?? null) : null;

  useEffect(() => {
    onLocalHostIdChange(currentLocalHostId);
  }, [currentLocalHostId, onLocalHostIdChange]);

  const refreshHooksAndSidecar = useCallback(async () => {
    const sess = session();
    const [hooksRes, sidecarRes] = await Promise.allSettled([
      localMcpApi.listHooks(),
      localMcpApi.antigravitySidecarStatus(),
    ]);
    if (!mountedRef.current || sess !== session()) return;
    if (hooksRes.status === "fulfilled") {
      setHooks(hooksRes.value);
      setHooksErr("");
    } else {
      setHooksErr(
        hooksRes.reason instanceof Error ? hooksRes.reason.message : String(hooksRes.reason),
      );
    }
    if (sidecarRes.status === "fulfilled") {
      setSidecar(sidecarRes.value);
      setSidecarErr("");
    } else {
      setSidecarErr(
        sidecarRes.reason instanceof Error ? sidecarRes.reason.message : String(sidecarRes.reason),
      );
    }
  }, []);

  const loadLocalSettings = useCallback(
    async (rediscover = false) => {
      const sess = session();
      try {
        const res = await getPersonalAgentLocalSettings({ rediscover });
        if (!mountedRef.current || sess !== session()) return;
        setSettings(res);
      } catch (e) {
        if (!mountedRef.current || sess !== session()) return;
        setSettings(null);
        if (rediscover) {
          setErr(e instanceof Error ? e.message : String(e));
        }
      }
    },
    [],
  );

  const loadAllDesktopState = useCallback(
    async (rediscover = false) => {
      if (!accountKey) return;
      const sess = session();
      const gen = ++loadGenRef.current;
      const [polRes, stRes] = await Promise.allSettled([getLocalPolicy(), getHostPairStatus()]);
      if (!mountedRef.current || sess !== session() || gen !== loadGenRef.current) return;
      if (polRes.status === "fulfilled") setCloudControl(polRes.value.cloud_control_enabled);
      let isPairedNow = false;
      if (stRes.status === "fulfilled") {
        setPairStatus(stRes.value);
        const stSrv = stRes.value.server_url
          ? (normalizeServerUrl(stRes.value.server_url) ?? stRes.value.server_url)
          : null;
        isPairedNow = Boolean(
          stRes.value.paired && stRes.value.host_id && (!stSrv || stSrv === normServer),
        );
      }
      if (isPairedNow) {
        await loadLocalSettings(rediscover);
      } else {
        setSettings(null);
      }
      await refreshHooksAndSidecar();
    },
    [accountKey, normServer, loadLocalSettings, refreshHooksAndSidecar],
  );

  // 账号/服务器切换时重置全部本地状态，防止串号。
  useEffect(() => {
    if (prevAccountRef.current !== accountKey) {
      prevAccountRef.current = accountKey;
      loadGenRef.current++;
      setPairStatus(null);
      setSettings(null);
      setHooks(null);
      setSidecar(null);
      setHookUpgrades([]);
      setEnableLocalOnFirstHarness(true);
      setErr("");
      setInfo("");
      setHostNameDraft("");
      setNewRootDraft("");
    }
    if (accountKey) void loadAllDesktopState(false);
  }, [accountKey, loadAllDesktopState]);

  const eventDepsRef = useRef({
    userId: me?.id ?? null,
    localHostId: currentLocalHostId,
    loadLocalSettings,
    onRefreshHosts,
  });
  eventDepsRef.current = {
    userId: me?.id ?? null,
    localHostId: currentLocalHostId,
    loadLocalSettings,
    onRefreshHosts,
  };

  // 实时监听 host:event：同步真实在线状态（解决旧页面配对后停在“离线”的问题）及候选项目刷新。
  useEffect(() => {
    if (!accountKey) return;
    let active = true;
    let unlisten: (() => void) | null = null;
    void subscribeLocalHostEvents((ev) => {
      if (!active || !mountedRef.current) return;
      const deps = eventDepsRef.current;
      if (ev.type === "host_status") {
        void getHostPairStatus()
          .then((fresh) => {
            if (!active || !mountedRef.current) return;
            setPairStatus(fresh);
            if (fresh.paired && fresh.online) {
              void deps.loadLocalSettings(false);
              void deps.onRefreshHosts();
            }
          })
          .catch(() => {});
      } else if (ev.type === "pa_discovered_projects_updated") {
        if (
          ev.account_user_id === deps.userId &&
          (!deps.localHostId || ev.host_id === deps.localHostId)
        ) {
          void deps.loadLocalSettings(false);
        }
      }
    }).then((stop) => {
      if (active) unlisten = stop;
      else stop();
    });
    return () => {
      active = false;
      unlisten?.();
    };
  }, [accountKey]);

  // 配对后若正在建连/重连，做有限次状态核对，避免挂载前错过的 host_status 事件导致假离线。
  useEffect(() => {
    if (
      !pairedForAccount ||
      !cloudControl ||
      pairStatus?.online ||
      isFatalHostError(pairStatus?.last_error)
    ) {
      return;
    }
    let active = true;
    let ticks = 0;
    const timer = setInterval(() => {
      ticks++;
      if (!active || ticks > 6) {
        clearInterval(timer);
        return;
      }
      void getHostPairStatus()
        .then((fresh) => {
          if (!active || !mountedRef.current) return;
          setPairStatus(fresh);
          if (fresh.online) {
            clearInterval(timer);
            void loadLocalSettings(false);
            void onRefreshHosts();
          }
        })
        .catch(() => {});
    }, 1500);
    return () => {
      active = false;
      clearInterval(timer);
    };
  }, [
    pairedForAccount,
    cloudControl,
    pairStatus?.online,
    pairStatus?.last_error,
    loadLocalSettings,
    onRefreshHosts,
  ]);

  const runAction = async (action: () => Promise<void>) => {
    if (busy) return;
    setBusy(true);
    setErr("");
    setInfo("");
    try {
      await action();
    } catch (e) {
      if (mountedRef.current) setErr(e instanceof Error ? e.message : String(e));
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  /**
   * 幂等配对与绑定：
   * 1. 若本机尚未配对当前服务器，则走 acpHost.pairLocalHost；已配对则直接复用。
   * 2. 若当前账号尚无 local_mcp 机器绑定，则创建并保存；已存在则直接复用（重试绝不重复建机器）。
   * 3. 调 host_bind_personal_agent_machine 将 machine_id 绑定到当前 host_id。
   */
  const handlePairAndBind = () =>
    runAction(async () => {
      const sess = session();
      const targetName =
        hostNameDraft.trim() ||
        pairStatus?.host_name ||
        activeBinding?.machine_name ||
        localMcp?.hostname ||
        "本机";

      // Step 1: 宿主配对（已有则复用）
      let status = await getHostPairStatus().catch(() => pairStatus);
      const stSrv = status?.server_url
        ? (normalizeServerUrl(status.server_url) ?? status.server_url)
        : null;
      const alreadyPaired = Boolean(
        status?.paired &&
          status.host_id &&
          (!stSrv || stSrv === normServer) &&
          !isFatalHostError(status?.last_error),
      );
      if (!alreadyPaired) {
        status = await pairLocalHost(targetName);
      }
      if (sess !== session() || !mountedRef.current) return;
      if (status) setPairStatus(status);
      if (!status?.paired || !status.host_id) {
        throw new Error("本机宿主配对未完成，请重试");
      }

      // Step 2: 机器通知身份（已有则复用，禁用则重新启用，绝不重复建机器）
      await localMcpApi.refresh().catch(() => {});
      if (sess !== session() || !mountedRef.current) return;
      let binding = accountBinding(getState().localMcp, getServer(), me?.id);
      if (!binding) {
        await localMcpApi.register(targetName);
        if (sess !== session() || !mountedRef.current) return;
        binding = accountBinding(getState().localMcp, getServer(), me?.id);
      } else if (!binding.enabled) {
        await localMcpApi.options({ enabled: true }, binding.machine_id);
        if (sess !== session() || !mountedRef.current) return;
        binding = accountBinding(getState().localMcp, getServer(), me?.id);
      }
      if (!binding?.machine_id) {
        throw new Error("未能初始化本机通知身份，请检查本机 MCP 状态后重试");
      }

      // Step 3: 绑定 host_id ↔ machine_id
      await bindPersonalAgentMachine(binding.machine_id);
      if (sess !== session() || !mountedRef.current) return;

      await localMcpApi.refresh().catch(() => {});
      const freshPair = await getHostPairStatus().catch(() => status);
      if (sess !== session() || !mountedRef.current) return;
      if (freshPair) setPairStatus(freshPair);

      await Promise.allSettled([
        loadLocalSettings(false),
        refreshHooksAndSidecar(),
        onRefreshHosts(),
        refreshHarnessMachines(),
        refreshAcpBootstrap(),
        refreshSupervisors(),
      ]);
      if (mountedRef.current && sess === session()) {
        setInfo("本机已完成配对并绑定通知身份。");
      }
    });

  const handleUnbindMachine = () =>
    runAction(async () => {
      const sess = session();
      const ok = await confirmDialog(
        "解绑后当前电脑的 Hook 通知将不再关联到此个人 Agent 宿主，已发现的候选项目也会清空，确定继续？",
        { title: "解绑通知身份", okText: "解绑", danger: true },
      );
      if (!ok || sess !== session()) return;
      await unbindPersonalAgentMachine();
      if (sess !== session() || !mountedRef.current) return;
      await Promise.allSettled([
        localMcpApi.refresh(),
        loadLocalSettings(false),
        onRefreshHosts(),
        refreshHarnessMachines(),
      ]);
      if (mountedRef.current && sess === session()) {
        setInfo("已解绑当前电脑的通知身份。");
      }
    });

  const handleUnpairLocal = () =>
    runAction(async () => {
      const sess = session();
      const ok = await confirmDialog(
        "取消本机配对后，当前电脑将断开宿主连接并清除自动发现候选，确定继续？",
        { title: "取消本机配对", okText: "确认取消", danger: true },
      );
      if (!ok || sess !== session()) return;
      const next = await unpairLocalHost();
      if (sess !== session() || !mountedRef.current) return;
      setPairStatus(next);
      setSettings(null);
      setHookUpgrades([]);
      await Promise.allSettled([
        localMcpApi.refresh(),
        onRefreshHosts(),
        refreshAcpBootstrap(),
        refreshHarnessMachines(),
      ]);
      if (mountedRef.current && sess === session()) {
        setInfo("已取消本机宿主配对。");
      }
    });

  const handleToggleCloudControl = (enabled: boolean) =>
    runAction(async () => {
      const pol = await setCloudControlEnabled(enabled);
      if (!mountedRef.current) return;
      setCloudControl(pol.cloud_control_enabled);
      const fresh = await getHostPairStatus().catch(() => null);
      if (mountedRef.current && fresh) setPairStatus(fresh);
      setInfo(enabled ? "已开启云端控制" : "已暂停云端控制，本机宿主已断开长连接");
      void onRefreshHosts();
    });

  const applySettingsPatch = async (
    patch: PersonalAgentLocalSettingsPatch,
    successText?: string,
  ) => {
    const sess = session();
    const updated = await updatePersonalAgentLocalSettings(patch);
    if (!mountedRef.current || sess !== session()) return;
    setSettings(updated);
    if (updated.hook_upgrades && updated.hook_upgrades.length > 0) {
      setHookUpgrades(updated.hook_upgrades);
      if (updated.hook_upgrades.some((u) => u.action === "upgraded" || u.action === "error")) {
        await refreshHooksAndSidecar();
      }
    }
    if (patch.harnesses?.some((h) => h.id === "antigravity")) {
      await refreshHooksAndSidecar();
    }
    if (successText && mountedRef.current && sess === session()) {
      setInfo(successText);
    }
    void onRefreshHosts();
  };

  const handleToggleLocalTools = (enabled: boolean) =>
    runAction(() =>
      applySettingsPatch(
        { local_tools_enabled: enabled },
        enabled ? "已开启本机直接控制工具" : "已关闭本机直接控制工具（不影响已授权 Harness）",
      ),
    );

  const handleChangeApprovalMode = (mode: PersonalAgentApprovalMode) =>
    runAction(() => applySettingsPatch({ approval_mode: mode }, "已更新直接工具审批模式"));

  const handleAddAllowedRoot = () => {
    const dir = newRootDraft.trim();
    if (!dir || !settings) return;
    const nextRoots = dedupeDirList([...settings.allowed_roots, dir]);
    void runAction(async () => {
      await applySettingsPatch({ allowed_roots: nextRoots }, "已添加允许目录");
      if (mountedRef.current) setNewRootDraft("");
    });
  };

  const handleRemoveAllowedRoot = (dir: string) => {
    if (!settings) return;
    const nextRoots = settings.allowed_roots.filter((r) => r !== dir);
    void runAction(() => applySettingsPatch({ allowed_roots: nextRoots }, "已移除允许目录"));
  };

  const handleToggleHarness = (id: PersonalAgentHarnessId, enabled: boolean) => {
    if (!settings) return;
    const hadAnyEnabled = settings.harnesses.some((h) => h.enabled);
    const isFirstEnable = enabled && !hadAnyEnabled && !settings.local_tools_explicitly_set;
    const patch: PersonalAgentLocalSettingsPatch = {
      harnesses: [{ id, enabled }],
      ...(isFirstEnable
        ? { enable_local_tools_on_first_harness: enableLocalOnFirstHarness }
        : {}),
    };
    void runAction(async () => {
      setHookUpgrades([]);
      await applySettingsPatch(patch);
    });
  };

  const handleChangeDefaultHarness = (value: PersonalAgentDefaultHarness) =>
    runAction(() => applySettingsPatch({ default_harness: value }, "已更新机器默认调度策略"));

  const handleSaveProjects = async (nextProjects: PersonalAgentProject[]) => {
    if (busy) return;
    setBusy(true);
    setErr("");
    setInfo("");
    try {
      await applySettingsPatch({ projects: nextProjects }, "已保存本机项目授权");
    } catch (e) {
      if (mountedRef.current) setErr(e instanceof Error ? e.message : String(e));
      throw e;
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const handleRediscover = () =>
    runAction(async () => {
      await loadLocalSettings(true);
      await onRefreshHosts();
    });

  const handleRedetectAll = () =>
    runAction(async () => {
      await loadAllDesktopState(false);
      await onRefreshHosts();
    });

  const handleInstallHook = (target: HarnessHookStatus["id"] | "all") =>
    runAction(async () => {
      const next = await localMcpApi.installHook(target);
      if (!mountedRef.current) return;
      setHooks(next);
      setHooksErr("");
      setHookUpgrades((prev) =>
        target === "all" ? [] : prev.filter((u) => u.harness !== target),
      );
      setInfo(target === "all" ? "已完成全部已检测 Hook 配置" : "Hook 已更新");
    });

  const handleUninstallHook = (target: HarnessHookStatus["id"]) =>
    runAction(async () => {
      const next = await localMcpApi.uninstallHook(target);
      if (!mountedRef.current) return;
      setHooks(next);
      setHooksErr("");
      setInfo("已卸载 Hook");
    });

  const handleInstallSidecar = () =>
    runAction(async () => {
      const next = await localMcpApi.installAntigravitySidecar();
      if (!mountedRef.current) return;
      setSidecar(next);
      setSidecarErr("");
      await loadLocalSettings(false);
      setInfo("Antigravity Sidecar 已安装");
    });

  const handleUninstallSidecar = () =>
    runAction(async () => {
      const next = await localMcpApi.uninstallAntigravitySidecar();
      if (!mountedRef.current) return;
      setSidecar(next);
      setSidecarErr("");
      await loadLocalSettings(false);
      setInfo("已卸载 Antigravity Sidecar");
    });

  const handleToggleMcpEnabled = () =>
    runAction(async () => {
      if (!activeBinding) {
        const name = hostNameDraft.trim() || localMcp?.hostname || "本机";
        await localMcpApi.register(name);
        return;
      }
      const sess = session();
      const nextEnabled = !activeBinding.enabled;
      await localMcpApi.options({ enabled: nextEnabled }, activeBinding.machine_id);
      if (!nextEnabled && sess === session()) {
        await harnessApi.away(activeBinding.machine_id).catch(() => {});
      }
    });

  const handleSaveMcpPort = () =>
    runAction(async () => {
      const p = Number(portDraft);
      if (!Number.isInteger(p) || p < 1 || p > 65535) {
        throw new Error("端口范围为 1 至 65535");
      }
      await localMcpApi.port(p);
      if (mountedRef.current) setInfo(`本机 MCP 已监听 127.0.0.1:${p}`);
    });

  const conn = resolveLocalHostConnection(pairStatus, cloudControl);
  const connPillClass =
    conn.state === "online"
      ? " lh-pill-ok"
      : conn.state === "reconnecting" || conn.state === "paused"
        ? " lh-pill-warn"
        : conn.state === "error"
          ? " lh-pill-err"
          : "";
  const connDotClass =
    conn.state === "online"
      ? " lh-dot-ok"
      : conn.state === "reconnecting" || conn.state === "paused"
        ? " lh-dot-warn"
        : conn.state === "error"
          ? " lh-dot-err"
          : "";

  const isBoundToCurrentHost = Boolean(
    pairedForAccount &&
      currentLocalHostId &&
      ((activeBinding?.host_id && activeBinding.host_id === currentLocalHostId) ||
        (serverHost?.bound_machine_id &&
          activeBinding?.machine_id &&
          serverHost.bound_machine_id === activeBinding.machine_id)),
  );
  const authRootCount =
    settings?.capabilities?.authorized_root_count ??
    (settings ? settings.allowed_roots.length : 0);

  return (
    <>
      {err && (
        <div className={cx("lh-banner lh-banner-err")} role="alert" data-testid="desktop-lh-error">
          <span className={cx("lh-banner-text")}>{err}</span>
        </div>
      )}
      {info && (
        <div className={cx("lh-banner lh-banner-ok")} role="status" data-testid="desktop-lh-info">
          <span className={cx("lh-banner-text")}>{info}</span>
        </div>
      )}
      {localMcpError && (
        <div className={cx("lh-banner lh-banner-err")} role="alert">
          <span className={cx("lh-banner-text")}>本机 MCP 状态异常：{localMcpError}</span>
        </div>
      )}

      {/* 卡片 0：本机宿主配对与通知身份绑定 */}
      <section className={cx("lh-card")} data-testid="desktop-host-pairing-card">
        <div className={cx("lh-card-head")}>
          <div className={cx("lh-card-head-main")}>
            <h3 className={cx("lh-card-title")}>本机宿主连接与绑定</h3>
            <p className={cx("lh-card-sub")}>
              {pairedForAccount
                ? `${pairStatus?.host_name || serverHost?.name || "本机"} · ${
                    isBoundToCurrentHost
                      ? `已绑定通知身份「${activeBinding?.machine_name ?? serverHost?.bound_machine_name ?? "本机"}」`
                      : "尚未绑定机器通知身份"
                  }`
                : "首次使用可直接在此完成本机宿主配对并复用或创建通知身份，无需先进入旧版设置页。"}
            </p>
          </div>
          <span
            className={cx(`lh-pill${connPillClass}`)}
            data-testid="desktop-connection-status"
          >
            <span className={cx(`lh-dot${connDotClass}`)} aria-hidden="true" />
            <span>{conn.label}</span>
          </span>
        </div>

        {conn.detail && (
          <div
            className={cx(`lh-banner${conn.state === "error" ? " lh-banner-err" : " lh-banner-warn"}`)}
            role="status"
          >
            <span className={cx("lh-banner-text")}>{conn.detail}</span>
          </div>
        )}

        {!pairedForAccount && (
          <div className={cx("lh-inline-form")}>
            <input
              aria-label="本机名称"
              className={cx("lh-input")}
              value={hostNameDraft}
              maxLength={60}
              placeholder="为这台电脑命名（例如：办公室台式机）"
              disabled={busy}
              onChange={(e) => setHostNameDraft(e.target.value)}
            />
          </div>
        )}

        <div className={cx("lh-card-actions")}>
          {(!pairedForAccount || !isBoundToCurrentHost || conn.state === "error") && (
            <button
              type="button"
              className="primary"
              data-testid="desktop-pair-bind-btn"
              disabled={busy}
              onClick={() => void handlePairAndBind()}
            >
              {busy
                ? "处理中…"
                : !pairedForAccount
                  ? "配对并接入本机"
                  : conn.state === "error"
                    ? "重新配对并绑定"
                    : "绑定通知身份"}
            </button>
          )}
          {pairedForAccount && isBoundToCurrentHost && (
            <button
              type="button"
              className={cx("lh-btn-sm")}
              data-testid="desktop-unbind-btn"
              disabled={busy}
              onClick={() => void handleUnbindMachine()}
            >
              解绑通知身份
            </button>
          )}
          {pairedForAccount && (
            <button
              type="button"
              className={cx("lh-btn-sm lh-btn-danger")}
              data-testid="desktop-unpair-btn"
              disabled={busy}
              onClick={() => void handleUnpairLocal()}
            >
              取消本机配对
            </button>
          )}
        </div>

        <div className={cx("lh-row")}>
          <div className={cx("lh-row-main")}>
            <div className={cx("lh-row-title")}>允许云端远程控制</div>
            <div className={cx("lh-muted")}>
              独立控制宿主与服务器的长连接；关闭后断开外网派发，不影响本机规则与直接工具开关记录。
            </div>
          </div>
          <input
            type="checkbox"
            role="switch"
            aria-label="允许云端远程控制"
            className={cx("lh-switch")}
            checked={cloudControl}
            disabled={busy}
            onChange={(e) => void handleToggleCloudControl(e.target.checked)}
          />
        </div>
      </section>

      {/* 卡片 1：本机直接控制权限（local_tools_enabled） */}
      {pairedForAccount && settings && (
        <section className={cx("lh-card")} data-testid="desktop-local-tools-card">
          <div className={cx("lh-card-head")}>
            <div className={cx("lh-card-head-main")}>
              <h3 className={cx("lh-card-title")}>允许个人 Agent 控制本机</h3>
              <p className={cx("lh-card-sub")}>
                仅本机保存，独立控制四个直接工具；关闭后不影响已授权的外部 Harness 独立工作。
              </p>
            </div>
            <input
              type="checkbox"
              role="switch"
              aria-label="允许个人 Agent 控制本机"
              className={cx("lh-switch")}
              checked={settings.local_tools_enabled}
              disabled={busy}
              onChange={(e) => void handleToggleLocalTools(e.target.checked)}
            />
          </div>

          <div className={cx("lh-tools-row")}>
            {LOCAL_DIRECT_TOOLS.map((tool) => (
              <span
                key={tool}
                className={cx(
                  `lh-tool-chip${settings.local_tools_enabled ? " lh-tool-chip-on" : ""}`,
                )}
              >
                {settings.local_tools_enabled && <CheckIcon size={13} />}
                <span>{tool}</span>
              </span>
            ))}
          </div>

          <div className={cx("lh-field")}>
            <label className={cx("lh-label")} htmlFor="lh-approval-mode">
              直接工具审批模式
            </label>
            <select
              id="lh-approval-mode"
              className={cx("lh-select")}
              value={settings.approval_mode}
              disabled={busy}
              onChange={(e) =>
                void handleChangeApprovalMode(e.target.value as PersonalAgentApprovalMode)
              }
            >
              {APPROVAL_MODE_OPTIONS.map((opt) => (
                <option key={opt.value} value={opt.value}>
                  {opt.label}
                </option>
              ))}
            </select>
            <span className={cx("lh-muted")}>
              {APPROVAL_MODE_OPTIONS.find((x) => x.value === settings.approval_mode)?.desc}
            </span>
          </div>

          <div className={cx("lh-subbox")}>
            <div className={cx("lh-proj-head")}>
              <span className={cx("lh-label")}>允许目录（直接工具工作边界）</span>
              <span className={cx("lh-muted lh-num")}>
                有效已授权目录 {authRootCount} 个（含已确认项目目录）
              </span>
            </div>

            {settings.local_tools_enabled && authRootCount === 0 && (
              <div className={cx("lh-banner lh-banner-warn")} role="status">
                <span className={cx("lh-banner-text")}>
                  尚未添加有效允许目录或确认项目目录，直接工具调用将被拒绝。
                </span>
              </div>
            )}

            <div className={cx("lh-inline-form")}>
              <input
                aria-label="添加允许目录"
                className={cx("lh-input")}
                value={newRootDraft}
                placeholder="输入本机目录路径，例如 D:\workspace"
                disabled={busy}
                onChange={(e) => setNewRootDraft(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") handleAddAllowedRoot();
                }}
              />
              <button
                type="button"
                className={cx("lh-btn-sm")}
                disabled={busy || !newRootDraft.trim()}
                onClick={handleAddAllowedRoot}
              >
                <PlusIcon size={14} />
                <span>添加目录</span>
              </button>
            </div>

            {settings.allowed_roots.length === 0 ? (
              <div className={cx("lh-muted")}>暂未单独添加允许目录。</div>
            ) : (
              settings.allowed_roots.map((dir) => (
                <div key={dir} className={cx("lh-proj-head")}>
                  <span className={cx("lh-mono")}>{dir}</span>
                  <button
                    type="button"
                    className={cx("lh-btn-sm lh-btn-danger")}
                    aria-label={`移除目录 ${dir}`}
                    disabled={busy}
                    onClick={() => handleRemoveAllowedRoot(dir)}
                  >
                    <TrashIcon size={13} />
                  </button>
                </div>
              ))
            )}
          </div>
        </section>
      )}

      {/* 卡片 2：5 家 Harness 独立接入、Hook 与 Antigravity Sidecar */}
      <DesktopHarnessList
        paired={pairedForAccount}
        settings={settings}
        hooks={hooks}
        hooksError={hooksErr}
        sidecar={sidecar}
        sidecarError={sidecarErr}
        hookUpgrades={hookUpgrades}
        enableLocalOnFirstHarness={enableLocalOnFirstHarness}
        onChangeEnableLocalOnFirstHarness={setEnableLocalOnFirstHarness}
        busy={busy}
        onToggleHarness={handleToggleHarness}
        onChangeDefaultHarness={handleChangeDefaultHarness}
        onRedetectAll={() => void handleRedetectAll()}
        onInstallHook={handleInstallHook}
        onUninstallHook={handleUninstallHook}
        onInstallSidecar={handleInstallSidecar}
        onUninstallSidecar={handleUninstallSidecar}
      />

      {/* 卡片 3：本机项目与目录（已授权 + 自动发现候选） */}
      {pairedForAccount && settings && (
        <DesktopProjectsCard
          projects={settings.projects}
          discoveredProjects={settings.discovered_projects ?? []}
          discoveryActive={Boolean(settings.discovery_active)}
          rediscoveredAt={settings.rediscovered_at}
          busy={busy}
          onSaveProjects={handleSaveProjects}
          onRediscover={() => void handleRediscover()}
        />
      )}

      {/* 卡片 3.5：本机 MCP 回环服务与自动在场设置（复用 localMcpApi） */}
      {localMcp && (
        <section className={cx("lh-card")} data-testid="desktop-local-mcp-card">
          <div className={cx("lh-card-head")}>
            <div className={cx("lh-card-head-main")}>
              <h3 className={cx("lh-card-title")}>本机 MCP 服务与自动在场</h3>
              <p className={cx("lh-card-sub")}>
                {localMcp.error
                  ? `监听失败：${localMcp.error}`
                  : activeBinding?.enabled && localMcp.running
                    ? `运行中 · 127.0.0.1:${localMcp.port}`
                    : "未启用本机回环接收"}
                {localMcp.is_remote_session ? " · 检测到远程桌面会话" : ""}
              </p>
            </div>
            <input
              type="checkbox"
              role="switch"
              aria-label="启用本机 MCP"
              className={cx("lh-switch")}
              checked={Boolean(activeBinding?.enabled)}
              disabled={busy}
              onChange={() => void handleToggleMcpEnabled()}
            />
          </div>

          <div className={cx("lh-inline-form")}>
            <label className={cx("lh-label")} htmlFor="lh-mcp-port">
              监听端口
            </label>
            <input
              id="lh-mcp-port"
              type="number"
              min={1}
              max={65535}
              className={cx("lh-input")}
              style={{ maxWidth: 130 }}
              value={portDraft}
              disabled={busy}
              onChange={(e) => setPortDraft(e.target.value)}
            />
            <button
              type="button"
              className={cx("lh-btn-sm")}
              disabled={busy || (localMcp.running && Number(portDraft) === localMcp.port)}
              onClick={() => void handleSaveMcpPort()}
            >
              {localMcp.error && Number(portDraft) === localMcp.port ? "重试监听" : "应用端口"}
            </button>
          </div>

          <div className={cx("lh-divider-list")}>
            <div className={cx("lh-row")}>
              <div className={cx("lh-row-main")}>
                <div className={cx("lh-row-title")}>锁屏、睡眠或退出时自动离开</div>
              </div>
              <input
                type="checkbox"
                role="switch"
                aria-label="锁屏、睡眠或退出时自动离开"
                className={cx("lh-switch")}
                checked={activeBinding?.auto_away_on_lock ?? true}
                disabled={busy || !activeBinding}
                onChange={(e) =>
                  void runAction(() =>
                    localMcpApi.options({ auto_away_on_lock: e.target.checked }),
                  )
                }
              />
            </div>

            <div className={cx("lh-row")}>
              <div className={cx("lh-row-main")}>
                <div className={cx("lh-row-title")}>从托盘打开或切回 Chat 并操作时自动在场</div>
              </div>
              <input
                type="checkbox"
                role="switch"
                aria-label="从托盘打开或切回 Chat 并操作时自动在场"
                className={cx("lh-switch")}
                checked={activeBinding?.auto_present_on_focus ?? true}
                disabled={busy || !activeBinding}
                onChange={(e) =>
                  void runAction(() =>
                    localMcpApi.options({ auto_present_on_focus: e.target.checked }),
                  )
                }
              />
            </div>
          </div>

          {activeBinding?.enabled && localMcp.running && <LocalMcpSnippets local={localMcp} />}
        </section>
      )}
    </>
  );
}
