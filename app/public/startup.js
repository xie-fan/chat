// Hidden desktop webviews can suspend animation frames before module scripts execute.
if (!/Android|iPhone|iPad|iPod/i.test(navigator.userAgent)) {
  window.__TAURI_INTERNALS__?.invoke("show_startup_window").catch(() => {});
}
