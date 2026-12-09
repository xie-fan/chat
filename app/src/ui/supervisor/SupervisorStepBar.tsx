import { memo, useEffect, useState } from "react";
import type { SupervisorActivityState } from "../../types";
import { fmtElapsedMs, formatThinkingBadge } from "./supervisorMeta";
import { bindStyles } from "../../styles/cx";
import styles from "./supervisor.module.css";

const cx = bindStyles(styles);

export interface SupervisorStepBarProps {
  supervisorName: string;
  activity: SupervisorActivityState;
  /** 当紧邻的主管气泡已展示相同错误正文时，避免重复渲染整段报错 */
  compactError?: boolean;
  cancelling?: boolean;
  onCancel?: () => void;
  onOpenBrain?: () => void;
  onDismissError?: () => void;
}

/**
 * 主管聊天内实时步骤条：
 * - 运行中：紧凑单行展示当前动作、实际生效思考档位与实时耗时，完成后由最终回复自动收起；
 * - 异常态：保留红色显式报错行，使用 role="alert" 通知；
 * - 传入 onOpenBrain 时，点击步骤条本身（除「停止」/关闭按钮外）即可在侧边栏查看详细情况。
 */
export const SupervisorStepBar = memo(function SupervisorStepBar({
  supervisorName,
  activity,
  compactError = false,
  cancelling = false,
  onCancel,
  onOpenBrain,
  onDismissError,
}: SupervisorStepBarProps) {
  const isError = Boolean(activity.is_error || activity.phase === "error");
  const isCancelling = cancelling || activity.phase === "cancelling";
  const hasOpen = Boolean(onOpenBrain);
  const hasCancel = !isError && Boolean(onCancel);
  const hasDismiss = isError && Boolean(onDismissError);
  const hasActions = hasCancel || hasDismiss;
  const triggerHint = isError ? "查看错误原因" : "查看主管推理详情";
  const thinking = formatThinkingBadge(
    activity.thinking_requested,
    activity.thinking_actual,
  );
  const [startedAt, setStartedAt] = useState<number>(() => Date.now());
  const [nowMs, setNowMs] = useState<number>(() => Date.now());

  useEffect(() => {
    const base = Date.now();
    setStartedAt(base);
    setNowMs(base);
  }, [activity.run_id]);

  useEffect(() => {
    if (isError) return;
    const timer = window.setInterval(() => setNowMs(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, [isError, activity.run_id]);

  const elapsedLabel = !isError ? fmtElapsedMs(Math.max(0, nowMs - startedAt)) : "";

  return (
    <div
      className={cx(`sup-step-bar${isError ? " is-error" : ""}${compactError && isError ? " is-compact" : ""}${hasOpen ? " is-clickable" : ""}`)}
      data-testid="supervisor-step-bar"
      role={isError ? "alert" : "status"}
      aria-live={isError ? "assertive" : "off"}
      onClick={
        hasOpen
          ? (e) => {
              const target = e.target as HTMLElement | null;
              if (target?.closest("button, a, input, select, textarea")) return;
              if (window.getSelection()?.toString()) return;
              onOpenBrain?.();
            }
          : undefined
      }
    >
      <span
        className={cx(`sup-step-dot${isError ? " is-error" : " is-pulse"}`)}
        aria-hidden="true"
      />
      {hasOpen ? (
        <button
          type="button"
          className={cx("sup-step-trigger")}
          data-testid="supervisor-step-trigger"
          onClick={onOpenBrain}
          title={triggerHint}
          aria-label={`${supervisorName} ${activity.label}，${triggerHint}`}
        >
          <span className={cx("sup-step-who")}>{supervisorName}</span>
          <span className={cx("sup-step-label")}>{activity.label}</span>
        </button>
      ) : (
        <>
          <span className={cx("sup-step-who")}>{supervisorName}</span>
          <span className={cx("sup-step-label")}>{activity.label}</span>
        </>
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
        <span className={cx("sup-step-elapsed")} aria-label={`已耗时 ${elapsedLabel}`}>
          {elapsedLabel}
        </span>
      )}
      {activity.detail && !(isError && compactError) && (
        <span className={cx("sup-step-detail")} title={activity.detail}>
          {activity.detail}
        </span>
      )}
      {hasActions && (
        <span className={cx("sup-step-actions")}>
          {hasCancel && (
            <button
              type="button"
              className={cx("sup-step-link is-danger")}
              data-testid="supervisor-step-cancel"
              disabled={isCancelling}
              onClick={onCancel}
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
              onClick={onDismissError}
            >
              ✕
            </button>
          )}
        </span>
      )}
    </div>
  );
});

export default SupervisorStepBar;
