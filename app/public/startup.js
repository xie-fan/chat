// Hidden desktop webviews can suspend animation frames before module scripts execute.
if (!/Android|iPhone|iPad|iPod/i.test(navigator.userAgent)) {
  window.__TAURI_INTERNALS__?.invoke("show_startup_window").catch(() => {});
}

// Activate non-blocking production stylesheets without inline onload handlers (CSP script-src 'self').
if (typeof document !== "undefined") {
  const hasFailedTiming = (link) => {
    if (typeof performance === "undefined" || typeof performance.getEntriesByName !== "function" || !link.href) {
      return false;
    }
    const entries = performance.getEntriesByName(link.href, "resource");
    if (entries.length === 0) return false;
    const latest = entries[entries.length - 1];
    if (typeof latest?.responseStatus === "number") {
      return latest.responseStatus === 0 || latest.responseStatus >= 400;
    }
    return !link.sheet && (typeof latest?.responseEnd !== "number" || latest.responseEnd > 0);
  };

  const links = Array.from(document.querySelectorAll('link[rel="stylesheet"][data-async-css]'));
  const pending = [];
  for (const link of links) {
    const activate = () => {
      link.removeAttribute("data-async-css-error");
      link.media = "all";
    };
    const isReloading = link.hasAttribute("data-async-css-reloading");
    if (!isReloading && (hasFailedTiming(link) || (document.readyState === "complete" && !link.sheet))) {
      link.setAttribute("data-async-css-error", "1");
    } else if (link.sheet) {
      activate();
    } else {
      pending.push(link);
      link.addEventListener("load", activate, { once: true });
      link.addEventListener(
        "error",
        () => {
          link.setAttribute("data-async-css-error", "1");
        },
        { once: true },
      );
    }
  }

  if (
    pending.length > 0 &&
    document.readyState !== "complete" &&
    typeof window !== "undefined" &&
    typeof window.addEventListener === "function"
  ) {
    window.addEventListener(
      "load",
      () => {
        for (const link of pending) {
          if (link.media === "all" || link.hasAttribute("data-async-css-reloading")) continue;
          if (link.sheet) {
            link.removeAttribute("data-async-css-error");
            link.media = "all";
          } else {
            link.setAttribute("data-async-css-error", "1");
          }
        }
      },
      { once: true },
    );
  }
}
