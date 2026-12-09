import { bindStyles } from "../../styles/cx";
import styles from "./supervisor.module.css";
import { memo } from "react";
import type { SubagentRefView, SubagentRunView } from "../../types";
import {
  fmtElapsedMs,
  formatThinkingBadge,
  isSubagentActive,
  subagentStateMeta,
} from "./supervisorMeta";

const cx = bindStyles(styles);

export interface SubagentRefPillsProps {
  refs: SubagentRefView[];
  liveRuns?: SubagentRunView[];
  onOpenSubagent: (ref: SubagentRefView) => void;
  interactive?: boolean;
}

/** 紧贴主管最终回复下方的极简紧凑小标签（替代占屏大卡片） */
export const SubagentRefPills = memo(function SubagentRefPills({
  refs,
  liveRuns,
  onOpenSubagent,
  interactive = true,
}: SubagentRefPillsProps) {
  if (!refs || refs.length === 0) return null;

  return (
    <div className={cx("sup-ref-row")} data-testid="subagent-ref-pills">
      {refs.map((raw) => {
        const live = raw.can_drill_down
          ? liveRuns?.find((r) => r.id === raw.run_id)
          : undefined;
        const item: SubagentRefView = live
          ? {
              ...raw,
              status: live.status,
              elapsed_ms: live.elapsed_ms ?? raw.elapsed_ms,
              thinking_actual: live.thinking_actual ?? raw.thinking_actual,
            }
          : raw;
        const meta = subagentStateMeta(item.status);
        const active = isSubagentActive(item.status);
        const elapsed = fmtElapsedMs(item.elapsed_ms);
        const thinking = formatThinkingBadge(
          item.thinking_requested,
          item.thinking_actual,
        );
        const headParts: string[] = [];
        headParts.push(item.identity_name || item.title || "子代理");
        if (item.agent_name) headParts.push(item.agent_name);
        if (item.project_name) headParts.push(item.project_name);
        if (thinking && thinking.includes("→")) headParts.push(thinking);
        const headLabel = headParts.join(" · ");
        const tailLabel = elapsed || meta.label;

        if (!item.can_drill_down || !interactive) {
          return (
            <span
              key={item.run_id}
              className={cx(`sup-ref-pill${!item.can_drill_down ? " is-locked" : ""} tone-${meta.tone}`)}
              title={
                !item.can_drill_down
                  ? "需获得该主机 Viewer 及以上授权方可查看详情"
                  : undefined
              }
            >
              <i
                className={cx(`sup-ref-dot${active ? " is-pulse" : ""}`)}
                aria-hidden="true"
              />
              <span className={cx("sup-ref-text")}>{headLabel}</span>
              <span className={cx("sup-ref-tail")}> · {tailLabel}</span>
            </span>
          );
        }

        return (
          <button
            key={item.run_id}
            type="button"
            className={cx(`sup-ref-pill tone-${meta.tone}`)}
            data-testid={`subagent-ref-${item.run_id}`}
            onClick={() => onOpenSubagent(item)}
            title={`查看子代理详情：${item.title || item.identity_name}${item.model ? ` (${item.model}${thinking ? ` · ${thinking}` : ""})` : ""}`}
          >
            <i
              className={cx(`sup-ref-dot${active ? " is-pulse" : ""}`)}
              aria-hidden="true"
            />
            <span className={cx("sup-ref-text")}>{headLabel}</span>
            <span className={cx("sup-ref-tail")}> · {tailLabel}</span>
            <span className={cx("sup-ref-arrow")} aria-hidden="true">
              ↗
            </span>
          </button>
        );
      })}
    </div>
  );
});

export default SubagentRefPills;
