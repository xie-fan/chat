import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import { getServer, prepareNativeSession, session, watchIdentity } from "./api";
import { installNativeSleep, nativeDesktop } from "./nativeCore";
import { notifyEnabled, notifyPreview } from "./notify";
import { hasPendingWebviewWork } from "./ws";
import { installFileDropGuard } from "./fileDrop";
import { flushDrafts, getState, persistSnapshot } from "./store";
import { applyAccent, applyTheme, readAccentChoice, readThemeChoice } from "./theme";
import { mountWithAsyncStyles } from "./asyncStyles";
import "./styles/global.css";

installFileDropGuard(window);

// 主题在 React 渲染前应用，避免先白后黑闪一下（system = 不设 data-theme，媒体查询接管）
applyTheme(readThemeChoice(localStorage));
applyAccent(readAccentChoice(localStorage));
// Web 端最小 app-shell：服务端停止时用浏览器缓存仍能打开（/v1 API 不缓存；Tauri 壳不注册）
if (
  import.meta.env.PROD &&
  "serviceWorker" in navigator &&
  (!__IS_DESKTOP_TARGET__ || !("__TAURI_INTERNALS__" in globalThis))
) {
  window.addEventListener("load", () => {
    navigator.serviceWorker.register("/sw.js").catch(() => {});
  });
}
// 页面卸载/隐藏时把在途防抖草稿立即落盘
window.addEventListener("pagehide", flushDrafts);
// 别的标签页换了账号 / 服务器 / 登出：本页的界面、缓存、WS 都属于旧身份，整页重载最干净
watchIdentity(() => location.reload());

const mount = () => {
  ReactDOM.createRoot(document.getElementById("root")!).render(
    <React.StrictMode>
      <App />
    </React.StrictMode>,
  );
};

// 等待非阻塞入口样式就绪后再替换 #startup，避免慢网下首屏闪现未样式化的控件；超时或失败时提供可重试状态
async function startDesktop() {
  try {
    await prepareNativeSession();
  } catch (err) {
    console.error(err);
  }
  await installNativeSleep(() => {
    const { me, activeConv, activeHarnessMachineId, tab, editingMessage } = getState();
    if (editingMessage || hasPendingWebviewWork() || document.querySelector('[role="dialog"], dialog[open]')) return null;
    if (!me && Array.from(document.querySelectorAll("input")).some((input) => input.value && input.type !== "url")) return null;
    flushDrafts();
    if (me && !persistSnapshot()) return null;
    return { server: getServer(), userId: me?.id, generation: session(), activeConv, activeHarnessMachineId, tab };
  }, () => ({ notify: notifyEnabled(), preview: notifyPreview() }));
}

if (__IS_DESKTOP_TARGET__ && nativeDesktop) {
  void startDesktop().catch(console.error).finally(() => mountWithAsyncStyles(mount));
} else {
  void mountWithAsyncStyles(mount);
}
