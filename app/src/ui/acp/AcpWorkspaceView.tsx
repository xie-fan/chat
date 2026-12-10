import { Suspense, useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import { isDesktopShell } from "../../api";
import { getLocalAcpHostId } from "../../acpHost";
import { hostBridge } from "../../hostBridge";
import { useShallow } from "zustand/react/shallow";
import {
  getActiveDirectSessionId,
  nextDirectDetailRequestGen,
  setActiveDirectSessionId,
  setDirectTurnsDetail,
  setState,
  useAppStore,
} from "../../store";
import type { AcpPermissionPolicy, DirectSessionView } from "../../types";
import {
  CpuIcon,
  FolderIcon,
  GearIcon,
  PlusIcon,
  RefreshIcon,
  SendIcon,
  TrashIcon,
  XIcon,
} from "../icons";
import { confirmDialog } from "../Modal";
import {
  formatThinkingOptionLabel,
  isPiPreset,
  presetMeta,
  resolveAgentThinkingOptions,
} from "../supervisor/supervisorMeta";
import {
  AcpTurnItem,
  groupTurnsForDisplay,
  ProcessGroupCard,
} from "./AcpTurnView";
import { bindStyles } from "../../styles/cx";
import styles from "./AcpWorkspaceView.module.css";

import { LazyErrorBoundary, retryableLazy } from "../LazyErrorBoundary";

const DirPickerModal = retryableLazy(() => import("../supervisor/DirPickerModal"));
const SubagentDrawer = retryableLazy(() => import("../supervisor/SubagentDrawer"));
const SupervisorConfigModal = retryableLazy(() => import("../supervisor/SupervisorConfigModal"));

const cx = bindStyles(styles);

/**
 * 桌面端专属本机直连 Agent 页（ADR-003 Switch 1）：
 * - Web / 移动端隐藏此 Tab；
 * - 直接读写本机宿主 SQLite（`direct_sessions` / `direct_turns`），零云端往返、断网可用；
 * - 日常协作推荐直接在聊天窗与机器主管对话，此处提供高级直连调试与身份/项目配置快捷入口。
 */
export default function AcpWorkspaceView() {
  const s = useAppStore(
    useShallow((st) => ({
      acpHosts: st.acpHosts,
      acpSettings: st.acpSettings,
      directSessions: st.directSessions,
      directTurns: st.directTurns,
      localAgents: st.localAgents,
      localProjects: st.localProjects,
    })),
  );
  const rawIdPrefix = useId();
  const idPrefix = rawIdPrefix.replace(/[^a-zA-Z0-9_-]/g, "");
  const desktop = isDesktopShell();
  const scrollRef = useRef<HTMLDivElement>(null);

  const [activeId, setActiveId] = useState<string | null>(
    () => s.directSessions[0]?.id ?? null,
  );
  const [creating, setCreating] = useState(false);
  const [newAgentId, setNewAgentId] = useState("");
  const [newCwd, setNewCwd] = useState("");
  const [newTitle, setNewTitle] = useState("");
  const [promptText, setPromptText] = useState("");
  const [modelOverride, setModelOverride] = useState("");
  const [thinkingLevel, setThinkingLevel] = useState("high");
  const [permPolicy, setPermPolicy] = useState<AcpPermissionPolicy>("auto_read");
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  const [showSubagents, setShowSubagents] = useState(false);
  const [showSupConfig, setShowSupConfig] = useState(false);
  const [showDirPicker, setShowDirPicker] = useState(false);

  const localHostId = getLocalAcpHostId();
  const localHost = useMemo(
    () =>
      (localHostId ? s.acpHosts.find((h) => h.id === localHostId) : undefined) ??
      s.acpHosts[0] ??
      null,
    [s.acpHosts, localHostId],
  );

  const refreshAll = useCallback(async () => {
    if (!desktop) return;
    setErr("");
    try {
      const [agents, projects, sessions] = await Promise.all([
        hostBridge.listAgents(),
        hostBridge.listProjects(),
        hostBridge.listDirectSessions(),
      ]);
      setState({
        localAgents: agents,
        localProjects: projects,
        directSessions: sessions,
      });
      setActiveId((prev) =>
        prev && sessions.some((x) => x.id === prev) ? prev : (sessions[0]?.id ?? null),
      );
      setNewAgentId((prev) => prev || agents[0]?.id || "");
      setNewCwd((prev) => prev || projects[0]?.path || "");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "读取本机 Agent 数据失败");
    }
  }, [desktop]);

  useEffect(() => {
    void refreshAll();
  }, [refreshAll]);

  const activeSession: DirectSessionView | null = useMemo(
    () => s.directSessions.find((x) => x.id === activeId) ?? null,
    [s.directSessions, activeId],
  );
  const activeAgent = useMemo(
    () =>
      activeSession
        ? s.localAgents.find((a) => a.id === activeSession.agent_id) ?? null
        : null,
    [s.localAgents, activeSession],
  );
  const turns = useMemo(
    () => (activeSession ? s.directTurns[activeSession.id] ?? activeSession.turns ?? [] : []),
    [activeSession, s.directTurns],
  );
  const grouped = useMemo(() => groupTurnsForDisplay(turns), [turns]);

  useEffect(() => {
    const id = desktop ? (activeSession?.id ?? null) : null;
    setActiveDirectSessionId(id);
    return () => {
      if (id && getActiveDirectSessionId() === id) {
        setActiveDirectSessionId(null);
      }
    };
  }, [desktop, activeSession?.id]);

  useEffect(() => {
    if (!desktop || !activeSession) return;
    const targetSessionId = activeSession.id;
    const reqGen = nextDirectDetailRequestGen();
    let cancelled = false;
    setModelOverride(activeSession.selected_model || activeAgent?.default_model || "");
    setThinkingLevel(activeSession.thinking_level || "high");
    setPermPolicy(activeSession.permission_policy || "auto_read");
    void hostBridge
      .getDirectTurns(targetSessionId)
      .then((rows) => {
        if (cancelled) return;
        setDirectTurnsDetail(targetSessionId, rows, { requestGen: reqGen });
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [desktop, activeSession?.id, activeAgent?.default_model]);

  useEffect(() => {
    const el = scrollRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [turns.length, activeSession?.id]);

  if (!desktop) {
    return (
      <main className={cx("acp-empty-wrap")}>
        <div className={cx("empty-state")}>
          <CpuIcon size={32} />
          <div className={cx("empty-title")}>直连 Agent 仅支持桌面端</div>
          <div className={cx("empty-hint-sm")}>
            请在「会话」页直接与机器主管对话；本机直连会话仅在桌面客户端可用。
          </div>
        </div>
      </main>
    );
  }

  const handleCreateSession = async () => {
    const agentId = newAgentId || s.localAgents[0]?.id;
    const cwd = newCwd.trim();
    if (!agentId) {
      setErr("请先在「设置 → Agent」中添加至少一个本机 CLI Agent");
      return;
    }
    if (!cwd) {
      setErr("请填写或选择一个工作目录");
      return;
    }
    setBusy(true);
    setErr("");
    try {
      const ag = s.localAgents.find((a) => a.id === agentId);
      const created = await hostBridge.createDirectSession({
        agentId,
        cwd,
        title: newTitle.trim() || `${ag?.name ?? "Agent"} · ${cwd.split(/[/\\]/).pop() || cwd}`,
        model: ag?.default_model ?? "",
        thinkingLevel: "high",
        permissionPolicy: s.acpSettings.default_permission ?? "auto_read",
      });
      setState((cur) => ({
        directSessions: [created, ...cur.directSessions.filter((x) => x.id !== created.id)],
      }));
      setActiveId(created.id);
      setCreating(false);
      setNewTitle("");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "创建本机直连会话失败");
    } finally {
      setBusy(false);
    }
  };

  const handleDeleteSession = async (sess: DirectSessionView) => {
    if (
      !(await confirmDialog(`确定删除直连会话「${sess.title}」？`, {
        danger: true,
        okText: "删除",
      }))
    ) {
      return;
    }
    setErr("");
    try {
      await hostBridge.deleteDirectSession(sess.id);
      setState((cur) => {
        const next = cur.directSessions.filter((x) => x.id !== sess.id);
        const directTurns = { ...cur.directTurns };
        delete directTurns[sess.id];
        return { directSessions: next, directTurns };
      });
      if (activeId === sess.id) {
        const remaining = s.directSessions.filter((x) => x.id !== sess.id);
        setActiveId(remaining[0]?.id ?? null);
      }
    } catch (e) {
      setErr(e instanceof Error ? e.message : "删除会话失败");
    }
  };

  const handleSend = async () => {
    if (!activeSession || activeSession.running) return;
    const text = promptText.trim();
    if (!text) return;
    setBusy(true);
    setErr("");
    try {
      const userTurn = await hostBridge.startDirectPrompt({
        sessionId: activeSession.id,
        text,
        model: modelOverride.trim() || undefined,
        thinkingLevel,
        permissionPolicy: permPolicy,
      });
      setPromptText("");
      setState((cur) => ({
        directSessions: cur.directSessions.map((x) =>
          x.id === activeSession.id
            ? {
                ...x,
                running: true,
                selected_model: modelOverride.trim() || x.selected_model,
                thinking_level: thinkingLevel,
                permission_policy: permPolicy,
              }
            : x,
        ),
        directTurns: {
          ...cur.directTurns,
          [activeSession.id]: [
            ...(cur.directTurns[activeSession.id] ?? []).filter((t) => t.id !== userTurn.id),
            userTurn,
          ].sort((a, b) => a.seq - b.seq),
        },
      }));
    } catch (e) {
      setErr(e instanceof Error ? e.message : "发送本机指令失败");
    } finally {
      setBusy(false);
    }
  };

  const handleCancel = async () => {
    if (!activeSession) return;
    try {
      await hostBridge.cancelDirectPrompt(activeSession.id);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "取消失败");
    }
  };

  const handleReplyPermission = (
    turnId: string,
    opt: "allow_once" | "allow_always" | "reject_once" | "reject_always",
  ) => {
    const turn = turns.find((t) => t.id === turnId);
    const reqId = String(turn?.payload?.req_id ?? turnId);
    void hostBridge.replyDirectPermission(reqId, opt).catch((e) => {
      setErr(e instanceof Error ? e.message : "审批提交失败");
    });
  };

  const modelOptions = Array.from(
    new Set(
      [
        ...(activeAgent?.model_options ?? []),
        activeAgent?.default_model ?? "",
        modelOverride,
      ].filter(Boolean),
    ),
  );
  const thinkingCatalog = resolveAgentThinkingOptions(activeAgent, modelOverride);
  const thinkingSelectOptions = thinkingCatalog.unsupportedForModel
    ? []
    : thinkingLevel && !thinkingCatalog.options.some((o) => o.value === thinkingLevel)
      ? [
          ...thinkingCatalog.options,
          { value: thinkingLevel, label: formatThinkingOptionLabel(thinkingLevel) },
        ]
      : thinkingCatalog.options;

  return (
    <div className={cx("acp-shell")} data-drawer-host="" data-testid="acp-local-workspace">
      <aside className={cx("acp-sidebar")}>
        <div className={cx("acp-side-head")}>
          <div>
            <strong>本机直连 Agent</strong>
            <div className={cx("muted")} style={{ fontSize: 11.5 }}>
              直读本机 SQLite · 离线可用
            </div>
          </div>
          <div className={cx("row")} style={{ gap: 4 }}>
            <button
              type="button"
              className={cx("icon-btn")}
              title="刷新本机列表"
              aria-label="刷新本机列表"
              onClick={() => void refreshAll()}
            >
              <RefreshIcon size={14} />
            </button>
            <button
              type="button"
              className={cx("btn-accent sup-mini-btn")}
              onClick={() => setCreating((v) => !v)}
            >
              <PlusIcon size={13} /> 新建
            </button>
          </div>
        </div>

        <div className={cx("acp-side-shortcuts")}>
          <button
            type="button"
            className={cx("btn-ghost sup-mini-btn")}
            onClick={() => setShowSubagents(true)}
          >
            <CpuIcon size={12} /> 子代理
          </button>
          {localHost && (
            <button
              type="button"
              className={cx("btn-ghost sup-mini-btn")}
              onClick={() => setShowSupConfig(true)}
            >
              <GearIcon /> 身份与项目
            </button>
          )}
        </div>

        {creating && (
          <div className={cx("sup-fieldset")} style={{ margin: "0 10px 10px" }}>
            <div className={cx("sup-form-stack")}>
              <div className={cx("sup-field")}>
                <label htmlFor={`${idPrefix}-agent`}>本机 Agent</label>
                <select
                  id={`${idPrefix}-agent`}
                  className={cx("acp-select")}
                  value={newAgentId}
                  onChange={(e) => setNewAgentId(e.target.value)}
                >
                  {s.localAgents.length === 0 && <option value="">请先在设置页添加 Agent</option>}
                  {s.localAgents.map((a) => (
                    <option key={a.id} value={a.id}>
                      {a.name}
                      {isPiPreset(a.preset) ? " (Pi)" : ""}
                    </option>
                  ))}
                </select>
              </div>
              <div className={cx("sup-field")}>
                <label htmlFor={`${idPrefix}-cwd`}>工作目录</label>
                <div className={cx("row")} style={{ gap: 6 }}>
                  <input
                    id={`${idPrefix}-cwd`}
                    className={cx("sup-mono")}
                    style={{ flex: 1, minWidth: 0 }}
                    list={`${idPrefix}-proj-list`}
                    value={newCwd}
                    onChange={(e) => setNewCwd(e.target.value)}
                    placeholder="输入路径或点击浏览…"
                  />
                  <button
                    type="button"
                    className={cx("btn-ghost sup-mini-btn")}
                    onClick={() => setShowDirPicker(true)}
                  >
                    浏览…
                  </button>
                </div>
                <datalist id={`${idPrefix}-proj-list`}>
                  {s.localProjects.map((p) => (
                    <option key={p.id} value={p.path}>
                      {p.name}
                    </option>
                  ))}
                </datalist>
                {s.localProjects.length > 0 && (
                  <div className={cx("sup-quick-chips")}>
                    {s.localProjects.slice(0, 6).map((p) => (
                      <button
                        key={p.id}
                        type="button"
                        className={cx(`sup-pill-filter${newCwd === p.path ? " on" : ""}`)}
                        title={p.path}
                        onClick={() => setNewCwd(p.path)}
                      >
                        ★ {p.name}
                      </button>
                    ))}
                  </div>
                )}
              </div>
              <div className={cx("sup-field")}>
                <label htmlFor={`${idPrefix}-title`}>标题（可选）</label>
                <input
                  id={`${idPrefix}-title`}
                  value={newTitle}
                  onChange={(e) => setNewTitle(e.target.value)}
                  placeholder="默认按 Agent 与目录命名"
                />
              </div>
              <div className={cx("row")} style={{ gap: 6 }}>
                <button
                  type="button"
                  className={cx("btn-accent sup-mini-btn")}
                  disabled={busy || s.localAgents.length === 0}
                  onClick={() => void handleCreateSession()}
                >
                  创建会话
                </button>
                <button
                  type="button"
                  className={cx("btn-ghost sup-mini-btn")}
                  onClick={() => setCreating(false)}
                >
                  取消
                </button>
              </div>
            </div>
          </div>
        )}

        <div className={cx("acp-session-list")}>
          {s.directSessions.length === 0 ? (
            <div className={cx("muted sup-empty-pad")}>
              暂无本机直连会话。日常任务建议在「会话」中直接与机器主管对话；需要手动直连 CLI 时点右上角「新建」。
            </div>
          ) : (
            s.directSessions.map((sess) => {
              const ag = s.localAgents.find((a) => a.id === sess.agent_id);
              const pm = presetMeta(ag?.preset ?? "custom");
              const active = sess.id === activeSession?.id;
              return (
                <div
                  key={sess.id}
                  className={cx(`acp-sess-item${active ? " on" : ""}`)}
                  role="button"
                  tabIndex={0}
                  onClick={() => setActiveId(sess.id)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter" || e.key === " ") {
                      e.preventDefault();
                      setActiveId(sess.id);
                    }
                  }}
                >
                  <div className={cx("row between")} style={{ gap: 6 }}>
                    <span className={cx("acp-sess-title")}>
                        <span
                          className={cx("acp-chip")}
                          style={{ background: pm.badgeBg, color: "#fff", marginRight: 5 }}
                        >
                          {pm.shortTag}
                        </span>
                      {sess.title}
                    </span>
                    <button
                      type="button"
                      className={cx("icon-btn")}
                      title="删除会话"
                      aria-label={`删除会话 ${sess.title}`}
                      onClick={(e) => {
                        e.stopPropagation();
                        void handleDeleteSession(sess);
                      }}
                    >
                      <TrashIcon size={12} />
                    </button>
                  </div>
                  <div className={cx("muted acp-sess-cwd")} title={sess.cwd}>
                    <FolderIcon size={11} /> {sess.cwd}
                    {sess.running && <span className={cx("sup-inline-badge")} style={{ marginLeft: 6 }}>运行中</span>}
                  </div>
                </div>
              );
            })
          )}
        </div>
      </aside>

      <main className={cx("acp-main")}>
        {err && (
          <div style={{ padding: "10px 16px 0" }}>
            <div className={cx("sup-notice-err row between")} role="alert" style={{ gap: 8 }}>
              <span style={{ wordBreak: "break-word" }}>{err}</span>
              <button
                type="button"
                className={cx("btn-ghost sup-mini-btn")}
                onClick={() => void refreshAll()}
              >
                重试
              </button>
            </div>
          </div>
        )}
        {!activeSession ? (
          <div className={cx("empty-state")} style={{ margin: "auto", maxWidth: 420 }}>
            <CpuIcon size={34} />
            <div className={cx("empty-title")}>选择一个本机直连会话</div>
            <div className={cx("empty-hint-sm")}>
              此页面仅在桌面端可见，直连本机 SQLite 与 CLI 进程，不向服务端上传逐 token 流。
            </div>
            <div className={cx("row")} style={{ gap: 8, marginTop: 12 }}>
              <button
                type="button"
                className={cx("btn-accent")}
                onClick={() => setCreating(true)}
              >
                <PlusIcon size={14} /> 新建直连会话
              </button>
              <button
                type="button"
                className={cx("btn-ghost")}
                onClick={() => setState({ tab: "me" })}
              >
                管理本机 Agent
              </button>
            </div>
          </div>
        ) : (
          <>
            <header className={cx("acp-main-head")}>
              <div style={{ minWidth: 0 }}>
                <div className={cx("chat-title")}>{activeSession.title}</div>
                <div className={cx("muted")} style={{ fontSize: 12 }}>
                  {activeAgent?.name ?? "未知 Agent"} · <code className={cx("sup-mono")}>{activeSession.cwd}</code>
                </div>
              </div>
              {activeSession.running && (
                <button
                  type="button"
                  className={cx("btn-ghost sup-mini-btn")}
                  onClick={() => void handleCancel()}
                >
                  <XIcon size={12} /> 停止
                </button>
              )}
            </header>

            <div className={cx("acp-turns-scroll")} ref={scrollRef}>
              {grouped.length === 0 ? (
                <div className={cx("muted sup-empty-pad")}>输入指令直接与本机 CLI 对话…</div>
              ) : (
                grouped.map((entry) =>
                  entry.kind === "turn" ? (
                    <AcpTurnItem
                      key={entry.turn.id}
                      turn={entry.turn}
                      onDownloadAttachment={() => {}}
                      onReplyPermission={handleReplyPermission}
                    />
                  ) : (
                    <ProcessGroupCard
                      key={entry.id}
                      turns={entry.turns}
                      onDownloadAttachment={() => {}}
                      onReplyPermission={handleReplyPermission}
                    />
                  ),
                )
              )}
            </div>

            <footer className={cx("acp-composer-bar")}>
              <div className={cx("acp-composer-controls")}>
                <label htmlFor={`${idPrefix}-model`} className={cx("visually-hidden")}>
                  模型
                </label>
                <input
                  id={`${idPrefix}-model`}
                  className={cx("acp-select")}
                  list={`${idPrefix}-models`}
                  value={modelOverride}
                  onChange={(e) => setModelOverride(e.target.value)}
                  placeholder="默认模型"
                  style={{ width: 190 }}
                />
                <datalist id={`${idPrefix}-models`}>
                  {modelOptions.map((m) => (
                    <option key={m} value={m} />
                  ))}
                </datalist>

                <label htmlFor={`${idPrefix}-think`} className={cx("visually-hidden")}>
                  思考档位
                </label>
                <select
                  id={`${idPrefix}-think`}
                  className={cx("acp-select")}
                  disabled={thinkingCatalog.unsupportedForModel}
                  value={thinkingCatalog.unsupportedForModel ? "" : thinkingLevel}
                  onChange={(e) => setThinkingLevel(e.target.value)}
                >
                  {thinkingCatalog.unsupportedForModel ? (
                    <option value="">思考: 当前模型不支持</option>
                  ) : (
                    thinkingSelectOptions.map((opt) => (
                      <option key={opt.value} value={opt.value}>
                        思考: {opt.label}
                      </option>
                    ))
                  )}
                </select>

                <label htmlFor={`${idPrefix}-perm`} className={cx("visually-hidden")}>
                  权限策略
                </label>
                <select
                  id={`${idPrefix}-perm`}
                  className={cx("acp-select")}
                  value={permPolicy}
                  onChange={(e) => setPermPolicy(e.target.value as AcpPermissionPolicy)}
                >
                  <option value="ask">每次询问</option>
                  <option value="auto_read">自动允许只读</option>
                  <option value="allow_all">完全自动</option>
                </select>
              </div>
              <div className={cx("acp-composer-input-row")}>
                <label htmlFor={`${idPrefix}-prompt`} className={cx("visually-hidden")}>
                  输入直连指令
                </label>
                <textarea
                  id={`${idPrefix}-prompt`}
                  rows={2}
                  value={promptText}
                  onChange={(e) => setPromptText(e.target.value)}
                  placeholder="输入指令（Ctrl+Enter 发送）…"
                  onKeyDown={(e) => {
                    if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
                      e.preventDefault();
                      void handleSend();
                    }
                  }}
                />
                <button
                  type="button"
                  className={cx("btn-accent")}
                  disabled={busy || activeSession.running || !promptText.trim()}
                  onClick={() => void handleSend()}
                >
                  <SendIcon size={14} /> 发送
                </button>
              </div>
            </footer>
          </>
        )}
      </main>

      {showSubagents && (
        <LazyErrorBoundary label="子代理面板" onDismiss={() => setShowSubagents(false)}>
          <Suspense fallback={null}>
            <SubagentDrawer
              hostId={localHost?.id ?? localHostId}
              onClose={() => setShowSubagents(false)}
            />
          </Suspense>
        </LazyErrorBoundary>
      )}
      {showSupConfig && localHost && (
        <LazyErrorBoundary label="主管配置" onDismiss={() => setShowSupConfig(false)}>
          <Suspense fallback={null}>
            <SupervisorConfigModal
              host={localHost}
              initialTab="identities"
              onClose={() => setShowSupConfig(false)}
            />
          </Suspense>
        </LazyErrorBoundary>
      )}
      {showDirPicker && (
        <LazyErrorBoundary label="目录选择" onDismiss={() => setShowDirPicker(false)}>
          <Suspense fallback={null}>
            <DirPickerModal
              title="选择直连会话工作目录"
              initialPath={newCwd || s.localProjects[0]?.path || ""}
              favorites={s.localProjects}
              onSelect={(p) => setNewCwd(p)}
              onClose={() => setShowDirPicker(false)}
            />
          </Suspense>
        </LazyErrorBoundary>
      )}
    </div>
  );
}
