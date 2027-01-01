import { lazy, Suspense, useEffect, useLayoutEffect, useRef, useState } from "react";
import { harnessApi, session } from "../../api";
import { setHarnessPresence } from "../../localMcp";
import { applyHarnessEvent, pushToast, setState, upsertHarnessMachine, useAppSelector } from "../../store";
import { bindStyles } from "../../styles/cx";
import type { HarnessAttachmentView, HarnessMachineView, HarnessMessageView, HarnessPolicy } from "../../types";
import { openHarnessMachine, refreshHarnessMachines, updateHarnessMachine } from "../../ws";
import { ChunkErrorBoundary } from "../ChunkErrorBoundary";
import { pushBackLayer } from "../chat/backStack";
import { ChevronLeftIcon, DownloadIcon, FileTextIcon, SearchIcon, TerminalIcon, TrashIcon } from "../icons";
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
    } catch (e) {
      pushToast({ title: "下载失败", text: String(e) });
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

const kinds = { approval: "需审批", question: "有疑问", done: "已完成" };
const policies = { auto: "跟随位置", always: "永远接收", muted: "永久静音" };

function status(machine: HarnessMachineView) {
  if (machine.send_policy !== "auto") return policies[machine.send_policy];
  return machine.is_present ? "当前在场·已静音" : "监听中";
}

function displayHarness(name: string) {
  const lower = name.trim().toLowerCase();
  const head = lower.split(/[-_\s]/)[0];
  if (head === "codex") return "Codex";
  if (lower.startsWith("claude")) return "Claude Code";
  if (lower.startsWith("antigravity")) return "Antigravity";
  if (head === "dsh" || lower.startsWith("deepseek")) return "DeepSeek Harness";
  if (head === "pi" || lower.includes("-pi-")) return "Pi";
  return name;
}

function NotificationCard({ message }: { message: HarnessMessageView }) {
  const [expanded, setExpanded] = useState(false);
  const source = [message.harness_name && displayHarness(message.harness_name), message.project_name]
    .filter(Boolean)
    .join(" · ");
  const genericTitle =
    (message.kind === "done" && message.task_title === "执行完成") ||
    (message.kind === "approval" && message.task_title === "需要审批") ||
    (message.kind === "question" && message.task_title === "等待确认");
  const showTitle = Boolean(message.task_title && !(genericTitle && message.content));
  const long = Boolean(message.content && (message.content.length > 220 || message.content.split("\n").length > 4));
  return (
    <article className={styles.card} data-kind={message.kind}>
      <header>
        <div className={styles.headLeft}>
          <strong>{kinds[message.kind]}</strong>
          {source && <span className={styles.source}>{source}</span>}
        </div>
        <time dateTime={message.created_at}>{fmtRelativeTime(message.created_at)}</time>
      </header>
      {showTitle && <h4 className={styles.title}>{message.task_title}</h4>}
      {message.content && (
        <div className={long && !expanded ? styles.clamped : styles.body}>
          <ChunkErrorBoundary fallback={<span>{message.content}</span>}>
            <Suspense fallback={<span>{message.content}</span>}>
              <AcpMarkdown text={message.content} variant="supervisor" interactive />
            </Suspense>
          </ChunkErrorBoundary>
        </div>
      )}
      {long && (
        <button type="button" className={styles.more} onClick={() => setExpanded((v) => !v)}>
          {expanded ? "收起" : "展开全文"}
        </button>
      )}
      {message.attachment && <HarnessAttachmentCard att={message.attachment} />}
    </article>
  );
}

function MachineTimeline({ machine, mobile }: { machine: HarnessMachineView; mobile: boolean }) {
  const id = machine.id;
  const messages = useAppSelector((s) => s.harnessMessages[id]);
  const wsReady = useAppSelector((s) => s.wsReady);
  const scroller = useRef<HTMLDivElement>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const empty = machine.message_count === 0;
  const latest = messages?.[messages.length - 1]?.seq;

  useEffect(() => {
    if (empty) return;
    let cancelled = false;
    const gen = session();
    void harnessApi.listMessages(id).then((page) => {
      if (cancelled || session() !== gen) return;
      setState((s) => {
        const last = page[page.length - 1]?.seq ?? 0;
        const incoming = s.harnessMessages[id]?.filter((m) => m.seq > last) ?? [];
        return { harnessMessages: { ...s.harnessMessages, [id]: [...page, ...incoming] } };
      });
    }).catch((e) => { if (!cancelled) setError(String(e)); });
    return () => { cancelled = true; };
  }, [id, wsReady, empty]);

  useLayoutEffect(() => {
    if (scroller.current) scroller.current.scrollTop = scroller.current.scrollHeight;
  }, [latest]);

  useEffect(() => {
    if (!machine.unread_count || !messages?.length) return;
    let busy = false;
    const read = () => {
      if (busy || document.hidden || !document.hasFocus()) return;
      busy = true;
      const gen = session();
      void harnessApi.markRead(id).then((updated) => {
        if (gen !== session()) return;
        setState((s) => {
          const current = s.harnessMachines.find((m) => m.id === id);
          if (!current || current.last_message_at !== updated.last_message_at ||
              current.message_count !== updated.message_count || current.unread_count === updated.unread_count) return {};
          return { harnessMachines: upsertHarnessMachine(s.harnessMachines, {
            ...current, unread_count: updated.unread_count,
          }) };
        });
      }).catch((e) => setError(String(e))).finally(() => { busy = false; });
    };
    read();
    document.addEventListener("visibilitychange", read);
    window.addEventListener("focus", read);
    return () => {
      document.removeEventListener("visibilitychange", read);
      window.removeEventListener("focus", read);
    };
  }, [id, machine.unread_count, latest]);

  const older = async () => {
    if (!messages?.length || busy) return;
    setBusy(true);
    const gen = session();
    try {
      const page = await harnessApi.listMessages(id, { before_seq: messages[0].seq });
      if (gen !== session() || !page.length) return;
      const pane = scroller.current;
      const oldHeight = pane?.scrollHeight ?? 0;
      setState((s) => {
        const current = s.harnessMessages[id];
        if (!current?.length || current[0].id !== messages[0].id) return {};
        return { harnessMessages: { ...s.harnessMessages, [id]: [...page, ...current] } };
      });
      if (pane) requestAnimationFrame(() => { pane.scrollTop += pane.scrollHeight - oldHeight; });
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const update = async (policy?: HarnessPolicy) => {
    if (busy) return;
    const gen = session();
    if (!policy && !await confirmDialog(`清空「${machine.name}」的全部通知和附件？机器将继续接收新通知。`, {
      title: "清空记录", okText: "清空", danger: true,
    })) return;
    if (gen !== session()) return;
    setBusy(true);
    setError("");
    try {
      if (policy) {
        await updateHarnessMachine(id, { send_policy: policy });
        return;
      }
      await harnessApi.clearMessages(id);
      if (gen !== session()) return;
      setState((s) => {
        const current = s.harnessMachines.find((m) => m.id === id);
        if (!current) return {};
        // 清空的响应可能晚于下一条通知，保留新消息和实时状态。
        if (current.last_message_at !== machine.last_message_at && current.message_count > 0) return {};
        return {
          ...applyHarnessEvent(s, "machine_cleared", { machine_id: id }),
          harnessMachines: upsertHarnessMachine(s.harnessMachines, {
            ...current, unread_count: 0, message_count: 0, last_message_preview: "",
            last_message_at: null, last_message_kind: null,
          }),
        };
      });
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <section className={styles.detail} aria-label="通知记录">
      <header className={styles.head}>
        {mobile && (
          <button
            type="button"
            className={styles.backBtn}
            aria-label="返回"
            onClick={() => setState({ activeHarnessMachineId: null })}
          >
            <ChevronLeftIcon size={20} />
          </button>
        )}
        <div className={styles.identity}>
          <h2>{machine.name}</h2>
          <span>{machine.online ? "在线" : "离线"} · {status(machine)}</span>
        </div>
        <div className={styles.segment} role="group" aria-label="发送策略">
          {(Object.keys(policies) as HarnessPolicy[]).map((policy) => (
            <button key={policy} disabled={busy} aria-pressed={machine.send_policy === policy}
              onClick={() => void update(policy)}>{policies[policy]}</button>
          ))}
        </div>
        <button className={styles.remove} disabled={busy || empty} onClick={() => void update()}>
          <TrashIcon />清空记录
        </button>
      </header>
      {error && <p role="alert">{error}</p>}
      <div className={styles.timeline} ref={scroller}>
        {!!messages?.length && messages.length < machine.message_count &&
          <button disabled={busy} onClick={() => void older()}>加载更早的通知</button>}
        {empty ? <p className={styles.emptyState}>这台机器还没有通知</p> :
          messages?.map((m) => <NotificationCard key={m.id} message={m} />) ??
          <p className={styles.emptyState}>正在读取通知…</p>}
      </div>
    </section>
  );
}

export default function HarnessWorkspace({ embedded = false }: { embedded?: boolean } = {}) {
  const machines = useAppSelector((s) => s.harnessMachines);
  const loaded = useAppSelector((s) => s.harnessLoaded);
  const activeId = useAppSelector((s) => s.activeHarnessMachineId);
  const present = useAppSelector((s) => s.harnessPresence.present_token_id);
  const mobile = useMobileLayout();
  const [query, setQuery] = useState("");
  const [error, setError] = useState("");
  const active = machines.find((m) => m.id === activeId);
  const filtered = machines.filter((m) =>
    [m.name, m.last_message_preview].some((text) => text.toLowerCase().includes(query.trim().toLowerCase())));
  const selectMachine = (id: string) => {
    if (embedded) setState({ activeHarnessMachineId: id });
    else openHarnessMachine(id);
  };

  useEffect(() => {
    void refreshHarnessMachines().catch((e) => setError(String(e)));
  }, []);
  useEffect(() => {
    if (!mobile && !active && machines.length) selectMachine(machines[0].id);
    if (mobile && active) return pushBackLayer(() => setState({ activeHarnessMachineId: null }), { priority: 0 });
  }, [embedded, mobile, active?.id, machines.length]);

  const choose = (id: string | null) => {
    setError("");
    void setHarnessPresence(id).catch((e) => setError(String(e)));
  };

  return (
    <div className={styles.workspace} data-detail={Boolean(active)}>
      <div className={styles.switcher} data-presence-switcher role="group" aria-label="当前所在">
        <strong>当前所在</strong>
        {machines.map((m) => (
          <button key={m.id} aria-pressed={present === m.id} onClick={() => choose(m.id)}>{m.name}</button>
        ))}
        <button aria-pressed={present === null} onClick={() => choose(null)}>外出（全发）</button>
      </div>
      {error && <p role="alert">{error}</p>}
      <div className={styles.columns}>
        {(!mobile || !active) && (
          <aside className={styles.sidebar}>
            <h2>机器通知</h2>
            <label className={styles.search}><SearchIcon /><input type="search" placeholder="搜索机器或通知"
              value={query} onChange={(e) => setQuery(e.target.value)} /></label>
            <div className={styles.list}>
              {filtered.map((m) => (
                <button className={styles.machine} key={m.id} aria-current={m.id === activeId}
                  onClick={() => selectMachine(m.id)}>
                  <span className={styles.avatar}><TerminalIcon size={19} />
                    <i data-online={m.online} title={m.online ? "在线" : "离线"} /></span>
                  <b>{m.name}</b>
                  <time>{m.last_message_at && fmtRelativeTime(m.last_message_at)}</time>
                  <span className={styles.status} data-muted={m.send_policy === "muted" || (m.is_present && m.send_policy === "auto")}>
                    {status(m)}
                  </span>
                  <span className={styles.preview}>{m.last_message_preview || "暂无通知"}</span>
                  {m.unread_count > 0 && <em>{m.unread_count > 99 ? "99+" : m.unread_count}</em>}
                </button>
              ))}
              {!filtered.length && <p className={styles.emptyState}>{!loaded ? "正在读取机器…" : query ?
                "没有匹配的机器" : "在桌面端「设置 → 本机与 Harness」配对或启用通知后，机器会出现在这里。"}</p>}
            </div>
          </aside>
        )}
        {active ? <MachineTimeline key={active.id} machine={active} mobile={mobile} /> :
          !mobile && <p className={styles.emptyState}>选择一台机器查看通知</p>}
      </div>
    </div>
  );
}
