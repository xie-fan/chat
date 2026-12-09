// Hidden desktop webviews can suspend animation frames before module scripts execute.
if (!/Android|iPhone|iPad|iPod/i.test(navigator.userAgent)) {
  window.__TAURI_INTERNALS__?.invoke("show_startup_window").catch(() => {});
}

// Activate non-blocking production stylesheets without inline onload handlers (CSP script-src 'self').
if (typeof document !== "undefined") {
  const links = document.querySelectorAll('link[rel="stylesheet"][data-async-css]');
  for (const link of links) {
    const activate = () => {
      link.media = "all";
    };
    if (link.sheet) {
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
