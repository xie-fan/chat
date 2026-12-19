import { memo, Suspense, useEffect, useRef } from "react";
import { files } from "../../api";
import { saveAttachment } from "../../download";
import { getPendingLocalFile, isLocalAttachmentId, loadPendingLocalBlob } from "../../ws";
import type {
  AcpHost,
  AttachmentView,
  ChatRecord,
  ConversationView,
  MessageView,
  SupervisorView,
} from "../../types";
import { LazyFallback } from "../ChunkErrorBoundary";
import { LazyErrorBoundary, retryableLazy } from "../LazyErrorBoundary";
import type { FilePreviewTarget } from "../FilePreview";
import { DownloadIcon, ForwardIcon } from "../icons";
import { hasOpenModalDialog } from "../useLightDismissDialog";
import ChatRecordView, { type RecordViewState } from "./ChatRecordView";
import CtxMenu from "./CtxMenu";
import ForwardModal from "./ForwardModal";
import GroupInfo from "./GroupInfo";
import NewPollModal from "./NewPollModal";
import {
  menuIcon,
  type FwdBatchState,
  type FwdRecordState,
  type MsgMenuState,
  type PreviewState,
  type SheetState,
  type StagedPreviewState,
  type SupDrawerState,
} from "./chatTypes";
import {
  escClose,
  isGhostClick,
  type MenuAction,
  type MenuItem,
  type OverlayOpen,
} from "./msgMenu";
import { bindStyles } from "../../styles/cx";
import styles from "./ChatView.module.css";

const cx = bindStyles(styles);

const FilePreview = retryableLazy(() => import("../FilePreview"));
const SubagentDrawer = retryableLazy(() => import("../supervisor/SubagentDrawer"));
const SupervisorConfigModal = retryableLazy(() => import("../supervisor/SupervisorConfigModal"));

export interface ChatOverlaysProps {
  conv: ConversationView;
  showInfo: boolean;
  showPoll: boolean;
  fwdMsg: MessageView | null;
  fwdBatch: FwdBatchState | null;
  fwdRecord: FwdRecordState | null;
  recordView: RecordViewState | null;
  recordDead: boolean;
  preview: PreviewState | null;
  stagedPreview: StagedPreviewState | null;
  previewSeq: number;
  reuseUrls: Record<string, string>;
  msgMenu: MsgMenuState | null;
  sheet: SheetState | null;
  supDrawer: SupDrawerState;
  supConfigHost: AcpHost | null;
  activeSupervisor: SupervisorView | null;
  activeSupervisorHost: AcpHost | null;
  hint: string | null;
  menuAtRef: React.MutableRefObject<OverlayOpen>;
  sheetAtRef: React.MutableRefObject<OverlayOpen>;
  previewAtRef: React.MutableRefObject<OverlayOpen>;
  itemsFor: (m: MessageView) => MenuItem[];
  onCloseInfo: () => void;
  onOpenPreview: (att: AttachmentView, m?: MessageView, rec?: { outerId: string; attachmentId: string }) => void;
  onClosePoll: () => void;
  onCloseFwdMsg: () => void;
  onCloseFwdBatch: () => void;
  onCloseFwdRecord: () => void;
  onSubmitBatchForward: (mode: "separate" | "merged", ids: string[], targets: string[]) => Promise<void>;
  onSubmitRecordForward: (outerId: string, attachmentId: string, targets: string[]) => Promise<void>;
  onSetFwdRecord: (rec: FwdRecordState | null) => void;
  onCloseRecordView: () => void;
  onPopRecordLevel: () => void;
  onPushRecordLevel: (rec: ChatRecord) => void;
  onOpenRecordPreview: (att: AttachmentView) => void;
  onCloseAllPreview: () => void;
  onPreviewCollapsedChange: (collapsed: boolean) => void;
  onCloseMsgMenu: () => void;
  onCloseSheet: () => void;
  onRunMenuAction: (m: MessageView, action: MenuAction) => void;
  onCloseSupDrawer: () => void;
  onOpenSupConfigFromDrawer: (targetHostId: string) => void;
  onCloseSupConfig: () => void;
}

const ChatOverlays = memo(function ChatOverlays({
  conv,
  showInfo,
  showPoll,
  fwdMsg,
  fwdBatch,
  fwdRecord,
  recordView,
  recordDead,
  preview,
  stagedPreview,
  previewSeq,
  reuseUrls,
  msgMenu,
  sheet,
  supDrawer,
  supConfigHost,
  activeSupervisor,
  activeSupervisorHost,
  hint,
  menuAtRef,
  sheetAtRef,
  previewAtRef,
  itemsFor,
  onCloseInfo,
  onOpenPreview,
  onClosePoll,
  onCloseFwdMsg,
  onCloseFwdBatch,
  onCloseFwdRecord,
  onSubmitBatchForward,
  onSubmitRecordForward,
  onSetFwdRecord,
  onCloseRecordView,
  onPopRecordLevel,
  onPushRecordLevel,
  onOpenRecordPreview,
  onCloseAllPreview,
  onPreviewCollapsedChange,
  onCloseMsgMenu,
  onCloseSheet,
  onRunMenuAction,
  onCloseSupDrawer,
  onOpenSupConfigFromDrawer,
  onCloseSupConfig,
}: ChatOverlaysProps) {
  const infoMaskRef = useRef<HTMLButtonElement>(null);

  // Esc 关闭触屏动作面板（MM2 fix3）：捕获阶段拦截，composer 的 Esc 不再连发
  useEffect(() => {
    if (!sheet) return;
    const onKey = (e: KeyboardEvent) => {
      if (!hasOpenModalDialog()) escClose(e, onCloseSheet);
    };
    document.addEventListener("keydown", onKey, true);
    return () => document.removeEventListener("keydown", onKey, true);
  }, [sheet, onCloseSheet]);

  const activePreviewTarget: FilePreviewTarget | null = preview
    ? isLocalAttachmentId(preview.att.id)
      ? (() => {
          const localFile = preview.localFile ?? getPendingLocalFile(preview.att.id);
          if (localFile) {
            return {
              kind: "local-file" as const,
              key: `local-att:${preview.att.id}`,
              file: localFile,
              badge: "待发送",
            };
          }
          return {
            kind: "chat-attachment" as const,
            key: `local-att:${preview.att.id}`,
            fileName: preview.att.file_name,
            mime: preview.att.mime,
            size: preview.att.size,
            badge: "待发送",
            loadBlob: async () => {
              const blob = await loadPendingLocalBlob(preview.att.id);
              if (!blob) throw new Error("本地待发附件暂不可预览");
              return blob;
            },
          };
        })()
      : {
          kind: "chat-attachment",
          key: `att:${preview.att.id}:${preview.rec?.outerId ?? ""}:${preview.att.recalled ? (reuseUrls[preview.att.id] ?? "pending") : "pub"}`,
          fileName: preview.att.file_name,
          mime: preview.att.mime,
          size: preview.att.size,
          ...(preview.att.recalled
            ? { url: reuseUrls[preview.att.id] }
            : { loadUrl: async () => (await files.access(preview.att.id)).url }),
        }
    : stagedPreview?.kind === "pending"
      ? {
          kind: "local-file",
          key: `pending:${stagedPreview.id}`,
          file: stagedPreview.file,
          badge: "待发送",
        }
      : stagedPreview?.kind === "reuse"
        ? {
            kind: "chat-attachment",
            key: `reuse:${stagedPreview.reuse.attachment_id}`,
            fileName: stagedPreview.reuse.file_name,
            mime: stagedPreview.reuse.mime,
            size: stagedPreview.reuse.size,
            badge: "待发送",
            loadBlob: async () => {
              const objUrl = await files.recalledUrl(stagedPreview.reuse.attachment_id);
              try {
                return await (await fetch(objUrl)).blob();
              } finally {
                URL.revokeObjectURL(objUrl);
              }
            },
          }
        : null;

  return (
    <>
      {showInfo && (
        <>
          <button
            ref={infoMaskRef}
            type="button"
            className={cx("slide-mask")}
            aria-label="关闭面板"
            data-testid="slide-mask"
            onClick={onCloseInfo}
          />
          <GroupInfo
            conv={conv}
            maskRef={infoMaskRef}
            onClose={onCloseInfo}
            onPreview={onOpenPreview}
          />
        </>
      )}
      {showPoll && conv.kind === "group" && (
        <NewPollModal convId={conv.id} onClose={onClosePoll} />
      )}
      {fwdMsg && <ForwardModal message={fwdMsg} onClose={onCloseFwdMsg} />}
      {fwdBatch && (
        <ForwardModal
          submit={{
            title: `${fwdBatch.mode === "merged" ? "合并转发" : "逐条转发"} ${fwdBatch.ids.length} 条消息`,
            run: (targets) => onSubmitBatchForward(fwdBatch.mode, fwdBatch.ids, targets),
          }}
          onClose={onCloseFwdBatch}
        />
      )}
      {fwdRecord && (
        <ForwardModal
          submit={{
            title: `转发附件 ${fwdRecord.fileName}`,
            run: (targets) =>
              onSubmitRecordForward(fwdRecord.outerId, fwdRecord.attachmentId, targets),
          }}
          onClose={onCloseFwdRecord}
        />
      )}
      {recordView && (
        <ChatRecordView
          view={{
            ...recordView,
            error: recordView.error || recordDead,
          }}
          onClose={onCloseRecordView}
          onPopLevel={onPopRecordLevel}
          onPushLevel={onPushRecordLevel}
          onPreview={onOpenRecordPreview}
        />
      )}

      {activePreviewTarget && (
        <LazyErrorBoundary label="文件预览" onDismiss={onCloseAllPreview} resetKey={previewSeq}>
          <Suspense fallback={<LazyFallback label="正在加载预览…" />}>
            <FilePreview
              variant="chat"
              target={activePreviewTarget}
              openSeq={previewSeq}
              onClose={onCloseAllPreview}
              shouldIgnoreClick={() => isGhostClick(previewAtRef.current)}
              onMobileCollapsedChange={onPreviewCollapsedChange}
              toolbarActions={
                preview ? (
                  preview.rec ? (
                    <>
                      <button
                        type="button"
                        className="pv-act"
                        data-testid="viewer-download"
                        onClick={() => {
                          if (!isGhostClick(previewAtRef.current)) void saveAttachment(preview.att);
                        }}
                      >
                        <DownloadIcon />
                        <span>下载</span>
                      </button>
                      <button
                        type="button"
                        className="pv-act"
                        data-testid="viewer-forward"
                        onClick={() => {
                          if (isGhostClick(previewAtRef.current)) return;
                          onSetFwdRecord({
                            outerId: preview.rec!.outerId,
                            attachmentId: preview.rec!.attachmentId,
                            fileName: preview.att.file_name,
                          });
                        }}
                      >
                        <ForwardIcon />
                        <span>转发</span>
                      </button>
                    </>
                  ) : (
                    <>
                      {preview.m &&
                        itemsFor(preview.m)
                          .filter((it) => ["reply", "forward", "recall"].includes(it.action))
                          .map((it) => (
                            <button
                              key={it.action}
                              type="button"
                              className={`pv-act ${it.danger ? "danger" : ""}`}
                              data-testid={`viewer-${it.action}`}
                              title={it.label}
                              onClick={() => {
                                if (isGhostClick(previewAtRef.current)) return;
                                const m = preview.m!;
                                onCloseAllPreview();
                                onRunMenuAction(m, it.action);
                              }}
                            >
                              {menuIcon(it.action)}
                              <span>{it.label}</span>
                            </button>
                          ))}
                      {!preview.att.recalled && !isLocalAttachmentId(preview.att.id) && (
                        <button
                          type="button"
                          className="pv-act"
                          data-testid="viewer-download"
                          onClick={() => {
                            if (!isGhostClick(previewAtRef.current)) void saveAttachment(preview.att);
                          }}
                        >
                          <DownloadIcon />
                          <span>下载</span>
                        </button>
                      )}
                    </>
                  )
                ) : undefined
              }
            />
          </Suspense>
        </LazyErrorBoundary>
      )}

      {msgMenu && (
        <CtxMenu
          x={msgMenu.x}
          y={msgMenu.y}
          label="消息操作"
          onClose={() => {
            if (!isGhostClick(menuAtRef.current)) onCloseMsgMenu();
          }}
        >
          {itemsFor(msgMenu.m).map((it) => (
            <button
              type="button"
              role="menuitem"
              key={it.action}
              className={`ctx-item ${it.danger ? "danger" : ""}`}
              data-testid={`msg-menu-${it.action}`}
              onClick={() => {
                if (!isGhostClick(menuAtRef.current)) onRunMenuAction(msgMenu.m, it.action);
              }}
            >
              {menuIcon(it.action)}
              <span>{it.label}</span>
            </button>
          ))}
        </CtxMenu>
      )}

      {sheet && (() => {
        const allItems = itemsFor(sheet.m);
        const normalItems = allItems.filter((it) => !it.danger);
        const dangerItems = allItems.filter((it) => it.danger);
        const previewText =
          sheet.m.content?.trim() ||
          sheet.m.attachment?.file_name ||
          (sheet.m.kind === "poll" ? sheet.m.poll?.question : "") ||
          "消息";
        return (
          <div
            className={cx("sheet-mask")}
            data-testid="action-sheet"
            onClick={() => {
              if (!isGhostClick(sheetAtRef.current)) onCloseSheet();
            }}
          >
            <div className={cx("action-sheet")} onClick={(e) => e.stopPropagation()}>
              <div className={cx("sheet-handle")} aria-hidden="true" />
              <div className={cx("sheet-preview")}>
                <span className={cx("sheet-preview-sender")}>{sheet.m.sender_name}</span>
                <span className={cx("sheet-preview-text")}>{previewText}</span>
              </div>
              {normalItems.length > 0 && (
                <div className={cx("sheet-grid")}>
                  {normalItems.map((it) => (
                    <button
                      key={it.action}
                      type="button"
                      className={cx("sheet-tile")}
                      data-testid={`msg-menu-${it.action}`}
                      onClick={() => {
                        if (!isGhostClick(sheetAtRef.current)) onRunMenuAction(sheet.m, it.action);
                      }}
                    >
                      <span className={cx("sheet-tile-ico")}>{menuIcon(it.action)}</span>
                      <span className={cx("sheet-tile-lbl")}>{it.label}</span>
                    </button>
                  ))}
                </div>
              )}
              {dangerItems.map((it) => (
                <button
                  key={it.action}
                  type="button"
                  className={cx("sheet-item danger")}
                  data-testid={`msg-menu-${it.action}`}
                  onClick={() => {
                    if (!isGhostClick(sheetAtRef.current)) onRunMenuAction(sheet.m, it.action);
                  }}
                >
                  {menuIcon(it.action)}
                  <span>{it.label}</span>
                </button>
              ))}
              <button
                type="button"
                className={cx("sheet-item sheet-cancel")}
                onClick={() => {
                  if (!isGhostClick(sheetAtRef.current)) onCloseSheet();
                }}
              >
                取消
              </button>
            </div>
          </div>
        );
      })()}

      {supDrawer.open && (
        <LazyErrorBoundary label="推理记录" onDismiss={onCloseSupDrawer}>
          <Suspense fallback={<LazyFallback label="正在加载推理记录…" />}>
            <SubagentDrawer
              supervisor={activeSupervisor}
              conversationId={conv.id}
              hostId={
                supDrawer.hostId ??
                activeSupervisor?.host_id ??
                activeSupervisorHost?.id ??
                null
              }
              onOpenConfig={onOpenSupConfigFromDrawer}
              onClose={onCloseSupDrawer}
            />
          </Suspense>
        </LazyErrorBoundary>
      )}

      {supConfigHost && (
        <LazyErrorBoundary label="主管配置" onDismiss={onCloseSupConfig} resetKey={supConfigHost.id}>
          <Suspense fallback={<LazyFallback label="正在加载主管配置…" />}>
            <SupervisorConfigModal host={supConfigHost} onClose={onCloseSupConfig} />
          </Suspense>
        </LazyErrorBoundary>
      )}

      {hint && <div className={cx("op-hint")}>{hint}</div>}
    </>
  );
});

export default ChatOverlays;
