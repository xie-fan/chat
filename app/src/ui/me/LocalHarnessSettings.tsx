import { Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  ApiError,
  getServer,
  harnessApi,
  isDesktopShell,
  personalAgentApi,
  session,
} from "../../api";
import { setHarnessPresence } from "../../localMcp";
import {
  applyHarnessEvent,
  personalAgentAccountKeyOf,
  setState,
  useAppSelector,
} from "../../store";
import { bindStyles } from "../../styles/cx";
import type {
  HarnessMachineView,
  HarnessPolicy,
  PersonalAgentHarnessId,
  PersonalAgentHostView,
  PersonalAgentProject,
} from "../../types";
import { refreshHarnessMachines, updateHarnessMachine } from "../../ws";
import { LazyFallback } from "../ChunkErrorBoundary";
import { LazyErrorBoundary, retryableLazy } from "../LazyErrorBoundary";
import { confirmDialog } from "../Modal";
import { CheckIcon, RefreshIcon, TerminalIcon, TrashIcon } from "../icons";
import {
  approvalModeLabel,
  defaultHarnessLabel,
  describeHarnessAccess,
  HARNESS_META,
  HARNESS_ORDER,
  hostRoleBadge,
  LOCAL_DIRECT_TOOLS,
  normalizeHarnessList,
  partitionProjectsForDisplay,
  SEND_POLICY_OPTIONS,
} from "./localHarnessMeta";
import styles from "./LocalHarnessSettings.module.css";

const cx = bindStyles(styles);

// 桌面专属控制面严格挂在 __IS_DESKTOP_TARGET__ 下，确保 Web 构建零残留桌面/Tauri 代码。
const DesktopLocalHarnessControls = __IS_DESKTOP_TARGET__
  ? retryableLazy(() => import("./DesktopLocalHarnessControls"))
  : null;

function ProjectEntryReadonly({ project }: { project: PersonalAgentProject }) {
  return (
    <div className={cx("lh-proj-card")}>
      <div className={cx("lh-proj-head")}>
        <div className={cx("lh-proj-name")}>{project.name}</div>
        <div className={cx("lh-tags")}>
          {project.native_project_id && (
            <span className={cx("lh-pill lh-pill-accent lh-tag-mono")}>
              #{project.native_project_id}
            </span>
          )}
          {project.preferred_harness && (
            <span className={cx("lh-tag")}>
              偏好 {defaultHarnessLabel(project.preferred_harness)}
            </span>
          )}
        </div>
      </div>
      {project.aliases.length > 0 && (
        <div className={cx("lh-muted")}>别名：{project.aliases.join("、")}</div>
      )}
      {project.directories.map((dir) => (
        <div key={dir} className={cx("lh-mono")}>
          {dir}
        </div>
      ))}
    </div>
  );
}

function RemoteHostOverview({
  host,
  isDesktop,
}: {
  host: PersonalAgentHostView;
  isDesktop: boolean;
}) {
  const harnesses = useMemo(() => normalizeHarnessList(host.harnesses), [host.harnesses]);
  const enabledCount = harnesses.filter((h) => h.enabled).length;
  const { confirmedEntries, unconfirmedProjects } = useMemo(
    () => partitionProjectsForDisplay(host.projects),
    [host.projects],
  );
  const rootCount = host.capabilities?.authorized_root_count ?? host.allowed_roots.length;

  return (
    <>
      {host.online && !host.personal_agent_v1 && (
        <div className={cx("lh-banner lh-banner-warn")} role="status">
          <span className={cx("lh-banner-text")}>
            该宿主机运行旧版客户端协议，暂不支持个人 Agent 派发，请升级该电脑上的 Chat 桌面端或 chat-host。
          </span>
        </div>
      )}

      {/* 卡片 1：直接控制权限（远端只读视图） */}
      <section className={cx("lh-card")}>
        <div className={cx("lh-card-head")}>
          <div className={cx("lh-card-head-main")}>
            <h3 className={cx("lh-card-title")}>直接控制权限</h3>
            <p className={cx("lh-card-sub")}>
              {isDesktop
                ? "仅可在对应电脑本地修改开关、目录与 Hook。"
                : "只读视图；开关、目录与 Hook 需在对应电脑的桌面端本地修改。"}
            </p>
          </div>
          <span className={cx(`lh-pill${host.local_tools_enabled ? " lh-pill-ok" : ""}`)}>
            <span className={cx(`lh-dot${host.local_tools_enabled ? " lh-dot-ok" : ""}`)} />
            <span>{host.local_tools_enabled ? "已允许控制" : "未开启控制"}</span>
          </span>
        </div>

        <div className={cx("lh-tools-row")}>
          {LOCAL_DIRECT_TOOLS.map((tool) => (
            <span
              key={tool}
              className={cx(`lh-tool-chip${host.local_tools_enabled ? " lh-tool-chip-on" : ""}`)}
            >
              {host.local_tools_enabled && <CheckIcon size={13} />}
              <span>{tool}</span>
            </span>
          ))}
        </div>

        <div className={cx("lh-foot-row")}>
          <span className={cx("lh-muted")}>
            审批模式：{approvalModeLabel(host.approval_mode)}
          </span>
          <span className={cx("lh-muted lh-num")}>
            已授权目录 {rootCount} 个
          </span>
        </div>

        {host.allowed_roots.length > 0 && (
          <div className={cx("lh-subbox")}>
            <div className={cx("lh-label")}>允许目录</div>
            {host.allowed_roots.map((dir) => (
              <div key={dir} className={cx("lh-mono")}>
                {dir}
              </div>
            ))}
          </div>
        )}
      </section>

      {/* 卡片 2：5 家 Harness 接入（远端只读视图） */}
      <section className={cx("lh-card")}>
        <div className={cx("lh-card-head")}>
          <div className={cx("lh-card-head-main")}>
            <h3 className={cx("lh-card-title")}>Harness 接入</h3>
          </div>
          <span className={cx("lh-pill lh-num")}>
            已启用 {enabledCount} / {HARNESS_ORDER.length}
          </span>
        </div>

        <div className={cx("lh-divider-list")}>
          {HARNESS_ORDER.map((id: PersonalAgentHarnessId) => {
            const h = harnesses.find((x) => x.id === id);
            const sidecar = id === "antigravity" ? host.capabilities?.antigravity_sidecar : null;
            const summary = describeHarnessAccess(id, h, sidecar, null);
            const pillTone =
              summary.statusTone === "ok"
                ? " lh-pill-ok"
                : summary.statusTone === "warn"
                  ? " lh-pill-warn"
                  : summary.statusTone === "err"
                    ? " lh-pill-err"
                    : "";
            return (
              <div key={id} className={cx("lh-row")}>
                <div className={cx("lh-row-main")}>
                  <div className={cx("lh-row-title")}>
                    <span>{HARNESS_META[id].label}</span>
                    <span className={cx(`lh-pill${pillTone}`)}>{summary.statusLabel}</span>
                    {h?.version && <span className={cx("lh-tag lh-tag-mono")}>{h.version}</span>}
                  </div>
                  {summary.chips.length > 0 && (
                    <div className={cx("lh-tags")}>
                      {summary.chips.map((chip) => (
                        <span key={chip} className={cx("lh-tag")}>
                          {chip}
                        </span>
                      ))}
                    </div>
                  )}
                  {summary.unavailableReason && (
                    <div className={cx("lh-muted")}>{summary.unavailableReason}</div>
                  )}
                </div>
              </div>
            );
          })}
        </div>

        <div className={cx("lh-foot-row")}>
          <span className={cx("lh-muted")}>机器默认调度</span>
          <span className={cx("lh-pill lh-pill-accent")}>
            {defaultHarnessLabel(host.default_harness)}
          </span>
        </div>
      </section>

      {/* 卡片 3：已授权项目与目录（远端只读视图） */}
      <section className={cx("lh-card")}>
        <div className={cx("lh-card-head")}>
          <div className={cx("lh-card-head-main")}>
            <h3 className={cx("lh-card-title")}>已授权项目与目录</h3>
          </div>
          <span className={cx("lh-muted lh-num")}>
            {host.projects.filter((p) => p.source === "manual").length} 个项目
          </span>
        </div>

        {confirmedEntries.length === 0 ? (
          <div className={cx("lh-muted")}>该电脑尚未配置已授权项目。</div>
        ) : (
          confirmedEntries.map((entry) =>
            entry.kind === "shared" ? (
              <div key={entry.dirKey} className={cx("lh-shared-group")}>
                <div className={cx("lh-shared-head")}>
                  <span className={cx("lh-mono")}>{entry.dirDisplay}</span>
                  <span className={cx("lh-tag")}>共享目录</span>
                </div>
                <div className={cx("lh-shared-grid")}>
                  {entry.projects.map((p) => (
                    <div key={p.id || `${p.name}-${p.native_project_id ?? ""}`} className={cx("lh-proj-card")}>
                      <div className={cx("lh-proj-head")}>
                        <div className={cx("lh-proj-name")}>{p.name}</div>
                        {p.native_project_id && (
                          <span className={cx("lh-pill lh-pill-accent lh-tag-mono")}>
                            #{p.native_project_id}
                          </span>
                        )}
                      </div>
                      {p.aliases.length > 0 && (
                        <div className={cx("lh-muted")}>别名：{p.aliases.join("、")}</div>
                      )}
                      {p.preferred_harness && (
                        <div className={cx("lh-muted")}>
                          偏好：{defaultHarnessLabel(p.preferred_harness)}
                        </div>
                      )}
                    </div>
                  ))}
                </div>
              </div>
            ) : (
              <ProjectEntryReadonly
                key={entry.project.id || entry.project.name}
                project={entry.project}
              />
            ),
          )
        )}

        {unconfirmedProjects.length > 0 && (
          <div className={cx("lh-muted")}>
            另有 {unconfirmedProjects.length} 个未在该电脑确认的项目记录，未纳入可执行范围。
          </div>
        )}
      </section>
    </>
  );
}

function MachinePolicyRow({
  machine,
  localMachineId,
  boundHostName,
  busy,
  onRun,
}: {
  machine: HarnessMachineView;
  localMachineId: string | null;
  boundHostName: string | null;
  busy: boolean;
  onRun: (action: () => Promise<void>) => void;
}) {
  const [name, setName] = useState(machine.name);
  useEffect(() => setName(machine.name), [machine.name]);
  const isLocalMachine = localMachineId === machine.id;

  const onSaveName = () => {
    const trimmed = name.trim();
    if (!trimmed || trimmed === machine.name) return;
    onRun(() => updateHarnessMachine(machine.id, { name: trimmed }));
  };

  const onChangePolicy = (policy: HarnessPolicy) => {
    onRun(() => updateHarnessMachine(machine.id, { send_policy: policy }));
  };

  const onDelete = () => {
    onRun(async () => {
      const gen = session();
      const ok = await confirmDialog(`将删除「${machine.name}」的绑定、通知和附件。`, {
        title: "删除机器通知身份？",
        danger: true,
        okText: "删除",
      });
      if (!ok || gen !== session()) return;
      await harnessApi.deleteMachine(machine.id);
      if (gen !== session()) return;
      setState((s) => applyHarnessEvent(s, "machine_deleted", { machine_id: machine.id }));
      await refreshHarnessMachines();
    });
  };

  return (
    <div className={cx("lh-machine-row")}>
      <div className={cx("lh-machine-info")}>
        <div className={cx("lh-inline-form")}>
          <input
            aria-label={`机器名称 ${machine.name}`}
            className={cx("lh-input")}
            value={name}
            maxLength={60}
            disabled={busy}
            onChange={(e) => setName(e.target.value)}
          />
          {name.trim() !== machine.name && (
            <button
              type="button"
              className={cx("lh-btn-sm")}
              disabled={busy || !name.trim()}
              onClick={onSaveName}
            >
              保存
            </button>
          )}
        </div>
        <div className={cx("lh-muted lh-num")}>
          {isLocalMachine ? "本机 · " : ""}
          {machine.online ? "在线" : "离线"}
          {machine.is_present ? " · 当前在场" : ""}
          {boundHostName ? ` · 绑定宿主 ${boundHostName}` : ""}
          {` · ${machine.message_count} 条历史通知`}
        </div>
      </div>

      <div className={cx("lh-machine-ctrl")}>
        <select
          aria-label={`${machine.name} 通知策略`}
          className={cx("lh-select")}
          value={machine.send_policy}
          disabled={busy}
          onChange={(e) => onChangePolicy(e.target.value as HarnessPolicy)}
        >
          {SEND_POLICY_OPTIONS.map((opt) => (
            <option key={opt.value} value={opt.value}>
              {opt.label}
            </option>
          ))}
        </select>
        <button
          type="button"
          aria-label={`删除 ${machine.name}`}
          className={cx("lh-btn-sm lh-btn-danger")}
          disabled={busy}
          onClick={onDelete}
        >
          <TrashIcon size={14} />
        </button>
      </div>
    </div>
  );
}

export default function LocalHarnessSettings({
  onOpenHistory,
}: {
  onOpenHistory?: () => void;
}) {
  const desktop = __IS_DESKTOP_TARGET__ && isDesktopShell();
  const me = useAppSelector((s) => s.me);
  const wsReady = useAppSelector((s) => s.wsReady);
  const paRevision = useAppSelector((s) => s.personalAgentRevision);
  const machines = useAppSelector((s) => s.harnessMachines);
  const presentId = useAppSelector((s) => s.harnessPresence.present_token_id);
  const cleanupDays = useAppSelector((s) => s.harnessCleanupDays);
  const localMachineId = useAppSelector((s) =>
    s.localMcp?.account?.user_id === me?.id && s.localMcp?.account?.server_url === getServer()
      ? (s.localMcp.binding?.machine_id ?? null)
      : null,
  );
  const accountKey = personalAgentAccountKeyOf(getServer(), me?.id);

  const [hosts, setHosts] = useState<PersonalAgentHostView[]>([]);
  const [hostsLoaded, setHostsLoaded] = useState(false);
  const [hostsLoading, setHostsLoading] = useState(false);
  const [hostsUnsupported, setHostsUnsupported] = useState(false);
  const [hostsErr, setHostsErr] = useState("");
  const [selectedHostId, setSelectedHostId] = useState<string | null>(null);
  const [localHostId, setLocalHostId] = useState<string | null>(null);
  const [policyBusy, setPolicyBusy] = useState(false);
  const [policyErr, setPolicyErr] = useState("");

  const reqGenRef = useRef(0);
  const mountedRef = useRef(true);
  const prevAccountRef = useRef<string | null>(accountKey);
  const localHostIdRef = useRef<string | null>(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // 账号或服务器切换时清空旧列表，避免串号展示。
  useEffect(() => {
    if (prevAccountRef.current === accountKey) return;
    prevAccountRef.current = accountKey;
    reqGenRef.current++;
    setHosts([]);
    setHostsLoaded(false);
    setHostsUnsupported(false);
    setHostsErr("");
    setSelectedHostId(null);
    localHostIdRef.current = null;
    setLocalHostId(null);
    setPolicyErr("");
  }, [accountKey]);

  const loadHosts = useCallback(
    async (refreshLive = false) => {
      if (!accountKey) return;
      const sess = session();
      const reqId = ++reqGenRef.current;
      setHostsLoading(true);
      setHostsErr("");
      try {
        const list = await personalAgentApi.hosts(refreshLive);
        if (!mountedRef.current || sess !== session() || reqId !== reqGenRef.current) return;
        setHosts(list);
        setHostsLoaded(true);
        setHostsUnsupported(false);
      } catch (e) {
        if (!mountedRef.current || sess !== session() || reqId !== reqGenRef.current) return;
        if (e instanceof ApiError && e.status === 404) {
          setHosts([]);
          setHostsLoaded(true);
          setHostsUnsupported(true);
          return;
        }
        setHostsErr(e instanceof Error ? e.message : "加载已授权电脑失败");
      } finally {
        if (mountedRef.current && reqId === reqGenRef.current) setHostsLoading(false);
      }
    },
    [accountKey],
  );

  useEffect(() => {
    if (!accountKey) return;
    void loadHosts(false);
    void refreshHarnessMachines().catch((e) => {
      if (mountedRef.current) setPolicyErr(e instanceof Error ? e.message : String(e));
    });
  }, [accountKey, paRevision, loadHosts]);

  // 自动选择当前本机宿主或首台在线宿主机：配对刚完成而列表尚未返回时保留 localHostId，
  // 待 hosts 包含 localHostId 后立刻从 "__local__" 升级为真实宿主选中态以渲染顶部协议与角色徽章。
  useEffect(() => {
    if (desktop && localHostId && hosts.some((h) => h.host_id === localHostId)) {
      if (
        !selectedHostId ||
        selectedHostId === "__local__" ||
        !hosts.some((h) => h.host_id === selectedHostId)
      ) {
        setSelectedHostId(localHostId);
      }
      return;
    }
    if (
      selectedHostId &&
      (selectedHostId === "__local__" ||
        (desktop && selectedHostId === localHostId) ||
        hosts.some((h) => h.host_id === selectedHostId))
    ) {
      return;
    }
    if (desktop) {
      setSelectedHostId("__local__");
      return;
    }
    const preferred = hosts.find((h) => h.online) ?? hosts[0] ?? null;
    setSelectedHostId(preferred ? preferred.host_id : null);
  }, [desktop, hosts, localHostId, selectedHostId]);

  const handleLocalHostIdChange = useCallback((hid: string | null) => {
    const prev = localHostIdRef.current;
    if (prev === hid) return;
    localHostIdRef.current = hid;
    setLocalHostId(hid);
    setSelectedHostId((cur) => {
      if (hid && (cur === "__local__" || cur === null || cur === prev)) return hid;
      if (!hid && cur && cur === prev) return "__local__";
      return cur;
    });
  }, []);

  const selectedHost = useMemo(
    () => hosts.find((h) => h.host_id === selectedHostId) ?? null,
    [hosts, selectedHostId],
  );

  const viewingLocalDesktop =
    desktop &&
    (selectedHostId === "__local__" ||
      (Boolean(localHostId) && selectedHostId === localHostId) ||
      (!selectedHost && hosts.length === 0));

  const runPolicyAction = useCallback(
    (action: () => Promise<void>) => {
      if (policyBusy) return;
      setPolicyBusy(true);
      setPolicyErr("");
      void action()
        .catch((e) => {
          if (mountedRef.current) setPolicyErr(e instanceof Error ? e.message : String(e));
        })
        .finally(() => {
          if (mountedRef.current) setPolicyBusy(false);
        });
    },
    [policyBusy],
  );

  const refreshHostsLive = useCallback(() => loadHosts(true), [loadHosts]);

  const handleRefreshAll = () => {
    void refreshHostsLive();
    void refreshHarnessMachines().catch((e) => {
      if (mountedRef.current) setPolicyErr(e instanceof Error ? e.message : String(e));
    });
  };

  const handlePresence = (machineId: string | null) => {
    runPolicyAction(() => setHarnessPresence(machineId));
  };

  const handleRetention = (days: number) => {
    runPolicyAction(async () => {
      const gen = session();
      const res = await harnessApi.updateSettings(days);
      if (gen === session()) setState({ harnessCleanupDays: res.auto_cleanup_days });
    });
  };

  const hostNameById = useMemo(
    () => new Map(hosts.map((h) => [h.host_id, h.name])),
    [hosts],
  );

  const presentMachine = machines.find((m) => m.id === presentId) ?? null;

  return (
    <div className={cx("lh-wrap")} data-testid="local-harness-settings">
      {/* 顶部设备切换与协议状态条 */}
      <header className={cx("lh-top")}>
        <div className={cx("lh-hosts")} role="tablist" aria-label="已授权电脑">
          {desktop && (!localHostId || !hosts.some((h) => h.host_id === localHostId)) && (
            <button
              type="button"
              role="tab"
              aria-selected={viewingLocalDesktop}
              className={cx(`lh-host-pill${viewingLocalDesktop ? " lh-host-pill-on" : ""}`)}
              onClick={() => setSelectedHostId("__local__")}
            >
              <span className={cx("lh-dot")} aria-hidden="true" />
              <span className={cx("lh-host-pill-name")}>当前电脑（本机）</span>
            </button>
          )}
          {hosts.map((h) => {
            const isLocal = Boolean(desktop && localHostId && h.host_id === localHostId);
            const active = selectedHostId === h.host_id;
            return (
              <button
                key={h.host_id}
                type="button"
                role="tab"
                aria-selected={active}
                className={cx(`lh-host-pill${active ? " lh-host-pill-on" : ""}`)}
                onClick={() => setSelectedHostId(h.host_id)}
              >
                <span
                  className={cx(`lh-dot${h.online ? " lh-dot-ok" : ""}`)}
                  aria-hidden="true"
                />
                <span className={cx("lh-host-pill-name")}>
                  {h.name}
                  {isLocal ? "（本机）" : ""} · {h.online ? "在线" : "离线"}
                </span>
              </button>
            );
          })}
          {!desktop && hostsLoaded && hosts.length === 0 && !hostsUnsupported && (
            <span className={cx("lh-muted")}>暂无已授权电脑</span>
          )}
        </div>

        <div className={cx("lh-top-right")}>
          {selectedHost && (
            <span
              className={cx(
                `lh-pill lh-tag-mono${selectedHost.online && selectedHost.personal_agent_v1 ? " lh-pill-ok" : ""}`,
              )}
            >
              <span
                className={cx(
                  `lh-dot${selectedHost.online && selectedHost.personal_agent_v1 ? " lh-dot-ok" : ""}`,
                )}
                aria-hidden="true"
              />
              <span>
                {selectedHost.personal_agent_v1 ? "personal_agent_v1" : "旧版宿主"} ·{" "}
                {hostRoleBadge(selectedHost.my_role)} · v{selectedHost.grants_version}
              </span>
            </span>
          )}
          <button
            type="button"
            className={cx("lh-btn-sm")}
            disabled={hostsLoading}
            onClick={handleRefreshAll}
          >
            <RefreshIcon size={14} />
            <span>{hostsLoading ? "刷新中…" : "刷新"}</span>
          </button>
        </div>
      </header>

      {!wsReady && (
        <div className={cx("lh-banner lh-banner-warn")} role="status">
          <span className={cx("lh-banner-text")}>
            当前与服务器断开连接，在线状态和跨端策略将在重连后自动刷新。
          </span>
        </div>
      )}

      {hostsErr && (
        <div className={cx("lh-banner lh-banner-err")} role="alert">
          <span className={cx("lh-banner-text")}>{hostsErr}</span>
          <button type="button" className={cx("lh-btn-sm")} onClick={handleRefreshAll}>
            重试
          </button>
        </div>
      )}

      {hostsUnsupported && (
        <div className={cx("lh-banner lh-banner-warn")} role="status">
          <span className={cx("lh-banner-text")}>
            当前服务器暂不支持个人 Agent 宿主机列表接口，本机通知与原有机器策略仍可正常使用。
          </span>
        </div>
      )}

      {/* 主体：桌面端当前电脑走完整交互控制面；Web/移动端或远端电脑走只读权限展示 */}
      {viewingLocalDesktop && DesktopLocalHarnessControls ? (
        <LazyErrorBoundary label="本机控制面">
          <Suspense fallback={<LazyFallback label="正在加载本机配置…" />}>
            <DesktopLocalHarnessControls
              serverHost={selectedHost}
              onLocalHostIdChange={handleLocalHostIdChange}
              onRefreshHosts={refreshHostsLive}
            />
          </Suspense>
        </LazyErrorBoundary>
      ) : selectedHost ? (
        <RemoteHostOverview host={selectedHost} isDesktop={desktop} />
      ) : (
        !hostsLoading &&
        !hostsUnsupported && (
          <section className={cx("lh-card")}>
            <div className={cx("lh-card-head")}>
              <div className={cx("lh-card-head-main")}>
                <h3 className={cx("lh-card-title")}>尚未配对个人 Agent 电脑</h3>
                <p className={cx("lh-card-sub")}>
                  在需要执行任务的电脑上打开 Chat 桌面端，进入「我 → 本机与 Harness」配对本机并勾选权限后，此处将实时显示该电脑的状态、Harness 入口与已授权项目。
                </p>
              </div>
            </div>
          </section>
        )
      )}

      {/* 卡片 4：在场与通知策略（跨端复用现有 harnessMachines / presence API） */}
      <section className={cx("lh-card")} data-testid="lh-presence-policy-card">
        <div className={cx("lh-card-head")}>
          <div className={cx("lh-card-head-main")}>
            <h3 className={cx("lh-card-title")}>在场与通知策略</h3>
            <p className={cx("lh-card-sub")}>
              自动模式按当前在场电脑决定是否静默常规回报，审批待办优先提醒。
            </p>
          </div>
          {onOpenHistory && (
            <div className={cx("lh-card-actions")}>
              <button
                type="button"
                className={cx("lh-btn-sm")}
                data-testid="lh-open-legacy-history"
                onClick={onOpenHistory}
              >
                <TerminalIcon size={14} />
                <span>旧机器通知历史</span>
              </button>
            </div>
          )}
        </div>

        {policyErr && (
          <div className={cx("lh-banner lh-banner-err")} role="alert">
            <span className={cx("lh-banner-text")}>{policyErr}</span>
          </div>
        )}

        <div className={cx("lh-subbox")}>
          <div className={cx("lh-label")}>当前所在位置</div>
          <div
            className={cx("lh-presence-bar")}
            data-presence-switcher
            role="group"
            aria-label="当前所在位置"
          >
            {machines.map((m) => (
              <button
                key={m.id}
                type="button"
                disabled={policyBusy}
                aria-pressed={presentId === m.id}
                className={cx(`lh-presence-btn${presentId === m.id ? " lh-presence-btn-on" : ""}`)}
                onClick={() => handlePresence(m.id)}
              >
                {m.name}
              </button>
            ))}
            <button
              type="button"
              disabled={policyBusy}
              aria-pressed={presentId === null}
              className={cx(`lh-presence-btn${presentId === null ? " lh-presence-btn-on" : ""}`)}
              onClick={() => handlePresence(null)}
            >
              外出（全发通知）
            </button>
          </div>
          <div className={cx("lh-muted")}>
            {presentMachine
              ? `当前在「${presentMachine.name}」前 · 该机自动模式下常规回报静默`
              : "当前处于离开状态 · 所有未静音机器均接收通知"}
          </div>
        </div>

        <div className={cx("lh-divider-list")}>
          {machines.length === 0 ? (
            <div className={cx("lh-muted")}>
              暂无已注册的机器通知身份。
            </div>
          ) : (
            machines.map((m) => (
              <MachinePolicyRow
                key={m.id}
                machine={m}
                localMachineId={localMachineId}
                boundHostName={m.host_id ? (hostNameById.get(m.host_id) ?? null) : null}
                busy={policyBusy}
                onRun={runPolicyAction}
              />
            ))
          )}
        </div>

        <div className={cx("lh-foot-row")}>
          <label className={cx("lh-label")} htmlFor="lh-cleanup-days">
            通知与附件保留时间
          </label>
          <select
            id="lh-cleanup-days"
            className={cx("lh-select")}
            style={{ width: "auto" }}
            value={cleanupDays}
            disabled={policyBusy}
            onChange={(e) => handleRetention(Number(e.target.value))}
          >
            {[3, 7, 30, 0].map((n) => (
              <option key={n} value={n}>
                {n ? `${n} 天` : "仅手动清理"}
              </option>
            ))}
          </select>
        </div>
      </section>
    </div>
  );
}
