import { lazy, memo, Suspense, useCallback, useEffect, useRef, useState } from "react";
import { ApiError } from "../../api";
import { copyPlainText } from "../../clipboard";
import { saveAttachment } from "../../download";
import { getState, useAppSelector } from "../../store";
import { bindStyles } from "../../styles/cx";
import type {
  AttachmentView,
  MessageTaskDetailView,
  MessageView,
  PersonalAgentMessageStatusView,
} from "../../types";
import { ChunkErrorBoundary } from "../ChunkErrorBoundary";
import { CheckIcon, CopyIcon, DownloadIcon, FileTextIcon } from "../icons";
import AttachmentImage from "./AttachmentImage";
import { fmtSize } from "./chatTypes";
import {
  approvalStatusLabel,
  buildOperationSpecRows,
  disabledReasonText,
  executePersonalAgentTaskAction,
  fetchMessageTaskDetail,
  getCachedMessageTaskDetail,
  getInflightTaskAction,
  invalidateMessageTaskDetails,
  isTerminalTaskStatus,
  purgeMessageTaskDetail,
  shortSessionTag,
  subscribeInflightTaskActions,
  taskArtifactToView,
  taskAttachmentToView,
  taskExecutorLabel,
  taskStatusMeta,
  textStatusInfo,
  type TaskActionKind,
} from "./personalAgentTask";
import styles from "./PersonalAgentTaskBlock.module.css";

const cx = bindStyles(styles);

const AcpMarkdown = lazy(() =>
  import("../acp/AcpMarkdown").then((m) => ({ default: m.AcpMarkdown })),
);

export interface PersonalAgentTaskBlockProps {
  m: MessageView;
  convId: string;
  task: PersonalAgentMessageStatusView;
  interactive: boolean;
  hasSiblingEventReply?: boolean;
  onOpenPreview: (att: AttachmentView, m?: MessageView) => void;
}

function CopyTextButton({ text, label = "复制" }: { text: string; label?: string }) {
  const [copied, setCopied] = useState(false);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => () => {
    if (timerRef.current) clearTimeout(timerRef.current);
  }, []);

  const handleCopy = () => {
    void copyPlainText(text).then((ok) => {
      if (!ok) return;
      setCopied(true);
      if (timerRef.current) clearTimeout(timerRef.current);
      timerRef.current = setTimeout(() => setCopied(false), 1600);
    });
  };

  return (
    <button type="button" className={cx("pa-copy-btn")} onClick={handleCopy}>
      {copied ? <CheckIcon size={12} /> : <CopyIcon />}
      <span>{copied ? "已复制" : label}</span>
    </button>
  );
}

function AttachmentRow({
  att,
  onOpenPreview,
  msg,
}: {
  att: AttachmentView;
  onOpenPreview: (att: AttachmentView, m?: MessageView) => void;
  msg: MessageView;
}) {
  const isImage = att.mime.startsWith("image/");
  return (
    <div className={cx("pa-att-item")}>
      <button
        type="button"
        className={cx("pa-att-open")}
        onClick={() => onOpenPreview(att, msg)}
      >
        {isImage ? (
          <AttachmentImage
            attachment={att}
            className={cx("pa-att-thumb")}
            fallback={<span className={cx("pa-att-thumb-ph")}>🖼</span>}
          />
        ) : (
          <span className={cx("pa-att-thumb-ph")}>
            <FileTextIcon size={15} />
          </span>
        )}
        <span className={cx("pa-att-meta")}>
          <span className={cx("pa-att-name")} title={att.file_name}>
            {att.file_name}
          </span>
          {att.size > 0 && <span className={cx("pa-att-size")}>{fmtSize(att.size)}</span>}
        </span>
      </button>
      <button
        type="button"
        className={cx("pa-att-dl")}
        title={`下载 ${att.file_name}`}
        aria-label={`下载 ${att.file_name}`}
        onClick={() => void saveAttachment(att)}
      >
        <DownloadIcon />
      </button>
    </div>
  );
}

const PersonalAgentTaskBlock = memo(function PersonalAgentTaskBlock({
  m,
  convId,
  task,
  interactive,
  hasSiblingEventReply = false,
  onOpenPreview,
}: PersonalAgentTaskBlockProps) {
  const [openInstruction, setOpenInstruction] = useState(false);
  const [openResult, setOpenResult] = useState(false);
  const isOpen = interactive && (openInstruction || openResult);

  const [detail, setDetail] = useState<MessageTaskDetailView | null>(() =>
    getCachedMessageTaskDetail(m.id),
  );
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailError, setDetailError] = useState<{ message: string; gone: boolean } | null>(null);

  const [pendingAction, setPendingAction] = useState<TaskActionKind | null>(null);
  const effectiveOpId =
    task.operation_id ??
    detail?.actions.approval_op_id ??
    detail?.actions.cancel_target_op_id ??
    null;
  const [sharedPending, setSharedPending] = useState<TaskActionKind | null>(() =>
    getInflightTaskAction(task.task_id, effectiveOpId, m.id),
  );
  const activePending = pendingAction ?? sharedPending;
  const [actionError, setActionError] = useState<{
    action: TaskActionKind;
    message: string;
    retryable: boolean;
  } | null>(null);

  const mountedRef = useRef(true);
  const actionPendingRef = useRef(false);
  const actionGenRef = useRef(0);
  const detailReqGenRef = useRef(0);
  const lastEventSeqRef = useRef(0);
  const expandEventSeqRef = useRef(0);
  const wasOpenRef = useRef(false);
  const wasOpenWsRef = useRef(false);
  const prevWsReadyRef = useRef(true);

  const taskEvent = useAppSelector((s) => (isOpen ? s.personalAgentTaskEvent : null));
  const wsReady = useAppSelector((s) => (isOpen ? s.wsReady : true));

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    const sync = () =>
      setSharedPending(getInflightTaskAction(task.task_id, effectiveOpId, m.id));
    sync();
    return subscribeInflightTaskActions(sync);
  }, [task.task_id, effectiveOpId, m.id]);

  // 消息切换或撤回时重置本地展开态与详情缓存
  useEffect(() => {
    if (m.deleted_at) {
      purgeMessageTaskDetail(m.id);
    }
    actionPendingRef.current = false;
    expandEventSeqRef.current = 0;
    wasOpenRef.current = false;
    wasOpenWsRef.current = false;
    setOpenInstruction(false);
    setOpenResult(false);
    setDetail(m.deleted_at ? null : getCachedMessageTaskDetail(m.id));
    setDetailLoading(false);
    setDetailError(null);
    setPendingAction(null);
    setActionError(null);
  }, [m.id, m.deleted_at]);

  const loadDetail = useCallback(
    async (force = false) => {
      const reqGen = ++detailReqGenRef.current;
      setDetailLoading(true);
      setDetailError(null);
      try {
        const loaded = await fetchMessageTaskDetail(m.id, { force });
        if (!mountedRef.current || reqGen !== detailReqGenRef.current) return;
        setDetail(loaded);
      } catch (err) {
        if (!mountedRef.current || reqGen !== detailReqGenRef.current) return;
        const gone = err instanceof ApiError && err.status === 404;
        if (gone) setDetail(null);
        setDetailError({
          gone,
          message: gone
            ? "该消息详情已不可用（可能已撤回或失效）"
            : err instanceof Error && err.message
              ? err.message
              : "加载详情失败，请稍后重试",
        });
      } finally {
        if (mountedRef.current && reqGen === detailReqGenRef.current) {
          setDetailLoading(false);
        }
      }
    },
    [m.id],
  );

  const prevHasInstructionRef = useRef(task.has_instruction);
  useEffect(() => {
    const prev = prevHasInstructionRef.current;
    prevHasInstructionRef.current = task.has_instruction;
    if (prev && !task.has_instruction) {
      purgeMessageTaskDetail(m.id);
      setOpenInstruction(false);
      setDetail(null);
    }
  }, [m.id, task.has_instruction]);

  // 详情展开期间，收到当前消息的 WS 任务更新或撤回事件时按需刷新
  useEffect(() => {
    if (!isOpen) {
      wasOpenRef.current = false;
      lastEventSeqRef.current = getState().personalAgentTaskEvent?.seq ?? 0;
      return;
    }
    if (!wasOpenRef.current) {
      wasOpenRef.current = true;
      if (!taskEvent || taskEvent.seq <= expandEventSeqRef.current) {
        lastEventSeqRef.current = taskEvent?.seq ?? 0;
        return;
      }
    }
    if (!taskEvent || taskEvent.seq === lastEventSeqRef.current) return;
    lastEventSeqRef.current = taskEvent.seq;
    if (taskEvent.convId !== convId) return;
    const hit = taskEvent.recalled || taskEvent.messageIds.includes(m.id);
    if (!hit) return;
    invalidateMessageTaskDetails([m.id]);
    void loadDetail(true);
  }, [convId, isOpen, loadDetail, m.id, taskEvent]);

  // 断网重连后，若详情正处于展开状态则同步最新详情
  useEffect(() => {
    if (!isOpen) {
      wasOpenWsRef.current = false;
      prevWsReadyRef.current = wsReady;
      return;
    }
    const wasOpen = wasOpenWsRef.current;
    wasOpenWsRef.current = true;
    const wasReady = prevWsReadyRef.current;
    prevWsReadyRef.current = wsReady;
    if (wasOpen && !wasReady && wsReady) {
      invalidateMessageTaskDetails([m.id]);
      void loadDetail(true);
    }
  }, [isOpen, loadDetail, m.id, wsReady]);

  // 状态由服务端事实刷新到终态或审批已处理时，清除过期的动作报错
  useEffect(() => {
    if (
      actionError &&
      ((actionError.action === "cancel" && !task.can_cancel) ||
        (actionError.action === "approve" && !task.can_approve) ||
        (actionError.action === "reject" && !task.can_reject))
    ) {
      setActionError(null);
    }
  }, [actionError, task.can_approve, task.can_cancel, task.can_reject]);

  const handleToggleInstruction = () => {
    const next = !openInstruction;
    setOpenInstruction(next);
    if (next) {
      expandEventSeqRef.current = getState().personalAgentTaskEvent?.seq ?? 0;
      void loadDetail(false);
    }
  };

  const handleToggleResult = () => {
    const next = !openResult;
    setOpenResult(next);
    if (next) {
      expandEventSeqRef.current = getState().personalAgentTaskEvent?.seq ?? 0;
      void loadDetail(false);
    }
  };

  const runAction = async (action: TaskActionKind) => {
    if (actionPendingRef.current || activePending) return;
    actionPendingRef.current = true;
    const gen = ++actionGenRef.current;
    setPendingAction(action);
    setActionError(null);
    try {
      const outcome = await executePersonalAgentTaskAction({
        convId,
        messageId: m.id,
        taskId: task.task_id,
        action,
        statusView: task,
        detail,
      });
      if (!mountedRef.current) return;
      if (outcome.detail) setDetail(outcome.detail);
      if (outcome.ok) {
        if (isOpen) void loadDetail(true);
      } else if (!outcome.skipped) {
        if (outcome.refreshDetail && isOpen) void loadDetail(true);
        if (outcome.message) {
          setActionError({
            action,
            message: outcome.message,
            retryable: Boolean(outcome.retryable),
          });
        }
      }
    } finally {
      if (actionGenRef.current === gen) actionPendingRef.current = false;
      if (mountedRef.current) setPendingAction(null);
    }
  };

  const statusInfo = taskStatusMeta(task.status, {
    approvalPending: task.approval_pending,
    cancelRequested: task.cancel_requested,
    queuedWhileOffline: detail?.operation?.queued_while_offline,
    reconcileStatus: detail?.operation?.reconcile_status,
  });
  const executorText = taskExecutorLabel(task.task_kind, task.executor);
  const terminal = isTerminalTaskStatus(task.status);

  // 多选模式保持纯文本只读状态，不渲染可交互按钮
  if (!interactive) {
    return (
      <div className={cx("pa-task-wrap")} data-testid="pa-task-block">
        <div className={cx("pa-compact-readonly")}>
          <span className={cx(`pa-status-pill pa-tone-${statusInfo.tone}`)}>
            <span className={cx("pa-status-dot")} aria-hidden="true" />
            {statusInfo.label}
          </span>
          <span>{executorText}</span>
        </div>
      </div>
    );
  }

  const canApprove = task.can_approve;
  const canReject = task.can_reject;
  const canCancel = task.can_cancel && !(task.approval_pending && canReject);
  const nativeOnlyApproval =
    task.approval_pending &&
    (!task.approval_callback_supported || !task.operation_id || (!canApprove && !canReject));
  const nativeHint = nativeOnlyApproval
    ? detail?.operation?.approval.advice ||
      disabledReasonText(detail?.actions.disabled_reason, task.executor) ||
      (task.executor === "antigravity"
        ? "请在 Antigravity 桌面端原生界面处理此确认"
        : "该提醒不支持聊天内回传，请前往对应原生界面处理")
    : task.approval_pending && !canApprove && canReject && detail?.actions.disabled_reason
      ? disabledReasonText(detail.actions.disabled_reason, task.executor)
      : !terminal && !task.operation_id && !canCancel
        ? disabledReasonText(detail?.actions.disabled_reason, task.executor)
        : null;

  const showInstructionToggle =
    task.has_detail && (task.has_instruction || task.approval_pending);
  const showResultToggle =
    task.has_detail &&
    (task.has_result || task.artifact_count > 0) &&
    !(task.link_source === "operation_reply" && hasSiblingEventReply) &&
    !(task.approval_pending && !terminal);

  const metaParts: string[] = [executorText];
  if (detail?.target.host_name) metaParts.unshift(detail.target.host_name);
  const sessionTag = shortSessionTag(detail?.target.native_session_id);
  if (sessionTag) metaParts.push(`会话 ${sessionTag}`);
  if (task.artifact_count > 0) metaParts.push(`${task.artifact_count} 个产物`);

  const opSpecRows = detail ? buildOperationSpecRows(detail) : [];
  const dupWorkDirInSpecs = Boolean(
    detail &&
      !detail.target.project_name &&
      detail.target.work_dir &&
      opSpecRows.some((r) => r.value === detail.target.work_dir),
  );
  const resultEvent = detail?.event ?? null;
  const resultText =
    resultEvent?.text_status === "summary_only"
      ? resultEvent.summary || resultEvent.content
      : resultEvent?.content || resultEvent?.summary || detail?.operation?.result_summary || "";
  const resultTextNote = resultEvent
    ? textStatusInfo(resultEvent.text_status, resultEvent.content_truncated)
    : null;

  return (
    <div className={cx("pa-task-wrap")} data-own-action="" data-testid="pa-task-block">
      <div className={cx("pa-task-head")}>
        <div className={cx("pa-task-status-group")}>
          <span
            className={cx(`pa-status-pill pa-tone-${statusInfo.tone}`)}
            data-testid="pa-task-status"
          >
            <span className={cx("pa-status-dot")} aria-hidden="true" />
            {statusInfo.label}
          </span>
          <span className={cx("pa-task-meta")}>{metaParts.join(" · ")}</span>
        </div>

        {canCancel && (
          <button
            type="button"
            className={cx("pa-btn-cancel")}
            disabled={activePending !== null}
            onClick={() => void runAction("cancel")}
          >
            {activePending === "cancel"
              ? "取消中…"
              : task.status === "queued"
                ? "取消排队"
                : "取消任务"}
          </button>
        )}
      </div>

      {(canApprove || canReject) && (
        <div className={cx("pa-actions-row")} data-testid="pa-approval-actions">
          {canApprove && (
            <button
              type="button"
              className={cx("pa-btn-approve")}
              disabled={activePending !== null}
              onClick={() => void runAction("approve")}
            >
              {activePending === "approve" ? "提交中…" : "允许执行"}
            </button>
          )}
          {canReject && (
            <button
              type="button"
              className={cx("pa-btn-reject")}
              disabled={activePending !== null}
              onClick={() => void runAction("reject")}
            >
              {activePending === "reject" ? "提交中…" : "拒绝"}
            </button>
          )}
          {task.approval_callback_supported && (
            <span className={cx("pa-action-caption")}>回传至原会话</span>
          )}
        </div>
      )}

      {nativeHint && (
        <div className={cx("pa-native-hint")} data-testid="pa-native-hint">
          {nativeHint}
        </div>
      )}

      {actionError && (
        <div className={cx("pa-action-err")} role="alert" data-testid="pa-action-error">
          <span>{actionError.message}</span>
          {actionError.retryable && (
            <button
              type="button"
              className={cx("pa-err-retry")}
              disabled={activePending !== null}
              onClick={() => void runAction(actionError.action)}
            >
              重试
            </button>
          )}
        </div>
      )}

      {(showInstructionToggle || showResultToggle) && (
        <div className={cx("pa-toggles")}>
          {showInstructionToggle && (
            <>
              <button
                type="button"
                className={cx("pa-toggle-btn")}
                aria-expanded={openInstruction}
                data-testid="pa-toggle-instruction"
                onClick={handleToggleInstruction}
              >
                <span>
                  {openInstruction
                    ? task.approval_pending
                      ? "▾ 收起审批详情"
                      : "▾ 收起发送的指令"
                    : task.approval_pending
                      ? task.has_instruction
                        ? "▸ 查看审批详情与发送的指令"
                        : "▸ 查看审批详情"
                      : "▸ 查看发送的指令"}
                </span>
              </button>

              {openInstruction && (
                <div className={cx("pa-detail-panel")} data-testid="pa-instruction-panel">
                  {detailLoading && !detail ? (
                    <div className={cx("pa-detail-loading")}>正在加载当轮详情…</div>
                  ) : detailError && !detail ? (
                    <div className={cx("pa-action-err")}>
                      <span>{detailError.message}</span>
                      {!detailError.gone && (
                        <button
                          type="button"
                          className={cx("pa-err-retry")}
                          onClick={() => void loadDetail(true)}
                        >
                          重试
                        </button>
                      )}
                    </div>
                  ) : detail ? (
                    <>
                      <div className={cx("pa-kv-grid")}>
                        <span className={cx("pa-kv-label")}>目标设备</span>
                        <span className={cx("pa-kv-val")}>
                          {detail.target.host_name}
                          {!detail.target.host_authorized
                            ? "（授权失效）"
                            : detail.target.host_online
                              ? "（在线）"
                              : "（离线）"}
                        </span>
                        <span className={cx("pa-kv-label")}>执行入口</span>
                        <span className={cx("pa-kv-val")}>
                          {taskExecutorLabel(detail.task_kind, detail.executor)}
                        </span>
                        {(detail.target.project_name ||
                          (detail.target.work_dir && !dupWorkDirInSpecs)) && (
                          <>
                            <span className={cx("pa-kv-label")}>项目路径</span>
                            <span className={cx("pa-kv-mono")}>
                              {detail.target.project_name
                                ? `${detail.target.project_name} · ${detail.target.work_dir}`
                                : detail.target.work_dir}
                            </span>
                          </>
                        )}
                        {detail.target.native_session_id && (
                          <>
                            <span className={cx("pa-kv-label")}>原生会话</span>
                            <span className={cx("pa-kv-mono")}>
                              {detail.target.native_session_id}
                              {detail.target.is_child_session ? "（子会话）" : ""}
                            </span>
                          </>
                        )}
                        {(detail.operation?.approval.required || detail.approval_pending) && (
                          <>
                            <span className={cx("pa-kv-label")}>审批状态</span>
                            <span className={cx("pa-kv-val")}>
                              {approvalStatusLabel(
                                detail.operation?.approval.status ??
                                  (detail.approval_pending ? "pending" : undefined),
                              )}
                            </span>
                          </>
                        )}
                      </div>

                      {opSpecRows.length > 0 && (
                        <div className={cx("pa-section")} data-testid="pa-op-specs">
                          {opSpecRows.map((row) =>
                            row.block ? (
                              <div key={row.label} className={cx("pa-section")}>
                                <div className={cx("pa-section-head")}>
                                  <span className={cx("pa-section-title")}>{row.label}</span>
                                  <CopyTextButton text={row.value} />
                                </div>
                                <pre className={cx("pa-verbatim")}>{row.value}</pre>
                              </div>
                            ) : (
                              <div key={row.label} className={cx("pa-kv-grid")}>
                                <span className={cx("pa-kv-label")}>{row.label}</span>
                                <span className={cx(row.mono ? "pa-kv-mono" : "pa-kv-val")}>
                                  {row.value}
                                </span>
                              </div>
                            ),
                          )}
                        </div>
                      )}

                      <div className={cx("pa-section")}>
                        {!detail.operation ? (
                          <>
                            {detail.approval_pending &&
                              (detail.event?.content || detail.event?.summary) && (
                                <div className={cx("pa-section")}>
                                  <span className={cx("pa-section-title")}>审批说明</span>
                                  <pre className={cx("pa-verbatim")}>
                                    {detail.event.content || detail.event.summary}
                                  </pre>
                                </div>
                              )}
                            <div className={cx("pa-detail-empty")}>
                              该提醒来自桌面原生会话，未经过聊天指令投递。
                            </div>
                          </>
                        ) : detail.operation.source_recalled ? (
                          <div className={cx("pa-detail-empty")} data-testid="pa-source-recalled">
                            原消息已撤回，本轮发送的指令与原件已隐藏。
                          </div>
                        ) : detail.operation.delivered_instruction != null ? (
                          <>
                            <div className={cx("pa-section-head")}>
                              <span className={cx("pa-section-title")}>
                                <span>实际发送的指令</span>
                                {detail.operation.verbatim && (
                                  <span className={cx("pa-tag-mini")}>原样</span>
                                )}
                              </span>
                              <CopyTextButton
                                text={detail.operation.delivered_instruction}
                                label="复制指令"
                              />
                            </div>
                            <pre
                              className={cx("pa-verbatim")}
                              data-testid="pa-delivered-instruction"
                            >
                              {detail.operation.delivered_instruction}
                            </pre>
                            {detail.operation.delivered_instruction_truncated && (
                              <div className={cx("pa-detail-empty")}>
                                投递记录较长，以上为服务端保留部分。
                              </div>
                            )}
                          </>
                        ) : (
                          <>
                            <div className={cx("pa-detail-empty")} data-testid="pa-delivery-pending">
                              {detail.operation.status === "canceled"
                                ? "待发送（操作已取消，未投递到目标设备）"
                                : detail.operation.approval.required &&
                                    detail.operation.approval.status === "pending"
                                  ? "待发送（等待你确认后投递到目标设备）"
                                  : "待发送（尚未投递到目标设备）"}
                            </div>
                            {detail.operation.instruction && opSpecRows.length === 0 && (
                              <>
                                <div className={cx("pa-section-head")}>
                                  <span className={cx("pa-section-title")}>待发送指令</span>
                                  <CopyTextButton
                                    text={detail.operation.instruction}
                                    label="复制指令"
                                  />
                                </div>
                                <pre
                                  className={cx("pa-verbatim")}
                                  data-testid="pa-planned-instruction"
                                >
                                  {detail.operation.instruction}
                                </pre>
                              </>
                            )}
                          </>
                        )}
                      </div>

                      {detail.operation &&
                        !detail.operation.source_recalled &&
                        detail.operation.attachments.length > 0 && (
                          <div className={cx("pa-section")}>
                            <span className={cx("pa-section-title")}>随轮发送的原件</span>
                            <div className={cx("pa-att-list")}>
                              {detail.operation.attachments.map((att) => {
                                const view = taskAttachmentToView(att);
                                return view ? (
                                  <AttachmentRow
                                    key={att.attachment_id}
                                    att={view}
                                    onOpenPreview={onOpenPreview}
                                    msg={m}
                                  />
                                ) : (
                                  <div
                                    key={att.attachment_id}
                                    className={cx("pa-att-unavail")}
                                  >
                                    原件已不可用或已撤回
                                  </div>
                                );
                              })}
                            </div>
                          </div>
                        )}
                    </>
                  ) : null}
                </div>
              )}
            </>
          )}

          {showResultToggle && (
            <>
              <button
                type="button"
                className={cx("pa-toggle-btn")}
                aria-expanded={openResult}
                data-testid="pa-toggle-result"
                onClick={handleToggleResult}
              >
                <span>
                  {openResult
                    ? `▾ 收起完整结果${resultEvent?.content_chars ? `（${resultEvent.content_chars.toLocaleString()} 字）` : ""}`
                    : `▸ 查看完整结果${task.artifact_count > 0 ? `（含 ${task.artifact_count} 个产物）` : ""}`}
                </span>
              </button>

              {openResult && (
                <div className={cx("pa-detail-panel")} data-testid="pa-result-panel">
                  {detailLoading && !detail ? (
                    <div className={cx("pa-detail-loading")}>正在加载完整结果…</div>
                  ) : detailError && !detail ? (
                    <div className={cx("pa-action-err")}>
                      <span>{detailError.message}</span>
                      {!detailError.gone && (
                        <button
                          type="button"
                          className={cx("pa-err-retry")}
                          onClick={() => void loadDetail(true)}
                        >
                          重试
                        </button>
                      )}
                    </div>
                  ) : detail ? (
                    <>
                      <div className={cx("pa-section-head")}>
                        <span className={cx("pa-section-title")}>
                          <span>
                            {resultEvent?.text_status === "summary_only"
                              ? "结果摘要"
                              : resultEvent?.text_status === "truncated"
                                ? "部分结果"
                                : "完整结果"}
                          </span>
                          {resultEvent && resultEvent.content_chars > 0 && (
                            <span className={cx("pa-tag-mini")}>
                              {resultEvent.content_chars.toLocaleString()} 字
                            </span>
                          )}
                        </span>
                        {resultText && (
                          <CopyTextButton
                            text={resultText}
                            label={resultEvent?.text_status === "summary_only" ? "复制摘要" : "复制全文"}
                          />
                        )}
                      </div>

                      {resultTextNote && (
                        <div
                          className={cx(`pa-text-status-banner pa-tone-${resultTextNote.tone}`)}
                          data-testid="pa-text-status"
                        >
                          {resultTextNote.label}
                        </div>
                      )}

                      {resultEvent?.not_started && (
                        <div className={cx("pa-native-hint")}>
                          任务尚未启动{resultEvent.summary ? `：${resultEvent.summary}` : ""}
                        </div>
                      )}

                      {resultText ? (
                        <div className={cx("pa-md-scroll")} data-testid="pa-result-markdown">
                          <ChunkErrorBoundary
                            fallback={<pre className={cx("pa-verbatim")}>{resultText}</pre>}
                          >
                            <Suspense
                              fallback={<pre className={cx("pa-verbatim")}>{resultText}</pre>}
                            >
                              <AcpMarkdown
                                text={resultText}
                                interactive={interactive}
                                allowExternalLinks={false}
                              />
                            </Suspense>
                          </ChunkErrorBoundary>
                        </div>
                      ) : (
                        <div className={cx("pa-detail-empty")}>暂无详细结果正文</div>
                      )}

                      {detail.artifacts.length > 0 && (
                        <div className={cx("pa-section")} data-testid="pa-artifacts-list">
                          <span className={cx("pa-section-title")}>
                            本轮产物（{detail.artifacts.length}）
                          </span>
                          <div className={cx("pa-att-list")}>
                            {detail.artifacts.map((art) => {
                              const view = taskArtifactToView(art);
                              return view ? (
                                <AttachmentRow
                                  key={art.artifact_id}
                                  att={view}
                                  onOpenPreview={onOpenPreview}
                                  msg={m}
                                />
                              ) : (
                                <div key={art.artifact_id} className={cx("pa-att-unavail")}>
                                  产物已不可用或已撤回
                                </div>
                              );
                            })}
                          </div>
                        </div>
                      )}
                    </>
                  ) : null}
                </div>
              )}
            </>
          )}
        </div>
      )}
    </div>
  );
});

export default PersonalAgentTaskBlock;
