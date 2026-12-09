import { Suspense } from "react";
import { isLocalAcpHost } from "../../acpHost";
import { resolveEffectiveHostRole, useAppSelector } from "../../store";
import type { SupervisorView } from "../../types";
import { LazyErrorBoundary, retryableLazy } from "../LazyErrorBoundary";
import type { ApprovalInlineBarProps } from "../supervisor/ApprovalInlineBar";
import { hostRoleRank } from "../supervisor/supervisorMeta";

const ApprovalInlineBar = retryableLazy(() => import("../supervisor/ApprovalInlineBar"));

type Props = Omit<ApprovalInlineBarProps, "canOperate"> & {
  fallbackSupervisor: SupervisorView | null;
  fallbackHostId?: string | null;
};

export default function ChatApprovalBar({ fallbackSupervisor, fallbackHostId, ...props }: Props) {
  const explicit = props.approval.host_id;
  const hostId = explicit ?? fallbackSupervisor?.host_id ?? fallbackHostId;
  const canOperate = useAppSelector((s) => isLocalAcpHost(hostId) ||
    hostRoleRank(resolveEffectiveHostRole(s, hostId,
      !explicit || fallbackSupervisor?.host_id === explicit ? fallbackSupervisor : null)) >= 2);
  const approval = props.approval;
  return (
    <LazyErrorBoundary
      label="审批条" inline interactive={props.interactive}
      inlineFallback={
        <div className="sup-approval-fallback muted" data-testid="approval-fallback">
          <strong>审批请求</strong>
          {" · "}
          {approval.tool_title || approval.command_preview || approval.tool_kind}
          {"（模块暂不可用，请联网后刷新查看）"}
        </div>
      }
    >
      <Suspense fallback={null}>
        <ApprovalInlineBar {...props} canOperate={canOperate} />
      </Suspense>
    </LazyErrorBoundary>
  );
}
