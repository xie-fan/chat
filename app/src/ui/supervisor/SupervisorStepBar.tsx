import { memo, useEffect, useState } from "react";
import type { SupervisorActivityState } from "../../types";
import { fmtElapsedMs, formatThinkingBadge } from "./supervisorMeta";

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
 * - 异常态：保留红色显式报错行，使用 role="alert" 通知并提供「查看原因」入口。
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
      className={`sup-step-bar${isError ? " is-error" : ""}${compactError && isError ? " is-compact" : ""}`}
      data-testid="supervisor-step-bar"
      role={isError ? "alert" : "status"}
      aria-live={isError ? "assertive" : "off"}
    >
      <span
        className={`sup-step-dot${isError ? " is-error" : " is-pulse"}`}
        aria-hidden="true"
      />
      <span className="sup-step-who">{supervisorName}</span>
      <span className="sup-step-label">{activity.label}</span>
      {thinking && (
        <span
          className={`sup-step-chip${thinking.includes("→") ? " is-warn" : ""}`}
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
        <span className="sup-step-elapsed" aria-label={`已耗时 ${elapsedLabel}`}>
          {elapsedLabel}
        </span>
      )}
      {activity.detail && !(isError && compactError) && (
        <span className="sup-step-detail" title={activity.detail}>
          {activity.detail}
        </span>
      )}
      <span className="sup-step-actions">
        {!isError && onCancel && (
          <button
            type="button"
            className="sup-step-link is-danger"
            data-testid="supervisor-step-cancel"
            disabled={isCancelling}
            onClick={onCancel}
            title="停止当前主管执行轮次"
          >
            {isCancelling ? "停止中…" : "停止"}
          </button>
        )}
        {onOpenBrain && (
          <button
            type="button"
            className="sup-step-link"
            onClick={onOpenBrain}
          >
            {isError ? "查看原因" : "推理"}
          </button>
        )}
        {isError && onDismissError && (
          <button
            type="button"
            className="sup-step-link"
            aria-label="关闭错误提示"
            onClick={onDismissError}
          >
            ✕
          </button>
        )}
      </span>
    </div>
  );
});

export default SupervisorStepBar;
