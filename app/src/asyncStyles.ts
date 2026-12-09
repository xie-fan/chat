/**
 * Waits for any non-blocking production entry stylesheets (`link[data-async-css]`)
 * to load and activate (`media = "all"`) before React replaces `#startup`.
 *
 * This preserves 0 render-blocking CSS and immediate `#startup` FCP while ensuring
 * React never paints unstyled chrome (auth server editor, mobile rail, etc.) on slow networks.
 */
export function waitForAsyncStyles(
  doc: Document = document,
  timeoutMs = 5000,
): Promise<void> {
  const pending = Array.from(
    doc.querySelectorAll<HTMLLinkElement>('link[rel="stylesheet"][data-async-css]'),
  ).filter((link) => {
    if (link.media === "all") return false;
    if (link.sheet) {
      link.media = "all";
      return false;
    }
    return true;
  });

  if (pending.length === 0) return Promise.resolve();

  return new Promise((resolve) => {
    let remaining = pending.length;
    let done = false;
    const finish = () => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      resolve();
    };
    const timer = setTimeout(finish, timeoutMs);

    for (const link of pending) {
      const onSettled = (e: Event) => {
        if (e.type === "load") link.media = "all";
        remaining -= 1;
        if (remaining <= 0) finish();
      };
      link.addEventListener("load", onSettled, { once: true });
      link.addEventListener("error", onSettled, { once: true });
    }
  });
}
