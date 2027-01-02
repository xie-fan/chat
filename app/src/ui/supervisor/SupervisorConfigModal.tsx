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
  LocalScheduleView,
  SupervisorLocalConfig,
  SupervisorLocalConfigPatch,
  SupervisorTriggerPolicy,
} from "../../types";
import { openConversation, refreshHostGrants } from "../../ws";
import { CpuIcon, PlusIcon, RefreshIcon, TrashIcon, XIcon } from "../icons";
import { confirmDialog } from "../Modal";
import { DIRECT_API_THINKING_LEVEL_OPTIONS } from "./supervisorMeta";
import { LIGHT_DISMISS_PROPS, useLightDismissDialog } from "../useLightDismissDialog";

const cx = bindStyles(styles);

const MIN_SCHEDULE_INTERVAL_SECS = 60;

type TabKey = "general" | "schedules";

export interface SupervisorConfigModalProps {
  host: AcpHost;
  initialTab?: TabKey;
  onClose: () => void;
}

const NATIVE_TOOLS: ReadonlyArray<{
  name: string;
  label: string;
  desc: string;
  localOnly: boolean;
}> = [
  { name: "post_message", label: "发送消息", desc: "向会话发送结构化进度或回复", localOnly: false },
  { name: "schedule_wakeup", label: "定时唤醒", desc: "自主创建定时巡检或延迟提醒", localOnly: false },
  { name: "list_dir", label: "列目录", desc: "读取本机目录结构（受限于根目录边界）", localOnly: true },
  { name: "read_file", label: "读文件", desc: "读取本机文本文件（单次上限 256 KB）", localOnly: true },
  { name: "write_file", label: "写文件", desc: "新建或覆写本机文件", localOnly: true },
  { name: "run_command", label: "执行命令", desc: "在受控超时与进程树限制下运行 Shell 命令", localOnly: true },
];

const DEFAULT_LOCAL_CFG: SupervisorLocalConfig = {
  driver_kind: "builtin_api",
  agent_id: null,
  model: "",
  thinking_level: "",
  profile_md: "",
  allowed_global_mcp_prefixes: [],
  isolate_default_customizations: true,
  warm_ttl_secs: 900,
  warm_max_turns: 20,
  max_parallel_subagents: 1,
  max_blocked_tool_calls: 5,
  approval_timeout_secs: 600,
  api_base_url: "",
  api_key: "",
  allow_local_tools: false,
};

function normalizeLocalConfig(cfg: Partial<SupervisorLocalConfig>): SupervisorLocalConfig {
  return {
    ...DEFAULT_LOCAL_CFG,
    ...cfg,
    driver_kind: "builtin_api",
    model: cfg.model ?? "",
    thinking_level: cfg.thinking_level ?? "",
    profile_md: cfg.profile_md ?? "",
    api_base_url: cfg.api_base_url ?? "",
    api_key: cfg.api_key ?? "",
    has_api_key: cfg.has_api_key ?? Boolean(cfg.api_key?.trim()),
    allow_local_tools: Boolean(cfg.allow_local_tools),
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

function normalizeApiBaseUrl(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return "";
  try {
    const parsed = new URL(trimmed);
    parsed.pathname = parsed.pathname.replace(/\/+$/, "");
    return parsed.toString().replace(/\/+$/, "");
  } catch {
    return trimmed.replace(/\/+$/, "");
  }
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
  const idPrefix = useId().replace(/[^a-zA-Z0-9_-]/g, "");
  const dialogRef = useLightDismissDialog(onClose);

  const isLocal = isLocalAcpHost(host.id);
  const { storeHost, existing } = s;
  const liveHost = storeHost ?? host;
  const { role: effectiveRole } = useAppStore(
    useShallow((st) => resolveEffectiveHostRoleInfo(st, host)),
  );
  const isOwner = !effectiveRole || effectiveRole === "owner";
  const canManageHost = isLocal || (isOwner && liveHost.online);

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
  const [notice, setNotice] = useState("");

  // ---- Server-side fields ----
  const [username, setUsername] = useState(
    () =>
      existing?.username ??
      `sup_${host.name.toLowerCase().replace(/[^a-z0-9_]/g, "").slice(0, 12) || "host"}`,
  );
  const [displayName, setDisplayName] = useState(
    () => existing?.display_name ?? `${host.name} 助手`,
  );
  const [triggerPolicy, setTriggerPolicy] = useState<SupervisorTriggerPolicy>(
    () => existing?.trigger_policy ?? "owner_only",
  );
  const [allowedSenders, setAllowedSenders] = useState<string[]>(
    () => existing?.allowed_sender_ids ?? [],
  );
  const [profileMd, setProfileMd] = useState(() => existing?.profile_md ?? "");
  const [disabled, setDisabled] = useState(() => Boolean(existing?.disabled_at));
  const [billingMode, setBillingMode] = useState<"me" | "team">(
    () => (host.is_team ? "team" : "me"),
  );

  // ---- Local SQLite Direct API config ----
  const [localCfg, setLocalCfg] = useState<SupervisorLocalConfig>(DEFAULT_LOCAL_CFG);
  const [localCfgLoaded, setLocalCfgLoaded] = useState(false);
  const [loadedApiBaseUrl, setLoadedApiBaseUrl] = useState("");
  const [apiKeyDirty, setApiKeyDirty] = useState(false);
  const [showApiKey, setShowApiKey] = useState(false);
  const [apiModels, setApiModels] = useState<string[]>([]);
  const [apiModelsLoading, setApiModelsLoading] = useState(false);
  const [apiModelsError, setApiModelsError] = useState("");
  const [apiModelCustom, setApiModelCustom] = useState(false);

  // ---- Schedules ----
  const [schedules, setSchedules] = useState<LocalScheduleView[]>([]);
  const [schedName, setSchedName] = useState("");
  const [schedKind, setSchedKind] = useState<"interval" | "cron" | "once">("interval");
  const [schedInterval, setSchedInterval] = useState(3600);
  const [schedCron, setSchedCron] = useState("0 9 * * *");
  const [schedPrompt, setSchedPrompt] = useState("");
  const [schedBusy, setSchedBusy] = useState(false);

  const tabRefs = useRef<Array<HTMLButtonElement | null>>([]);

  useEffect(() => {
    if (isOwner) {
      void refreshHostGrants(host.id).catch(() => {});
    }
  }, [host.id, isOwner]);

  const loadLocalData = useCallback(async () => {
    if (!canManageHost) return;
    try {
      const [cfg, scheds] = await Promise.all([
        hostControl.getSupervisorConfig(),
        hostControl.listSchedules().catch(() => []),
      ]);
      const norm = normalizeLocalConfig(cfg);
      setLocalCfg(norm);
      setLoadedApiBaseUrl(normalizeApiBaseUrl(norm.api_base_url ?? ""));
      setApiKeyDirty(false);
      setLocalCfgLoaded(true);
      setSchedules(scheds);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "读取宿主机配置失败");
    }
  }, [canManageHost, hostControl]);

  useEffect(() => {
    void loadLocalData();
  }, [loadLocalData]);

  const fetchApiModels = useCallback(async () => {
    if (!canManageHost || apiModelsLoading) return;
    setApiModelsLoading(true);
    setApiModelsError("");
    try {
      const res = await hostControl.listDirectApiModels(
        isLocal
          ? {
              apiBaseUrl: localCfg.api_base_url?.trim() || undefined,
              apiKey: localCfg.api_key?.trim() || undefined,
            }
          : undefined,
      );
      setApiModels(res.models ?? []);
      if (!localCfg.model && res.default_model) {
        setLocalCfg((prev) => ({ ...prev, model: res.default_model ?? prev.model }));
      }
    } catch (e) {
      setApiModelsError(e instanceof Error ? e.message : "获取模型列表失败");
    } finally {
      setApiModelsLoading(false);
    }
  }, [canManageHost, apiModelsLoading, hostControl, isLocal, localCfg.api_base_url, localCfg.api_key, localCfg.model]);

  const candidateUsers = useMemo(() => {
    const map = new Map<string, { id: string; name: string; username: string }>();
    for (const g of s.hostGrants ?? []) {
      map.set(g.user.id, {
        id: g.user.id,
        name: g.user.display_name,
        username: g.user.username,
      });
    }
    for (const f of s.friends) {
      if (!map.has(f.user.id)) {
        map.set(f.user.id, {
          id: f.user.id,
          name: f.user.display_name,
          username: f.user.username,
        });
      }
    }
    return Array.from(map.values());
  }, [s.hostGrants, s.friends]);

  const onSave = async () => {
    if (busy) return;
    setErr("");
    setNotice("");

    const baseUrl = (localCfg.api_base_url ?? "").trim();
    if (baseUrl && !isValidHttpUrl(baseUrl)) {
      setErr("API Base URL 格式无效，请使用 http:// 或 https:// 开头。");
      return;
    }

    setBusy(true);
    try {
      const driverConfig: Record<string, unknown> = {
        model: localCfg.model.trim(),
        thinking_level: localCfg.thinking_level.trim(),
        ...(localCfg.api_timeout_secs ? { timeout_secs: localCfg.api_timeout_secs } : {}),
        ...(localCfg.api_max_steps ? { max_steps: localCfg.api_max_steps } : {}),
      };

      // 1. Save server-side supervisor account / routing / HOST.md
      let savedSup = existing;
      if (!existing) {
        savedSup = await supervisorsApi.create(host.id, {
          username: username.trim(),
          display_name: displayName.trim() || `${host.name} 助手`,
          driver_kind: "builtin_api",
          driver_config: driverConfig,
          trigger_policy: triggerPolicy,
          profile_md: profileMd,
          billing_mode: billingMode,
        });
      } else {
        savedSup = await supervisorsApi.update(existing.bot_user_id, {
          display_name: displayName.trim() || existing.display_name,
          driver_kind: "builtin_api",
          driver_config: driverConfig,
          trigger_policy: triggerPolicy,
          allowed_sender_ids: allowedSenders,
          profile_md: profileMd,
          expected_profile_version: existing.profile_version,
          disabled,
        });
      }

      if (savedSup) {
        setState((cur) => {
          const exists = cur.supervisors.some((x) => x.bot_user_id === savedSup!.bot_user_id);
          return {
            supervisors: exists
              ? cur.supervisors.map((x) => (x.bot_user_id === savedSup!.bot_user_id ? savedSup! : x))
              : [...cur.supervisors, savedSup!],
          };
        });
      }

      // 2. Save host-local Direct API config & allow_local_tools
      if (canManageHost && localCfgLoaded) {
        const nextLocal: SupervisorLocalConfig = {
          ...localCfg,
          driver_kind: "builtin_api",
          profile_md: profileMd,
          api_base_url: baseUrl,
        };
        if (isLocal) {
          const updated = await hostBridge.setSupervisorConfig(nextLocal);
          const normUpdated = normalizeLocalConfig(updated);
          setLocalCfg(normUpdated);
          setLoadedApiBaseUrl(normalizeApiBaseUrl(normUpdated.api_base_url ?? ""));
          setApiKeyDirty(false);
        } else {
          const patch: SupervisorLocalConfigPatch = {
            driver_kind: "builtin_api",
            model: nextLocal.model,
            thinking_level: nextLocal.thinking_level,
            profile_md: profileMd,
            api_base_url: baseUrl,
            allow_local_tools: Boolean(nextLocal.allow_local_tools),
            api_timeout_secs: nextLocal.api_timeout_secs ?? null,
            api_max_steps: nextLocal.api_max_steps ?? null,
            expected_version: nextLocal.config_version,
          };
          if (nextLocal.api_key && nextLocal.api_key.trim()) {
            patch.api_key = nextLocal.api_key.trim();
          }
          const updated = await hostControl.setSupervisorConfig(patch);
          const normUpdated = normalizeLocalConfig(updated);
          setLocalCfg(normUpdated);
          setLoadedApiBaseUrl(normalizeApiBaseUrl(normUpdated.api_base_url ?? ""));
          setApiKeyDirty(false);
        }
      }

      setNotice("内置 Agent 配置已保存");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "保存配置失败");
    } finally {
      setBusy(false);
    }
  };

  const onDeleteSupervisor = async () => {
    if (!existing) return;
    const ok = await confirmDialog(
      `确定移除宿主机「${host.name}」的内置 Agent（@${existing.username}）？`,
      { title: "移除内置 Agent", okText: "确认移除", danger: true },
    );
    if (!ok) return;
    setBusy(true);
    setErr("");
    try {
      await supervisorsApi.remove(existing.bot_user_id);
      setState((cur) => ({
        supervisors: cur.supervisors.filter((x) => x.bot_user_id !== existing.bot_user_id),
      }));
      onClose();
    } catch (e) {
      setErr(e instanceof Error ? e.message : "移除失败");
    } finally {
      setBusy(false);
    }
  };

  const onAddSchedule = async () => {
    const name = schedName.trim();
    const prompt = schedPrompt.trim();
    const convId = existing?.dm_conversation_id ?? s.activeConv ?? "";
    if (!name || !prompt || !convId || schedBusy) return;
    setSchedBusy(true);
    setErr("");
    try {
      const created = await hostControl.upsertSchedule({
        conversation_id: convId,
        name,
        schedule_kind: schedKind,
        interval_secs:
          schedKind === "interval"
            ? Math.max(MIN_SCHEDULE_INTERVAL_SECS, schedInterval)
            : null,
        cron_expr: schedKind === "cron" ? schedCron.trim() : null,
        prompt,
        enabled: true,
      });
      setSchedules((prev) => [...prev, created]);
      setSchedName("");
      setSchedPrompt("");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "添加定时巡检失败");
    } finally {
      setSchedBusy(false);
    }
  };

  const onDeleteSchedule = async (id: string) => {
    if (schedBusy) return;
    setSchedBusy(true);
    setErr("");
    try {
      await hostControl.deleteSchedule(id);
      setSchedules((prev) => prev.filter((x) => x.id !== id));
    } catch (e) {
      setErr(e instanceof Error ? e.message : "删除定时巡检失败");
    } finally {
      setSchedBusy(false);
    }
  };

  const tabs: Array<{ key: TabKey; label: string }> = [
    { key: "general", label: "基本与模型" },
    { key: "schedules", label: `定时巡检 (${schedules.length})` },
  ];

  const onTabKeyDown = (idx: number, e: React.KeyboardEvent<HTMLButtonElement>) => {
    if (e.key === "ArrowRight" || e.key === "ArrowLeft") {
      e.preventDefault();
      const next = (idx + 1) % tabs.length;
      setTab(tabs[next].key);
      tabRefs.current[next]?.focus();
    }
  };

  return (
    <dialog
      ref={dialogRef}
      className={cx("sup-modal-dialog")}
      aria-labelledby={titleId}
      data-testid="supervisor-config-modal"
      {...LIGHT_DISMISS_PROPS}
    >
      <div className={cx("sup-modal-panel")}>
        <header className={cx("sup-drawer-head")}>
          <div className="row" style={{ gap: 8, alignItems: "center" }}>
            <CpuIcon size={18} />
            <h3 id={titleId} className={cx("sup-drawer-title")}>
              {host.name} · 内置 Agent 配置
            </h3>
          </div>
          <div className="row" style={{ gap: 6 }}>
            {existing && !(existing.dm_conversation_id && existing.dm_conversation_id === s.activeConv) && (
              <button
                type="button"
                onClick={async () => {
                  const res = await supervisorsApi.openDm(existing.bot_user_id);
                  openConversation(res.conversation_id);
                  onClose();
                }}
              >
                打开私聊
              </button>
            )}
            <button type="button" onClick={onClose} aria-label="关闭">
              <XIcon size={16} />
            </button>
          </div>
        </header>

        <div className={cx("sup-top-tabs")} role="tablist" aria-label="内置 Agent 配置分区">
          {tabs.map((t, idx) => (
            <button
              key={t.key}
              ref={(el) => {
                tabRefs.current[idx] = el;
              }}
              id={`${idPrefix}-tab-${t.key}`}
              type="button"
              role="tab"
              tabIndex={tab === t.key ? 0 : -1}
              aria-selected={tab === t.key}
              className={cx(`sup-tab-btn${tab === t.key ? " is-active" : ""}`)}
              onClick={() => setTab(t.key)}
              onKeyDown={(e) => onTabKeyDown(idx, e)}
            >
              {t.label}
            </button>
          ))}
        </div>

        <div className={cx("sup-modal-body")} style={{ display: "flex", flexDirection: "column", gap: 14 }}>
          {err && (
            <div style={{ color: "var(--danger-fg)", fontSize: 13 }} role="alert">
              {err}
            </div>
          )}
          {notice && (
            <div style={{ color: "var(--ok-fg)", fontSize: 13 }} role="status">
              {notice}
            </div>
          )}

          {/* Tab 1: 基本与模型 */}
          <div
            role="tabpanel"
            aria-labelledby={`${idPrefix}-tab-general`}
            hidden={tab !== "general"}
          >
            <div style={{ display: "flex", flexDirection: "column", gap: 14 }}>
              <section className={cx("sup-section")} style={{ display: "flex", flexDirection: "column", gap: 10 }}>
                <div className={cx("sup-label-txt")}>基础身份与触发策略</div>
                <div className={cx("sup-grid-4")}>
                  {!existing && (
                    <label style={{ display: "flex", flexDirection: "column", gap: 4, fontSize: 12 }}>
                      <span>用户名（创建后不可改）</span>
                      <input
                        value={username}
                        onChange={(e) => setUsername(e.target.value)}
                        placeholder="sup_myhost"
                      />
                    </label>
                  )}
                  <label style={{ display: "flex", flexDirection: "column", gap: 4, fontSize: 12 }}>
                    <span>展示名称</span>
                    <input
                      value={displayName}
                      onChange={(e) => setDisplayName(e.target.value)}
                      placeholder="本机助手"
                    />
                  </label>
                  <label style={{ display: "flex", flexDirection: "column", gap: 4, fontSize: 12 }}>
                    <span>触发权限</span>
                    <select
                      value={triggerPolicy}
                      onChange={(e) => setTriggerPolicy(e.target.value as SupervisorTriggerPolicy)}
                    >
                      <option value="owner_only">仅主机 Owner</option>
                      <option value="allowlist">指定白名单</option>
                      <option value="group_any">群内所有成员</option>
                    </select>
                  </label>
                  {!existing && (
                    <label style={{ display: "flex", flexDirection: "column", gap: 4, fontSize: 12 }}>
                      <span>归属模式</span>
                      <select
                        value={billingMode}
                        onChange={(e) => setBillingMode(e.target.value as "me" | "team")}
                      >
                        <option value="me">个人使用</option>
                        <option value="team">团队共享</option>
                      </select>
                    </label>
                  )}
                </div>

                {triggerPolicy === "allowlist" && candidateUsers.length > 0 && (
                  <div className={cx("sup-member-pick-grid")}>
                    {candidateUsers.map((u) => {
                      const checked = allowedSenders.includes(u.id);
                      return (
                        <label key={u.id} className={cx("sup-member-chip")}>
                          <input
                            type="checkbox"
                            checked={checked}
                            onChange={(e) => {
                              setAllowedSenders((prev) =>
                                e.target.checked
                                  ? [...prev, u.id]
                                  : prev.filter((x) => x !== u.id),
                              );
                            }}
                          />
                          <span>
                            {u.name} (@{u.username})
                          </span>
                        </label>
                      );
                    })}
                  </div>
                )}

                {existing && (
                  <label style={{ display: "inline-flex", alignItems: "center", gap: 8, fontSize: 12.5 }}>
                    <input
                      type="checkbox"
                      checked={disabled}
                      onChange={(e) => setDisabled(e.target.checked)}
                    />
                    <span>暂时停用此内置 Agent（停用后不再自动响应消息）</span>
                  </label>
                )}
              </section>

              <section className={cx("sup-section")} style={{ display: "flex", flexDirection: "column", gap: 10 }}>
                <div className="row" style={{ justifyContent: "space-between", alignItems: "center", flexWrap: "wrap", gap: "8px 12px", margin: 0 }}>
                  <span className={cx("sup-label-txt")}>直连模型 API（OpenAI 兼容）</span>
                  {canManageHost && (
                    <button
                      type="button"
                      data-testid="supervisor-fetch-models-btn"
                      style={{ display: "inline-flex", alignItems: "center", gap: 5, whiteSpace: "nowrap", flexShrink: 0 }}
                      disabled={apiModelsLoading}
                      onClick={() => void fetchApiModels()}
                    >
                      <RefreshIcon size={13} />
                      <span>{apiModelsLoading ? "获取中…" : "拉取模型列表"}</span>
                    </button>
                  )}
                </div>
                {!canManageHost ? (
                  <div className="muted" style={{ fontSize: 12.5 }}>
                    宿主机离线或非 Owner，仅可修改上方服务端路由策略。
                  </div>
                ) : (
                  <>
                    <label style={{ display: "flex", flexDirection: "column", gap: 4, fontSize: 12 }}>
                      <span>API Base URL</span>
                      <input
                        data-testid="supervisor-api-base-url"
                        value={localCfg.api_base_url ?? ""}
                        onChange={(e) => {
                          const nextUrl = e.target.value;
                          const urlChangedFromLoaded =
                            normalizeApiBaseUrl(nextUrl) !== loadedApiBaseUrl;
                          setLocalCfg((prev) => ({
                            ...prev,
                            api_base_url: nextUrl,
                            ...(urlChangedFromLoaded && !apiKeyDirty
                              ? { api_key: "", has_api_key: false }
                              : {}),
                          }));
                        }}
                        placeholder="https://api.openai.com/v1 或兼容端点"
                      />
                    </label>
                    <label style={{ display: "flex", flexDirection: "column", gap: 4, fontSize: 12 }}>
                      <span>
                        API Key
                        {!isLocal && localCfg.has_api_key ? "（宿主机已配置，留空保持不变）" : ""}
                      </span>
                      <div className="row" style={{ gap: 6, margin: 0 }}>
                        <input
                          data-testid="supervisor-api-key"
                          type={showApiKey ? "text" : "password"}
                          value={localCfg.api_key ?? ""}
                          onChange={(e) => {
                            const nextKey = e.target.value;
                            setApiKeyDirty(true);
                            setLocalCfg((prev) => ({ ...prev, api_key: nextKey }));
                          }}
                          placeholder={localCfg.has_api_key ? "已保存（输入新值覆盖）" : "sk-..."}
                          style={{ flex: 1 }}
                        />
                        <button type="button" onClick={() => setShowApiKey((v) => !v)}>
                          {showApiKey ? "隐藏" : "显示"}
                        </button>
                      </div>
                    </label>
                    <div className={cx("sup-grid-4")}>
                      <label style={{ display: "flex", flexDirection: "column", gap: 4, fontSize: 12 }}>
                        <span>模型名称</span>
                        {apiModels.length > 0 && !apiModelCustom ? (
                          <select
                            value={localCfg.model}
                            onChange={(e) => {
                              if (e.target.value === "__custom__") {
                                setApiModelCustom(true);
                              } else {
                                setLocalCfg((prev) => ({ ...prev, model: e.target.value }));
                              }
                            }}
                          >
                            <option value="">默认模型</option>
                            {apiModels.map((m) => (
                              <option key={m} value={m}>
                                {m}
                              </option>
                            ))}
                            <option value="__custom__">手动输入…</option>
                          </select>
                        ) : (
                          <input
                            value={localCfg.model}
                            onChange={(e) =>
                              setLocalCfg((prev) => ({ ...prev, model: e.target.value }))
                            }
                            placeholder="gpt-4o / deepseek-chat / claude-sonnet-4"
                          />
                        )}
                      </label>
                      <label style={{ display: "flex", flexDirection: "column", gap: 4, fontSize: 12 }}>
                        <span>推理深度（Thinking）</span>
                        <select
                          value={localCfg.thinking_level}
                          onChange={(e) =>
                            setLocalCfg((prev) => ({ ...prev, thinking_level: e.target.value }))
                          }
                        >
                          <option value="">自动 / 模型默认</option>
                          {DIRECT_API_THINKING_LEVEL_OPTIONS.map((o) => (
                            <option key={o.value} value={o.value}>
                              {o.label}
                            </option>
                          ))}
                        </select>
                      </label>
                      <label style={{ display: "flex", flexDirection: "column", gap: 4, fontSize: 12 }}>
                        <span>单步超时（秒）</span>
                        <input
                          type="number"
                          min={10}
                          max={3600}
                          value={localCfg.api_timeout_secs ?? 120}
                          onChange={(e) =>
                            setLocalCfg((prev) => ({
                              ...prev,
                              api_timeout_secs: Number(e.target.value) || 120,
                            }))
                          }
                        />
                      </label>
                      <label style={{ display: "flex", flexDirection: "column", gap: 4, fontSize: 12 }}>
                        <span>最大工具步数</span>
                        <input
                          type="number"
                          min={1}
                          max={50}
                          value={localCfg.api_max_steps ?? 12}
                          onChange={(e) =>
                            setLocalCfg((prev) => ({
                              ...prev,
                              api_max_steps: Number(e.target.value) || 12,
                            }))
                          }
                        />
                      </label>
                    </div>
                    {apiModelsError && (
                      <div style={{ fontSize: 12, color: "var(--danger-fg)" }}>{apiModelsError}</div>
                    )}
                  </>
                )}
              </section>

              {/* 本机原生工具权限卡片 */}
              <section className={cx("sup-section")} style={{ display: "flex", flexDirection: "column", gap: 10 }}>
                <div className="row" style={{ justifyContent: "space-between", alignItems: "center", flexWrap: "wrap", gap: "8px 12px", margin: 0 }}>
                  <div style={{ flex: "1 1 220px", minWidth: 0 }}>
                    <div className={cx("sup-label-txt")}>内置原生工具（6 项）</div>
                    <div className="muted" style={{ fontSize: 12, marginTop: 2 }}>
                      仅对具备宿主机 Owner / Operator 权限的发送者生效；关闭开关时仅允许对话与定时工具。
                    </div>
                  </div>
                  <label style={{ display: "inline-flex", alignItems: "center", gap: 8, fontSize: 12.5, fontWeight: 600, whiteSpace: "nowrap", flexShrink: 0, cursor: "pointer" }}>
                    <input
                      type="checkbox"
                      data-testid="supervisor-allow-local-tools"
                      checked={Boolean(localCfg.allow_local_tools)}
                      disabled={!canManageHost}
                      onChange={(e) =>
                        setLocalCfg((prev) => ({ ...prev, allow_local_tools: e.target.checked }))
                      }
                    />
                    <span>启用本机原生工具</span>
                  </label>
                </div>

                <div
                  style={{
                    display: "grid",
                    gridTemplateColumns: "repeat(auto-fit, minmax(185px, 1fr))",
                    gap: 8,
                  }}
                >
                  {NATIVE_TOOLS.map((tool) => {
                    const active = !tool.localOnly || Boolean(localCfg.allow_local_tools);
                    return (
                      <div
                        key={tool.name}
                        style={{
                          padding: "8px 10px",
                          borderRadius: 9,
                          border: "1px solid var(--border-color)",
                          background: active ? "var(--bg-panel)" : "var(--bg-subtle)",
                          opacity: active ? 1 : 0.55,
                          display: "flex",
                          flexDirection: "column",
                          gap: 3,
                        }}
                      >
                        <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", gap: 6 }}>
                          <code style={{ fontSize: 12, fontWeight: 600, color: "var(--accent-fg)" }}>
                            {tool.name}
                          </code>
                          <span style={{ fontSize: 10.5, color: active ? "var(--ok-fg)" : "var(--text-muted)" }}>
                            {active ? "已启用" : "已关闭"}
                          </span>
                        </div>
                        <span style={{ fontSize: 11.5, color: "var(--text-muted)" }}>{tool.desc}</span>
                      </div>
                    );
                  })}
                </div>
              </section>

              {/* HOST.md 人设与机器上下文 */}
              <section className={cx("sup-section")} style={{ display: "flex", flexDirection: "column", gap: 6 }}>
                <label style={{ display: "flex", flexDirection: "column", gap: 6, fontSize: 12 }}>
                  <span className={cx("sup-label-txt")}>HOST.md 机器画像与工作偏好</span>
                  <textarea
                    rows={4}
                    value={profileMd}
                    onChange={(e) => setProfileMd(e.target.value)}
                    placeholder="描述这台机器的用途、常用目录路径、安全约定与回复风格…"
                    style={{ width: "100%", fontFamily: "inherit", fontSize: 12.5, padding: 8, borderRadius: 8 }}
                  />
                </label>
              </section>
            </div>
          </div>

          {/* Tab 2: 定时巡检 */}
          <div
            role="tabpanel"
            aria-labelledby={`${idPrefix}-tab-schedules`}
            hidden={tab !== "schedules"}
          >
            <div style={{ display: "flex", flexDirection: "column", gap: 12 }}>
              {!canManageHost ? (
                <div className="muted" style={{ fontSize: 13 }}>
                  宿主机离线或非 Owner，暂无法管理本机定时巡检。
                </div>
              ) : (
                <>
                  <section className={cx("sup-section")} style={{ display: "flex", flexDirection: "column", gap: 8 }}>
                    <div className={cx("sup-label-txt")}>新增定时巡检 / 提醒</div>
                    <div className={cx("sup-inline-add")}>
                      <input
                        value={schedName}
                        onChange={(e) => setSchedName(e.target.value)}
                        placeholder="任务名称（如 每日磁盘巡检）"
                      />
                      <select
                        value={schedKind}
                        onChange={(e) => setSchedKind(e.target.value as "interval" | "cron" | "once")}
                      >
                        <option value="interval">固定间隔（秒）</option>
                        <option value="cron">Cron 表达式</option>
                        <option value="once">单次延迟</option>
                      </select>
                      {schedKind === "cron" ? (
                        <input
                          value={schedCron}
                          onChange={(e) => setSchedCron(e.target.value)}
                          placeholder="0 9 * * *"
                        />
                      ) : (
                        <input
                          type="number"
                          min={MIN_SCHEDULE_INTERVAL_SECS}
                          value={schedInterval}
                          onChange={(e) => setSchedInterval(Number(e.target.value) || 3600)}
                          placeholder="间隔秒数（≥60）"
                        />
                      )}
                    </div>
                    <div className="row" style={{ gap: 8, margin: 0 }}>
                      <input
                        style={{ flex: 1 }}
                        value={schedPrompt}
                        onChange={(e) => setSchedPrompt(e.target.value)}
                        placeholder="到点后要让内置 Agent 执行的指令…"
                      />
                      <button
                        type="button"
                        className="primary"
                        disabled={schedBusy || !schedName.trim() || !schedPrompt.trim()}
                        onClick={() => void onAddSchedule()}
                      >
                        <PlusIcon size={14} />
                        <span>添加</span>
                      </button>
                    </div>
                  </section>

                  {schedules.length === 0 ? (
                    <div className="muted" style={{ fontSize: 13, padding: "8px 0" }}>
                      暂无定时巡检任务。
                    </div>
                  ) : (
                    schedules.map((sc) => (
                      <div key={sc.id} className={cx("sup-section")} style={{ display: "flex", justifyContent: "space-between", gap: 10 }}>
                        <div style={{ minWidth: 0 }}>
                          <div style={{ fontWeight: 600, fontSize: 13 }}>{sc.name}</div>
                          <div className="muted" style={{ fontSize: 12, marginTop: 2 }}>
                            {sc.schedule_kind === "cron"
                              ? `Cron: ${sc.cron_expr}`
                              : sc.schedule_kind === "interval"
                                ? `每 ${sc.interval_secs ?? 60}s`
                                : "单次"}
                            {" · "}已运行 {sc.run_count} 次 · 下次 {new Date(sc.next_run_at).toLocaleString()}
                          </div>
                          <div style={{ fontSize: 12.5, marginTop: 4 }}>{sc.prompt}</div>
                        </div>
                        <button
                          type="button"
                          className="danger"
                          disabled={schedBusy}
                          onClick={() => void onDeleteSchedule(sc.id)}
                          aria-label={`删除定时任务 ${sc.name}`}
                        >
                          <TrashIcon size={14} />
                        </button>
                      </div>
                    ))
                  )}
                </>
              )}
            </div>
          </div>
        </div>

        <footer className={cx("sup-modal-footer")}>
          <div>
            {existing && isOwner && (
              <button
                type="button"
                className="danger"
                disabled={busy}
                onClick={() => void onDeleteSupervisor()}
              >
                移除内置 Agent
              </button>
            )}
          </div>
          <div className="row" style={{ gap: 8, margin: 0 }}>
            <button type="button" onClick={onClose}>
              关闭
            </button>
            {isOwner && (
              <button
                type="button"
                className="primary"
                data-testid="supervisor-config-save-btn"
                disabled={busy}
                onClick={() => void onSave()}
              >
                {busy ? "保存中…" : existing ? "保存配置" : "创建内置 Agent"}
              </button>
            )}
          </div>
        </footer>
      </div>
    </dialog>
  );
}
