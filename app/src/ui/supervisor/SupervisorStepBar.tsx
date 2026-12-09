import { bindStyles } from "../../styles/cx";
import styles from "./supervisor.module.css";
import { memo, useEffect, useMemo, useRef, useState } from "react";
import type {
  BrainEventView,
  BrainRunDetailView,
  SupervisorActivityState,
} from "../../types";
import { ChevronRightIcon } from "../icons";
import {
  brainStatusMeta,
  brainTriggerLabel,
  fmtElapsedMs,
  formatThinkingBadge,
} from "./supervisorMeta";
import { buildNormalizedSteps } from "./supervisorSteps";

const cx = bindStyles(styles);

export interface SupervisorStepBarProps {
  supervisorName: string;
  /** 实时运行态（或未关闭的错误态） */
  activity?: SupervisorActivityState | null;
  /** 已持久化或已完成的执行轮次（用于历史/已完成轮次内联回看，也可与 live activity 合并） */
  run?: BrainRunDetailView | null;
  /** 实时事件流（如本地 host 推送的 brain_event） */
  events?: BrainEventView[] | null;
  /** 实时步骤轨迹（由 supervisor_activity / supervisor_step 累积，远端/移动端即时可见） */
  liveTrail?: SupervisorActivityState[] | null;
  /** 当紧邻的主管气泡已展示相同错误正文时，避免重复渲染整段报错 */
  compactError?: boolean;
  /** 放在消息流内已完成回复上方时启用更紧凑的内联外边距 */
  inline?: boolean;
  /** 仅当该轮最终结果已由紧邻的聊天消息气泡展示时为 true（避免重复展示 final_text） */
  hasReplyMessage?: boolean;
  loadingSteps?: boolean;
  cancelling?: boolean;
  onCancel?: () => void;
  onDismissError?: () => void;
  onExpand?: () => void;
  onExpandedChange?: (expanded: boolean, runId: string) => void;
}

/**
 * 主管聊天内联可折叠执行步骤条（唯一真相，替代独立「主管推理界面」）：
 * - 默认折叠为紧凑单行（自适应内容宽度，不再拉成宽而空的进度框）；
 * - 点击单行后就地展开，按时间顺序展示每一步执行明细（实时态与已完成轮次一致）；
 * - 适配桌面端与移动端 / Android 窄屏。
 */
export const SupervisorStepBar = memo(function SupervisorStepBar({
  supervisorName,
  activity = null,
  run = null,
  events = null,
  liveTrail = null,
  compactError = false,
  inline = false,
  hasReplyMessage = false,
  loadingSteps = false,
  cancelling = false,
  onCancel,
  onDismissError,
  onExpand,
  onExpandedChange,
}: SupervisorStepBarProps) {
  const [expanded, setExpanded] = useState(false);
  const onExpandedChangeRef = useRef(onExpandedChange);
  onExpandedChangeRef.current = onExpandedChange;

  const isLive = Boolean(
    activity && activity.phase !== "idle" && activity.phase !== "done",
  );
  const runStatus = run?.status ?? (isLive ? "running" : "completed");
  const isRunning =
    (isLive && !activity?.is_error && activity?.phase !== "error") ||
    (!activity && (runStatus === "running" || runStatus === "pending"));
  const isError = Boolean(
    activity?.is_error ||
      activity?.phase === "error" ||
      (!isLive && (runStatus === "failed" || runStatus === "error" || Boolean(run?.error_text))),
  );
  const isCancelled = !isLive && !isError && runStatus === "cancelled";
  const isCancelling = cancelling || activity?.phase === "cancelling";

  const hasCancel = isRunning && !isError && Boolean(onCancel);
  const hasDismiss = Boolean(activity) && isError && Boolean(onDismissError);
  const hasActions = hasCancel || hasDismiss;

  const thinking = formatThinkingBadge(
    activity?.thinking_requested ?? run?.thinking_requested,
    activity?.thinking_actual ?? run?.thinking_actual,
  );

  const runKey = activity?.run_id || run?.id || "";
  const [startedAt, setStartedAt] = useState<number>(() => {
    const parsed = run?.started_at ? Date.parse(run.started_at) : NaN;
    return Number.isFinite(parsed) ? parsed : Date.now();
  });
  const [nowMs, setNowMs] = useState<number>(() => Date.now());

  useEffect(() => {
    const parsed = run?.started_at ? Date.parse(run.started_at) : NaN;
    const base = Number.isFinite(parsed) ? parsed : Date.now();
    setStartedAt(base);
    setNowMs(Date.now());
  }, [runKey, run?.started_at]);

  useEffect(() => {
    if (!isRunning) return;
    const timer = window.setInterval(() => setNowMs(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, [isRunning, runKey]);

  const elapsedLabel = useMemo(() => {
    if (isRunning) {
      return fmtElapsedMs(Math.max(0, nowMs - startedAt));
    }
    if (run?.started_at && run?.finished_at) {
      const ms = Date.parse(run.finished_at) - Date.parse(run.started_at);
      if (Number.isFinite(ms) && ms >= 0) return fmtElapsedMs(ms);
    }
    return "";
  }, [isRunning, nowMs, startedAt, run?.started_at, run?.finished_at]);

  const steps = useMemo(
    () =>
      buildNormalizedSteps({
        run,
        events,
        liveTrail,
        activeActivity: isLive ? activity : null,
        hasReplyMessage,
      }),
    [run, events, liveTrail, isLive, activity, hasReplyMessage],
  );

  const stMeta = brainStatusMeta(runStatus);

  // 单行摘要文案：紧凑清晰，运行中展示当前动作，已完成展示状态与步数
  const summaryLabel = useMemo(() => {
    if (isLive && activity) {
      return activity.label || (isError ? "执行失败" : "正在思考…");
    }
    if (isError) return "执行失败";
    if (isCancelled) return "已取消";
    return stMeta.label || "已完成";
  }, [isLive, activity, isError, isCancelled, stMeta.label]);

  const stepCountText =
    steps.length > 0 && (!isRunning || steps.length > 1) ? `${steps.length} 步` : "";

  const errorText = (run?.error_text ?? (isError ? activity?.detail : "") ?? "").trim();
  const errorAlreadyInSteps = Boolean(
    errorText &&
      steps.some(
        (st) =>
          st.isError &&
          (st.label.includes(errorText) || (st.detail ?? "").includes(errorText)),
      ),
  );

  useEffect(() => {
    if (!expanded || !runKey) return;
    onExpandedChangeRef.current?.(true, runKey);
    return () => {
      onExpandedChangeRef.current?.(false, runKey);
    };
  }, [expanded, runKey]);

  const toggleExpand = () => {
    const next = !expanded;
    setExpanded(next);
    if (runKey) onExpandedChangeRef.current?.(next, runKey);
    if (next) onExpand?.();
  };

  const triggerHint = expanded ? "收起执行步骤" : "展开执行步骤";
  const dotClass = isError
    ? "sup-step-dot is-error"
    : isRunning
      ? "sup-step-dot is-pulse"
      : isCancelled
        ? "sup-step-dot is-muted"
        : "sup-step-dot is-done";

  return (
    <div
      className={cx(`sup-step-bar${isError ? " is-error" : ""}${!isRunning && !isError ? " is-settled" : ""}${compactError && isError ? " is-compact" : ""}${expanded ? " is-expanded" : ""}${inline ? " is-inline" : ""} is-clickable`)}
      data-testid="supervisor-step-bar"
      data-run-id={runKey || undefined}
      role={isError ? "alert" : "status"}
      aria-live={isError ? "assertive" : "off"}
      onClick={(e) => {
        e.stopPropagation();
        const target = e.target as HTMLElement | null;
        if (target?.closest('button, a, input, select, textarea, [data-testid="supervisor-step-panel"]')) return;
        if (window.getSelection()?.toString()) return;
        toggleExpand();
      }}
    >
      <div className={cx("sup-step-summary")}>
        <button
          type="button"
          className={cx("sup-step-trigger")}
          data-testid="supervisor-step-trigger"
          aria-expanded={expanded}
          title={triggerHint}
          aria-label={`${supervisorName} ${summaryLabel}，${triggerHint}`}
          onClick={(e) => {
            e.stopPropagation();
            toggleExpand();
          }}
        >
          <span className={cx(dotClass)} aria-hidden="true" />
          {(isRunning || isError) && (
            <span className={cx("sup-step-who")}>{supervisorName}</span>
          )}
          <span className={cx("sup-step-label")}>{summaryLabel}</span>
          {stepCountText && (
            <span className={cx("sup-step-meta")} data-testid="supervisor-step-count">
              · {stepCountText}
            </span>
          )}
          {thinking && (
            <span
              className={cx(`sup-step-chip${thinking.includes("→") ? " is-warn" : ""}`)}
              title={
                thinking.includes("→")
                  ? `请求档位与实际生效档位不同：${thinking}`
                  : `思考强度：${thinking}`
              }
            >
              {thinking}
            </span>
          )}
          {elapsedLabel && (
            <span className={cx("sup-step-elapsed")} aria-label={`耗时 ${elapsedLabel}`}>
              {elapsedLabel}
            </span>
          )}
          <ChevronRightIcon
            size={12}
            className={cx(`sup-step-chev${expanded ? " is-open" : ""}`)}
          />
        </button>

        {hasActions && (
          <span className={cx("sup-step-actions")}>
            {hasCancel && (
              <button
                type="button"
                className={cx("sup-step-link is-danger")}
                data-testid="supervisor-step-cancel"
                disabled={isCancelling}
                onClick={(e) => {
                  e.stopPropagation();
                  onCancel?.();
                }}
                title="停止当前主管执行轮次"
              >
                {isCancelling ? "停止中…" : "停止"}
              </button>
            )}
            {hasDismiss && (
              <button
                type="button"
                className={cx("sup-step-link")}
                aria-label="关闭错误提示"
                onClick={(e) => {
                  e.stopPropagation();
                  onDismissError?.();
                }}
              >
                ✕
              </button>
            )}
          </span>
        )}
      </div>

      {expanded && (
        <div
          className={cx("sup-step-panel")}
          data-testid="supervisor-step-panel"
          onClick={(e) => e.stopPropagation()}
        >
          {run && (
            <div className={cx("sup-step-run-meta")}>
              <span>{brainTriggerLabel(run.trigger_kind)}</span>
              <span>· {run.resumed ? "热复用" : "冷启动"}</span>
              {run.model && <span>· {run.model}</span>}
            </div>
          )}

          {steps.length > 0 ? (
            <ul className={cx("sup-step-list")} role="list">
              {steps.map((st) => (
                <li
                  key={st.key}
                  className={cx(`sup-step-item${st.isError ? " is-error" : ""}`)}
                >
                  <span className={cx(`sup-step-kind is-${st.kind}`)}>{st.kindLabel}</span>
                  <span className={cx("sup-step-item-body")}>
                    <span className={cx("sup-step-item-label")}>{st.label}</span>
                    {st.detail && (
                      <span className={cx("sup-step-item-detail")}>{st.detail}</span>
                    )}
                  </span>
                  {(st.clock || st.deltaLabel) && (
                    <span className={cx("sup-step-item-time")}>
                      {st.deltaLabel ? `${st.deltaLabel} · ${st.clock}` : st.clock}
                    </span>
                  )}
                </li>
              ))}
            </ul>
          ) : loadingSteps ? (
            <div className={cx("sup-step-empty")}>正在加载执行步骤…</div>
          ) : (
            <div className={cx("sup-step-empty")}>
              {isRunning ? "等待执行步骤…" : "本次执行未记录额外步骤"}
            </div>
          )}

          {loadingSteps && steps.length > 0 && (
            <div className={cx("sup-step-loading")}>正在同步完整步骤…</div>
          )}

          {errorText && !errorAlreadyInSteps && !(isError && compactError) && (
            <div className={cx("sup-step-err-box")}>{errorText}</div>
          )}
        </div>
      )}
    </div>
  );
});

export default SupervisorStepBar;
