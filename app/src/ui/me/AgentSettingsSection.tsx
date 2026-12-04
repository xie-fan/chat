import { useEffect, useState } from "react";
import { acp, isDesktopShell, supervisors } from "../../api";
import {
  deleteAgentLocalFirst,
  getHostPairStatus,
  getLocalPolicy,
  isLocalAcpHost,
  mutateAgentLocalFirst,
  mutateSettingsLocalFirst,
  pairLocalHost,
  probeAgentModelsLocalFirst,
  renameHostLocalFirst,
  setCloudControlEnabled,
  setLocalAllowAll,
  unpairLocalHost,
} from "../../acpHost";
import { applyAcpBootstrap, setState, useApp } from "../../store";
import type { AcpAgent, AcpHost, AcpPermissionPolicy, HostPairStatus } from "../../types";
import { openConversation } from "../../ws";
import { AttachAgentModal } from "../acp/AcpModals";
import { agentStatusLabel } from "../acp/adapterHint";
import {
  ChevronDownIcon,
  ChevronRightIcon,
  CpuIcon,
  KeyIcon,
  PlusIcon,
  RefreshIcon,
  TrashIcon,
  UsersIcon,
  XIcon,
} from "../icons";
import { confirmDialog } from "../Modal";
import HostGrantsModal from "../supervisor/HostGrantsModal";
import SupervisorConfigModal from "../supervisor/SupervisorConfigModal";
import { hostRoleLabel, hostRoleRank } from "../supervisor/supervisorMeta";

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

export default function AgentSettingsSection() {
  const s = useApp();
  const [collapsedHosts, setCollapsedHosts] = useState<Set<string>>(() => new Set());
  const [customInputs, setCustomInputs] = useState<Record<string, string>>({});
  const [renamingHostId, setRenamingHostId] = useState<string | null>(null);
  const [hostNameDraft, setHostNameDraft] = useState("");
  const [attachHostId, setAttachHostId] = useState<string | null | undefined>(undefined);
  const [err, setErr] = useState("");
  const [probingAgents, setProbingAgents] = useState<Record<string, boolean>>({});
  const [localAllowAll, setLocalAllowAllState] = useState(false);
  const [cloudControl, setCloudControlState] = useState(true);
  const [localPolicyBusy, setLocalPolicyBusy] = useState(false);
  const [cloudControlBusy, setCloudControlBusy] = useState(false);
  const [pairStatus, setPairStatus] = useState<HostPairStatus | null>(null);
  const [pairBusy, setPairBusy] = useState(false);
  const [grantsHost, setGrantsHost] = useState<AcpHost | null>(null);
  const [supHost, setSupHost] = useState<AcpHost | null>(null);
  const [infoMsg, setInfoMsg] = useState("");

  useEffect(() => {
    if (isDesktopShell()) {
      void getLocalPolicy().then((p) => {
        setLocalAllowAllState(p.allow_all_local);
        setCloudControlState(p.cloud_control_enabled);
      });
      void getHostPairStatus()
        .then(setPairStatus)
        .catch(() => {});
    }
  }, []);

  useEffect(() => {
    if (!s.acpLoaded) {
      void acp
        .bootstrap()
        .then((bs) => setState((cur) => applyAcpBootstrap(cur, bs)))
        .catch(() => {});
    }
  }, [s.acpLoaded]);

  const setPolicy = (policy: AcpPermissionPolicy) => {
    setErr("");
    mutateSettingsLocalFirst(policy);
  };

  const toggleHost = (id: string) => {
    setCollapsedHosts((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const addModelOption = (ag: AcpAgent) => {
    const val = (customInputs[ag.id] ?? "").trim();
    if (!val || ag.model_options.includes(val)) return;
    const nextOptions = [...ag.model_options, val];
    setErr("");
    setCustomInputs((m) => ({ ...m, [ag.id]: "" }));
    mutateAgentLocalFirst(ag.id, { model_options: nextOptions });
  };

  const removeModelOption = (ag: AcpAgent, target: string) => {
    const nextOptions = ag.model_options.filter((m) => m !== target);
    if (nextOptions.length === 0) return;
    const nextDefault = nextOptions.includes(ag.default_model)
      ? ag.default_model
      : nextOptions[0];
    setErr("");
    mutateAgentLocalFirst(ag.id, {
      model_options: nextOptions,
      default_model: nextDefault,
    });
  };

  const refreshAgentModels = async (ag: AcpAgent) => {
    if (probingAgents[ag.id]) return;
    setErr("");
    setProbingAgents((m) => ({ ...m, [ag.id]: true }));
    try {
      const updated = await probeAgentModelsLocalFirst(ag, { wait: true });
      setState((cur) => ({
        acpAgents: cur.acpAgents.map((a) => (a.id === updated.id ? updated : a)),
      }));
    } catch (e) {
      setErr(e instanceof Error ? e.message : "探测模型失败");
    } finally {
      setProbingAgents((m) => ({ ...m, [ag.id]: false }));
    }
  };

  const removeAgent = async (agentId: string, name: string) => {
    if (
      !(await confirmDialog(`确定移除 Agent「${name}」？关联的对话也将删除。`, {
        danger: true,
        okText: "移除",
      }))
    )
      return;
    try {
      await deleteAgentLocalFirst(agentId);
      setState((cur) => ({
        acpAgents: cur.acpAgents.filter((a) => a.id !== agentId),
        acpSessions: cur.acpSessions.filter((sess) => sess.agent_id !== agentId),
      }));
    } catch (e) {
      setErr(e instanceof Error ? e.message : "移除失败");
    }
  };

  const removeHost = async (hostId: string, name: string) => {
    if (
      !(await confirmDialog(`确定解绑机器「@${name}」及其下所有工作区与 Agent？`, {
        danger: true,
        okText: "解绑",
      }))
    )
      return;
    try {
      await acp.deleteHost(hostId);
      setState((cur) => ({
        acpHosts: cur.acpHosts.filter((h) => h.id !== hostId),
        acpAgents: cur.acpAgents.filter((a) => a.host_id !== hostId),
        acpWorkspaces: cur.acpWorkspaces.filter((w) => w.host_id !== hostId),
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
      setInfoMsg("本机已生成独立宿主凭据，切换聊天账号不会断开连接。");
      void acp
        .bootstrap()
        .then((bs) => setState((cur) => applyAcpBootstrap(cur, bs)))
        .catch(() => {});
    } catch (e) {
      setErr(e instanceof Error ? e.message : "配对本机宿主失败");
    } finally {
      setPairBusy(false);
    }
  };

  const handleUnpairLocal = async () => {
    if (
      !(await confirmDialog("确定清除本机独立宿主凭据？本机将停止以嵌入式宿主身份连云。", {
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
      setInfoMsg("已解除本机独立配对凭据。");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "解除配对失败");
    } finally {
      setPairBusy(false);
    }
  };

  const handleRotateHostToken = async (host: AcpHost) => {
    if (
      !(await confirmDialog(
        `确定轮换「@${host.name}」的宿主凭据？旧凭据将立即失效，远端无头节点需更新新令牌。`,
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
    <div className="st-container">
      {err && <div className="auth-err">{err}</div>}
      {infoMsg && <div className="sup-notice-ok">{infoMsg}</div>}

      <section className="st-card">
        <div className="st-card-head">
          <div>
            <h3>全局权限策略</h3>
            <div className="st-card-sub">作为新对话及未单独覆写 Agent 的默认审批策略</div>
          </div>
        </div>

        <div className="agent-policy-grid">
          {GLOBAL_POLICIES.map((p) => (
            <button
              key={p.v}
              type="button"
              className={`agent-policy-card${s.acpSettings.default_permission === p.v ? " on" : ""}`}
              onClick={() => void setPolicy(p.v)}
            >
              <strong>{p.title}</strong>
              <span>{p.desc}</span>
            </button>
          ))}
        </div>

        {isDesktopShell() && (
          <>
            <div
              className="row between"
              style={{
                marginTop: 12,
                paddingTop: 12,
                borderTop: "1px solid var(--border-subtle, rgba(0,0,0,0.08))",
                gap: 12,
              }}
            >
              <div>
                <div style={{ fontSize: 13.5, fontWeight: 600 }}>
                  本机允许被云端控制（多端同步）
                </div>
                <div className="muted" style={{ fontSize: 12 }}>
                  开启时手机与网页端可查看并远程操控本机 Agent；关闭后其他端不可见，且本机数据立即从云端全部删除、不再同步（本机自身仍可纯本地正常使用）。
                </div>
              </div>
              <input
                type="checkbox"
                aria-label="本机允许被云端控制"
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
              className="row between"
              style={{
                marginTop: 12,
                paddingTop: 12,
                borderTop: "1px solid var(--border-subtle, rgba(0,0,0,0.08))",
                gap: 12,
              }}
            >
              <div>
                <div style={{ fontSize: 13.5, fontWeight: 600 }}>
                  本机允许完全自动执行 (allow_all)
                </div>
                <div className="muted" style={{ fontSize: 12 }}>
                  未开启本机放行时，传入的 allow_all 将在本机自动降级为 auto_read。
                </div>
              </div>
              <input
                type="checkbox"
                aria-label="本机允许完全自动执行"
                checked={localAllowAll}
                disabled={localPolicyBusy}
                onChange={(e) => {
                  const next = e.target.checked;
                  setErr("");
                  setLocalPolicyBusy(true);
                  void setLocalAllowAll(next)
                    .then((v) => setLocalAllowAllState(v.allow_all_local))
                    .catch((ex) => setErr(ex instanceof Error ? ex.message : "更新本机策略失败"))
                    .finally(() => setLocalPolicyBusy(false));
                }}
              />
            </div>
            <div
              className="row between"
              style={{
                marginTop: 12,
                paddingTop: 12,
                borderTop: "1px solid var(--border-subtle, rgba(0,0,0,0.08))",
                gap: 12,
              }}
            >
              <div>
                <div style={{ fontSize: 13.5, fontWeight: 600 }}>
                  本机独立宿主配对（切换账号不断线）
                </div>
                <div className="muted" style={{ fontSize: 12 }}>
                  {pairStatus?.paired
                    ? `已配对 @${pairStatus.host_name || "本机"}（${pairStatus.online ? "在线" : "离线"}）· 独立宿主凭据与当前登录账号隔离`
                    : "未配对独立凭据；配对后本机主管与 Agent 在切换界面账号时保持在线。"}
                </div>
              </div>
              <div className="row" style={{ gap: 6, flexShrink: 0 }}>
                {pairStatus?.paired ? (
                  <button
                    type="button"
                    className="btn-ghost"
                    style={{ padding: "4px 10px", fontSize: 12 }}
                    disabled={pairBusy}
                    onClick={() => void handleUnpairLocal()}
                  >
                    {pairBusy ? "处理中…" : "解除配对"}
                  </button>
                ) : (
                  <button
                    type="button"
                    className="btn-accent"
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

      <section className="st-card">
        <div className="st-card-head">
          <div>
            <h3>已接入宿主节点 (@Host) 与 Agent 列表</h3>
            <div className="st-card-sub">
              管理各机器上注册的 ACP CLI Agent、默认模型、自定义模型与权限覆写
            </div>
          </div>
          <button
            type="button"
            className="btn-accent"
            onClick={() => setAttachHostId(s.acpHosts[0]?.id ?? null)}
          >
            <PlusIcon size={14} /> 通过 ACP 协议接入本地 Agent
          </button>
        </div>

        {s.acpHosts.length === 0 ? (
          <div className="empty-state" style={{ padding: "28px 16px" }}>
            <CpuIcon size={30} />
            <div className="empty-title">还没有已接入的机器节点</div>
            <div className="empty-hint-sm">
              使用桌面端登录本账号后本机将自动上线，或点击右上角查看远程无头接入命令。
            </div>
          </div>
        ) : (
          <div style={{ display: "flex", flexDirection: "column", gap: 10 }}>
            {s.acpHosts.map((h) => {
              const open = !collapsedHosts.has(h.id);
              const agents = s.acpAgents.filter((a) => a.host_id === h.id);
              const isOwner = hostRoleRank(h.my_role) >= 3;
              const isLocalOnly = h.ip === "Local-Only";
              return (
                <div key={h.id} className="host-group-card">
                  <div
                    className="host-group-head"
                    aria-expanded={open}
                    onClick={() => toggleHost(h.id)}
                  >
                    <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
                      {open ? <ChevronDownIcon size={15} /> : <ChevronRightIcon size={15} />}
                      <span
                        className="dot"
                        style={{ background: h.online ? "var(--ok)" : "var(--text-muted)" }}
                      />
                      {renamingHostId === h.id ? (
                        <div className="row" style={{ gap: 6 }} onClick={(e) => e.stopPropagation()}>
                          <input
                            value={hostNameDraft}
                            onChange={(e) => setHostNameDraft(e.target.value)}
                          />
                          <button
                            type="button"
                            className="btn-accent"
                            onClick={() => {
                              setErr("");
                              void renameHostLocalFirst(h.id, hostNameDraft.trim())
                                .then(() => {
                                  setRenamingHostId(null);
                                })
                                .catch((e) =>
                                  setErr(e instanceof Error ? e.message : "重命名主机失败"),
                                );
                            }}
                          >
                            保存
                          </button>
                        </div>
                      ) : (
                        <span>@{h.name}</span>
                      )}
                      <span className="acp-chip">{h.os}</span>
                      <span className="acp-chip">
                        {isLocalOnly
                          ? "仅本机"
                          : h.online
                            ? `${h.latency_ms}ms`
                            : "离线"}
                      </span>
                      {h.my_role && (
                        <span className={`acp-chip sup-role-${h.my_role}`}>
                          {hostRoleLabel(h.my_role)}
                        </span>
                      )}
                      {h.is_team && <span className="acp-chip">团队</span>}
                      {h.supervisor && (
                        <span
                          className="acp-chip sup-brief-chip"
                          title={`机器主管 @${h.supervisor.username}`}
                        >
                          <CpuIcon size={11} /> {h.supervisor.display_name}
                          {h.supervisor.disabled ? "（已停用）" : ""}
                        </span>
                      )}
                    </div>

                    <div
                      className="row"
                      style={{ gap: 6, flexWrap: "wrap" }}
                      onClick={(e) => e.stopPropagation()}
                    >
                      {h.supervisor && (
                        <button
                          type="button"
                          className="btn-ghost"
                          style={{ padding: "4px 8px", fontSize: 12 }}
                          onClick={() => void handleOpenSupervisorDm(h.supervisor!.bot_user_id)}
                        >
                          发消息
                        </button>
                      )}
                      {(isOwner || h.supervisor) && (
                        <button
                          type="button"
                          className="btn-ghost"
                          style={{ padding: "4px 8px", fontSize: 12 }}
                          onClick={() => setSupHost(h)}
                        >
                          <CpuIcon size={12} /> {h.supervisor ? "主管配置" : "开启主管"}
                        </button>
                      )}
                      {!isLocalOnly && (
                        <button
                          type="button"
                          className="btn-ghost sup-inline-btn"
                          style={{ padding: "4px 8px", fontSize: 12 }}
                          onClick={() => setGrantsHost(h)}
                        >
                          <UsersIcon /> 团队授权
                        </button>
                      )}
                      {isOwner && (
                        <>
                          <button
                            type="button"
                            className="btn-ghost"
                            style={{ padding: "4px 8px", fontSize: 12 }}
                            onClick={() => setAttachHostId(h.id)}
                          >
                            + 添加 Agent
                          </button>
                          <button
                            type="button"
                            className="btn-ghost"
                            style={{ padding: "4px 8px", fontSize: 12 }}
                            onClick={() => {
                              setHostNameDraft(h.name);
                              setRenamingHostId(h.id);
                            }}
                          >
                            重命名
                          </button>
                          {!isLocalOnly && (
                            <button
                              type="button"
                              className="icon-btn"
                              title="轮换宿主凭据"
                              aria-label="轮换宿主凭据"
                              onClick={() => void handleRotateHostToken(h)}
                            >
                              <KeyIcon size={14} />
                            </button>
                          )}
                          {!isLocalOnly && (
                            <button
                              type="button"
                              className="icon-btn"
                              title="解绑节点"
                              onClick={() => void removeHost(h.id, h.name)}
                            >
                              <TrashIcon size={14} />
                            </button>
                          )}
                        </>
                      )}
                    </div>
                  </div>

                  {open && (
                    <div className="host-group-body">
                      {agents.length === 0 ? (
                        <div className="muted" style={{ paddingTop: 10, fontSize: 12.5 }}>
                          该机器上尚未注册 Agent。
                        </div>
                      ) : (
                        agents.map((ag) => {
                          const st = agentStatusLabel(ag.status);
                          return (
                            <div key={ag.id} className="agent-item-card">
                              <div className="row between">
                                <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
                                  <span className="acp-chip">{ag.short_tag}</span>
                                  <b>{ag.name}</b>
                                  <span
                                    className={`status-pill${st.tone === "online" || st.tone === "installing" ? " online" : ""}`}
                                  >
                                    {st.text}
                                  </span>
                                  <code className="muted" style={{ fontSize: 12 }}>
                                    {ag.cmd}
                                  </code>
                                </div>
                              <button
                                type="button"
                                className="icon-btn"
                                title="移除 Agent"
                                onClick={() => void removeAgent(ag.id, ag.name)}
                              >
                                <TrashIcon size={14} />
                              </button>
                            </div>

                            <div className="row" style={{ flexWrap: "wrap", gap: 12 }}>
                              <label style={{ display: "flex", alignItems: "center", gap: 6, fontSize: 12.5 }}>
                                <span className="muted">默认模型</span>
                                <select
                                  className="acp-select"
                                  value={ag.default_model}
                                  onChange={(e) => {
                                    setErr("");
                                    mutateAgentLocalFirst(ag.id, { default_model: e.target.value });
                                  }}
                                >
                                  {ag.model_options.map((m) => (
                                    <option key={m} value={m}>
                                      {m}
                                    </option>
                                  ))}
                                </select>
                                <button
                                  type="button"
                                  className="btn-ghost"
                                  style={{ padding: "4px 8px", fontSize: 12 }}
                                  disabled={
                                    (!h.online && !isLocalAcpHost(h.id)) ||
                                    Boolean(probingAgents[ag.id])
                                  }
                                  title={
                                    h.online || isLocalAcpHost(h.id)
                                      ? "重新探测可用模型列表"
                                      : "宿主节点离线，无法探测模型"
                                  }
                                  onClick={() => void refreshAgentModels(ag)}
                                >
                                  <RefreshIcon size={12} />{" "}
                                  {probingAgents[ag.id] ? "探测中…" : "探测模型"}
                                </button>
                              </label>

                              <label style={{ display: "flex", alignItems: "center", gap: 6, fontSize: 12.5 }}>
                                <span className="muted">权限策略</span>
                                <select
                                  className="acp-select"
                                  value={ag.permission_override}
                                  onChange={(e) => {
                                    setErr("");
                                    mutateAgentLocalFirst(ag.id, {
                                      permission_override: e.target.value as
                                        | "inherit"
                                        | AcpPermissionPolicy,
                                    });
                                  }}
                                >
                                  <option value="inherit">继承全局策略</option>
                                  <option value="ask">每次询问</option>
                                  <option value="auto_read">自动允许只读</option>
                                  <option value="allow_all">完全自动执行</option>
                                </select>
                              </label>
                            </div>

                            <div className="acp-composer-pills">
                              {ag.model_options.map((m) => (
                                <span key={m} className="acp-chip">
                                  <span>{m}</span>
                                  {ag.model_options.length > 1 && (
                                    <button
                                      type="button"
                                      style={{ border: "none", background: "none", cursor: "pointer", padding: 0 }}
                                      title="移除模型选项"
                                      aria-label={`移除模型 ${m}`}
                                      onClick={() => removeModelOption(ag, m)}
                                    >
                                      <XIcon size={11} />
                                    </button>
                                  )}
                                </span>
                              ))}
                              <div className="row" style={{ gap: 6 }}>
                                <input
                                  style={{ width: 160, height: 28, fontSize: 12, padding: "0 8px" }}
                                  value={customInputs[ag.id] ?? ""}
                                  onChange={(e) =>
                                    setCustomInputs((map) => ({
                                      ...map,
                                      [ag.id]: e.target.value,
                                    }))
                                  }
                                  placeholder="自定义模型名…"
                                  onKeyDown={(e) =>
                                    e.key === "Enter" && addModelOption(ag)
                                  }
                                />
                                <button
                                  type="button"
                                  className="btn-ghost"
                                  style={{ padding: "4px 8px", fontSize: 12 }}
                                  onClick={() => addModelOption(ag)}
                                >
                                  添加模型
                                </button>
                              </div>
                            </div>
                          </div>
                          );
                        })
                      )}
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        )}
      </section>

      {attachHostId !== undefined && (
        <AttachAgentModal
          defaultHostId={attachHostId}
          onClose={() => setAttachHostId(undefined)}
        />
      )}
      {grantsHost && (
        <HostGrantsModal
          host={s.acpHosts.find((x) => x.id === grantsHost.id) ?? grantsHost}
          onClose={() => setGrantsHost(null)}
        />
      )}
      {supHost && (
        <SupervisorConfigModal
          host={s.acpHosts.find((x) => x.id === supHost.id) ?? supHost}
          onClose={() => setSupHost(null)}
          onOpenDm={(convId) => {
            setState({ tab: "chats" });
            openConversation(convId);
          }}
        />
      )}
    </div>
  );
}
