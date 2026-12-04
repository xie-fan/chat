import { useCallback, useEffect, useMemo, useState } from "react";
import { ApiError, auth, supervisors } from "../../api";
import { applyAcpEvent, convTitle, setState, useApp } from "../../store";
import type {
  AcpHost,
  MemoryProposalView,
  SupervisorDriverKind,
  SupervisorScheduleView,
  SupervisorTriggerPolicy,
  SupervisorView,
  UserPublic,
} from "../../types";
import { confirmDialog } from "../Modal";
import { CheckIcon, PlusIcon, RefreshIcon, SearchIcon, TrashIcon, XIcon } from "../icons";
import {
  driverKindLabel,
  hostRoleRank,
  triggerPolicyLabel,
} from "./supervisorMeta";

type ConfigTab = "basic" | "policy" | "profile" | "schedules";

function suggestUsername(hostName: string): string {
  const cleaned = hostName
    .toLowerCase()
    .replace(/[^a-z0-9_]+/g, "_")
    .replace(/^_+|_+$/g, "")
    .slice(0, 18);
  return cleaned ? `sup_${cleaned}` : "sup_host";
}

export default function SupervisorConfigModal({
  host,
  onClose,
  onOpenDm,
}: {
  host: AcpHost;
  onClose: () => void;
  onOpenDm?: (convId: string) => void;
}) {
  const s = useApp();
  const isOwner = hostRoleRank(host.my_role) >= 3;
  const isLocalOnly = host.ip === "Local-Only";
  const hostAgents = useMemo(
    () => s.acpAgents.filter((a) => a.host_id === host.id),
    [s.acpAgents, host.id],
  );
  const cachedSup = useMemo(
    () =>
      host.supervisor
        ? s.supervisors.find((x) => x.bot_user_id === host.supervisor!.bot_user_id) ?? null
        : null,
    [s.supervisors, host.supervisor],
  );

  const [tab, setTab] = useState<ConfigTab>("basic");
  const [sup, setSup] = useState<SupervisorView | null>(cachedSup);
  const [loading, setLoading] = useState(Boolean(host.supervisor));
  const [saving, setSaving] = useState(false);
  const [err, setErr] = useState("");
  const [notice, setNotice] = useState("");

  // Basic & Driver
  const [username, setUsername] = useState(() => suggestUsername(host.name));
  const [displayName, setDisplayName] = useState(() => `${host.name} 主管`);
  const [billingMode, setBillingMode] = useState<"me" | "team">("me");
  const [driverKind, setDriverKind] = useState<SupervisorDriverKind>("acp_cli");
  const [driverAgentId, setDriverAgentId] = useState<string>(hostAgents[0]?.id ?? "");
  const [apiBaseUrl, setApiBaseUrl] = useState("https://api.openai.com/v1");
  const [apiModel, setApiModel] = useState("gpt-4o-mini");
  const [apiKeyDraft, setApiKeyDraft] = useState("");
  const [hasStoredApiKey, setHasStoredApiKey] = useState(false);
  const [httpEndpoint, setHttpEndpoint] = useState("");
  const [httpTokenDraft, setHttpTokenDraft] = useState("");
  const [hasStoredHttpToken, setHasStoredHttpToken] = useState(false);
  const [httpTimeoutSecs, setHttpTimeoutSecs] = useState(120);
  const [maxParallel, setMaxParallel] = useState(2);
  const [maxHopDepth, setMaxHopDepth] = useState(3);
  const [disabled, setDisabled] = useState(false);

  // Policy & Notify
  const [triggerPolicy, setTriggerPolicy] =
    useState<SupervisorTriggerPolicy>("owner_only");
  const [allowedIds, setAllowedIds] = useState<string[]>([]);
  const [allowedUsers, setAllowedUsers] = useState<Record<string, UserPublic>>({});
  const [allowQuery, setAllowQuery] = useState("");
  const [allowResults, setAllowResults] = useState<UserPublic[] | null>(null);
  const [notifyConvIds, setNotifyConvIds] = useState<string[]>([]);

  // L0 HOST.md & Memory proposals
  const [profileMd, setProfileMd] = useState("");
  const [profileVersion, setProfileVersion] = useState(0);
  const [proposals, setProposals] = useState<MemoryProposalView[]>([]);
  const [loadingProposals, setLoadingProposals] = useState(false);

  // Schedules
  const [schedules, setSchedules] = useState<SupervisorScheduleView[]>([]);
  const [loadingSchedules, setLoadingSchedules] = useState(false);
  const [schedName, setSchedName] = useState("");
  const [schedKind, setSchedKind] = useState<"interval" | "cron" | "once">("interval");
  const [schedInterval, setSchedInterval] = useState(3600);
  const [schedCron, setSchedCron] = useState("0 9 * * 1-5");
  const [schedRunAt, setSchedRunAt] = useState("");
  const [schedConvId, setSchedConvId] = useState("");
  const [schedPrompt, setSchedPrompt] = useState("");
  const [schedMaxRuns, setSchedMaxRuns] = useState("");

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        onClose();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  const hydrateFromView = useCallback(
    (v: SupervisorView) => {
      setSup(v);
      setUsername(v.username);
      setDisplayName(v.display_name);
      setDriverKind(v.driver_kind);
      setDriverAgentId(v.driver_agent_id ?? hostAgents[0]?.id ?? "");
      const cfg = v.driver_config ?? {};
      setApiBaseUrl(String(cfg.base_url ?? "https://api.openai.com/v1"));
      setApiModel(String(cfg.model ?? "gpt-4o-mini"));
      setHasStoredApiKey(Boolean(cfg.api_key || cfg.has_api_key));
      setApiKeyDraft("");
      setHttpEndpoint(String(cfg.endpoint_url ?? ""));
      setHasStoredHttpToken(Boolean(cfg.auth_token || cfg.has_auth_token));
      setHttpTokenDraft("");
      setHttpTimeoutSecs(
        typeof cfg.timeout_secs === "number" && cfg.timeout_secs > 0
          ? cfg.timeout_secs
          : 120,
      );
      setMaxParallel(v.max_parallel_workers);
      setMaxHopDepth(v.max_hop_depth);
      setDisabled(Boolean(v.disabled_at));
      setTriggerPolicy(v.trigger_policy);
      setAllowedIds(v.allowed_sender_ids ?? []);
      setNotifyConvIds(v.notify_conv_ids ?? []);
      setProfileMd(v.profile_md ?? "");
      setProfileVersion(v.profile_version ?? 1);
      setSchedConvId(
        (prev) => prev || v.dm_conversation_id || v.notify_conv_ids?.[0] || "",
      );
    },
    [hostAgents],
  );

  const loadSupervisor = useCallback(async () => {
    const botId = sup?.bot_user_id ?? host.supervisor?.bot_user_id;
    if (!botId) {
      setLoading(false);
      return;
    }
    setLoading(true);
    setErr("");
    try {
      const fresh = await supervisors.get(botId);
      setState((cur) => applyAcpEvent(cur, "supervisor_upserted", { supervisor: fresh }));
      hydrateFromView(fresh);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "加载主管配置失败");
    } finally {
      setLoading(false);
    }
  }, [sup?.bot_user_id, host.supervisor?.bot_user_id, hydrateFromView]);

  useEffect(() => {
    if (host.supervisor?.bot_user_id) {
      void loadSupervisor();
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [host.supervisor?.bot_user_id]);

  const loadProposals = useCallback(async () => {
    if (!sup) return;
    setLoadingProposals(true);
    try {
      const list = await supervisors.listMemoryProposals(sup.bot_user_id);
      setProposals(list);
    } catch {
      // 忽略老服务端未实现
    } finally {
      setLoadingProposals(false);
    }
  }, [sup]);

  const loadSchedules = useCallback(async () => {
    if (!sup) return;
    setLoadingSchedules(true);
    try {
      const list = await supervisors.listSchedules(sup.bot_user_id);
      setSchedules(list);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "加载定时巡检失败");
    } finally {
      setLoadingSchedules(false);
    }
  }, [sup]);

  useEffect(() => {
    if (tab === "profile" && sup) void loadProposals();
    if (tab === "schedules" && sup) void loadSchedules();
  }, [tab, sup, loadProposals, loadSchedules]);

  useEffect(() => {
    if (!sup) return;
    const onEvt = (ev: Event) => {
      const botId = (ev as CustomEvent).detail;
      if (!botId || botId === sup.bot_user_id) void loadSchedules();
    };
    window.addEventListener("chat:supervisor-schedules", onEvt);
    return () => window.removeEventListener("chat:supervisor-schedules", onEvt);
  }, [sup, loadSchedules]);

  const notifiableConvs = useMemo(
    () => s.conversations.filter((c) => c.kind !== "self"),
    [s.conversations],
  );

  const buildDriverConfig = (): Record<string, unknown> => {
    if (driverKind === "builtin_api") {
      const cfg: Record<string, unknown> = {
        base_url: apiBaseUrl.trim(),
        model: apiModel.trim(),
      };
      if (apiKeyDraft.trim()) cfg.api_key = apiKeyDraft.trim();
      return cfg;
    }
    if (driverKind === "custom_http") {
      const cfg: Record<string, unknown> = {
        endpoint_url: httpEndpoint.trim(),
        timeout_secs: Math.max(10, Math.min(600, Number(httpTimeoutSecs) || 120)),
      };
      if (httpTokenDraft.trim()) cfg.auth_token = httpTokenDraft.trim();
      return cfg;
    }
    return {};
  };

  const handleCreate = async () => {
    if (!username.trim()) {
      setErr("请输入主管用户名");
      return;
    }
    if (driverKind === "acp_cli" && !driverAgentId) {
      setErr("请先在该主机上添加一个 ACP Agent 作为主管驱动");
      return;
    }
    setSaving(true);
    setErr("");
    setNotice("");
    try {
      const created = await supervisors.create(host.id, {
        username: username.trim(),
        display_name: displayName.trim() || undefined,
        driver_kind: driverKind,
        driver_agent_id: driverKind === "acp_cli" ? driverAgentId || null : null,
        driver_config: buildDriverConfig(),
        trigger_policy: triggerPolicy,
        profile_md: profileMd.trim() || undefined,
        billing_mode: billingMode,
      });
      setState((cur) => applyAcpEvent(cur, "supervisor_upserted", { supervisor: created }));
      hydrateFromView(created);
      setNotice("机器主管已创建");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "创建主管失败");
    } finally {
      setSaving(false);
    }
  };

  const handleSaveBasic = async () => {
    if (!sup) return;
    setSaving(true);
    setErr("");
    setNotice("");
    try {
      const updated = await supervisors.update(sup.bot_user_id, {
        display_name: displayName.trim() || sup.display_name,
        driver_kind: driverKind,
        driver_agent_id: driverKind === "acp_cli" ? driverAgentId || null : null,
        driver_config: buildDriverConfig(),
        max_parallel_workers: Math.max(1, Math.min(8, Number(maxParallel) || 2)),
        max_hop_depth: Math.max(1, Math.min(8, Number(maxHopDepth) || 3)),
        disabled,
      });
      setState((cur) => applyAcpEvent(cur, "supervisor_upserted", { supervisor: updated }));
      hydrateFromView(updated);
      setNotice("基本配置已保存");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "保存失败");
    } finally {
      setSaving(false);
    }
  };

  const handleSavePolicy = async () => {
    if (!sup) return;
    setSaving(true);
    setErr("");
    setNotice("");
    try {
      const updated = await supervisors.update(sup.bot_user_id, {
        trigger_policy: triggerPolicy,
        allowed_sender_ids: allowedIds,
        notify_conv_ids: notifyConvIds,
      });
      setState((cur) => applyAcpEvent(cur, "supervisor_upserted", { supervisor: updated }));
      hydrateFromView(updated);
      setNotice("权限与通知配置已保存");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "保存失败");
    } finally {
      setSaving(false);
    }
  };

  const handleSaveProfile = async () => {
    if (!sup) return;
    setSaving(true);
    setErr("");
    setNotice("");
    try {
      const updated = await supervisors.update(sup.bot_user_id, {
        profile_md: profileMd,
        expected_profile_version: profileVersion,
      });
      setState((cur) => applyAcpEvent(cur, "supervisor_upserted", { supervisor: updated }));
      hydrateFromView(updated);
      setNotice(`机器档案已保存（v${updated.profile_version}）`);
    } catch (e) {
      if (e instanceof ApiError && e.status === 409) {
        setErr("档案版本冲突：他人刚更新了 HOST.md，请点击刷新后合并。");
      } else {
        setErr(e instanceof Error ? e.message : "保存档案失败");
      }
    } finally {
      setSaving(false);
    }
  };

  const handleDelete = async () => {
    if (!sup) return;
    if (
      !(await confirmDialog(
        `确定删除机器主管「${sup.display_name} (@${sup.username})」？关联的定时巡检也会停止。`,
        { danger: true, okText: "删除主管" },
      ))
    ) {
      return;
    }
    setSaving(true);
    setErr("");
    try {
      await supervisors.remove(sup.bot_user_id);
      setState((cur) =>
        applyAcpEvent(cur, "supervisor_deleted", {
          bot_user_id: sup.bot_user_id,
          host_id: host.id,
        }),
      );
      onClose();
    } catch (e) {
      setErr(e instanceof Error ? e.message : "删除失败");
    } finally {
      setSaving(false);
    }
  };

  const handleOpenDm = async () => {
    if (!sup) return;
    setErr("");
    try {
      const { conversation_id } = await supervisors.openDm(sup.bot_user_id);
      onOpenDm?.(conversation_id);
      onClose();
    } catch (e) {
      setErr(e instanceof Error ? e.message : "打开私聊失败");
    }
  };

  const searchAllowed = async () => {
    if (!allowQuery.trim()) return;
    try {
      const rows = await auth.searchUser(allowQuery.trim());
      setAllowResults(
        rows.filter(
          (u) =>
            !u.is_bot &&
            u.account_kind !== "supervisor" &&
            !allowedIds.includes(u.id),
        ),
      );
    } catch (e) {
      setErr(e instanceof Error ? e.message : "搜索失败");
    }
  };

  const decideProposal = async (eventId: string, approve: boolean) => {
    if (!sup) return;
    setErr("");
    try {
      const updated = await supervisors.decideMemoryProposal(
        sup.bot_user_id,
        eventId,
        approve,
      );
      setState((cur) => applyAcpEvent(cur, "supervisor_upserted", { supervisor: updated }));
      hydrateFromView(updated);
      setProposals((prev) =>
        prev.map((p) =>
          p.event_id === eventId
            ? { ...p, status: approve ? "approved" : "rejected" }
            : p,
        ),
      );
      setNotice(approve ? "已批准并追加至 HOST.md" : "已拒绝该记忆建议");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "操作失败");
    }
  };

  const handleCreateSchedule = async () => {
    if (!sup) return;
    const convId = schedConvId || sup.dm_conversation_id || notifiableConvs[0]?.id;
    if (!schedName.trim() || !schedPrompt.trim() || !convId) {
      setErr("请填写巡检名称、目标会话与提示词");
      return;
    }
    if (schedKind === "interval" && Number(schedInterval) < 60) {
      setErr("周期巡检间隔不能小于 60 秒");
      return;
    }
    setSaving(true);
    setErr("");
    setNotice("");
    try {
      const created = await supervisors.createSchedule(sup.bot_user_id, {
        conversation_id: convId,
        name: schedName.trim(),
        schedule_kind: schedKind,
        ...(schedKind === "interval" ? { interval_secs: Number(schedInterval) } : {}),
        ...(schedKind === "cron" ? { cron_expr: schedCron.trim() } : {}),
        ...(schedKind === "once" && schedRunAt
          ? { run_at: new Date(schedRunAt).toISOString() }
          : {}),
        prompt: schedPrompt.trim(),
        ...(schedMaxRuns.trim() ? { max_runs: Number(schedMaxRuns) } : {}),
      });
      setSchedules((prev) => [created, ...prev]);
      setSchedName("");
      setSchedPrompt("");
      setNotice("定时巡检已创建");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "创建定时巡检失败");
    } finally {
      setSaving(false);
    }
  };

  const toggleSchedule = async (sc: SupervisorScheduleView) => {
    if (!sup) return;
    setErr("");
    try {
      const updated = await supervisors.updateSchedule(sup.bot_user_id, sc.id, {
        enabled: !sc.enabled,
      });
      setSchedules((prev) => prev.map((x) => (x.id === sc.id ? updated : x)));
    } catch (e) {
      setErr(e instanceof Error ? e.message : "更新巡检状态失败");
    }
  };

  const removeSchedule = async (sc: SupervisorScheduleView) => {
    if (!sup) return;
    setErr("");
    try {
      await supervisors.deleteSchedule(sup.bot_user_id, sc.id);
      setSchedules((prev) => prev.filter((x) => x.id !== sc.id));
    } catch (e) {
      setErr(e instanceof Error ? e.message : "删除巡检失败");
    }
  };

  const driverConfigFields = (
    <>
      {driverKind === "acp_cli" && (
        <label className="sup-field">
          <span>主管使用的 ACP Agent</span>
          <select
            className="acp-select"
            value={driverAgentId}
            disabled={!isOwner}
            onChange={(e) => setDriverAgentId(e.target.value)}
          >
            <option value="">请选择主机上的 ACP Agent…</option>
            {hostAgents.map((a) => (
              <option key={a.id} value={a.id}>
                {a.name} ({a.cmd})
              </option>
            ))}
          </select>
          <small className="muted">
            主管将以只读+无终端模式冷启动，仅通过 MCP 桥接工具调度 Worker 与主动发消息。
          </small>
        </label>
      )}
      {driverKind === "builtin_api" && (
        <div className="sup-field-grid">
          <label className="sup-field">
            <span>API Base URL（OpenAI 兼容）</span>
            <input
              value={apiBaseUrl}
              disabled={!isOwner}
              onChange={(e) => setApiBaseUrl(e.target.value)}
              placeholder="https://api.openai.com/v1"
            />
          </label>
          <label className="sup-field">
            <span>模型名</span>
            <input
              value={apiModel}
              disabled={!isOwner}
              onChange={(e) => setApiModel(e.target.value)}
              placeholder="gpt-4o-mini"
            />
          </label>
          <label className="sup-field" style={{ gridColumn: "1 / -1" }}>
            <span>
              API Key{" "}
              {hasStoredApiKey && (
                <em className="muted" style={{ fontStyle: "normal" }}>
                  （已加密保存，留空表示不修改）
                </em>
              )}
            </span>
            <input
              type="password"
              value={apiKeyDraft}
              disabled={!isOwner}
              onChange={(e) => setApiKeyDraft(e.target.value)}
              placeholder={hasStoredApiKey ? "••••••••" : "sk-..."}
            />
          </label>
        </div>
      )}
      {driverKind === "custom_http" && (
        <div className="sup-field-grid">
          <label className="sup-field" style={{ gridColumn: "1 / -1" }}>
            <span>外部 Agent 唤醒端点 (POST WakeupPacket)</span>
            <input
              value={httpEndpoint}
              disabled={!isOwner}
              onChange={(e) => setHttpEndpoint(e.target.value)}
              placeholder="https://agent.example.com/wakeup"
            />
          </label>
          <label className="sup-field">
            <span>
              鉴权 Token{" "}
              {hasStoredHttpToken && (
                <em className="muted" style={{ fontStyle: "normal" }}>
                  （已保存，留空不变）
                </em>
              )}
            </span>
            <input
              type="password"
              value={httpTokenDraft}
              disabled={!isOwner}
              onChange={(e) => setHttpTokenDraft(e.target.value)}
              placeholder={hasStoredHttpToken ? "••••••••" : "Bearer token"}
            />
          </label>
          <label className="sup-field">
            <span>请求超时（秒）</span>
            <input
              type="number"
              min={10}
              max={600}
              value={httpTimeoutSecs}
              disabled={!isOwner}
              onChange={(e) => setHttpTimeoutSecs(Number(e.target.value))}
            />
          </label>
        </div>
      )}
    </>
  );

  return (
    <div className="acp-modal-mask" onClick={onClose}>
      <div
        className="acp-modal sup-modal sup-modal-wide"
        role="dialog"
        aria-modal="true"
        aria-label={`@${host.name} 机器主管配置`}
        data-testid="supervisor-config-modal"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="st-card-head">
          <div>
            <h3>
              {sup ? `机器主管 · ${sup.display_name}` : `开启机器主管 · @${host.name}`}
            </h3>
            <div className="st-card-sub">
              {sup
                ? `@${sup.username} · ${driverKindLabel(sup.driver_kind)} · ${host.online ? "主机在线" : "主机离线"}`
                : "为该机器绑定一个常驻主管身份账号，支持私聊/群聊 @ 派活、任务追踪与定时巡检"}
            </div>
          </div>
          <div className="row" style={{ gap: 6 }}>
            {sup && onOpenDm && (
              <button
                type="button"
                className="btn-ghost sup-mini-btn"
                onClick={() => void handleOpenDm()}
              >
                发消息
              </button>
            )}
            <button type="button" className="icon-btn" aria-label="关闭" onClick={onClose}>
              <XIcon size={16} />
            </button>
          </div>
        </div>

        {isLocalOnly && (
          <div className="auth-err">
            当前主机处于「仅本机 (Local-Only)」模式；机器主管依赖云端聊天与任务账本，请先开启「本机允许被云端控制」。
          </div>
        )}
        {err && <div className="auth-err">{err}</div>}
        {notice && <div className="sup-notice-ok">{notice}</div>}

        {loading && !sup ? (
          <div className="muted sup-empty-pad">正在加载主管配置…</div>
        ) : !sup ? (
          <div className="sup-form">
            <div className="sup-field-grid">
              <label className="sup-field">
                <span>主管用户名 (@username)</span>
                <input
                  value={username}
                  disabled={!isOwner || isLocalOnly}
                  onChange={(e) => setUsername(e.target.value)}
                  placeholder="sup_devbox"
                />
              </label>
              <label className="sup-field">
                <span>显示名称</span>
                <input
                  value={displayName}
                  disabled={!isOwner || isLocalOnly}
                  onChange={(e) => setDisplayName(e.target.value)}
                  placeholder="DevBox 主管"
                />
              </label>
              <label className="sup-field">
                <span>归属 / 记账模式</span>
                <select
                  className="acp-select"
                  value={billingMode}
                  disabled={!isOwner || isLocalOnly}
                  onChange={(e) => setBillingMode(e.target.value as "me" | "team")}
                >
                  <option value="me">个人记账（归属当前 Owner）</option>
                  <option value="team">团队机器（无单人归属）</option>
                </select>
              </label>
              <label className="sup-field">
                <span>驱动类型</span>
                <select
                  className="acp-select"
                  value={driverKind}
                  disabled={!isOwner || isLocalOnly}
                  onChange={(e) => setDriverKind(e.target.value as SupervisorDriverKind)}
                >
                  <option value="acp_cli">ACP CLI（本机 Codex / Antigravity 等）</option>
                  <option value="builtin_api">内置 API 循环（OpenAI 兼容）</option>
                  <option value="custom_http">自定义 HTTP Agent</option>
                </select>
              </label>
            </div>

            {driverConfigFields}

            <label className="sup-field">
              <span>群聊触发策略</span>
              <select
                className="acp-select"
                value={triggerPolicy}
                disabled={!isOwner || isLocalOnly}
                onChange={(e) =>
                  setTriggerPolicy(e.target.value as SupervisorTriggerPolicy)
                }
              >
                <option value="owner_only">{triggerPolicyLabel("owner_only")}</option>
                <option value="allowlist">{triggerPolicyLabel("allowlist")}</option>
                <option value="group_any">{triggerPolicyLabel("group_any")}</option>
              </select>
            </label>

            <label className="sup-field">
              <span>初始机器档案 HOST.md（可选）</span>
              <textarea
                rows={4}
                className="mono-code"
                value={profileMd}
                disabled={!isOwner || isLocalOnly}
                onChange={(e) => setProfileMd(e.target.value)}
                placeholder="例如：该机器负责前端构建与集成测试，常用仓库位于 ~/projects..."
              />
            </label>

            <div className="row" style={{ justifyContent: "flex-end", gap: 8 }}>
              <button type="button" className="btn-ghost" onClick={onClose}>
                取消
              </button>
              <button
                type="button"
                className="btn-accent"
                disabled={!isOwner || isLocalOnly || saving}
                onClick={() => void handleCreate()}
              >
                {saving ? "创建中…" : "开启主管"}
              </button>
            </div>
          </div>
        ) : (
          <>
            <div className="sup-filter-bar" role="tablist" aria-label="主管配置分页">
              {(
                [
                  ["basic", "基本与驱动"],
                  ["policy", "权限与主动通知"],
                  ["profile", `机器档案 L0 (v${profileVersion})`],
                  ["schedules", "定时巡检"],
                ] as const
              ).map(([k, label]) => (
                <button
                  key={k}
                  type="button"
                  role="tab"
                  aria-selected={tab === k}
                  className={`sup-tab-btn${tab === k ? " on" : ""}`}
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

            <div className="sup-modal-scroll">
              {tab === "basic" && (
                <div className="sup-form">
                  <div className="sup-field-grid">
                    <label className="sup-field">
                      <span>用户名</span>
                      <input value={`@${sup.username}`} disabled />
                    </label>
                    <label className="sup-field">
                      <span>显示名称</span>
                      <input
                        value={displayName}
                        disabled={!isOwner}
                        onChange={(e) => setDisplayName(e.target.value)}
                      />
                    </label>
                    <label className="sup-field">
                      <span>驱动类型</span>
                      <select
                        className="acp-select"
                        value={driverKind}
                        disabled={!isOwner}
                        onChange={(e) =>
                          setDriverKind(e.target.value as SupervisorDriverKind)
                        }
                      >
                        <option value="acp_cli">ACP CLI</option>
                        <option value="builtin_api">内置 API 循环</option>
                        <option value="custom_http">自定义 HTTP Agent</option>
                      </select>
                    </label>
                    <label className="sup-field">
                      <span>最大并行 Worker</span>
                      <input
                        type="number"
                        min={1}
                        max={8}
                        value={maxParallel}
                        disabled={!isOwner}
                        onChange={(e) => setMaxParallel(Number(e.target.value))}
                      />
                    </label>
                    <label className="sup-field">
                      <span>跨机委派最大跳数</span>
                      <input
                        type="number"
                        min={1}
                        max={8}
                        value={maxHopDepth}
                        disabled={!isOwner}
                        onChange={(e) => setMaxHopDepth(Number(e.target.value))}
                      />
                    </label>
                    <label className="sup-check-row" style={{ alignSelf: "end" }}>
                      <input
                        type="checkbox"
                        checked={!disabled}
                        disabled={!isOwner}
                        onChange={(e) => setDisabled(!e.target.checked)}
                      />
                      <span>启用主管（关闭后暂停响应 @ 与巡检）</span>
                    </label>
                  </div>

                  {driverConfigFields}

                  {isOwner && (
                    <div className="row between" style={{ marginTop: 6 }}>
                      <button
                        type="button"
                        className="danger"
                        disabled={saving}
                        onClick={() => void handleDelete()}
                      >
                        <TrashIcon size={13} /> 删除主管
                      </button>
                      <button
                        type="button"
                        className="btn-accent"
                        disabled={saving}
                        onClick={() => void handleSaveBasic()}
                      >
                        <CheckIcon size={13} /> {saving ? "保存中…" : "保存配置"}
                      </button>
                    </div>
                  )}
                </div>
              )}

              {tab === "policy" && (
                <div className="sup-form">
                  <label className="sup-field">
                    <span>群聊 @ 触发策略</span>
                    <select
                      className="acp-select"
                      value={triggerPolicy}
                      disabled={!isOwner}
                      onChange={(e) =>
                        setTriggerPolicy(e.target.value as SupervisorTriggerPolicy)
                      }
                    >
                      <option value="owner_only">{triggerPolicyLabel("owner_only")}</option>
                      <option value="allowlist">{triggerPolicyLabel("allowlist")}</option>
                      <option value="group_any">{triggerPolicyLabel("group_any")}</option>
                    </select>
                    <small className="muted">
                      无论何种策略，机器主管与机器人之间均不会通过 @ 互相触发，防止死循环。
                    </small>
                  </label>

                  {triggerPolicy === "allowlist" && (
                    <div className="sup-field">
                      <span>
                        允许触发的成员白名单{isOwner ? ` (${allowedIds.length})` : ""}
                      </span>
                      {isOwner && (
                        <div className="row" style={{ gap: 8 }}>
                          <div className="conv-search-bar" style={{ flex: 1 }}>
                            <span className="conv-search-icon">
                              <SearchIcon size={14} />
                            </span>
                            <input
                              className="search"
                              placeholder="搜索用户名加入白名单"
                              value={allowQuery}
                              onChange={(e) => setAllowQuery(e.target.value)}
                              onKeyDown={(e) => e.key === "Enter" && void searchAllowed()}
                            />
                          </div>
                          <button
                            type="button"
                            className="btn-ghost"
                            onClick={() => void searchAllowed()}
                          >
                            搜索
                          </button>
                        </div>
                      )}
                      {allowResults && allowResults.length > 0 && (
                        <div className="sup-grant-results">
                          {allowResults.map((u) => (
                            <div key={u.id} className="sup-grant-row">
                              <span className="grow">
                                {u.display_name} (@{u.username})
                              </span>
                              <button
                                type="button"
                                className="btn-ghost sup-mini-btn"
                                onClick={() => {
                                  setAllowedIds((prev) => [...prev, u.id]);
                                  setAllowedUsers((m) => ({ ...m, [u.id]: u }));
                                  setAllowResults(
                                    (prev) => prev?.filter((x) => x.id !== u.id) ?? null,
                                  );
                                }}
                              >
                                添加
                              </button>
                            </div>
                          ))}
                        </div>
                      )}
                      <div className="acp-composer-pills">
                        {!isOwner ? (
                          <span className="muted" style={{ fontSize: 12 }}>
                            仅 Owner 可查看白名单成员
                          </span>
                        ) : allowedIds.length === 0 ? (
                          <span className="muted" style={{ fontSize: 12 }}>
                            尚未添加白名单成员（Owner 始终可触发）
                          </span>
                        ) : (
                          allowedIds.map((uid) => {
                            const u =
                              allowedUsers[uid] ??
                              s.friends.find((f) => f.user.id === uid)?.user;
                            return (
                              <span key={uid} className="acp-chip">
                                <span>{u ? `${u.display_name} (@${u.username})` : uid.slice(0, 8)}</span>
                                {isOwner && (
                                  <button
                                    type="button"
                                    className="sup-chip-x"
                                    aria-label="移除"
                                    onClick={() =>
                                      setAllowedIds((prev) => prev.filter((x) => x !== uid))
                                    }
                                  >
                                    <XIcon size={11} />
                                  </button>
                                )}
                              </span>
                            );
                          })
                        )}
                      </div>
                    </div>
                  )}

                  <div className="sup-field">
                    <span>允许主动发消息的目标会话（定时巡检 / 外部事件）</span>
                    <small className="muted">
                      聊天触发的唤醒锁定回复原会话；后台/定时唤醒仅允许向勾选会话调用{" "}
                      <code>post_message</code>。
                    </small>
                    <div className="sup-conv-check-list">
                      {!isOwner ? (
                        <div className="muted" style={{ fontSize: 12 }}>
                          仅 Owner 可查看主动通知会话配置
                        </div>
                      ) : notifiableConvs.length === 0 ? (
                        <div className="muted" style={{ fontSize: 12 }}>
                          暂无可用会话
                        </div>
                      ) : (
                        notifiableConvs.map((c) => {
                          const checked = notifyConvIds.includes(c.id);
                          return (
                            <label key={c.id} className="sup-check-row">
                              <input
                                type="checkbox"
                                checked={checked}
                                disabled={!isOwner}
                                onChange={(e) => {
                                  const on = e.target.checked;
                                  setNotifyConvIds((prev) =>
                                    on
                                      ? Array.from(new Set([...prev, c.id]))
                                      : prev.filter((x) => x !== c.id),
                                  );
                                }}
                              />
                              <span>{convTitle(c, s.me?.id)}</span>
                              <span className="muted" style={{ fontSize: 11.5 }}>
                                {c.kind === "group" ? "群聊" : "私聊"}
                              </span>
                            </label>
                          );
                        })
                      )}
                    </div>
                  </div>

                  {isOwner && (
                    <div className="row" style={{ justifyContent: "flex-end" }}>
                      <button
                        type="button"
                        className="btn-accent"
                        disabled={saving}
                        onClick={() => void handleSavePolicy()}
                      >
                        <CheckIcon size={13} /> {saving ? "保存中…" : "保存权限与通知"}
                      </button>
                    </div>
                  )}
                </div>
              )}

              {tab === "profile" && (
                <div className="sup-form">
                  <div className="row between">
                    <span className="muted" style={{ fontSize: 12 }}>
                      HOST.md（当前版本 v{profileVersion}）· 仅人工编辑或经人工批准后追加
                    </span>
                    <button
                      type="button"
                      className="btn-ghost sup-mini-btn"
                      onClick={() => {
                        void loadSupervisor();
                        void loadProposals();
                      }}
                    >
                      <RefreshIcon size={12} /> 刷新
                    </button>
                  </div>
                  {!isOwner ? (
                    <div className="muted" style={{ fontSize: 12 }}>
                      仅 Owner 可查看与编辑 HOST.md
                    </div>
                  ) : (
                    <textarea
                      rows={10}
                      className="mono-code sup-profile-editor"
                      value={profileMd}
                      onChange={(e) => setProfileMd(e.target.value)}
                      placeholder="# 机器说明&#10;- 用途、常用仓库路径、禁止触碰的环境说明…"
                    />
                  )}
                  {isOwner && (
                    <div className="row" style={{ justifyContent: "flex-end" }}>
                      <button
                        type="button"
                        className="btn-accent"
                        disabled={saving}
                        onClick={() => void handleSaveProfile()}
                      >
                        <CheckIcon size={13} /> {saving ? "保存中…" : "保存档案"}
                      </button>
                    </div>
                  )}

                  <div className="sup-section" style={{ marginTop: 6 }}>
                    <h4 className="sup-sec-title">
                      待审核记忆建议 ({proposals.filter((p) => p.status === "pending").length})
                    </h4>
                    {loadingProposals ? (
                      <div className="muted" style={{ fontSize: 12 }}>
                        加载中…
                      </div>
                    ) : proposals.filter((p) => p.status === "pending").length === 0 ? (
                      <div className="muted" style={{ fontSize: 12 }}>
                        暂无待审批的 HOST.md 追加建议
                      </div>
                    ) : (
                      proposals
                        .filter((p) => p.status === "pending")
                        .map((p) => (
                          <div key={p.event_id} className="sup-proposal-card">
                            <div style={{ fontSize: 12 }} className="muted">
                              理由：{p.reason}
                            </div>
                            <pre className="sup-pre">{p.proposed_append}</pre>
                            {isOwner && (
                              <div className="row" style={{ gap: 6, justifyContent: "flex-end" }}>
                                <button
                                  type="button"
                                  className="btn-ghost sup-mini-btn"
                                  onClick={() => void decideProposal(p.event_id, false)}
                                >
                                  拒绝
                                </button>
                                <button
                                  type="button"
                                  className="btn-accent sup-mini-btn"
                                  onClick={() => void decideProposal(p.event_id, true)}
                                >
                                  批准追加
                                </button>
                              </div>
                            )}
                          </div>
                        ))
                    )}
                  </div>
                </div>
              )}

              {tab === "schedules" && (
                <div className="sup-form">
                  {isOwner && (
                    <div className="sup-section">
                      <h4 className="sup-sec-title">新增定时巡检（每主管最多 20 条）</h4>
                      <div className="sup-field-grid">
                        <label className="sup-field">
                          <span>名称</span>
                          <input
                            value={schedName}
                            onChange={(e) => setSchedName(e.target.value)}
                            placeholder="每日构建健康检查"
                          />
                        </label>
                        <label className="sup-field">
                          <span>目标会话</span>
                          <select
                            className="acp-select"
                            value={schedConvId}
                            onChange={(e) => setSchedConvId(e.target.value)}
                          >
                            <option value="">选择会话…</option>
                            {sup.dm_conversation_id &&
                              !notifiableConvs.some((c) => c.id === sup.dm_conversation_id) && (
                                <option value={sup.dm_conversation_id}>主管私聊</option>
                              )}
                            {notifiableConvs.map((c) => (
                              <option key={c.id} value={c.id}>
                                {convTitle(c, s.me?.id)}
                              </option>
                            ))}
                          </select>
                        </label>
                        <label className="sup-field">
                          <span>调度类型</span>
                          <select
                            className="acp-select"
                            value={schedKind}
                            onChange={(e) =>
                              setSchedKind(e.target.value as "interval" | "cron" | "once")
                            }
                          >
                            <option value="interval">固定间隔 (≥60s)</option>
                            <option value="cron">Cron 表达式</option>
                            <option value="once">单次执行</option>
                          </select>
                        </label>
                        {schedKind === "interval" && (
                          <label className="sup-field">
                            <span>间隔（秒，最小 60）</span>
                            <input
                              type="number"
                              min={60}
                              value={schedInterval}
                              onChange={(e) => setSchedInterval(Number(e.target.value))}
                            />
                          </label>
                        )}
                        {schedKind === "cron" && (
                          <label className="sup-field">
                            <span>Cron（5 段）</span>
                            <input
                              className="mono-code"
                              value={schedCron}
                              onChange={(e) => setSchedCron(e.target.value)}
                              placeholder="0 9 * * 1-5"
                            />
                          </label>
                        )}
                        {schedKind === "once" && (
                          <label className="sup-field">
                            <span>触发时间</span>
                            <input
                              type="datetime-local"
                              value={schedRunAt}
                              onChange={(e) => setSchedRunAt(e.target.value)}
                            />
                          </label>
                        )}
                        <label className="sup-field">
                          <span>最大次数（可选）</span>
                          <input
                            type="number"
                            min={1}
                            value={schedMaxRuns}
                            onChange={(e) => setSchedMaxRuns(e.target.value)}
                            placeholder="不限"
                          />
                        </label>
                      </div>
                      <label className="sup-field" style={{ marginTop: 8 }}>
                        <span>唤醒提示词（异常时主管通过 post_message 汇报，无异常可静默结束）</span>
                        <textarea
                          rows={3}
                          value={schedPrompt}
                          onChange={(e) => setSchedPrompt(e.target.value)}
                          placeholder="检查磁盘占用与最近一次 CI 状态，仅在磁盘 > 85% 或构建失败时发消息提醒。"
                        />
                      </label>
                      <div className="row" style={{ justifyContent: "flex-end", marginTop: 8 }}>
                        <button
                          type="button"
                          className="btn-accent sup-mini-btn"
                          disabled={saving}
                          onClick={() => void handleCreateSchedule()}
                        >
                          <PlusIcon size={13} /> 添加巡检
                        </button>
                      </div>
                    </div>
                  )}

                  {loadingSchedules && schedules.length === 0 ? (
                    <div className="muted sup-empty-pad">正在加载定时巡检…</div>
                  ) : schedules.length === 0 ? (
                    <div className="muted sup-empty-pad">尚未配置定时巡检</div>
                  ) : (
                    <div className="sup-sched-list">
                      {schedules.map((sc) => (
                        <div key={sc.id} className="sup-sched-card">
                          <div className="row between" style={{ gap: 8 }}>
                            <div className="row" style={{ gap: 8 }}>
                              <strong>{sc.name}</strong>
                              <span className="acp-chip mono-code">
                                {sc.schedule_kind === "interval"
                                  ? `每 ${sc.interval_secs}s`
                                  : sc.schedule_kind === "cron"
                                    ? sc.cron_expr
                                    : "单次"}
                              </span>
                              <span className="muted" style={{ fontSize: 12 }}>
                                已执行 {sc.run_count}
                                {sc.max_runs ? `/${sc.max_runs}` : ""} 次
                              </span>
                            </div>
                            {isOwner && (
                              <div className="row" style={{ gap: 6 }}>
                                <input
                                  type="checkbox"
                                  aria-label={`启用 ${sc.name}`}
                                  checked={sc.enabled}
                                  onChange={() => void toggleSchedule(sc)}
                                />
                                <button
                                  type="button"
                                  className="icon-btn"
                                  title="删除巡检"
                                  aria-label={`删除 ${sc.name}`}
                                  onClick={() => void removeSchedule(sc)}
                                >
                                  <TrashIcon size={13} />
                                </button>
                              </div>
                            )}
                          </div>
                          <div className="muted" style={{ fontSize: 12, marginTop: 4 }}>
                            {sc.prompt}
                          </div>
                          <div className="muted" style={{ fontSize: 11.5, marginTop: 4 }}>
                            下次运行：{new Date(sc.next_run_at).toLocaleString()}
                          </div>
                        </div>
                      ))}
                    </div>
                  )}
                </div>
              )}
            </div>
          </>
        )}
      </div>
    </div>
  );
}
