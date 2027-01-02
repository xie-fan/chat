import { lazy, Suspense, useEffect, useState } from "react";
import { clearSkipAutoLogin, getServer, hasSkipAutoLogin, loadSession, prepareNativeSession, serverScope, session } from "./api";
import { startAcpHost, stopAcpHost } from "./acpHost";
import { clearMcpAccount, useDesktopHarness } from "./localMcp";
import { clearAndroidPush, watchAndroidPush } from "./androidPush";
import { draftsKey, readDrafts } from "./drafts";
import { clearReedits, purgeReedits } from "./reedit";
import { cacheKey, clearRecent, parseSnapshot, readLocalCache, seedRecent } from "./localCache";
import { nativeDesktop, takeNativeResume, takeNativeSnapshot } from "./nativeCore";
import { listenForNotificationClicks, notificationReady, syncWindowTitle } from "./notify";
import { commitDraft, flushDrafts, getState, resetSessionState, setState, useAppSelector } from "./store";
import { openConversationFromNotification, runBootstrap, startWs, stopWs } from "./ws";
import { ChunkErrorBoundary, LazyFallback } from "./ui/ChunkErrorBoundary";
import { DialogHost, dismissAllDialogs } from "./ui/Modal";

const AuthScreen = lazy(() => import("./ui/AuthScreen"));
const ChatScreen = lazy(() => import("./ui/ChatScreen"));

function hydrateSavedSession(): boolean {
  const cached = loadSession()?.user;
  if (!cached) return false;
  const scope = serverScope();
  purgeReedits(localStorage, scope, cached.id);
  const snap = __IS_DESKTOP_TARGET__ && nativeDesktop
    ? (parseSnapshot(takeNativeSnapshot(getServer(), cached.id)) ??
      readLocalCache(localStorage, cacheKey(scope, cached.id)))
    : readLocalCache(localStorage, cacheKey(scope, cached.id));
  const resume = __IS_DESKTOP_TARGET__ ? takeNativeResume(cached.id) : null;
  if (snap) seedRecent(snap.recent);
  setState({
    me: cached,
    drafts: readDrafts(localStorage, scope, cached.id),
    conversations: snap?.conversations ?? [],
    messages: snap?.messages ?? {},
    friends: snap?.friends ?? [],
    friendsLoaded: false,
    ...(resume ? {
      tab: resume.tab,
      activeConv: resume.activeConv,
      activeHarnessMachineId: resume.activeHarnessMachineId,
    } : {}),
  });
  return true;
}

export default function App() {
  const [bootFromSession] = useState(() => !hasSkipAutoLogin() && !getState().me && hydrateSavedSession());
  const meId = useAppSelector((s) => s.me?.id ?? null);
  const conversations = useAppSelector((s) => s.conversations);
  const [bootSeq, setBootSeq] = useState(0);
  const [sessionEpoch, setSessionEpoch] = useState(0);
  useDesktopHarness(meId, bootSeq);

  useEffect(() => {
    clearSkipAutoLogin();
    if (bootFromSession) {
      if (!nativeDesktop) void runBootstrap();
      void startWs();
    }
  }, [bootFromSession]);

  // 未读消息数同步窗口标题
  useEffect(() => {
    syncWindowTitle(conversations);
  }, [conversations]);

  const server = getServer();
  useEffect(() => {
    if (!__IS_DESKTOP_TARGET__ || !meId) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void listenForNotificationClicks((id, jump) => {
      if (!disposed && getState().me) openConversationFromNotification(id, jump);
    }, meId).then((stop) => {
      if (disposed) stop?.();
      else {
        unlisten = stop;
        void notificationReady(meId).catch(() => {});
      }
    }).catch(() => {});
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [meId, server, sessionEpoch]);
  // 桌面壳登录/切换账号后自动同步并接入本地 ACP 宿主；注销/切换时先停旧连接并清空活动归属
  useEffect(() => {
    if (!__IS_DESKTOP_TARGET__) return;
    if (meId) {
      void startAcpHost(server, meId);
    } else {
      void stopAcpHost({ keepPaired: true });
    }
  }, [meId, bootSeq, server]);

  useEffect(() => {
    if (__IS_DESKTOP_TARGET__ && meId) return watchAndroidPush();
  }, [meId, bootSeq]);

  // 401/403 或手动登出：清敏感暂存与复用附件 chip；切账号仅切换视图态并保留多账号隔离数据
  useEffect(() => {
    const onBeforeSwitch = () => {
      if (__IS_DESKTOP_TARGET__) {
        clearMcpAccount();
        void stopAcpHost({ keepPaired: true });
        clearAndroidPush();
      }
      flushDrafts();
    };
    const onSwitch = () => {
      clearRecent();
      dismissAllDialogs();
      stopWs();
      if (__IS_DESKTOP_TARGET__) void stopAcpHost({ keepPaired: true });
      resetSessionState();
      const gen = session();
      const restore = () => {
        if (gen !== session()) return;
        if (hydrateSavedSession()) {
          if (!nativeDesktop) void runBootstrap();
          void startWs();
        }
        setBootSeq((n) => n + 1);
      };
      if (__IS_DESKTOP_TARGET__ && nativeDesktop) void prepareNativeSession().catch(console.error).finally(restore);
      else restore();
    };
    const onLogout = () => {
      if (__IS_DESKTOP_TARGET__) {
        clearMcpAccount();
        clearAndroidPush();
      }
      commitDraft();
      const { me, drafts } = getState();
      const scope = serverScope();
      const clean = Object.fromEntries(
        Object.entries(drafts)
          .filter(([, e]) => e.text)
          .map(([k, e]) => [k, { text: e.text }]),
      );
      setState({ drafts: clean });
      flushDrafts();
      if (me?.id) {
        clearReedits(localStorage, scope, me.id);
        if (Object.keys(clean).length === 0) {
          try {
            localStorage.removeItem(draftsKey(scope, me.id));
          } catch {}
        }
      }
      clearRecent();
      dismissAllDialogs();
      stopWs();
      if (__IS_DESKTOP_TARGET__) void stopAcpHost({ keepPaired: true });
      resetSessionState();
    };
    const listeners: Array<[string, () => void]> = [
      ["chat:before-switch-account", onBeforeSwitch],
      ["chat:switch-account", onSwitch],
      ["chat:logout", onLogout],
    ];
    if (__IS_DESKTOP_TARGET__) {
      listeners.push(["chat:session-updated", () => setSessionEpoch((n) => n + 1)]);
    }
    for (const [ev, fn] of listeners) window.addEventListener(ev, fn);
    return () => {
      for (const [ev, fn] of listeners) window.removeEventListener(ev, fn);
    };
  }, []);

  return (
    <>
      {meId ? (
        <ChunkErrorBoundary key="chat" fallbackTitle="主界面加载失败">
          <Suspense fallback={<LazyFallback label="正在加载会话…" />}>
            <ChatScreen />
          </Suspense>
        </ChunkErrorBoundary>
      ) : (
        <ChunkErrorBoundary key="auth" fallbackTitle="登录页加载失败">
          <Suspense fallback={<LazyFallback label="正在加载登录页…" />}>
            <AuthScreen />
          </Suspense>
        </ChunkErrorBoundary>
      )}
      <DialogHost />
    </>
  );
}
