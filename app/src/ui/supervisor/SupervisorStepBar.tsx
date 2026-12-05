import { memo } from "react";
import type { SupervisorActivityState } from "../../types";
import { formatThinkingBadge } from "./supervisorMeta";

export interface SupervisorStepBarProps {
  supervisorName: string;
  activity: SupervisorActivityState;
  onOpenBrain?: () => void;
  onDismissError?: () => void;
}

/**
 * 主管聊天内实时步骤条：
 * - 运行中：紧凑单行展示当前动作与实际生效思考档位，完成后由最终回复自动收起；
 * - 异常态：保留红色显式报错行，使用 role="alert" 通知并提供「查看推理」入口。
 */
export const SupervisorStepBar = memo(function SupervisorStepBar({
  supervisorName,
  activity,
  onOpenBrain,
  onDismissError,
}: SupervisorStepBarProps) {
  const isError = Boolean(activity.is_error || activity.phase === "error");
  const thinking = formatThinkingBadge(
    activity.thinking_requested,
    activity.thinking_actual,
  );

  return (
    <div
      className={`sup-step-bar${isError ? " is-error" : ""}`}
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
      {activity.detail && (
        <span className="sup-step-detail" title={activity.detail}>
          {activity.detail}
        </span>
      )}
      <span className="sup-step-actions">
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
