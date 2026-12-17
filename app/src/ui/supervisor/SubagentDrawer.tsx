import { bindStyles } from "../../styles/cx";
import styles from "./supervisor.module.css";
import { useCallback, useEffect, useId, useMemo, useState } from "react";
import { supervisors as supervisorsApi } from "../../api";
import { hostBridge } from "../../hostBridge";
import { isLocalAcpHost } from "../../acpHost";
import { useShallow } from "zustand/react/shallow";
import { useAppStore } from "../../store";
import type { BrainRunDetailView, SupervisorView } from "../../types";
import { CpuIcon, RefreshIcon, XIcon } from "../icons";
import {
  brainEventKindLabel,
  brainStatusMeta,
  brainTriggerLabel,
  formatThinkingBadge,
} from "./supervisorMeta";
import { LIGHT_DISMISS_PROPS, useLightDismissDialog } from "../useLightDismissDialog";
import { pushBackLayer } from "../chat/backStack";

const cx = bindStyles(styles);

export interface SubagentDrawerProps {
  supervisor?: SupervisorView | null;
  conversationId?: string | null;
  hostId?: string | null;
  onOpenConfig?: (hostId: string) => void;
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
    second: "2-digit",
  });
}

export default function SubagentDrawer({
  supervisor,
  conversationId,
  hostId,
  onOpenConfig,
  onClose,
}: SubagentDrawerProps) {
  const s = useAppStore(
    useShallow((st) => ({
      supervisors: st.supervisors,
      supervisorActivity: st.supervisorActivity,
    })),
  );
  const titleId = useId();
  const dialogRef = useLightDismissDialog(onClose);

  const resolvedHostId = hostId ?? supervisor?.host_id ?? null;
  const resolvedSup = useMemo(
    () =>
      supervisor ??
      (resolvedHostId
        ? (s.supervisors.find((x) => x.host_id === resolvedHostId) ?? null)
        : null),
    [supervisor, resolvedHostId, s.supervisors],
  );
  const isLocal = isLocalAcpHost(resolvedHostId);
  const liveActivity = conversationId ? s.supervisorActivity[conversationId] : undefined;

  const [runs, setRuns] = useState<BrainRunDetailView[]>([]);
  const [hostOffline, setHostOffline] = useState(false);
  const [loading, setLoading] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const [err, setErr] = useState("");

  useEffect(() => pushBackLayer(onClose), [onClose]);

  const loadRuns = useCallback(async () => {
    setLoading(true);
    setErr("");
    try {
      if (isLocal) {
        const list = await hostBridge.listBrainRuns(conversationId ?? null, 30);
        setRuns(list);
        setHostOffline(false);
      } else if (resolvedSup) {
        const res = await supervisorsApi.getBrainHistory(resolvedSup.bot_user_id, {
          conversationId: conversationId ?? undefined,
          limit: 30,
        });
        setRuns(res.runs ?? []);
        setHostOffline(!res.host_online);
      }
    } catch (e) {
      setErr(e instanceof Error ? e.message : "加载推理记录失败");
    } finally {
      setLoading(false);
    }
  }, [isLocal, resolvedSup, conversationId]);

  useEffect(() => {
    void loadRuns();
  }, [loadRuns]);

  const onCancelActive = async () => {
    if (cancelling) return;
    setCancelling(true);
    setErr("");
    try {
      if (isLocal) {
        await hostBridge.cancelBrainRun({
          runId: liveActivity?.run_id ?? null,
          conversationId: conversationId ?? null,
          reason: "用户手动中断",
        });
      } else if (resolvedSup) {
        await supervisorsApi.cancelBrainRun(resolvedSup.bot_user_id, {
          runId: liveActivity?.run_id,
          conversationId: conversationId ?? undefined,
          reason: "用户手动中断",
        });
      }
      await loadRuns();
    } catch (e) {
      setErr(e instanceof Error ? e.message : "中断失败");
    } finally {
      setCancelling(false);
    }
  };

  return (
    <dialog
      ref={dialogRef}
      className={cx("sup-drawer-dialog")}
      aria-labelledby={titleId}
      data-testid="supervisor-brain-drawer"
      {...LIGHT_DISMISS_PROPS}
    >
      <div className={cx("sup-drawer-panel")}>
        <header className={cx("sup-drawer-head")}>
          <div className="row" style={{ gap: 8, alignItems: "center" }}>
            <CpuIcon size={17} />
            <h3 id={titleId} className={cx("sup-drawer-title")}>
              {resolvedSup?.display_name ? `${resolvedSup.display_name} · 推理记录` : "内置 Agent 推理记录"}
            </h3>
          </div>
          <div className="row" style={{ gap: 6 }}>
            {resolvedHostId && onOpenConfig && (
              <button type="button" onClick={() => onOpenConfig(resolvedHostId)}>
                配置
              </button>
            )}
            <button type="button" onClick={() => void loadRuns()} aria-label="刷新推理记录">
              <RefreshIcon size={14} />
            </button>
            <button type="button" onClick={onClose} aria-label="关闭">
              <XIcon size={16} />
            </button>
          </div>
        </header>

        <div className={cx("sup-modal-body")} style={{ display: "flex", flexDirection: "column", gap: 10 }}>
          {liveActivity && (
            <div className={cx("sup-brain-live")}>
              <div className="row" style={{ justifyContent: "space-between", alignItems: "center", margin: 0 }}>
                <strong>
                  正在执行：{liveActivity.label}
                  {liveActivity.detail ? ` — ${liveActivity.detail}` : ""}
                </strong>
                <button
                  type="button"
                  className="danger"
                  disabled={cancelling}
                  onClick={() => void onCancelActive()}
                >
                  {cancelling ? "中断中…" : "中断"}
                </button>
              </div>
            </div>
          )}

          {err && (
            <div style={{ color: "var(--danger-fg)", fontSize: 12.5 }} role="alert">
              {err}
            </div>
          )}

          {hostOffline && (
            <div className="muted" style={{ fontSize: 12.5 }}>
              宿主机当前离线，历史推理记录保存在宿主机本地 SQLite，上线后可查看。
            </div>
          )}

          {loading && runs.length === 0 ? (
            <div className="muted" style={{ fontSize: 13 }}>
              正在加载推理记录…
            </div>
          ) : runs.length === 0 ? (
            <div className="muted" style={{ fontSize: 13 }}>
              暂无推理记录。
            </div>
          ) : (
            runs.map((run) => {
              const st = brainStatusMeta(run.status);
              const thinkBadge = formatThinkingBadge(run.thinking_requested, run.thinking_actual);
              return (
                <section key={run.id} className={cx("sup-section")}>
                  <div className={cx("sup-brain-head")}>
                    <div className="row" style={{ gap: 6, margin: 0 }}>
                      <span className={cx(`sup-state-pill tone-${st.tone}`)}>{st.label}</span>
                      <span>{brainTriggerLabel(run.trigger_kind)}</span>
                      {run.model && <code>{run.model}</code>}
                      {thinkBadge && <span>思考: {thinkBadge}</span>}
                    </div>
                    <span>{fmtShortTime(run.started_at)}</span>
                  </div>

                  {run.error_text && (
                    <div style={{ color: "var(--danger-fg)", fontSize: 12, marginTop: 6 }}>
                      {run.error_text}
                    </div>
                  )}

                  {run.events && run.events.length > 0 && (
                    <ul className={cx("sup-brain-steps")}>
                      {run.events.map((ev) => {
                        const text =
                          typeof ev.payload?.label === "string"
                            ? ev.payload.label
                            : typeof ev.payload?.tool === "string"
                              ? ev.payload.tool
                              : typeof ev.payload?.text === "string"
                                ? ev.payload.text
                                : JSON.stringify(ev.payload);
                        const detail =
                          typeof ev.payload?.detail === "string" ? ev.payload.detail : "";
                        return (
                          <li key={ev.id} className={cx("sup-brain-step-row")}>
                            <span className={cx("sup-brain-ev-kind")}>
                              {brainEventKindLabel(ev.kind)}
                            </span>
                            <span className={cx("sup-brain-ev-text")}>
                              {text}
                              {detail && <span className={cx("sup-brain-ev-detail")}>{detail}</span>}
                            </span>
                            <span className={cx("sup-brain-ev-time")}>
                              {fmtShortTime(ev.created_at)}
                            </span>
                          </li>
                        );
                      })}
                    </ul>
                  )}
                </section>
              );
            })
          )}
        </div>
      </div>
    </dialog>
  );
}
