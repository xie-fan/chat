import { useCallback, useEffect, useMemo, useState } from "react";
import { acp, supervisors } from "../../api";
import { mergeSessionTurns, setState, useApp } from "../../store";
import type { AcpTurn, SupervisorTaskView } from "../../types";
import { subscribeAcpSession, unsubscribeAcpSession } from "../../ws";
import { confirmDialog } from "../Modal";
import {
  AcpTurnItem,
  groupTurnsForDisplay,
  ProcessGroupCard,
} from "../acp/AcpTurnView";
import {
  ChevronLeftIcon,
  ChevronRightIcon,
  CpuIcon,
  GitBranchIcon,
  RefreshIcon,
  TerminalIcon,
  XIcon,
} from "../icons";
import {
  fmtElapsedMs,
  hostRoleRank,
  isTaskActive,
  progressKindLabel,
  taskStateMeta,
} from "./supervisorMeta";

type FilterTab = "all" | "active" | "waiting" | "done";
type DetailTab = "overview" | "worker" | "brain";

export interface SupervisorTaskDrawerProps {
  conversationId?: string | null;
  hostId?: string | null;
  initialTaskId?: string | null;
  onClose: () => void;
}

function fmtShortTime(iso?: string | null): string {
  if (!iso) return "";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return "";
  return d.toLocaleString(undefined, {
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
}

function SessionTurnsViewer({
  sessionId,
  emptyText,
  canOperate,
  onJumpAcp,
}: {
  sessionId: string;
  emptyText: string;
  canOperate: boolean;
  onJumpAcp?: () => void;
}) {
  const s = useApp();
  const [loading, setLoading] = useState(false);
  const [hasMore, setHasMore] = useState(false);
  const [err, setErr] = useState("");

  const session = useMemo(
    () => s.acpSessions.find((x) => x.id === sessionId) ?? null,
    [s.acpSessions, sessionId],
  );
  const turns: AcpTurn[] = session?.turns ?? [];
  const loaded = Boolean(s.acpTurnsLoaded[sessionId]);

  useEffect(() => {
    subscribeAcpSession(sessionId);
    return () => unsubscribeAcpSession(sessionId);
  }, [sessionId]);

  const loadPage = useCallback(
    async (beforeSeq?: number) => {
      setLoading(true);
      setErr("");
      try {
        const page = await acp.getSessionTurns(sessionId, {
          beforeSeq,
          limit: 60,
        });
        setHasMore(page.has_more);
        setState((cur) => mergeSessionTurns(cur, page));
      } catch (e) {
        setErr(e instanceof Error ? e.message : "加载执行记录失败");
      } finally {
        setLoading(false);
      }
    },
    [sessionId],
  );

  useEffect(() => {
    if (!loaded) {
      void loadPage();
    }
  }, [loaded, loadPage]);

  const entries = useMemo(() => groupTurnsForDisplay(turns), [turns]);

  const handleDownload = useCallback((id: string, fileName: string) => {
    void acp.downloadFile(id, fileName).catch((e) => {
      setErr(e instanceof Error ? e.message : "下载附件失败");
    });
  }, []);

  const handleReplyPermission = useCallback(
    (
      turnId: string,
      opt: "allow_once" | "allow_always" | "reject_once" | "reject_always",
    ) => {
      if (!canOperate) {
        setErr("仅主机 Owner / Operator 可审批权限请求");
        return;
      }
      setErr("");
      void acp.replyPermission(turnId, opt).catch((e) => {
        setErr(e instanceof Error ? e.message : "提交审批失败");
      });
    },
    [canOperate],
  );

  return (
    <div className="sup-turns-wrap">
      <div className="sup-turns-toolbar">
        <span className="muted" style={{ fontSize: 12 }}>
          {session?.running ? "实时流式同步中…" : `共 ${turns.length} 条记录`}
        </span>
        <div className="row" style={{ gap: 6 }}>
          <button
            type="button"
            className="btn-ghost sup-mini-btn"
            disabled={loading}
            onClick={() => void loadPage()}
          >
            <RefreshIcon size={12} /> 刷新
          </button>
          {onJumpAcp && (
            <button
              type="button"
              className="btn-ghost sup-mini-btn"
              onClick={onJumpAcp}
            >
              在 ACP 工作区打开
            </button>
          )}
        </div>
      </div>

      {err && <div className="auth-err">{err}</div>}

      {hasMore && turns.length > 0 && (
        <button
          type="button"
          className="btn-ghost sup-load-more"
          disabled={loading}
          onClick={() => void loadPage(turns[0].seq)}
        >
          {loading ? "加载中…" : "加载更早记录"}
        </button>
      )}

      {loading && turns.length === 0 ? (
        <div className="muted sup-empty-pad">正在加载执行过程…</div>
      ) : entries.length === 0 ? (
        <div className="muted sup-empty-pad">{emptyText}</div>
      ) : (
        <div className="sup-turns-list">
          {entries.map((entry) =>
            entry.kind === "turn" ? (
              <AcpTurnItem
                key={entry.turn.id}
                turn={entry.turn}
                onDownloadAttachment={handleDownload}
                onReplyPermission={handleReplyPermission}
              />
            ) : (
              <ProcessGroupCard
                key={entry.id}
                turns={entry.turns}
                onDownloadAttachment={handleDownload}
                onReplyPermission={handleReplyPermission}
              />
            ),
          )}
        </div>
      )}
    </div>
  );
}

export default function SupervisorTaskDrawer({
  conversationId,
  hostId,
  initialTaskId,
  onClose,
}: SupervisorTaskDrawerProps) {
  const s = useApp();
  const [filter, setFilter] = useState<FilterTab>("all");
  const [selectedId, setSelectedId] = useState<string | null>(initialTaskId ?? null);
  const [detailTab, setDetailTab] = useState<DetailTab>("overview");
  const [loadingList, setLoadingList] = useState(false);
  const [loadingDetail, setLoadingDetail] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const [err, setErr] = useState("");

  useEffect(() => {
    setSelectedId(initialTaskId ?? null);
    setDetailTab("overview");
  }, [initialTaskId]);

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

  const upsertTasksIntoStore = useCallback((items: SupervisorTaskView[]) => {
    if (items.length === 0) return;
    setState((cur) => {
      const byId = new Map<string, SupervisorTaskView>();
      for (const t of cur.supervisorTasks) byId.set(t.id, t);
      for (const t of items) byId.set(t.id, t);
      const next = Array.from(byId.values()).sort(
        (a, b) => Date.parse(b.updated_at) - Date.parse(a.updated_at),
      );
      return { supervisorTasks: next };
    });
  }, []);

  const refreshList = useCallback(async () => {
    setLoadingList(true);
    setErr("");
    try {
      const rows = await supervisors.listAllTasks({
        conversationId: conversationId ?? undefined,
        limit: 80,
      });
      upsertTasksIntoStore(rows);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "加载任务列表失败");
    } finally {
      setLoadingList(false);
    }
  }, [conversationId, upsertTasksIntoStore]);

  useEffect(() => {
    void refreshList();
  }, [refreshList]);

  useEffect(() => {
    if (!selectedId) return;
    let alive = true;
    setLoadingDetail(true);
    setErr("");
    void supervisors
      .getTask(selectedId)
      .then((t) => {
        if (alive) upsertTasksIntoStore([t]);
      })
      .catch((e) => {
        if (alive) setErr(e instanceof Error ? e.message : "无权查看或任务不存在");
      })
      .finally(() => {
        if (alive) setLoadingDetail(false);
      });
    return () => {
      alive = false;
    };
  }, [selectedId, upsertTasksIntoStore]);

  const scopedTasks = useMemo(() => {
    return s.supervisorTasks.filter((t) => {
      if (conversationId && t.conversation_id !== conversationId) return false;
      if (hostId && t.host_id !== hostId) return false;
      return true;
    });
  }, [s.supervisorTasks, conversationId, hostId]);

  const filteredTasks = useMemo(() => {
    return scopedTasks.filter((t) => {
      if (filter === "active") return isTaskActive(t.state);
      if (filter === "waiting") return t.state === "waiting_permission";
      if (filter === "done") return !isTaskActive(t.state);
      return true;
    });
  }, [scopedTasks, filter]);

  const selectedTask = useMemo(
    () => (selectedId ? s.supervisorTasks.find((t) => t.id === selectedId) ?? null : null),
    [s.supervisorTasks, selectedId],
  );

  const selectedHost = useMemo(
    () =>
      selectedTask
        ? s.acpHosts.find((h) => h.id === selectedTask.host_id) ?? null
        : null,
    [s.acpHosts, selectedTask],
  );

  const canOperate = hostRoleRank(selectedHost?.my_role) >= 2;

  const handleCancel = async (task: SupervisorTaskView) => {
    if (
      !(await confirmDialog(
        task.child_count > 0
          ? `确定取消任务「${task.title}」？其下 ${task.child_count} 个子委派任务也会级联取消。`
          : `确定取消任务「${task.title}」？`,
        { danger: true, okText: "取消任务" },
      ))
    ) {
      return;
    }
    setCancelling(true);
    setErr("");
    try {
      const updated = await supervisors.cancelTask(task.id, "用户手动取消");
      upsertTasksIntoStore([updated]);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "取消任务失败");
    } finally {
      setCancelling(false);
    }
  };

  const jumpToAcpSession = (task: SupervisorTaskView, sessionId: string) => {
    setState({
      tab: "agents",
      activeAcpHostId: task.host_id,
      activeAcpWorkspaceId: task.acp_workspace_id ?? null,
      activeAcpSessionId: sessionId,
    });
    onClose();
  };

  return (
    <div className="sup-drawer-mask" onClick={onClose}>
      <aside
        className="sup-drawer"
        role="dialog"
        aria-modal="true"
        aria-label="主管任务抽屉"
        data-testid="supervisor-task-drawer"
        onClick={(e) => e.stopPropagation()}
      >
        <header className="sup-drawer-head">
          <div className="row" style={{ gap: 8, minWidth: 0 }}>
            {selectedId ? (
              <button
                type="button"
                className="icon-btn"
                title="返回任务列表"
                aria-label="返回任务列表"
                onClick={() => {
                  setSelectedId(null);
                  setDetailTab("overview");
                  setErr("");
                }}
              >
                <ChevronLeftIcon size={16} />
              </button>
            ) : (
              <CpuIcon size={16} />
            )}
            <h3 className="sup-drawer-title">
              {selectedTask ? selectedTask.title : "主管任务"}
            </h3>
          </div>
          <div className="row" style={{ gap: 4 }}>
            {!selectedId && (
              <button
                type="button"
                className="icon-btn"
                title="刷新列表"
                aria-label="刷新列表"
                disabled={loadingList}
                onClick={() => void refreshList()}
              >
                <RefreshIcon size={14} />
              </button>
            )}
            <button
              type="button"
              className="icon-btn"
              title="关闭"
              aria-label="关闭"
              onClick={onClose}
            >
              <XIcon size={16} />
            </button>
          </div>
        </header>

        {err && (
          <div style={{ padding: "8px 16px 0" }}>
            <div className="auth-err">{err}</div>
          </div>
        )}

        {!selectedId ? (
          <>
            <div className="sup-filter-bar" role="tablist" aria-label="任务状态筛选">
              {(
                [
                  ["all", `全部 (${scopedTasks.length})`],
                  ["active", `进行中 (${scopedTasks.filter((t) => isTaskActive(t.state)).length})`],
                  [
                    "waiting",
                    `待审批 (${scopedTasks.filter((t) => t.state === "waiting_permission").length})`,
                  ],
                  ["done", `已结束 (${scopedTasks.filter((t) => !isTaskActive(t.state)).length})`],
                ] as const
              ).map(([k, label]) => (
                <button
                  key={k}
                  type="button"
                  role="tab"
                  aria-selected={filter === k}
                  className={`sup-tab-btn${filter === k ? " on" : ""}`}
                  onClick={() => setFilter(k)}
                >
                  {label}
                </button>
              ))}
            </div>

            <div className="sup-drawer-body">
              {loadingList && scopedTasks.length === 0 ? (
                <div className="muted sup-empty-pad">正在加载主管任务…</div>
              ) : filteredTasks.length === 0 ? (
                <div className="muted sup-empty-pad">当前筛选下暂无主管任务</div>
              ) : (
                <div className="sup-task-list">
                  {filteredTasks.map((t) => {
                    const meta = taskStateMeta(t.state);
                    const active = isTaskActive(t.state);
                    const lastProg = t.progress[t.progress.length - 1];
                    return (
                      <button
                        key={t.id}
                        type="button"
                        className="sup-task-row"
                        onClick={() => {
                          setSelectedId(t.id);
                          setDetailTab("overview");
                        }}
                      >
                        <div className="row between" style={{ gap: 8 }}>
                          <span className="sup-task-row-title">{t.title}</span>
                          <span className={`sup-state-pill tone-${meta.tone}`}>
                            {active && <i className="sup-state-dot" aria-hidden="true" />}
                            {meta.label}
                          </span>
                        </div>
                        <div className="sup-task-row-sub">
                          <span>
                            {t.supervisor_name} · @{t.host_name}
                          </span>
                          {t.agent_name && <span>· {t.agent_name}</span>}
                          {t.hop_depth > 0 && <span>· 跨机 L{t.hop_depth}</span>}
                          <span style={{ marginLeft: "auto" }}>
                            {fmtShortTime(t.updated_at)}
                          </span>
                        </div>
                        {lastProg && (
                          <div className="sup-task-row-prog">{lastProg.summary}</div>
                        )}
                      </button>
                    );
                  })}
                </div>
              )}
            </div>
          </>
        ) : loadingDetail && !selectedTask ? (
          <div className="sup-drawer-body">
            <div className="muted sup-empty-pad">正在加载任务详情…</div>
          </div>
        ) : !selectedTask ? (
          <div className="sup-drawer-body">
            <div className="muted sup-empty-pad">未找到该任务或无权限查看。</div>
          </div>
        ) : (
          <>
            <div className="sup-detail-subhead">
              <div className="sup-detail-chips">
                {(() => {
                  const meta = taskStateMeta(selectedTask.state);
                  return (
                    <span className={`sup-state-pill tone-${meta.tone}`}>
                      {isTaskActive(selectedTask.state) && (
                        <i className="sup-state-dot" aria-hidden="true" />
                      )}
                      {meta.label}
                    </span>
                  );
                })()}
                <span className="acp-chip">
                  {selectedTask.supervisor_name} (@{selectedTask.host_name})
                </span>
                {selectedTask.agent_name && (
                  <span className="acp-chip">{selectedTask.agent_name}</span>
                )}
                {selectedTask.resumed_state && (
                  <span className="acp-chip" title="Worker 会话复用状态">
                    {selectedTask.resumed_state === "resumed" ? "热复用" : "新会话"}
                  </span>
                )}
                {selectedTask.worktree_branch && (
                  <span className="acp-chip">
                    <GitBranchIcon size={11} /> {selectedTask.worktree_branch}
                  </span>
                )}
                {selectedTask.hop_depth > 0 && (
                  <span className="acp-chip">跨机深度 {selectedTask.hop_depth}</span>
                )}
              </div>

              <div className="row between" style={{ gap: 8, marginTop: 8 }}>
                <span className="muted" style={{ fontSize: 12 }}>
                  预算：唤醒 {selectedTask.budget.used_wakeups}/
                  {selectedTask.budget.max_wakeups} · Worker{" "}
                  {selectedTask.budget.used_workers}/{selectedTask.budget.max_workers}
                  {selectedTask.child_count > 0 &&
                    ` · 子任务 ${selectedTask.child_count}`}
                </span>
                {isTaskActive(selectedTask.state) && canOperate && (
                  <button
                    type="button"
                    className="danger sup-mini-btn"
                    disabled={cancelling}
                    onClick={() => void handleCancel(selectedTask)}
                  >
                    {cancelling ? "取消中…" : "取消任务"}
                  </button>
                )}
              </div>
            </div>

            <div className="sup-filter-bar" role="tablist" aria-label="任务详情视图">
              <button
                type="button"
                role="tab"
                aria-selected={detailTab === "overview"}
                className={`sup-tab-btn${detailTab === "overview" ? " on" : ""}`}
                onClick={() => setDetailTab("overview")}
              >
                概览与交接
              </button>
              {selectedTask.acp_session_id && (
                <button
                  type="button"
                  role="tab"
                  aria-selected={detailTab === "worker"}
                  className={`sup-tab-btn${detailTab === "worker" ? " on" : ""}`}
                  onClick={() => setDetailTab("worker")}
                >
                  Worker 过程
                </button>
              )}
              {selectedTask.brain_session_id && (
                <button
                  type="button"
                  role="tab"
                  aria-selected={detailTab === "brain"}
                  className={`sup-tab-btn${detailTab === "brain" ? " on" : ""}`}
                  onClick={() => setDetailTab("brain")}
                >
                  主管推理
                </button>
              )}
            </div>

            <div className="sup-drawer-body">
              {detailTab === "overview" && (
                <div className="sup-overview">
                  {selectedTask.cancel_reason && (
                    <div className="sup-section sup-notice-err">
                      <strong>取消/终止原因：</strong>
                      {selectedTask.cancel_reason}
                    </div>
                  )}

                  <details className="sup-section sup-details">
                    <summary className="sup-sec-summary">
                      <ChevronRightIcon size={13} className="sup-chev" />
                      <span>原始指令（原文）</span>
                      <span className="muted" style={{ marginLeft: "auto", fontSize: 11.5 }}>
                        {fmtShortTime(selectedTask.created_at)}
                      </span>
                    </summary>
                    <pre className="sup-pre">{selectedTask.origin_prompt}</pre>
                  </details>

                  {selectedTask.plan.length > 0 && (
                    <section className="sup-section">
                      <h4 className="sup-sec-title">执行计划</h4>
                      <ul className="sup-plan-list">
                        {selectedTask.plan.map((step, i) => (
                          <li key={i} className={`sup-plan-item is-${step.state}`}>
                            <span className="sup-plan-mark" aria-hidden="true">
                              {step.state === "done"
                                ? "✓"
                                : step.state === "active"
                                  ? "●"
                                  : "○"}
                            </span>
                            <span>{step.label}</span>
                          </li>
                        ))}
                      </ul>
                    </section>
                  )}

                  {selectedTask.progress.length > 0 && (
                    <section className="sup-section">
                      <h4 className="sup-sec-title">Worker 进度汇报</h4>
                      <ul className="sup-prog-list">
                        {selectedTask.progress.map((p, i) => {
                          const k = progressKindLabel(p.kind);
                          return (
                            <li key={i} className="sup-prog-item">
                              <span className={`sup-state-pill tone-${k.tone}`}>
                                {k.label}
                              </span>
                              <span className="sup-prog-text">{p.summary}</span>
                              {p.ts && (
                                <span className="muted sup-prog-ts">
                                  {fmtShortTime(p.ts)}
                                </span>
                              )}
                            </li>
                          );
                        })}
                      </ul>
                    </section>
                  )}

                  {selectedTask.handover && (
                    <section className="sup-section">
                      <h4 className="sup-sec-title">交接摘要 (Handover)</h4>
                      {selectedTask.handover.error && (
                        <div className="auth-err" style={{ marginBottom: 8 }}>
                          {selectedTask.handover.error}
                        </div>
                      )}
                      {selectedTask.handover.facts && (
                        <div className="sup-facts">
                          <div className="sup-detail-chips" style={{ marginBottom: 8 }}>
                            {selectedTask.handover.facts.branch && (
                              <span className="acp-chip">
                                <GitBranchIcon size={11} />{" "}
                                {selectedTask.handover.facts.branch}
                              </span>
                            )}
                            {selectedTask.handover.facts.commit && (
                              <span className="acp-chip mono-code">
                                {selectedTask.handover.facts.commit.slice(0, 10)}
                              </span>
                            )}
                            {selectedTask.handover.facts.duration_ms != null && (
                              <span className="acp-chip">
                                耗时 {fmtElapsedMs(selectedTask.handover.facts.duration_ms)}
                              </span>
                            )}
                            {selectedTask.handover.facts.changed_files && (
                              <span className="acp-chip">
                                变更 {selectedTask.handover.facts.changed_files.length} 个文件
                              </span>
                            )}
                          </div>

                          {selectedTask.handover.facts.diffstat &&
                            selectedTask.handover.facts.diffstat.length > 0 && (
                              <div className="sup-diffstat">
                                {selectedTask.handover.facts.diffstat.map((d, i) => (
                                  <div key={i} className="sup-diff-row mono-code">
                                    <span className="sup-diff-file" title={d.file}>
                                      {d.file}
                                    </span>
                                    <span className="sup-diff-add">+{d.added}</span>
                                    <span className="sup-diff-del">-{d.removed}</span>
                                  </div>
                                ))}
                              </div>
                            )}

                          {selectedTask.handover.facts.commands &&
                            selectedTask.handover.facts.commands.length > 0 && (
                              <div className="sup-cmd-list">
                                {selectedTask.handover.facts.commands.map((c, i) => (
                                  <div key={i} className="sup-cmd-row mono-code">
                                    <TerminalIcon size={12} />
                                    <span className="sup-cmd-text" title={c.command}>
                                      {c.command}
                                    </span>
                                    {c.exit_code != null && (
                                      <span
                                        className={`acp-mini-badge${c.exit_code !== 0 ? " is-err" : ""}`}
                                      >
                                        exit {c.exit_code}
                                      </span>
                                    )}
                                  </div>
                                ))}
                              </div>
                            )}
                        </div>
                      )}

                      {selectedTask.handover.narrative && (
                        <pre className="sup-pre" style={{ marginTop: 8 }}>
                          {selectedTask.handover.narrative}
                        </pre>
                      )}
                    </section>
                  )}

                  {selectedTask.acp_session_id && (
                    <div className="row" style={{ gap: 8 }}>
                      <button
                        type="button"
                        className="btn-accent"
                        onClick={() => setDetailTab("worker")}
                      >
                        查看 Worker 过程
                      </button>
                      <button
                        type="button"
                        className="btn-ghost"
                        onClick={() =>
                          jumpToAcpSession(selectedTask, selectedTask.acp_session_id!)
                        }
                      >
                        在 ACP 工作区打开
                      </button>
                    </div>
                  )}
                </div>
              )}

              {detailTab === "worker" && selectedTask.acp_session_id && (
                <SessionTurnsViewer
                  sessionId={selectedTask.acp_session_id}
                  emptyText="Worker 尚未产出执行记录。"
                  canOperate={canOperate}
                  onJumpAcp={() =>
                    jumpToAcpSession(selectedTask, selectedTask.acp_session_id!)
                  }
                />
              )}

              {detailTab === "brain" && selectedTask.brain_session_id && (
                <SessionTurnsViewer
                  sessionId={selectedTask.brain_session_id}
                  emptyText="主管尚未记录内部推理过程。"
                  canOperate={false}
                />
              )}
            </div>
          </>
        )}
      </aside>
    </div>
  );
}
