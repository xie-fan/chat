/**
 * Waits for any non-blocking production entry stylesheets (`link[data-async-css]`)
 * to load and activate (`media = "all"`) before React replaces `#startup`.
 *
 * This preserves 0 render-blocking CSS and immediate `#startup` FCP while ensuring
 * React never paints unstyled chrome (auth server editor, mobile rail, etc.) on slow networks.
 */
export function waitForAsyncStyles(doc: Document = document): Promise<void> {
  const pending = Array.from(
    doc.querySelectorAll<HTMLLinkElement>('link[rel="stylesheet"][data-async-css]'),
  ).filter((link) => {
    if (link.media === "all" || link.hasAttribute("data-async-css-error")) return false;
    if (link.sheet) {
      link.media = "all";
      return false;
    }
    return true;
  });

  if (pending.length === 0) return Promise.resolve();

  return new Promise((resolve) => {
    let remaining = pending.length;
    const onSettled = (e: Event) => {
      const link = e.currentTarget as HTMLLinkElement | null;
      if (e.type === "load" && link) link.media = "all";
      if (e.type === "error" && link) link.setAttribute("data-async-css-error", "1");
      remaining -= 1;
      if (remaining <= 0) resolve();
    };

    for (const link of pending) {
      link.addEventListener("load", onSettled, { once: true });
      link.addEventListener("error", onSettled, { once: true });
    }
  });
}
