import { bindStyles } from "../../styles/cx";
import styles from "./MePanel.module.css";
import { Suspense, useEffect, useState } from "react";
import { acp, getServer, isDesktopShell, normalizeServerUrl, supervisors } from "../../api";
import {
  getHostPairStatus,
  getLocalPolicy,
  isLocalAcpHost,
  pairLocalHost,
  renameHostLocalFirst,
  setCloudControlEnabled,
  subscribeLocalHostEvents,
  unpairLocalHost,
} from "../../acpHost";
import { useShallow } from "zustand/react/shallow";
import { resolveEffectiveHostRoleInfo, setState, useAppStore } from "../../store";
import type { AcpHost, HostPairStatus } from "../../types";
import { openConversation, refreshAcpBootstrap, refreshSupervisors } from "../../ws";
import InteractiveRow from "../InteractiveRow";
import {
  CpuIcon,
  EditIcon,
  KeyIcon,
  RefreshIcon,
  TrashIcon,
  UsersIcon,
  XIcon,
} from "../icons";
import { LazyFallback } from "../ChunkErrorBoundary";
import { LazyErrorBoundary, retryableLazy } from "../LazyErrorBoundary";
import { confirmDialog } from "../Modal";
import { hostRoleLabel, hostRoleRank } from "../supervisor/supervisorMeta";
import { resolveLocalHostConnection } from "./localHarnessMeta";

declare const __CHAT_DEV_API_TARGET__: string | undefined;

const cx = bindStyles(styles);

const HostGrantsModal = retryableLazy(() => import("../supervisor/HostGrantsModal"));
const SupervisorConfigModal = retryableLazy(() => import("../supervisor/SupervisorConfigModal"));

export default function AgentSettingsSection() {
  const s = useAppStore(
    useShallow((st) => ({
      acpHosts: st.acpHosts,
      acpLoaded: st.acpLoaded,
    })),
  );
  const desktop = isDesktopShell();

  const [collapsedHosts, setCollapsedHosts] = useState<Set<string>>(() => new Set());
  const [renamingHostId, setRenamingHostId] = useState<string | null>(null);
  const [hostNameDraft, setHostNameDraft] = useState("");
  const [err, setErr] = useState("");
  const [infoMsg, setInfoMsg] = useState("");
  const [cloudControl, setCloudControlState] = useState(true);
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

  const hostRoles = useAppStore(
    useShallow((st) =>
      Object.fromEntries(
        st.acpHosts.map((h) => [h.id, resolveEffectiveHostRoleInfo(st, h).role]),
      ),
    ),
  );

  // 一次性配对码（供无头 chat-host CLI 接入）
  const [pairCode, setPairCode] = useState<{
    code: string;
    expiresIn: number;
    baseHostIds: string[];
    pairedHostName?: string;
  } | null>(null);
  const [pairCodeBusy, setPairCodeBusy] = useState(false);
  const [copiedPairCmd, setCopiedPairCmd] = useState(false);

  useEffect(() => {
    if (!desktop) return;
    let active = true;
    let unlisten: (() => void) | null = null;
    void getLocalPolicy().then((p) => {
      if (active) setCloudControlState(p.cloud_control_enabled);
    });
    void getHostPairStatus()
      .then((st) => {
        if (active) setPairStatus(st);
      })
      .catch(() => {});
    void subscribeLocalHostEvents((ev) => {
      if (!active || ev.type !== "host_status") return;
      void getHostPairStatus()
        .then((st) => {
          if (!active) return;
          setPairStatus(st);
          if (st.paired && st.online) {
            void refreshAcpBootstrap().catch(() => {});
          }
        })
        .catch(() => {});
    }).then((stop) => {
      if (active) unlisten = stop;
      else stop();
    });
    return () => {
      active = false;
      unlisten?.();
    };
  }, [desktop]);

  useEffect(() => {
    if (!s.acpLoaded) {
      void refreshAcpBootstrap().catch(() => {});
    }
    void refreshSupervisors().catch(() => {});
  }, [s.acpLoaded]);

  // 检测通过配对码刚接入的新宿主机
  useEffect(() => {
    if (!pairCode || pairCode.pairedHostName) return;
    const added = s.acpHosts.find((h) => !pairCode.baseHostIds.includes(h.id));
    if (added) {
      setPairCode((prev) => (prev ? { ...prev, pairedHostName: added.name } : null));
    }
  }, [s.acpHosts, pairCode]);

  const toggleCloudControl = async (enabled: boolean) => {
    if (!desktop || cloudControlBusy) return;
    setCloudControlBusy(true);
    setErr("");
    setInfoMsg("");
    try {
      const pol = await setCloudControlEnabled(enabled);
      setCloudControlState(pol.cloud_control_enabled);
      setPairStatus(await getHostPairStatus().catch(() => null));
      setInfoMsg(enabled ? "已开启云端控制" : "已暂停云端控制，内嵌宿主已断开外网连接");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "切换云端控制失败");
    } finally {
      setCloudControlBusy(false);
    }
  };

  const handlePairLocal = async () => {
    if (!desktop || pairBusy) return;
    setPairBusy(true);
    setErr("");
    setInfoMsg("");
    try {
      const next = await pairLocalHost();
      setPairStatus(next);
      await refreshAcpBootstrap().catch(() => {});
      await refreshSupervisors().catch(() => {});
      setInfoMsg("本机已配对并上线，可点击下方「配置内置 Agent」设置模型与本机工具权限。");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "配对本机失败");
    } finally {
      setPairBusy(false);
    }
  };

  const handleUnpairLocal = async () => {
    if (!desktop || pairBusy) return;
    const ok = await confirmDialog("取消本机配对后，当前电脑将停止响应远程消息，确定继续？", {
      title: "取消本机配对",
      okText: "确认取消",
      danger: true,
    });
    if (!ok) return;
    setPairBusy(true);
    setErr("");
    setInfoMsg("");
    try {
      const next = await unpairLocalHost();
      setPairStatus(next);
      setInfoMsg("已取消本机配对");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "取消配对失败");
    } finally {
      setPairBusy(false);
    }
  };

  const handleGeneratePairCode = async () => {
    if (pairCodeBusy) return;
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

  const handleRenameHost = async (host: AcpHost) => {
    const next = hostNameDraft.trim();
    if (!next || next === host.name) {
      setRenamingHostId(null);
      return;
    }
    setErr("");
    try {
      await renameHostLocalFirst(host.id, next);
      setRenamingHostId(null);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "重命名失败");
    }
  };

  const handleDeleteHost = async (host: AcpHost) => {
    const ok = await confirmDialog(
      `移除宿主机「${host.name}」？关联的内置 Agent 账号也将停用。`,
      { title: "移除宿主机", okText: "移除", danger: true },
    );
    if (!ok) return;
    setErr("");
    try {
      await acp.deleteHost(host.id);
      setState((cur) => ({
        acpHosts: cur.acpHosts.filter((x) => x.id !== host.id),
        supervisors: cur.supervisors.filter((x) => x.host_id !== host.id),
      }));
    } catch (e) {
      setErr(e instanceof Error ? e.message : "移除宿主机失败");
    }
  };

  const handleOpenSupervisorDm = async (botUserId: string) => {
    setErr("");
    try {
      const res = await supervisors.openDm(botUserId);
      openConversation(res.conversation_id);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "打开私聊失败");
    }
  };

  const activeServer = normalizeServerUrl(getServer()) || getServer();
  const apiOrigin =
    activeServer ||
    (typeof __CHAT_DEV_API_TARGET__ !== "undefined" && __CHAT_DEV_API_TARGET__) ||
    (typeof location !== "undefined" ? location.origin : "");
  const pairCliCmd = pairCode
    ? `chat-host pair --server "${apiOrigin}" --code "${pairCode.code}"`
    : "";

  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 16 }}>
      {err && (
        <div className={cx("card")} style={{ color: "var(--danger-fg)", fontSize: 13 }} role="alert">
          {err}
        </div>
      )}
      {infoMsg && (
        <div className={cx("card")} style={{ color: "var(--accent-fg)", fontSize: 13 }} role="status">
          {infoMsg}
        </div>
      )}

      {/* 本机桌面端内嵌宿主 */}
      {desktop && (
        <section className={cx("card set-group")}>
          <div className={cx("set-row")}>
            <div className={cx("set-main")}>
              <strong>本机内置 Agent 宿主</strong>
              <span className="muted" style={{ fontSize: 12 }}>
                {pairStatus?.paired
                  ? `${pairStatus.host_name || "本机"} · ${resolveLocalHostConnection(pairStatus, cloudControl).label}`
                  : "将本机配对为内嵌宿主，直接在聊天里使用直连 LLM 与 6 个本机原生工具"}
              </span>
            </div>
            <div className="row" style={{ gap: 8, margin: 0 }}>
              {pairStatus?.paired ? (
                <button
                  type="button"
                  className="danger"
                  disabled={pairBusy}
                  onClick={() => void handleUnpairLocal()}
                >
                  取消配对
                </button>
              ) : (
                <button
                  type="button"
                  className="primary"
                  disabled={pairBusy}
                  onClick={() => void handlePairLocal()}
                >
                  {pairBusy ? "配对中…" : "配对本机"}
                </button>
              )}
            </div>
          </div>

          <div className={cx("set-row")}>
            <div className={cx("set-main")}>
              <strong>允许云端远程控制</strong>
              <span className="muted" style={{ fontSize: 12 }}>
                关闭后内嵌宿主断开与服务器的 WebSocket 长连接，仅在需要时开启
              </span>
            </div>
            <input
              type="checkbox"
              className={cx("switch")}
              checked={cloudControl}
              disabled={cloudControlBusy}
              aria-label="允许云端远程控制"
              onChange={(e) => void toggleCloudControl(e.target.checked)}
            />
          </div>
        </section>
      )}

      {/* 已配对宿主机列表 */}
      <section className={cx("card")} style={{ display: "flex", flexDirection: "column", gap: 12 }}>
        <div className="row" style={{ justifyContent: "space-between", alignItems: "center", flexWrap: "wrap", gap: "10px 12px", margin: 0 }}>
          <div style={{ flex: "1 1 220px", minWidth: 0 }}>
            <strong style={{ fontSize: 15 }}>内置 Agent 宿主机</strong>
            <div className="muted" style={{ fontSize: 12, marginTop: 2 }}>
              每台宿主机可绑定一个直连模型 API 的内置 Agent（支持 <code>post_message</code>、<code>schedule_wakeup</code> 与可选的本机读写/命令工具）。
            </div>
          </div>
          <div className="row" style={{ gap: 8, margin: 0, flexWrap: "wrap", flexShrink: 0 }}>
            <button
              type="button"
              className={cx("sup-inline-btn")}
              disabled={pairCodeBusy}
              onClick={() => void handleGeneratePairCode()}
            >
              <KeyIcon size={14} />
              <span>{pairCodeBusy ? "生成中…" : "配对无头机器"}</span>
            </button>
            <button
              type="button"
              className={cx("sup-inline-btn")}
              onClick={() => {
                void refreshAcpBootstrap().catch(() => {});
                void refreshSupervisors().catch(() => {});
              }}
              title="刷新宿主机状态"
            >
              <RefreshIcon size={14} />
              <span>刷新</span>
            </button>
          </div>
        </div>

        {pairCode && (
          <div className={cx("agent-item-card")} style={{ marginTop: 0 }}>
            <div className="row" style={{ justifyContent: "space-between", margin: 0 }}>
              <strong>
                一次性配对码：<code>{pairCode.code}</code>
              </strong>
              <button type="button" onClick={() => setPairCode(null)} aria-label="关闭配对码">
                <XIcon size={14} />
              </button>
            </div>
            {pairCode.pairedHostName ? (
              <div style={{ fontSize: 12.5, color: "var(--ok-fg)" }}>
                宿主机「{pairCode.pairedHostName}」已配对成功！
              </div>
            ) : (
              <>
                <div className="muted" style={{ fontSize: 12 }}>
                  在无头服务器运行以下 <code>chat-host</code> 命令完成配对（{Math.round(pairCode.expiresIn / 60)} 分钟内有效）：
                </div>
                <div className={cx("push-url")}>
                  <code className={cx("push-url-text")}>{pairCliCmd}</code>
                  <button
                    type="button"
                    onClick={() => {
                      void navigator.clipboard?.writeText(pairCliCmd).then(() => setCopiedPairCmd(true));
                    }}
                  >
                    {copiedPairCmd ? "已复制" : "复制命令"}
                  </button>
                </div>
              </>
            )}
          </div>
        )}

        {s.acpHosts.length === 0 ? (
          <div className="muted" style={{ fontSize: 13, padding: "12px 0" }}>
            暂无已配对的宿主机。
            {desktop
              ? "可点击上方「配对本机」，或生成配对码连接其他电脑。"
              : "可点击上方「配对无头机器」在远程电脑通过 chat-host 接入。"}
          </div>
        ) : (
          <div style={{ display: "flex", flexDirection: "column", gap: 10 }}>
            {s.acpHosts.map((h) => {
              const role = hostRoles[h.id] ?? h.my_role;
              const isOwner = !role || role === "owner";
              const isLocal = isLocalAcpHost(h.id);
              const expanded = !collapsedHosts.has(h.id);
              const toggleExpanded = () => {
                setCollapsedHosts((prev) => {
                  const next = new Set(prev);
                  if (next.has(h.id)) next.delete(h.id);
                  else next.add(h.id);
                  return next;
                });
              };
              return (
                <div key={h.id} className={cx("host-group-card")} data-testid={`host-card-${h.id}`}>
                  <InteractiveRow
                    className={cx("host-group-head")}
                    triggerClassName={cx("host-group-trigger")}
                    ariaExpanded={expanded}
                    triggerLabel={`展开或收起 @${h.name}`}
                    onActivate={toggleExpanded}
                    actions={
                      <>
                        {renamingHostId === h.id && (
                          <div className="row" style={{ gap: 6, margin: 0 }}>
                            <input
                              value={hostNameDraft}
                              onChange={(e) => setHostNameDraft(e.target.value)}
                              placeholder="新的宿主机名称"
                              maxLength={64}
                              onKeyDown={(e) => {
                                if (e.key === "Enter") void handleRenameHost(h);
                              }}
                            />
                            <button
                              type="button"
                              className="primary"
                              onClick={() => void handleRenameHost(h)}
                            >
                              保存
                            </button>
                            <button type="button" onClick={() => setRenamingHostId(null)}>
                              取消
                            </button>
                          </div>
                        )}
                        <div className={cx("row host-group-actions")}>
                          {h.supervisor && (
                            <button
                              type="button"
                              className={cx("sup-nowrap-btn")}
                              onClick={() => void handleOpenSupervisorDm(h.supervisor!.bot_user_id)}
                            >
                              发消息
                            </button>
                          )}
                          <button
                            type="button"
                            className={cx("primary sup-nowrap-btn")}
                            data-testid={`host-config-sup-${h.id}`}
                            onClick={() => setSupHost(h)}
                          >
                            <CpuIcon size={13} />
                            <span>{h.supervisor ? "配置内置 Agent" : "启用内置 Agent"}</span>
                          </button>
                          {hostRoleRank(role) >= 3 && (
                            <button
                              type="button"
                              className={cx("sup-nowrap-btn")}
                              onClick={() => setGrantsHost(h)}
                              title="管理机器权限成员"
                            >
                              <UsersIcon />
                              <span>团队授权</span>
                            </button>
                          )}
                          {isOwner && (
                            <>
                              <button
                                type="button"
                                className={cx("sup-inline-btn")}
                                aria-label="重命名宿主机"
                                title="重命名宿主机"
                                onClick={() => {
                                  setRenamingHostId(h.id);
                                  setHostNameDraft(h.name);
                                }}
                              >
                                <EditIcon />
                                <span>重命名</span>
                              </button>
                              <button
                                type="button"
                                className={cx("danger sup-inline-btn")}
                                aria-label="移除宿主机"
                                title="移除宿主机"
                                onClick={() => void handleDeleteHost(h)}
                              >
                                <TrashIcon size={14} />
                              </button>
                            </>
                          )}
                        </div>
                      </>
                    }
                  >
                    <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
                      <span
                        style={{
                          width: 8,
                          height: 8,
                          borderRadius: "50%",
                          background: h.online ? "var(--ok-fg, #10b981)" : "var(--text-muted)",
                          flexShrink: 0,
                        }}
                      />
                      <span>@{h.name}</span>
                      {isLocal && <span className="acp-chip">本机</span>}
                      {role && (
                        <span className={cx(`acp-chip${role === "owner" ? " sup-role-owner" : ""}`)}>
                          {hostRoleLabel(role)}
                        </span>
                      )}
                      {h.supervisor && (
                        <span className={cx("acp-chip sup-brief-chip")}>
                          {h.supervisor.display_name}
                          {h.supervisor.disabled ? "（已停用）" : ""}
                        </span>
                      )}
                      <span className="muted" style={{ fontSize: 11.5, fontWeight: 400 }}>
                        {h.os || "Host"} · {h.online ? "在线" : "离线"}
                      </span>
                    </div>
                  </InteractiveRow>

                  {expanded && (
                    <div className={cx("host-group-body")} style={{ paddingTop: 10 }}>
                      <div className="muted" style={{ fontSize: 12 }}>
                        {h.supervisor
                          ? `已绑定内置 Agent：${h.supervisor.display_name}（@${h.supervisor.username}）`
                          : "尚未创建内置 Agent，点击「启用内置 Agent」绑定直连模型与本机原生工具。"}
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
        <LazyErrorBoundary label="主机权限" onDismiss={() => setGrantsHost(null)}>
          <Suspense fallback={<LazyFallback label="正在加载权限配置…" />}>
            <HostGrantsModal host={liveGrantsHost} onClose={() => setGrantsHost(null)} />
          </Suspense>
        </LazyErrorBoundary>
      )}

      {liveSupHost && (
        <LazyErrorBoundary label="内置 Agent 配置" onDismiss={() => setSupHost(null)}>
          <Suspense fallback={<LazyFallback label="加载内置 Agent 配置…" />}>
            <SupervisorConfigModal host={liveSupHost} onClose={() => setSupHost(null)} />
          </Suspense>
        </LazyErrorBoundary>
      )}
    </div>
  );
}
