import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { harnessApi } from "../../api";
import {
  setState,
  upsertHarnessMessage,
  upsertHarnessSession,
  useAppSelector,
} from "../../store";
import { bindStyles } from "../../styles/cx";
import type { HarnessAttachmentView, HarnessMessageView, HarnessSessionView } from "../../types";
import { openHarnessSession, refreshHarnessSessions } from "../../ws";
import { ChunkErrorBoundary } from "../ChunkErrorBoundary";
import { pushBackLayer } from "../chat/backStack";
import {
  CheckIcon,
  DownloadIcon,
  FileTextIcon,
  PaperclipIcon,
  SearchIcon,
  SendIcon,
  TerminalIcon,
  TrashIcon,
  XIcon,
} from "../icons";
import { confirmDialog } from "../Modal";
import { useMobileLayout } from "../useMobileViewport";
import styles from "./HarnessWorkspace.module.css";

const cx = bindStyles(styles);

const AcpMarkdown = lazy(() =>
  import("../acp/AcpMarkdown").then((m) => ({ default: m.AcpMarkdown })),
);

function fmtRelativeTime(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return "";
  const now = new Date();
  if (
    d.getFullYear() === now.getFullYear() &&
    d.getMonth() === now.getMonth() &&
    d.getDate() === now.getDate()
  ) {
    return d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  }
  return `${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")} ${d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}`;
}

function fmtSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function statusMeta(status: HarnessSessionView["status"]): {
  label: string;
  dotClass: string;
  badgeClass: string;
} {
  switch (status) {
    case "waiting":
      return { label: "等待回复", dotClass: "dot-waiting", badgeClass: "status-waiting" };
    case "done":
      return { label: "已完成", dotClass: "dot-done", badgeClass: "status-done" };
    default:
      return { label: "运行中", dotClass: "dot-running", badgeClass: "status-running" };
  }
}

function HarnessAttachmentCard({ att }: { att: HarnessAttachmentView }) {
  const isImage = att.mime.startsWith("image/");
  const [imgUrl, setImgUrl] = useState<string | null>(null);
  const [dlBusy, setDlBusy] = useState(false);

  useEffect(() => {
    if (!isImage) return;
    let alive = true;
    let objectUrl: string | null = null;
    void harnessApi
      .fetchFileBlob(att.id)
      .then((blob) => {
        if (!alive) return;
        objectUrl = URL.createObjectURL(blob);
        setImgUrl(objectUrl);
      })
      .catch(() => {});
    return () => {
      alive = false;
      if (objectUrl) URL.revokeObjectURL(objectUrl);
    };
  }, [att.id, isImage]);

  const onDownload = async () => {
    if (dlBusy) return;
    setDlBusy(true);
    try {
      await harnessApi.downloadFile(att.id, att.file_name);
    } finally {
      setDlBusy(false);
    }
  };

  return (
    <div className={cx("att-box")}>
      {isImage && imgUrl && (
        <img
          src={imgUrl}
          alt={att.file_name}
          className={cx("att-img")}
          onClick={() => void onDownload()}
          title="点击下载原图"
        />
      )}
      <button
        type="button"
        className={cx("att-file")}
        disabled={dlBusy}
        onClick={() => void onDownload()}
      >
        <FileTextIcon size={16} />
        <span>
          <strong>{att.file_name}</strong>{" "}
          <span style={{ opacity: 0.7 }}>({fmtSize(att.size)})</span>
        </span>
        <DownloadIcon />
      </button>
    </div>
  );
}

export default function HarnessWorkspace() {
  const sessions = useAppSelector((s) => s.harnessSessions);
  const loaded = useAppSelector((s) => s.harnessLoaded);
  const activeId = useAppSelector((s) => s.activeHarnessSessionId);
  const activeMessages = useAppSelector((s) =>
    s.activeHarnessSessionId ? s.harnessMessages[s.activeHarnessSessionId] : undefined,
  );
  const isMobile = useMobileLayout();

  const [query, setQuery] = useState("");
  const [draft, setDraft] = useState("");
  const [pendingFile, setPendingFile] = useState<File | null>(null);
  const [sending, setSending] = useState(false);
  const [cleaning, setCleaning] = useState(false);
  const [loadingMsgs, setLoadingMsgs] = useState(false);
  const [err, setErr] = useState("");

  const fileInputRef = useRef<HTMLInputElement>(null);
  const timelineEndRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    void refreshHarnessSessions().catch((e) => {
      setErr(e instanceof Error ? e.message : "加载任务列表失败");
    });
  }, []);

  // 移动端返回键退出当前任务详情
  useEffect(() => {
    if (!isMobile || !activeId) return;
    return pushBackLayer(() => setState({ activeHarnessSessionId: null }), { priority: 0 });
  }, [isMobile, activeId]);

  const filteredSessions = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return sessions;
    return sessions.filter(
      (s) =>
        s.session_name.toLowerCase().includes(q) ||
        s.machine_name.toLowerCase().includes(q) ||
        s.harness_name.toLowerCase().includes(q) ||
        s.project_name.toLowerCase().includes(q) ||
        s.last_message_preview.toLowerCase().includes(q),
    );
  }, [sessions, query]);

  const doneCount = useMemo(
    () => sessions.filter((s) => s.status === "done").length,
    [sessions],
  );

  const activeSession = useMemo(
    () => sessions.find((s) => s.id === activeId) ?? null,
    [sessions, activeId],
  );

  // 桌面端自动选中最新一条（若当前未选）
  useEffect(() => {
    if (isMobile) return;
    if (!activeId && sessions.length > 0) {
      openHarnessSession(sessions[0].id);
    }
  }, [isMobile, activeId, sessions]);

  // 加载当前会话消息历史
  useEffect(() => {
    if (!activeId) return;
    let alive = true;
    setErr("");
    setLoadingMsgs(true);
    void harnessApi
      .listMessages(activeId, { limit: 150 })
      .then((list) => {
        if (!alive) return;
        setState((cur) => ({
          harnessMessages: { ...cur.harnessMessages, [activeId]: list },
        }));
      })
      .catch((e) => {
        if (!alive) return;
        setErr(e instanceof Error ? e.message : "加载消息失败");
      })
      .finally(() => {
        if (alive) setLoadingMsgs(false);
      });
    return () => {
      alive = false;
    };
  }, [activeId]);

  // 滚动到最新消息
  useEffect(() => {
    timelineEndRef.current?.scrollIntoView?.({ behavior: "smooth", block: "end" });
  }, [activeId, activeMessages?.length]);

  const onCleanupDone = async () => {
    if (cleaning || doneCount === 0) return;
    const ok = await confirmDialog(
      `确定清理全部 ${doneCount} 个已完成的任务会话及其附件？此操作不可恢复。`,
      { title: "清理已完成任务", okText: "确认清理", danger: true },
    );
    if (!ok) return;
    setCleaning(true);
    setErr("");
    try {
      const res = await harnessApi.cleanupSessions({ scope: "done" });
      if (res.deleted_ids.length > 0) {
        const rm = new Set(res.deleted_ids);
        setState((cur) => {
          const nextMsgs = { ...cur.harnessMessages };
          for (const id of rm) delete nextMsgs[id];
          return {
            harnessSessions: cur.harnessSessions.filter((s) => !rm.has(s.id)),
            activeHarnessSessionId:
              cur.activeHarnessSessionId && rm.has(cur.activeHarnessSessionId)
                ? null
                : cur.activeHarnessSessionId,
            harnessMessages: nextMsgs,
          };
        });
      }
    } catch (e) {
      setErr(e instanceof Error ? e.message : "清理失败");
    } finally {
      setCleaning(false);
    }
  };

  const onToggleDone = async (sess: HarnessSessionView) => {
    setErr("");
    const nextStatus = sess.status === "done" ? "running" : "done";
    try {
      const updated = await harnessApi.patchSession(sess.id, { status: nextStatus });
      setState((cur) => ({
        harnessSessions: upsertHarnessSession(cur.harnessSessions, updated),
      }));
    } catch (e) {
      setErr(e instanceof Error ? e.message : "更新状态失败");
    }
  };

  const onDeleteSession = async (sess: HarnessSessionView) => {
    const ok = await confirmDialog(
      `删除任务「${sess.session_name}」？聊天记录与关联附件将一并清除。`,
      { title: "删除任务会话", okText: "删除", danger: true },
    );
    if (!ok) return;
    setErr("");
    try {
      await harnessApi.deleteSession(sess.id);
      setState((cur) => {
        const nextMsgs = { ...cur.harnessMessages };
        delete nextMsgs[sess.id];
        return {
          harnessSessions: cur.harnessSessions.filter((x) => x.id !== sess.id),
          activeHarnessSessionId:
            cur.activeHarnessSessionId === sess.id ? null : cur.activeHarnessSessionId,
          harnessMessages: nextMsgs,
        };
      });
    } catch (e) {
      setErr(e instanceof Error ? e.message : "删除失败");
    }
  };

  const onSend = useCallback(async () => {
    if (!activeSession || sending) return;
    const content = draft.trim();
    if (!content && !pendingFile) return;
    setSending(true);
    setErr("");
    try {
      let attachmentId: string | null = null;
      if (pendingFile) {
        const att = await harnessApi.uploadFile(activeSession.id, pendingFile);
        attachmentId = att.id;
      }
      const res = await harnessApi.sendMessage(activeSession.id, {
        content,
        attachment_id: attachmentId,
      });
      setDraft("");
      setPendingFile(null);
      setState((cur) => ({
        harnessSessions: upsertHarnessSession(cur.harnessSessions, res.session),
        harnessMessages: {
          ...cur.harnessMessages,
          [res.session.id]: upsertHarnessMessage(
            cur.harnessMessages[res.session.id] ?? [],
            res.message,
          ),
        },
      }));
    } catch (e) {
      setErr(e instanceof Error ? e.message : "发送失败");
    } finally {
      setSending(false);
    }
  }, [activeSession, sending, draft, pendingFile]);

  const workspaceClass = cx(
    `workspace ${activeSession ? "workspace-has-active" : "workspace-no-active"}`,
  );

  return (
    <div className={workspaceClass} data-testid="harness-workspace">
      <aside className={cx("sidebar")} aria-label="外部 Harness 任务列表">
        <div className={cx("side-head")}>
          <h2 className={cx("side-title")}>任务</h2>
          <button
            type="button"
            className={cx("cleanup-btn")}
            data-testid="harness-cleanup-done-btn"
            disabled={cleaning || doneCount === 0}
            onClick={() => void onCleanupDone()}
            title="一键清除所有已完成的任务会话"
          >
            <TrashIcon size={13} />
            <span>{doneCount > 0 ? `清理已完成 (${doneCount})` : "清理已完成"}</span>
          </button>
        </div>

        <div className={cx("search-wrap")}>
          <span className={cx("search-icon")}>
            <SearchIcon size={14} />
          </span>
          <input
            type="search"
            className={cx("search-input")}
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder="搜索机器、Harness、项目或会话..."
            aria-label="搜索任务会话"
          />
        </div>

        <div className={cx("list")} data-testid="harness-session-list">
          {!loaded && sessions.length === 0 ? (
            <div className={cx("side-empty")}>正在加载任务会话…</div>
          ) : filteredSessions.length === 0 ? (
            <div className={cx("side-empty")}>
              <TerminalIcon size={28} />
              <div>
                {sessions.length === 0
                  ? "暂无外部 Harness 任务会话"
                  : "没有匹配的任务会话"}
              </div>
              {sessions.length === 0 && (
                <>
                  <div style={{ fontSize: 12, lineHeight: 1.5 }}>
                    在远程电脑配置 MCP 或 <code>chat-bridge</code> 后，任务会按时间倒序出现在这里，无需创建机器人账号。
                  </div>
                  <button
                    type="button"
                    className={cx("side-empty-btn")}
                    onClick={() => setState({ tab: "me" })}
                  >
                    前往 Harness 接入设置
                  </button>
                </>
              )}
            </div>
          ) : (
            filteredSessions.map((s) => {
              const st = statusMeta(s.status);
              const isSelected = s.id === activeId;
              return (
                <button
                  key={s.id}
                  type="button"
                  data-testid={`harness-session-item-${s.id}`}
                  className={cx(
                    `item${isSelected ? " item-active" : ""}${s.status === "done" ? " item-done" : ""}`,
                  )}
                  onClick={() => openHarnessSession(s.id)}
                >
                  <div className={cx("item-top")}>
                    <div className={cx("item-name-wrap")}>
                      <span className={cx(`status-dot ${st.dotClass}`)} aria-hidden="true" />
                      <span className={cx("item-name")}>{s.session_name}</span>
                    </div>
                    <span className={cx("item-time")}>{fmtRelativeTime(s.last_message_at)}</span>
                  </div>

                  <div className={cx("item-meta")}>
                    <span className={cx("meta-pill meta-pill-machine")} title={`机器：${s.machine_name}`}>
                      {s.machine_name}
                    </span>
                    <span className={cx("meta-pill meta-pill-harness")} title={`Harness：${s.harness_name}`}>
                      {s.harness_name || "Harness"}
                    </span>
                    <span className={cx("meta-pill meta-pill-project")} title={`项目：${s.project_name}`}>
                      {s.project_name}
                    </span>
                    <span className={cx(`status-badge ${st.badgeClass}`)}>{st.label}</span>
                  </div>

                  <div className={cx("item-foot")}>
                    <span className={cx("item-preview")}>
                      {s.last_message_preview || "会话已建立"}
                    </span>
                    {s.unread_count > 0 && (
                      <span className={cx("unread-badge")}>
                        {s.unread_count > 99 ? "99+" : s.unread_count}
                      </span>
                    )}
                  </div>
                </button>
              );
            })
          )}
        </div>
      </aside>

      <main className={cx("main")}>
        {!activeSession ? (
          <div className={cx("main-empty")}>
            <TerminalIcon size={36} />
            <h3>选择一个远程任务开始对话</h3>
            <p>
              来自不同电脑的 Codex、Claude Code、OpenCode 或脚本都会以独立会话出现在左侧，按最新消息时间倒序排列，互不串线。
            </p>
          </div>
        ) : (
          <>
            <header className={cx("chat-head")} data-testid="harness-chat-head">
              <div className={cx("chat-head-left")}>
                <button
                  type="button"
                  className={cx("mobile-back")}
                  aria-label="返回任务列表"
                  onClick={() => setState({ activeHarnessSessionId: null })}
                >
                  ‹
                </button>
                <div className={cx("chat-head-info")}>
                  <div className={cx("chat-head-title-row")}>
                    <h3 className={cx("chat-head-title")}>{activeSession.session_name}</h3>
                    <span className={cx(`status-badge ${statusMeta(activeSession.status).badgeClass}`)}>
                      {statusMeta(activeSession.status).label}
                    </span>
                  </div>
                  <div className={cx("chat-head-meta")}>
                    <span title="机器名称">机器：{activeSession.machine_name}</span>
                    <span className={cx("meta-sep")}>·</span>
                    <span title="Harness 名称">Harness：{activeSession.harness_name || "Harness"}</span>
                    <span className={cx("meta-sep")}>·</span>
                    <span title="项目名称">项目：{activeSession.project_name}</span>
                  </div>
                </div>
              </div>

              <div className={cx("chat-head-actions")}>
                <button
                  type="button"
                  className={cx("head-btn")}
                  data-testid="harness-toggle-done-btn"
                  onClick={() => void onToggleDone(activeSession)}
                >
                  <CheckIcon size={14} />
                  <span>{activeSession.status === "done" ? "重新打开" : "标记完成"}</span>
                </button>
                <button
                  type="button"
                  className={cx("head-btn head-btn-danger")}
                  data-testid="harness-delete-btn"
                  onClick={() => void onDeleteSession(activeSession)}
                >
                  <TrashIcon size={14} />
                  <span>删除会话</span>
                </button>
              </div>
            </header>

            <div className={cx("timeline")} data-testid="harness-timeline">
              {loadingMsgs && (!activeMessages || activeMessages.length === 0) ? (
                <div className={cx("side-empty")}>正在加载消息记录…</div>
              ) : (activeMessages ?? []).length === 0 ? (
                <div className={cx("side-empty")}>暂无消息，可直接发送指令给远程 Harness。</div>
              ) : (
                (activeMessages as HarnessMessageView[]).map((m) => {
                  const isUser = m.sender === "user";
                  return (
                    <div
                      key={m.id}
                      className={cx(`msg-row ${isUser ? "msg-user" : "msg-harness"}`)}
                      data-testid={`harness-msg-${m.sender}`}
                    >
                      <div className={cx("msg-meta")}>
                        <span>
                          {isUser
                            ? "我"
                            : `${activeSession.machine_name} · ${activeSession.harness_name || "Harness"}`}
                        </span>
                        <span>{fmtRelativeTime(m.created_at)}</span>
                      </div>
                      <div
                        className={cx(
                          `msg-bubble ${isUser ? "bubble-user" : "bubble-harness"}`,
                        )}
                      >
                        {m.content &&
                          (isUser ? (
                            m.content
                          ) : (
                            <ChunkErrorBoundary fallback={<span>{m.content}</span>}>
                              <Suspense fallback={<span>{m.content}</span>}>
                                <AcpMarkdown text={m.content} variant="supervisor" interactive />
                              </Suspense>
                            </ChunkErrorBoundary>
                          ))}
                        {m.attachment && <HarnessAttachmentCard att={m.attachment} />}
                      </div>
                    </div>
                  );
                })
              )}
              {activeSession.status === "waiting" && (
                <div className={cx("waiting-cue")} data-testid="harness-waiting-cue">
                  <span className={cx("status-dot dot-waiting")} aria-hidden="true" />
                  <span>远程 Harness 正在等待你的回复…</span>
                </div>
              )}
              <div ref={timelineEndRef} />
            </div>

            <div className={cx("composer-wrap")}>
              {err && (
                <div className={cx("composer-err")} role="alert">
                  {err}
                </div>
              )}
              {pendingFile && (
                <div className={cx("pending-file")}>
                  <FileTextIcon size={14} />
                  <span>
                    {pendingFile.name} ({fmtSize(pendingFile.size)})
                  </span>
                  <button
                    type="button"
                    aria-label="移除附件"
                    onClick={() => setPendingFile(null)}
                  >
                    <XIcon size={13} />
                  </button>
                </div>
              )}
              <div className={cx("composer")}>
                <input
                  ref={fileInputRef}
                  type="file"
                  hidden
                  onChange={(e) => {
                    const f = e.target.files?.[0] ?? null;
                    if (f) setPendingFile(f);
                    e.target.value = "";
                  }}
                />
                <button
                  type="button"
                  className={cx("attach-btn")}
                  aria-label="添加附件"
                  title="上传附件发送给远程 Harness"
                  onClick={() => fileInputRef.current?.click()}
                >
                  <PaperclipIcon />
                </button>
                <textarea
                  className={cx("composer-input")}
                  data-testid="harness-reply-input"
                  rows={1}
                  value={draft}
                  onChange={(e) => setDraft(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
                      e.preventDefault();
                      void onSend();
                    }
                  }}
                  placeholder={`回复 ${activeSession.machine_name} / ${activeSession.session_name}…（Enter 发送，Shift+Enter 换行）`}
                />
                <button
                  type="button"
                  className={cx("send-btn")}
                  data-testid="harness-send-btn"
                  disabled={sending || (!draft.trim() && !pendingFile)}
                  onClick={() => void onSend()}
                >
                  <SendIcon size={14} />
                  <span>{sending ? "发送中" : "发送"}</span>
                </button>
              </div>
            </div>
          </>
        )}
      </main>
    </div>
  );
}
