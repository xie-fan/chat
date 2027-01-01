import { bindStyles } from "../styles/cx";
import styles from "./ChatScreen.module.css";
import { Suspense, useEffect, useRef, useState } from "react";
import { getServer } from "../api";
import { revealDownloaded } from "../download";
import { windowForeground } from "../notify";
import {
  dismissToast,
  harnessRailSummary,
  isMuted,
  isPersonalAgentEnabled,
  personalAgentAccountKeyOf,
  selectPersonalAgent,
  setState,
  useAppSelector,
} from "../store";
import {
  readThemeChoice,
  resolveRenderedDark,
  toggleQuickTheme,
} from "../theme";
import {
  openConversation,
  openConversationFromNotification,
  openHarnessMachine,
  openPersonalAgentDm,
  refreshHarnessMachines,
  refreshPersonalAgent,
} from "../ws";
import { installPaTaskWsBridge } from "../personalAgentTaskSync";
import Avatar from "./Avatar";
import { LazyFallback } from "./ChunkErrorBoundary";
import { LazyErrorBoundary, retryableLazy } from "./LazyErrorBoundary";
import InteractiveRow from "./InteractiveRow";
import ChatView from "./chat/ChatView";
import ConvList from "./chat/ConvList";
import { bindBackHistory } from "./chat/backStack";
import { useMobileLayout } from "./useMobileViewport";
import {
  ChatBubbleIcon,
  ContactsIcon,
  GearIcon,
  MoonIcon,
  ShieldIcon,
  SunIcon,
  TerminalIcon,
  WifiIcon,
  WifiOffIcon,
} from "./icons";

const cx = bindStyles(styles);

const ContactsPanel = retryableLazy(() => import("./ContactsPanel"));
const HarnessWorkspace = retryableLazy(() => import("./harness/HarnessWorkspace"));
const MePanel = retryableLazy(() => import("./me/MePanel"));
const AdminPanel = retryableLazy(() => import("./admin/AdminPanel"));

export default function ChatScreen() {
  const me = useAppSelector((s) => s.me);
  const tab = useAppSelector((s) => s.tab);
  const hasActiveConv = useAppSelector(
    (s) => Boolean(s.activeConv) && s.conversations.some((c) => c.id === s.activeConv),
  );
  const hasActiveTask = useAppSelector(
    (s) =>
      Boolean(s.activeHarnessMachineId) &&
      s.harnessMachines.some((x) => x.id === s.activeHarnessMachineId),
  );
  const wsReady = useAppSelector((s) => s.wsReady);
  const toasts = useAppSelector((s) => s.toasts);
  const totalUnread = useAppSelector((s) =>
    s.conversations.reduce(
      (n, c) => (isMuted(c) && !c.has_mention ? n : n + c.unread_count),
      0,
    ),
  );
  const taskBadgeCount = useAppSelector((s) => harnessRailSummary(s.harnessMachines));
  const pendingReq = useAppSelector((s) => s.requests.incoming.length);
  const paAccountKey = personalAgentAccountKeyOf(getServer(), me?.id);
  const personalAgent = useAppSelector((s) => selectPersonalAgent(s, paAccountKey));
  const paEnabled = isPersonalAgentEnabled(personalAgent);
  const [isDark, setIsDark] = useState(() =>
    resolveRenderedDark(readThemeChoice(localStorage)),
  );

  useEffect(() => {
    const mq = window.matchMedia?.("(prefers-color-scheme: dark)");
    const sync = () =>
      setIsDark(resolveRenderedDark(readThemeChoice(localStorage)));
    mq?.addEventListener("change", sync);
    return () => mq?.removeEventListener("change", sync);
  }, []);

  const isMobile = useMobileLayout();
  const mobileChatCovered = isMobile && tab === "chats" && hasActiveConv;
  const mobileTaskCovered = !paEnabled && isMobile && tab === "tasks" && hasActiveTask;
  const railRef = useRef<HTMLElement>(null);

  // 启用个人 Agent 后若仍处于隐藏的「任务」页（含托盘恢复/他端开启），自动切回个人 Agent 唯一私聊
  useEffect(() => {
    if (!paEnabled || tab !== "tasks" || !personalAgent?.dm_id) return;
    if (windowForeground()) {
      openPersonalAgentDm(personalAgent.dm_id);
    } else {
      setState({ tab: "chats", activeConv: personalAgent.dm_id });
    }
  }, [paEnabled, tab, personalAgent?.dm_id]);

  // 移动端全屏会话/任务覆盖在底部栏与列表之上时，对被遮挡的底层区域置 inert 防止焦点穿透
  useEffect(() => {
    const rail = railRef.current;
    if (!rail) return;
    rail.inert = mobileChatCovered || mobileTaskCovered;
    return () => {
      rail.inert = false;
    };
  }, [mobileChatCovered, mobileTaskCovered]);

  // 移动端系统侧滑返回 / Android 返回键 / 浏览器后退历史同步
  useEffect(() => bindBackHistory(), []);

  const paSyncedAccountRef = useRef<string | null>(null);
  // 登录、切号或重连后同步机器列表、在场状态、未读数与个人 Agent 状态。
  useEffect(() => {
    installPaTaskWsBridge();
    if (!wsReady || !me?.id) return;
    void refreshHarnessMachines().catch(() => {});
    const key = `${getServer()}|${me.id}`;
    const force = paSyncedAccountRef.current === key;
    paSyncedAccountRef.current = key;
    void refreshPersonalAgent({ force }).catch(() => {});
  }, [wsReady, me?.id]);

  return (
    <div className={cx("shell")} data-critical="shell">
      <nav ref={railRef} className={cx("rail")} data-critical="rail" aria-label="主导航">
        <button
          type="button"
          className={cx("rail-avatar-btn")}
          onClick={() => setState({ tab: "me" })}
          title={me?.display_name || "个人设置"}
          style={{ border: "none", background: "transparent", padding: 0, cursor: "pointer" }}
        >
          <Avatar
            className={cx("rail-avatar")}
            userId={me?.id}
            name={me?.display_name ?? ""}
            avatarVersion={me?.avatar_version}
            hasAvatar={me?.has_avatar}
          />
        </button>

        <button
          type="button"
          className={cx(`rail-btn${tab === "chats" ? " on" : ""}`)}
          aria-current={tab === "chats" ? "page" : undefined}
          onClick={() => setState({ tab: "chats" })}
          data-testid="rail-chats"
        >
          <span className={cx("rail-ico")}>
            <ChatBubbleIcon />
            {totalUnread > 0 && (
              <em className={cx("badge")}>{totalUnread > 99 ? "99+" : totalUnread}</em>
            )}
          </span>
          <span>消息</span>
        </button>

        {!paEnabled && (
          <button
            type="button"
            className={cx(`rail-btn${tab === "tasks" ? " on" : ""}`)}
            aria-current={tab === "tasks" ? "page" : undefined}
            onClick={() => setState({ tab: "tasks" })}
            data-testid="rail-tasks"
            title="机器通知"
          >
            <span className={cx("rail-ico")}>
              <TerminalIcon size={20} />
              {taskBadgeCount > 0 && (
                <em className={cx("badge")}>
                  {taskBadgeCount > 99 ? "99+" : taskBadgeCount}
                </em>
              )}
            </span>
            <span>任务</span>
          </button>
        )}

        <button
          type="button"
          className={cx(`rail-btn${tab === "contacts" ? " on" : ""}`)}
          aria-current={tab === "contacts" ? "page" : undefined}
          onClick={() => setState({ tab: "contacts" })}
          data-testid="rail-contacts"
        >
          <span className={cx("rail-ico")}>
            <ContactsIcon />
            {pendingReq > 0 && <em className={cx("badge")}>{pendingReq}</em>}
          </span>
          <span>通讯录</span>
        </button>

        <button
          type="button"
          className={cx(`rail-btn${tab === "me" ? " on" : ""}`)}
          aria-current={tab === "me" ? "page" : undefined}
          onClick={() => setState({ tab: "me" })}
          data-testid="rail-me"
        >
          <span className={cx("rail-ico")}>
            <GearIcon />
          </span>
          <span>设置</span>
        </button>

        {me?.role === "admin" && (
          <button
            type="button"
            className={cx(`rail-btn${tab === "admin" ? " on" : ""}`)}
            aria-current={tab === "admin" ? "page" : undefined}
            onClick={() => setState({ tab: "admin" })}
            data-testid="rail-admin"
          >
            <span className={cx("rail-ico")}>
              <ShieldIcon />
            </span>
            <span>管理</span>
          </button>
        )}

        <div className={cx("rail-foot")}>
          <div
            title={wsReady ? "实时连接正常" : "正在重连服务器…"}
            style={{ color: wsReady ? "var(--ok-fg)" : "var(--text-muted)" }}
          >
            {wsReady ? <WifiIcon size={16} /> : <WifiOffIcon size={16} />}
          </div>
          <button
            type="button"
            className={cx("rail-icon-btn")}
            onClick={() => setIsDark(toggleQuickTheme() === "dark")}
            title={isDark ? "切换浅色模式" : "切换深色模式"}
            aria-label="切换浅色/深色主题"
          >
            {isDark ? <SunIcon size={16} /> : <MoonIcon size={16} />}
          </button>
        </div>
      </nav>

      {tab === "chats" && (
        <>
          <ConvList inert={mobileChatCovered} />
          <ChatView />
        </>
      )}
      {!paEnabled && tab === "tasks" && (
        <LazyErrorBoundary label="任务" resetKey={tab}>
          <Suspense fallback={<LazyFallback label="正在加载任务工作区…" />}>
            <HarnessWorkspace />
          </Suspense>
        </LazyErrorBoundary>
      )}
      {tab === "contacts" && (
        <LazyErrorBoundary label="联系人" resetKey={tab}>
          <Suspense fallback={<LazyFallback label="正在加载联系人…" />}>
            <ContactsPanel />
          </Suspense>
        </LazyErrorBoundary>
      )}
      {tab === "me" && (
        <LazyErrorBoundary label="设置" resetKey={tab}>
          <Suspense fallback={<LazyFallback label="正在加载设置…" />}>
            <MePanel />
          </Suspense>
        </LazyErrorBoundary>
      )}
      {tab === "admin" && me?.role === "admin" && (
        <LazyErrorBoundary label="管理" resetKey={tab}>
          <Suspense fallback={<LazyFallback label="正在加载管理后台…" />}>
            <AdminPanel />
          </Suspense>
        </LazyErrorBoundary>
      )}

      <div className={cx("toasts")} aria-live="polite">
        {toasts.map((t) => (
          <InteractiveRow
            key={t.id}
            className={cx("toast")}
            triggerClassName={cx("toast-trigger")}
            onActivate={() => {
              dismissToast(t.id);
              if (t.filePath) void revealDownloaded(t.filePath);
              else if (t.harnessMachineId) openHarnessMachine(t.harnessMachineId);
              else if (t.convId) {
                if (t.messageId) {
                  openConversationFromNotification(t.convId, {
                    messageId: t.messageId,
                    seq: t.messageSeq,
                  });
                } else {
                  openConversation(t.convId);
                }
              }
            }}
            actions={
              t.action ? (
                <button
                  type="button"
                  className={cx("toast-act")}
                  onClick={(e) => {
                    e.stopPropagation();
                    dismissToast(t.id);
                    t.action!.run();
                  }}
                >
                  {t.action.label}
                </button>
              ) : undefined
            }
          >
            <b>{t.title}</b>
            {t.text && <div className={cx("toast-body")}>{t.text}</div>}
          </InteractiveRow>
        ))}
      </div>
    </div>
  );
}
