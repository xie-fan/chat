import { bindStyles } from "../../styles/cx";
import styles from "./supervisor.module.css";
import { memo, useState } from "react";
import type { ApprovalDecision, SupervisorApprovalView } from "../../types";
import { approvalStatusMeta } from "./supervisorMeta";

const cx = bindStyles(styles);

export interface ApprovalInlineBarProps {
  approval: SupervisorApprovalView;
  canOperate: boolean;
  onResolve: (approval: SupervisorApprovalView, decision: ApprovalDecision) => Promise<void>;
  onOpenSubagent?: (runId: string, approval: SupervisorApprovalView) => void;
  interactive?: boolean;
}

const LONG_CMD_THRESHOLD = 56;
const EXEC_TOOL_KINDS = new Set([
  "execute",
  "terminal/run",
  "bash",
  "powershell",
  "shell",
  "command",
]);

function hasShellMetachars(cmd: string): boolean {
  return /[|><;`\n\r]|&&|\|\||\$\(/.test(cmd);
}

function copyText(text: string, onDone: () => void) {
  try {
    void navigator.clipboard?.writeText(text);
  } catch {}
  onDone();
}

/**
 * 聊天内紧凑权限审批条（ADR-003）：
 * - pending 态：紧凑操作条，支持超长命令展开全文与一键复制，直接点允许一次 / 始终允许 / 拒绝；
 * - 已决/超时/取消：自动折叠为一行克制小字，避免刷屏。
 */
export const ApprovalInlineBar = memo(function ApprovalInlineBar({
  approval,
  canOperate,
  onResolve,
  onOpenSubagent,
  interactive = true,
}: ApprovalInlineBarProps) {
  const [busy, setBusy] = useState<ApprovalDecision | null>(null);
  const [err, setErr] = useState("");
  const [expanded, setExpanded] = useState(false);
  const [copied, setCopied] = useState(false);
  const meta = approvalStatusMeta(approval.status);
  const scopeLabel = [approval.identity_name || "子代理", approval.project_name]
    .filter(Boolean)
    .join(" · ");
  const cmdText = (
    approval.command_preview ||
    approval.tool_title ||
    approval.tool_kind ||
    ""
  ).trim();
  const isLongCmd = cmdText.length > LONG_CMD_THRESHOLD || cmdText.includes("\n");
  const allowButtons = approval.can_operate ?? canOperate;
  const isExecTool = EXEC_TOOL_KINDS.has((approval.tool_kind || "").trim().toLowerCase());
  const canPersistRule = !isExecTool || !hasShellMetachars(cmdText);
  const cwdText = (approval.cwd || "").trim();
  const isOutOfScopeWarn = (approval.tool_title || "").startsWith("警告：");

  const triggerCopy = () => {
    if (!cmdText) return;
    copyText(cmdText, () => {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    });
  };

  if (approval.status !== "pending") {
    return (
      <div
        className={cx(`sup-appr-settled tone-${meta.tone}${expanded ? " is-expanded" : ""}`)}
        data-testid={`approval-settled-${approval.id}`}
      >
        <div className={cx("sup-appr-settled-row")}>
          <span className={cx("sup-appr-sym")} aria-hidden="true">
            {meta.symbol}
          </span>
          <span className={cx("sup-appr-status")}>{meta.label}</span>
          <span className={cx("sup-appr-sep")} aria-hidden="true">
            ·
          </span>
          <span className={cx("sup-appr-scope")}>{scopeLabel}</span>
          {cmdText && !expanded && (
            <code className={cx("sup-appr-cmd-mini")} title={cmdText}>
              {cmdText}
            </code>
          )}
          {approval.decided_by_name && (
            <span className={cx("sup-appr-by")}>（由 {approval.decided_by_name} 处理）</span>
          )}
          {interactive && isLongCmd && (
            <button
              type="button"
              className={cx("sup-step-link")}
              onClick={() => setExpanded((v) => !v)}
            >
              {expanded ? "收起" : "展开全文"}
            </button>
          )}
          {interactive && cmdText && (
            <button type="button" className={cx("sup-step-link")} onClick={triggerCopy}>
              {copied ? "已复制" : "复制"}
            </button>
          )}
          {interactive && approval.subagent_run_id && onOpenSubagent && allowButtons && (
            <button
              type="button"
              className={cx("sup-step-link")}
              onClick={() => onOpenSubagent(approval.subagent_run_id!, approval)}
            >
              详情↗
            </button>
          )}
        </div>
        {expanded && cmdText && <pre className={cx("sup-appr-cmd-full")}>{cmdText}</pre>}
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
      className={cx(`sup-appr-bar${expanded ? " is-expanded" : ""}`)}
      data-testid={`approval-pending-${approval.id}`}
      role="group"
      aria-label={`权限审批：${scopeLabel}`}
    >
      <div className={cx("sup-appr-main")}>
        <span className={cx("sup-appr-badge")}>审批</span>
        <span className={cx("sup-appr-scope")} title={cwdText || undefined}>
          {scopeLabel}
        </span>
        {cwdText && (
          <span className={cx("sup-appr-cwd")} title={cwdText}>
            {cwdText}
          </span>
        )}
        {isOutOfScopeWarn && (
          <span className={cx("sup-appr-warn")} title={approval.tool_title}>
            路径越界
          </span>
        )}
        {cmdText && !expanded && (
          <code className={cx("sup-appr-cmd")} title={cmdText}>
            {cmdText}
          </code>
        )}
        {interactive && (
          <span className={cx("sup-appr-tools")}>
            {isLongCmd && (
              <button
                type="button"
                className={cx("sup-step-link")}
                onClick={() => setExpanded((v) => !v)}
              >
                {expanded ? "收起" : "展开全文"}
              </button>
            )}
            {cmdText && (
              <button type="button" className={cx("sup-step-link")} onClick={triggerCopy}>
                {copied ? "已复制" : "复制"}
              </button>
            )}
            {approval.subagent_run_id && onOpenSubagent && allowButtons && (
              <button
                type="button"
                className={cx("sup-step-link")}
                onClick={() => onOpenSubagent(approval.subagent_run_id!, approval)}
              >
                查看↗
              </button>
            )}
          </span>
        )}
      </div>

      {expanded && cmdText && <pre className={cx("sup-appr-cmd-full")}>{cmdText}</pre>}

      {!interactive ? (
        <span className={cx("sup-appr-readonly")}>待审批</span>
      ) : allowButtons ? (
        <div className={cx("sup-appr-btns")}>
          <button
            type="button"
            className={cx("sup-appr-btn is-allow")}
            disabled={busy !== null}
            onClick={() => void trigger("allow_once")}
          >
            {busy === "allow_once" ? "提交中…" : "允许一次"}
          </button>
          <button
            type="button"
            className={cx("sup-appr-btn")}
            disabled={busy !== null || !canPersistRule}
            title={
              canPersistRule
                ? "记住当前工作目录下该命令的允许规则（精确匹配）"
                : "包含复合/多行 Shell 语法，无法持久化规则，仅支持「允许一次」"
            }
            onClick={() => void trigger("allow_always")}
          >
            始终允许
          </button>
          <button
            type="button"
            className={cx("sup-appr-btn is-deny")}
            disabled={busy !== null}
            onClick={() => void trigger("reject_once")}
          >
            拒绝
          </button>
        </div>
      ) : (
        <span className={cx("sup-appr-readonly")}>等待主机 Operator 确认</span>
      )}

      {err && (
        <div className={cx("sup-appr-err")} role="alert">
          {err}
        </div>
      )}
    </div>
  );
});

export default ApprovalInlineBar;
