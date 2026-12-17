import { useEffect, useState } from "react";

const MOBILE_LAYOUT_QUERY = "(max-width: 720px)";

/**
 * 与全站 `@media (max-width: 720px)` 移动端单栏钻取布局断点保持一致。
 * 用于判断 ChatView / SettingsShell 是否处于全屏覆盖单栏模式。
 */
export function isMobileLayoutViewport(win: Window = window): boolean {
  if (win.innerWidth > 0) {
    return win.innerWidth <= 720;
  }
  if (typeof win.matchMedia === "function") {
    return win.matchMedia(MOBILE_LAYOUT_QUERY).matches;
  }
  return false;
}

export function useMobileLayout(): boolean {
  const [isMobile, setIsMobile] = useState(() =>
    typeof window !== "undefined" ? isMobileLayoutViewport(window) : false,
  );

  useEffect(() => {
    if (typeof window === "undefined") return;
    const sync = () => setIsMobile(isMobileLayoutViewport(window));
    sync();
    window.addEventListener("resize", sync);
    const mq = window.matchMedia?.(MOBILE_LAYOUT_QUERY);
    mq?.addEventListener?.("change", sync);
    return () => {
      window.removeEventListener("resize", sync);
      mq?.removeEventListener?.("change", sync);
    };
  }, []);

  return isMobile;
}
