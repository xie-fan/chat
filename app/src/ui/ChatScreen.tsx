import { Suspense, useEffect, useState } from "react";
import { isDesktopShell } from "../api";
import { revealDownloaded } from "../download";
import {
  dismissToast,
  isMuted,
  pendingAcpApprovalsCount,
  setState,
  useApp,
} from "../store";
import {
  readThemeChoice,
  resolveRenderedDark,
  toggleQuickTheme,
} from "../theme";
import { openConversation, refreshCatalogs } from "../ws";
import Avatar from "./Avatar";
import ChatView from "./chat/ChatView";
import ConvList from "./chat/ConvList";
import { consumeBack } from "./chat/backStack";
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
import { bindStyles } from "../styles/cx";
import styles from "./ChatScreen.module.css";
import { LazyErrorBoundary, retryableLazy } from "./LazyErrorBoundary";

const AcpWorkspaceView = retryableLazy(() => import("./acp/AcpWorkspaceView"));
const AdminPanel = retryableLazy(() => import("./admin/AdminPanel"));
const ContactsPanel = retryableLazy(() => import("./ContactsPanel"));
const MePanel = retryableLazy(() => import("./me/MePanel"));

const cx = bindStyles(styles);

export default function ChatScreen() {
  const s = useApp();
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

  // 初始化拉会话与联系人目录 + Android 硬件返回键支持
  useEffect(() => {
    void refreshCatalogs().catch((e) => console.warn("initial load failed", e));
    history.pushState({ chat: 1 }, "");
    const onPop = () => {
      if (consumeBack()) history.pushState({ chat: 1 }, "");
    };
    window.addEventListener("popstate", onPop);
    return () => window.removeEventListener("popstate", onPop);
  }, []);

  const desktop = isDesktopShell();
  useEffect(() => {
    if (!desktop && s.tab === "agents") {
      setState({ tab: "chats" });
    }
  }, [desktop, s.tab]);

  const totalUnread = s.conversations.reduce(
    (n, c) => (isMuted(c) && !c.has_mention ? n : n + c.unread_count),
    0,
  );
  const pendingReq = s.requests.incoming.length;
  const pendingApprovals = desktop ? pendingAcpApprovalsCount(s.acpSessions) : 0;

  return (
    <div className={cx("shell")} data-critical="shell">
      <nav className={cx("rail")} data-critical="rail" aria-label="主导航">
        <button
          type="button"
          className={cx("rail-avatar-btn")}
          onClick={() => setState({ tab: "me" })}
          title={s.me?.display_name || "个人设置"}
          style={{ border: "none", background: "transparent", padding: 0, cursor: "pointer" }}
        >
          <Avatar
            className={cx("rail-avatar")}
            userId={s.me?.id}
            name={s.me?.display_name ?? ""}
            avatarVersion={s.me?.avatar_version}
            hasAvatar={s.me?.has_avatar}
          />
        </button>

        <button
          className={cx(`rail-btn${s.tab === "chats" ? " on" : ""}`)}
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
          className={cx(`rail-btn${s.tab === "contacts" ? " on" : ""}`)}
          onClick={() => setState({ tab: "contacts" })}
          data-testid="rail-contacts"
        >
          <ContactsIcon />
          <span>联系人</span>
          {pendingReq > 0 && <em className={cx("badge")}>{pendingReq}</em>}
        </button>

        {desktop && (
          <button
            className={cx(`rail-btn${s.tab === "agents" ? " on" : ""}`)}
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
          className={cx(`rail-btn${s.tab === "me" ? " on" : ""}`)}
          onClick={() => setState({ tab: "me" })}
          data-testid="rail-me"
        >
          <GearIcon />
          <span>设置</span>
        </button>

        {s.me?.role === "admin" && (
          <button
            className={cx(`rail-btn${s.tab === "admin" ? " on" : ""}`)}
            onClick={() => setState({ tab: "admin" })}
            data-testid="rail-admin"
          >
            <ShieldIcon />
            <span>管理</span>
          </button>
        )}

        <div className={cx("rail-foot")}>
          <div
            title={s.wsReady ? "实时连接正常" : "正在重连服务器…"}
            style={{ color: s.wsReady ? "var(--ok)" : "var(--text-muted)" }}
          >
            {s.wsReady ? <WifiIcon size={16} /> : <WifiOffIcon size={16} />}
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

      {s.tab === "chats" && (
        <>
          <ConvList />
          <ChatView />
        </>
      )}
      {s.tab === "contacts" && (
        <LazyErrorBoundary label="联系人" resetKey={s.tab}>
          <Suspense fallback={null}>
            <ContactsPanel />
          </Suspense>
        </LazyErrorBoundary>
      )}
      {s.tab === "agents" && desktop && (
        <LazyErrorBoundary label="Agent 工作区" resetKey={s.tab}>
          <Suspense fallback={null}>
            <AcpWorkspaceView />
          </Suspense>
        </LazyErrorBoundary>
      )}
      {s.tab === "me" && (
        <LazyErrorBoundary label="设置" resetKey={s.tab}>
          <Suspense fallback={null}>
            <MePanel />
          </Suspense>
        </LazyErrorBoundary>
      )}
      {s.tab === "admin" && s.me?.role === "admin" && (
        <LazyErrorBoundary label="管理" resetKey={s.tab}>
          <Suspense fallback={null}>
            <AdminPanel />
          </Suspense>
        </LazyErrorBoundary>
      )}

      <div className={cx("toasts")} aria-live="polite">
        {s.toasts.map((t) => (
          <div
            key={t.id}
            className={cx("toast")}
            onClick={() => {
              dismissToast(t.id);
              if (t.filePath) void revealDownloaded(t.filePath);
              else if (t.convId) openConversation(t.convId);
            }}
          >
            <b>{t.title}</b>
            {t.text && <div className={cx("toast-body")}>{t.text}</div>}
            {t.action && (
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
            )}
          </div>
        ))}
      </div>
    </div>
  );
}
