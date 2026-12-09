// Hidden desktop webviews can suspend animation frames before module scripts execute.
if (!/Android|iPhone|iPad|iPod/i.test(navigator.userAgent)) {
  window.__TAURI_INTERNALS__?.invoke("show_startup_window").catch(() => {});
}

// Activate non-blocking production stylesheets without inline onload handlers (CSP script-src 'self').
if (typeof document !== "undefined") {
  const hasHttpError = (link) => {
    if (typeof performance === "undefined" || typeof performance.getEntriesByName !== "function" || !link.href) {
      return false;
    }
    const entries = performance.getEntriesByName(link.href);
    const latest = entries[entries.length - 1];
    return typeof latest?.responseStatus === "number" && latest.responseStatus >= 400;
  };

  const links = document.querySelectorAll('link[rel="stylesheet"][data-async-css]');
  for (const link of links) {
    const activate = () => {
      link.removeAttribute("data-async-css-error");
      link.media = "all";
    };
    if (hasHttpError(link)) {
      link.setAttribute("data-async-css-error", "1");
    } else if (link.sheet) {
      activate();
    } else {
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
}
