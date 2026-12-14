import { bindStyles } from "../styles/cx";
import styles from "./ChatScreen.module.css";
import { Suspense, useEffect, useRef, useState } from "react";
import { isDesktopShell } from "../api";
import { revealDownloaded } from "../download";
import {
  dismissToast,
  isMuted,
  pendingAcpApprovalsCount,
  setState,
  useAppSelector,
} from "../store";
import {
  readThemeChoice,
  resolveRenderedDark,
  toggleQuickTheme,
} from "../theme";
import { openConversation } from "../ws";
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
  CpuIcon,
  GearIcon,
  MoonIcon,
  ShieldIcon,
  SunIcon,
  WifiIcon,
  WifiOffIcon,
} from "./icons";

const cx = bindStyles(styles);

const ContactsPanel = retryableLazy(() => import("./ContactsPanel"));
const MePanel = retryableLazy(() => import("./me/MePanel"));
const AdminPanel = retryableLazy(() => import("./admin/AdminPanel"));
const AcpWorkspaceView = __IS_DESKTOP_TARGET__
  ? retryableLazy(() => import("./acp/AcpWorkspaceView"))
  : null;

export default function ChatScreen() {
  const me = useAppSelector((s) => s.me);
  const tab = useAppSelector((s) => s.tab);
  const hasActiveConv = useAppSelector(
    (s) => Boolean(s.activeConv) && s.conversations.some((c) => c.id === s.activeConv),
  );
  const wsReady = useAppSelector((s) => s.wsReady);
  const toasts = useAppSelector((s) => s.toasts);
  const totalUnread = useAppSelector((s) =>
    s.conversations.reduce(
      (n, c) => (isMuted(c) && !c.has_mention ? n : n + c.unread_count),
      0,
    ),
  );
  const pendingReq = useAppSelector((s) => s.requests.incoming.length);
  const desktop = __IS_DESKTOP_TARGET__ && isDesktopShell();
  const pendingApprovals = useAppSelector((s) =>
    desktop ? pendingAcpApprovalsCount(s.acpSessions) : 0,
  );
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
  const railRef = useRef<HTMLElement>(null);

  // 移动端全屏会话覆盖在底部栏与会话列表之上时，对被遮挡的底层区域置 inert 防止焦点穿透
  useEffect(() => {
    const rail = railRef.current;
    if (!rail) return;
    rail.inert = mobileChatCovered;
    return () => {
      rail.inert = false;
    };
  }, [mobileChatCovered]);

  // 移动端系统侧滑返回 / Android 返回键 / 浏览器后退历史同步
  useEffect(() => bindBackHistory(), []);

  useEffect(() => {
    if (!desktop && tab === "agents") {
      setState({ tab: "chats" });
    }
  }, [desktop, tab]);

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
          className={cx(`rail-btn${tab === "chats" ? " on" : ""}`)}
          onClick={() => setState({ tab: "chats" })}
          data-testid="rail-chats"
        >
          <ChatBubbleIcon />
          <span>会话</span>
          {totalUnread > 0 && (
            <em className={cx("badge")}>{totalUnread > 99 ? "99+" : totalUnread}</em>
          )}
        </button>

        <button
          className={cx(`rail-btn${tab === "contacts" ? " on" : ""}`)}
          onClick={() => setState({ tab: "contacts" })}
          data-testid="rail-contacts"
        >
          <ContactsIcon />
          <span>联系人</span>
          {pendingReq > 0 && <em className={cx("badge")}>{pendingReq}</em>}
        </button>

        {desktop && (
          <button
            className={cx(`rail-btn${tab === "agents" ? " on" : ""}`)}
            onClick={() => setState({ tab: "agents" })}
            data-testid="rail-agents"
            title="本机直连 Agent（仅桌面端）"
          >
            <CpuIcon size={20} />
            <span>Agent</span>
            {pendingApprovals > 0 && (
              <em className={cx("badge amber")}>{pendingApprovals}</em>
            )}
          </button>
        )}

        <button
          className={cx(`rail-btn${tab === "me" ? " on" : ""}`)}
          onClick={() => setState({ tab: "me" })}
          data-testid="rail-me"
        >
          <GearIcon />
          <span>设置</span>
        </button>

        {me?.role === "admin" && (
          <button
            className={cx(`rail-btn${tab === "admin" ? " on" : ""}`)}
            onClick={() => setState({ tab: "admin" })}
            data-testid="rail-admin"
          >
            <ShieldIcon />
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
      {tab === "contacts" && (
        <LazyErrorBoundary label="联系人" resetKey={tab}>
          <Suspense fallback={<LazyFallback label="正在加载联系人…" />}>
            <ContactsPanel />
          </Suspense>
        </LazyErrorBoundary>
      )}
      {__IS_DESKTOP_TARGET__ && tab === "agents" && desktop && AcpWorkspaceView && (
        <LazyErrorBoundary label="Agent 工作区" resetKey={tab}>
          <Suspense fallback={<LazyFallback label="正在加载 Agent 工作区…" />}>
            <AcpWorkspaceView />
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
              else if (t.convId) openConversation(t.convId);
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
