import { memo, useState } from "react";
import type { ApprovalDecision, SupervisorApprovalView } from "../../types";
import { approvalStatusMeta } from "./supervisorMeta";

export interface ApprovalInlineBarProps {
  approval: SupervisorApprovalView;
  canOperate: boolean;
  onResolve: (approval: SupervisorApprovalView, decision: ApprovalDecision) => Promise<void>;
  onOpenSubagent?: (runId: string) => void;
}

/**
 * 聊天内紧凑权限审批条（ADR-003）：
 * - pending 态：1~2 行紧凑操作条，直接点允许一次 / 始终允许 / 拒绝；
 * - 已决/超时/取消：自动折叠为一行克制小字，避免刷屏。
 */
export const ApprovalInlineBar = memo(function ApprovalInlineBar({
  approval,
  canOperate,
  onResolve,
  onOpenSubagent,
}: ApprovalInlineBarProps) {
  const [busy, setBusy] = useState<ApprovalDecision | null>(null);
  const [err, setErr] = useState("");
  const meta = approvalStatusMeta(approval.status);
  const scopeLabel = [approval.identity_name || "子代理", approval.project_name]
    .filter(Boolean)
    .join(" · ");
  const cmdText = approval.command_preview || approval.tool_title || approval.tool_kind;
  const allowButtons = approval.can_operate ?? canOperate;

  if (approval.status !== "pending") {
    return (
      <div
        className={`sup-appr-settled tone-${meta.tone}`}
        data-testid={`approval-settled-${approval.id}`}
      >
        <span className="sup-appr-sym" aria-hidden="true">
          {meta.symbol}
        </span>
        <span className="sup-appr-status">{meta.label}</span>
        <span className="sup-appr-sep" aria-hidden="true">
          ·
        </span>
        <span className="sup-appr-scope">{scopeLabel}</span>
        <code className="sup-appr-cmd-mini" title={cmdText}>
          {cmdText}
        </code>
        {approval.decided_by_name && (
          <span className="sup-appr-by">（由 {approval.decided_by_name} 处理）</span>
        )}
        {approval.subagent_run_id && onOpenSubagent && allowButtons && (
          <button
            type="button"
            className="sup-step-link"
            onClick={() => onOpenSubagent(approval.subagent_run_id!)}
          >
            详情↗
          </button>
        )}
      </div>
    );
  }

  const trigger = async (decision: ApprovalDecision) => {
    setBusy(decision);
    setErr("");
    try {
      await onResolve(approval, decision);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "提交审批失败");
    } finally {
      setBusy(null);
    }
  };

  return (
    <div
      className="sup-appr-bar"
      data-testid={`approval-pending-${approval.id}`}
      role="group"
      aria-label={`权限审批：${scopeLabel}`}
    >
      <div className="sup-appr-main">
        <span className="sup-appr-badge">审批</span>
        <span className="sup-appr-scope">{scopeLabel}</span>
        <code className="sup-appr-cmd" title={cmdText}>
          {cmdText}
        </code>
        {approval.subagent_run_id && onOpenSubagent && allowButtons && (
          <button
            type="button"
            className="sup-step-link"
            onClick={() => onOpenSubagent(approval.subagent_run_id!)}
          >
            查看↗
          </button>
        )}
      </div>

      {allowButtons ? (
        <div className="sup-appr-btns">
          <button
            type="button"
            className="sup-appr-btn is-allow"
            disabled={busy !== null}
            onClick={() => void trigger("allow_once")}
          >
            {busy === "allow_once" ? "提交中…" : "允许一次"}
          </button>
          <button
            type="button"
            className="sup-appr-btn"
            disabled={busy !== null}
            onClick={() => void trigger("allow_always")}
          >
            始终允许
          </button>
          <button
            type="button"
            className="sup-appr-btn is-deny"
            disabled={busy !== null}
            onClick={() => void trigger("reject_once")}
          >
            拒绝
          </button>
        </div>
      ) : (
        <span className="sup-appr-readonly">等待主机 Operator 确认</span>
      )}

      {err && (
        <div className="sup-appr-err" role="alert">
          {err}
        </div>
      )}
    </div>
  );
});

export default ApprovalInlineBar;
