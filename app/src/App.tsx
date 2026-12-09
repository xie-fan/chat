import { useEffect, useState } from "react";
import { clearSkipAutoLogin, getServer, hasSkipAutoLogin, loadSession, serverScope } from "./api";
import { startAcpHost, stopAcpHost } from "./acpHost";
import { clearAndroidPush, watchAndroidPush } from "./androidPush";
import { draftsKey, readDrafts } from "./drafts";
import { clearReedits, purgeReedits } from "./reedit";
import { cacheKey, clearRecent, readLocalCache, seedRecent } from "./localCache";
import { listenForNotificationClicks, notificationReady, syncWindowTitle } from "./notify";
import { flushDrafts, getState, resetSessionState, setState, useApp } from "./store";
import { openConversationFromNotification, runBootstrap, startWs, stopWs } from "./ws";
import AuthScreen from "./ui/AuthScreen";
import ChatScreen from "./ui/ChatScreen";
import { DialogHost, dismissAllDialogs } from "./ui/Modal";

function hydrateSavedSession(): boolean {
  const cached = loadSession()?.user;
  if (!cached) return false;
  const scope = serverScope();
  purgeReedits(localStorage, scope, cached.id);
  const snap = readLocalCache(localStorage, cacheKey(scope, cached.id));
  if (snap) seedRecent(snap.recent);
  setState({
    me: cached,
    drafts: readDrafts(localStorage, scope, cached.id),
    conversations: snap?.conversations ?? [],
    messages: snap?.messages ?? {},
    friends: snap?.friends ?? [],
    friendsLoaded: false,
  });
  return true;
}

export default function App() {
  const [bootFromSession] = useState(() => !hasSkipAutoLogin() && !getState().me && hydrateSavedSession());
  const s = useApp();
  const [bootSeq, setBootSeq] = useState(0);

  useEffect(() => {
    clearSkipAutoLogin();
    if (bootFromSession) {
      void runBootstrap();
      void startWs();
    }
  }, [bootFromSession]);

  // 未读消息数同步窗口标题
  useEffect(() => {
    syncWindowTitle(s.conversations);
  }, [s.conversations]);

  useEffect(() => {
    if (!s.me) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void listenForNotificationClicks((id) => {
      if (!disposed && getState().me) openConversationFromNotification(id);
    }, s.me.id).then((stop) => {
      if (disposed) stop?.();
      else {
        unlisten = stop;
        void notificationReady().catch(() => {});
      }
    }).catch(() => {});
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [s.me?.id]);

  // 桌面壳登录/切换账号后自动接入本地 ACP 宿主；退出时保留已独立配对的宿主凭据连接
  useEffect(() => {
    if (s.me) {
      void startAcpHost(getServer());
    } else {
      void stopAcpHost({ keepPaired: true });
    }
  }, [s.me?.id, bootSeq]);

  useEffect(() => {
    if (s.me) return watchAndroidPush();
  }, [s.me?.id, bootSeq]);

  // 401/403 或手动登出：清敏感暂存与复用附件 chip；切账号仅切换视图态并保留多账号隔离数据
  useEffect(() => {
    const onBeforeSwitch = () => {
      clearAndroidPush();
      flushDrafts();
    };
    const onSwitch = () => {
      clearRecent();
      dismissAllDialogs();
      stopWs();
      void stopAcpHost({ keepPaired: true });
      setState(resetSessionState());
      if (hydrateSavedSession()) {
        void runBootstrap();
        void startWs();
      }
      setBootSeq((n) => n + 1);
    };
    const onLogout = () => {
      clearAndroidPush();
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
      void stopAcpHost();
      setState(resetSessionState());
    };
    window.addEventListener("chat:before-switch-account", onBeforeSwitch);
    window.addEventListener("chat:switch-account", onSwitch);
    window.addEventListener("chat:logout", onLogout);
    return () => {
      window.removeEventListener("chat:before-switch-account", onBeforeSwitch);
      window.removeEventListener("chat:switch-account", onSwitch);
      window.removeEventListener("chat:logout", onLogout);
    };
  }, []);

  return (
    <>
      {s.me ? <ChatScreen /> : <AuthScreen />}
      <DialogHost />
    </>
  );
}
