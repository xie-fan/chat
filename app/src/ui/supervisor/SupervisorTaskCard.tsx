import { memo } from "react";
import type { SupervisorCardView } from "../../types";
import { ChevronRightIcon, CpuIcon, LockIcon } from "../icons";
import { fmtElapsedMs, isTaskActive, taskStateMeta } from "./supervisorMeta";

export interface SupervisorTaskCardProps {
  card: SupervisorCardView;
  onOpenTask?: (taskId: string) => void;
}

export const SupervisorTaskCard = memo(function SupervisorTaskCard({
  card,
  onOpenTask,
}: SupervisorTaskCardProps) {
  const meta = taskStateMeta(card.state);
  const active = isTaskActive(card.state);
  const elapsed = fmtElapsedMs(card.elapsed_ms);

  return (
    <div
      className={`sup-card sup-tone-${meta.tone}`}
      data-testid="supervisor-task-card"
      data-task-id={card.task_id}
    >
      <div className="sup-card-head">
        <span className="sup-card-ident">
          <CpuIcon size={14} />
          <span className="sup-card-sup">{card.supervisor_name}</span>
          <span className="sup-card-host">@{card.host_name}</span>
        </span>
        <span className={`sup-state-pill tone-${meta.tone}`}>
          {active && <i className="sup-state-dot" aria-hidden="true" />}
          {meta.label}
        </span>
      </div>

      <div className="sup-card-title">{card.title}</div>

      {(card.progress_label || card.agent_name || card.delegated_to_name || elapsed) && (
        <div className="sup-card-meta">
          {card.progress_label && (
            <span className="sup-card-progress">{card.progress_label}</span>
          )}
          {card.agent_name && <span className="sup-meta-chip">{card.agent_name}</span>}
          {card.delegated_to_name && (
            <span className="sup-meta-chip">委派 → {card.delegated_to_name}</span>
          )}
          {elapsed && <span className="sup-meta-time">{elapsed}</span>}
        </div>
      )}

      <div className="sup-card-foot">
        {card.can_drill_down ? (
          <button
            type="button"
            className="sup-card-btn"
            data-testid="supervisor-card-drill"
            onClick={() => onOpenTask?.(card.task_id)}
          >
            <span>查看过程</span>
            <ChevronRightIcon size={13} />
          </button>
        ) : (
          <span className="sup-card-locked" data-testid="supervisor-card-locked">
            <LockIcon size={12} />
            <span>仅主机授权成员可查看执行细节</span>
          </span>
        )}
      </div>
    </div>
  );
});

export default SupervisorTaskCard;
