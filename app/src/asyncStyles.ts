export const DEFAULT_ASYNC_STYLE_TIMEOUT_MS = 12_000;

export type AsyncStyleWaitResult =
  | { ok: true }
  | { ok: false; reason: "error" | "timeout"; failedLinks: HTMLLinkElement[] };

interface ResourceTimingLike {
  responseStatus?: number;
  responseEnd?: number;
}

function hasFailedResourceTiming(link: HTMLLinkElement, perf?: Performance): boolean {
  if (!perf || typeof perf.getEntriesByName !== "function" || !link.href) return false;
  const entries = perf.getEntriesByName(link.href, "resource") as unknown as ResourceTimingLike[];
  if (entries.length === 0) return false;
  const latest = entries[entries.length - 1];
  if (typeof latest?.responseStatus === "number") {
    return latest.responseStatus === 0 || latest.responseStatus >= 400;
  }
  return !link.sheet && (typeof latest?.responseEnd !== "number" || latest.responseEnd > 0);
}

/**
 * Waits for any non-blocking production entry stylesheets (`link[data-async-css]`)
 * to load and activate (`media = "all"`) before React replaces `#startup`.
 *
 * Detects already-failed stylesheets via `data-async-css-error`, completed
 * `PerformanceResourceTiming` entries (HTTP >= 400 / network error / completed
 * without a sheet), `document.readyState === "complete"` / `window` `"load"`
 * with `!link.sheet`, and a bounded fallback timeout so `#startup` never hangs.
 */
export function waitForAsyncStyles(
  doc: Document = document,
  timeoutMs: number = DEFAULT_ASYNC_STYLE_TIMEOUT_MS,
  perf: Performance | undefined = typeof performance !== "undefined" ? performance : undefined,
): Promise<AsyncStyleWaitResult> {
  const allLinks = Array.from(
    doc.querySelectorAll<HTMLLinkElement>('link[rel="stylesheet"][data-async-css]'),
  );
  const isDocComplete = doc.readyState === "complete";
  const failedSet = new Set<HTMLLinkElement>();
  const pendingSet = new Set<HTMLLinkElement>();

  for (const link of allLinks) {
    if (link.media === "all") continue;
    const isReloading = link.hasAttribute("data-async-css-reloading");
    if (
      link.hasAttribute("data-async-css-error") ||
      (!isReloading &&
        (hasFailedResourceTiming(link, perf) || (isDocComplete && !link.sheet)))
    ) {
      link.setAttribute("data-async-css-error", "1");
      failedSet.add(link);
      continue;
    }
    if (link.sheet) {
      link.removeAttribute("data-async-css-error");
      link.removeAttribute("data-async-css-reloading");
      link.media = "all";
      continue;
    }
    pendingSet.add(link);
  }

  if (pendingSet.size === 0) {
    if (failedSet.size === 0) return Promise.resolve({ ok: true });
    return Promise.resolve({
      ok: false,
      reason: "error",
      failedLinks: Array.from(failedSet),
    });
  }

  return new Promise((resolve) => {
    let settled = false;
    const win = doc.defaultView;
    const listeners: Array<{ link: HTMLLinkElement; onLoad: () => void; onError: () => void }> = [];

    const cleanup = () => {
      if (win && typeof win.removeEventListener === "function") {
        win.removeEventListener("load", onWindowLoad);
      }
      for (const { link, onLoad, onError } of listeners) {
        link.removeEventListener("load", onLoad);
        link.removeEventListener("error", onError);
      }
    };

    const finish = (result: AsyncStyleWaitResult) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      cleanup();
      resolve(result);
    };

    const checkDone = () => {
      if (pendingSet.size > 0) return;
      if (failedSet.size === 0) {
        finish({ ok: true });
      } else {
        finish({ ok: false, reason: "error", failedLinks: Array.from(failedSet) });
      }
    };

    const onWindowLoad = () => {
      for (const link of Array.from(pendingSet)) {
        if (link.hasAttribute("data-async-css-reloading")) continue;
        if (link.sheet || link.media === "all") {
          link.removeAttribute("data-async-css-error");
          link.media = "all";
          pendingSet.delete(link);
          failedSet.delete(link);
        } else {
          link.setAttribute("data-async-css-error", "1");
          pendingSet.delete(link);
          failedSet.add(link);
        }
      }
      checkDone();
    };

    if (!isDocComplete && win && typeof win.addEventListener === "function") {
      win.addEventListener("load", onWindowLoad, { once: true });
    }

    const timer = setTimeout(() => {
      const unresolved = Array.from(new Set([...failedSet, ...pendingSet]));
      finish({ ok: false, reason: "timeout", failedLinks: unresolved });
    }, timeoutMs);

    for (const link of pendingSet) {
      const onLoad = () => {
        link.removeAttribute("data-async-css-error");
        link.removeAttribute("data-async-css-reloading");
        link.media = "all";
        pendingSet.delete(link);
        failedSet.delete(link);
        checkDone();
      };
      const onError = () => {
        link.removeAttribute("data-async-css-reloading");
        link.setAttribute("data-async-css-error", "1");
        pendingSet.delete(link);
        failedSet.add(link);
        checkDone();
      };
      listeners.push({ link, onLoad, onError });
      link.addEventListener("load", onLoad, { once: true });
      link.addEventListener("error", onError, { once: true });
    }
  });
}

/**
 * Replaces failed or stalled `link[data-async-css]` elements with fresh `<link>`
 * elements so the browser issues a new network request for each stylesheet.
 */
export function reloadAsyncStyles(
  links: HTMLLinkElement[],
  doc: Document = document,
): HTMLLinkElement[] {
  const freshLinks: HTMLLinkElement[] = [];
  for (const stale of links) {
    const href = stale.getAttribute("href") || stale.href;
    if (!href) continue;
    const fresh = doc.createElement("link");
    fresh.rel = "stylesheet";
    fresh.href = href;
    fresh.media = "print";
    fresh.setAttribute("data-async-css", "");
    fresh.setAttribute("data-async-css-reloading", "1");
    const crossOrigin = stale.getAttribute("crossorigin");
    if (crossOrigin !== null) fresh.setAttribute("crossorigin", crossOrigin);
    const nonce = stale.getAttribute("nonce");
    if (nonce) fresh.setAttribute("nonce", nonce);

    if (stale.parentNode) {
      stale.parentNode.insertBefore(fresh, stale);
      stale.remove();
    } else {
      doc.head.appendChild(fresh);
    }
    freshLinks.push(fresh);
  }
  return freshLinks;
}

export interface MountWithAsyncStylesOptions {
  doc?: Document;
  timeoutMs?: number;
  perf?: Performance;
  onReload?: () => void;
}

function getStartupHost(doc: Document): HTMLElement | null {
  return doc.getElementById("startup") ?? doc.getElementById("root");
}

function renderStartupLoading(doc: Document): void {
  const host = getStartupHost(doc);
  if (!host) return;
  host.classList.remove("startup-error");
  host.setAttribute("role", "status");
  host.textContent = "正在启动 Chat…";
}

/**
 * Awaits non-blocking production entry stylesheets before mounting React.
 * If loading fails or exceeds the bounded wait, renders a retryable error state
 * inside `#startup` (styled by inline critical CSS) so the user is never stuck
 * on an infinite loading screen.
 */
export async function mountWithAsyncStyles(
  mount: () => void,
  options: MountWithAsyncStylesOptions = {},
): Promise<void> {
  const doc = options.doc ?? document;
  const timeoutMs = options.timeoutMs ?? DEFAULT_ASYNC_STYLE_TIMEOUT_MS;
  const perf = options.perf;
  const onReload =
    options.onReload ??
    (() => {
      if (typeof window !== "undefined") window.location.reload();
    });

  let mounted = false;
  let passiveCleanup: (() => void) | null = null;

  const doMount = () => {
    if (mounted) return;
    mounted = true;
    passiveCleanup?.();
    passiveCleanup = null;
    mount();
  };

  const attempt = async (): Promise<void> => {
    passiveCleanup?.();
    passiveCleanup = null;

    const result = await waitForAsyncStyles(doc, timeoutMs, perf);
    if (mounted) return;
    if (result.ok) {
      doMount();
      return;
    }

    // If we timed out on a very slow connection, still auto-mount if all pending
    // stylesheets finish loading before the user clicks Retry.
    if (result.reason === "timeout") {
      const stillPending = new Set(
        result.failedLinks.filter(
          (l) => l.isConnected && l.media !== "all" && !l.sheet && !l.hasAttribute("data-async-css-error"),
        ),
      );
      if (stillPending.size > 0) {
        const handlers: Array<{ link: HTMLLinkElement; fn: () => void }> = [];
        for (const link of stillPending) {
          const fn = () => {
            link.removeAttribute("data-async-css-error");
            link.media = "all";
            stillPending.delete(link);
            if (stillPending.size === 0) doMount();
          };
          handlers.push({ link, fn });
          link.addEventListener("load", fn, { once: true });
        }
        passiveCleanup = () => {
          for (const { link, fn } of handlers) link.removeEventListener("load", fn);
        };
      }
    }

    const host = getStartupHost(doc);
    if (!host) return;

    host.classList.add("startup-error");
    host.setAttribute("role", "alert");
    host.textContent = "";

    const box = doc.createElement("div");
    box.className = "startup-box";
    box.setAttribute("data-testid", "startup-css-error");

    const title = doc.createElement("div");
    title.className = "startup-title";
    title.textContent =
      result.reason === "timeout" ? "启动样式加载超时" : "启动样式加载失败";

    const desc = doc.createElement("div");
    desc.className = "startup-desc";
    desc.textContent = "请检查网络连接后重试，或刷新页面重新加载。";

    const actions = doc.createElement("div");
    actions.className = "startup-actions";

    const retryBtn = doc.createElement("button");
    retryBtn.type = "button";
    retryBtn.className = "startup-btn startup-btn-primary";
    retryBtn.setAttribute("data-testid", "startup-retry");
    retryBtn.textContent = "重试";
    retryBtn.addEventListener("click", () => {
      if (mounted) return;
      passiveCleanup?.();
      passiveCleanup = null;
      renderStartupLoading(doc);
      reloadAsyncStyles(result.failedLinks, doc);
      void attempt();
    });

    const reloadBtn = doc.createElement("button");
    reloadBtn.type = "button";
    reloadBtn.className = "startup-btn";
    reloadBtn.setAttribute("data-testid", "startup-reload");
    reloadBtn.textContent = "刷新页面";
    reloadBtn.addEventListener("click", () => {
      onReload();
    });

    actions.append(retryBtn, reloadBtn);
    box.append(title, desc, actions);
    host.appendChild(box);
  };

  await attempt();
}
