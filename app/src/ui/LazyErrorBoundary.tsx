import {
  Component,
  createContext,
  lazy,
  useContext,
  type ComponentProps,
  type ComponentType,
  type ErrorInfo,
  type ReactNode,
} from "react";

import ModalDialog from "./ModalDialog";

const LazyRetryContext = createContext(0);

const VITE_CSS_PRELOAD_RE = /^Unable to preload CSS for (.+)$/;

const confirmedFailedCss = new Set<string>();
const claimedLinks = new WeakSet<HTMLLinkElement>();
let cssTrackerInstalled = false;

/** @internal Clears tracked failed CSS URLs between unit tests. */
export function resetConfirmedFailedCss(): void {
  confirmedFailedCss.clear();
}

function normalizeCssHref(href: string): string {
  const trimmed = href.trim();
  if (typeof location !== "undefined") {
    try {
      const parsed = new URL(trimmed, location.href);
      if (parsed.origin === location.origin) {
        return parsed.pathname + parsed.search;
      }
    } catch {
      // Fall back to trimmed href
    }
  }
  return trimmed;
}

function getTrackedStylesheetHref(target: EventTarget | null): string | null {
  if (!(target instanceof HTMLLinkElement)) return null;
  if (target.rel !== "stylesheet") return null;
  if (target.hasAttribute("data-async-css")) return null;
  const raw = target.getAttribute("href") || target.href;
  return raw ? normalizeCssHref(raw) : null;
}

function ensureCssFailureTracker(): void {
  if (cssTrackerInstalled || typeof document === "undefined") return;
  cssTrackerInstalled = true;
  // Capture-phase listeners only observe stylesheets that actually fired error/load,
  // never touching other modules' in-flight <link> elements.
  document.addEventListener(
    "error",
    (e) => {
      const href = getTrackedStylesheetHref(e.target);
      if (href) confirmedFailedCss.add(href);
    },
    true,
  );
  document.addEventListener(
    "load",
    (e) => {
      const href = getTrackedStylesheetHref(e.target);
      if (href) confirmedFailedCss.delete(href);
    },
    true,
  );
}

ensureCssFailureTracker();

function matchesLinkHref(link: HTMLLinkElement, href: string): boolean {
  const target = normalizeCssHref(href);
  const attr = link.getAttribute("href");
  return (
    attr === href ||
    link.href === href ||
    (attr !== null && normalizeCssHref(attr) === target) ||
    normalizeCssHref(link.href) === target
  );
}

function getTrackedStylesheetLinks(doc: Document): HTMLLinkElement[] {
  return Array.from(doc.querySelectorAll<HTMLLinkElement>('link[rel="stylesheet"]')).filter(
    (link) => !link.hasAttribute("data-async-css"),
  );
}

function extractFailedCssUrl(err: unknown): string | null {
  const msg = err instanceof Error ? err.message : typeof err === "string" ? err : "";
  const match = VITE_CSS_PRELOAD_RE.exec(msg);
  return match?.[1] ? normalizeCssHref(match[1]) : null;
}

function reloadStylesheet(href: string, doc: Document): Promise<void> {
  const existing = Array.from(doc.querySelectorAll<HTMLLinkElement>('link[rel="stylesheet"]')).filter(
    (link) => !link.hasAttribute("data-async-css") && matchesLinkHref(link, href),
  );
  for (const stale of existing) stale.remove();

  return new Promise((resolve, reject) => {
    const link = doc.createElement("link");
    link.rel = "stylesheet";
    link.crossOrigin = "";
    link.href = href;
    const cspNonceMeta = doc.querySelector<HTMLMetaElement>("meta[property=csp-nonce]");
    const cspNonce = cspNonceMeta?.nonce || cspNonceMeta?.getAttribute("nonce");
    if (cspNonce) link.setAttribute("nonce", cspNonce);

    link.addEventListener("load", () => resolve(), { once: true });
    link.addEventListener(
      "error",
      () => {
        link.remove();
        reject(new Error(`Unable to preload CSS for ${href}`));
      },
      { once: true },
    );
    doc.head.appendChild(link);
  });
}

/**
 * Wraps `React.lazy` so a failed dynamic import is re-attempted when
 * `LazyErrorBoundary` retries or resets (incrementing `LazyRetryContext`),
 * without looping during the initial rejection unwind.
 *
 * Also reloads all confirmed-failed Vite-preloaded CSS `<link>` tags on retry,
 * since Vite marks failed CSS URLs as seen and skips re-fetching them on subsequent imports.
 */
// eslint-disable-next-line @typescript-eslint/no-explicit-any
export function retryableLazy<T extends ComponentType<any>>(
  loader: () => Promise<{ default: T }>,
): ComponentType<ComponentProps<T>> {
  ensureCssFailureTracker();
  let failed = false;
  let lastSeq = 0;
  let failedCssUrls: string[] = [];
  const make = () =>
    lazy(async () => {
      const addFailedCss = (href: string) => {
        if (!failedCssUrls.includes(href)) {
          failedCssUrls = [...failedCssUrls, href];
        }
      };

      let existingLinks: Set<HTMLLinkElement> | null = null;

      const trackNewLinks = () => {
        if (!existingLinks || typeof document === "undefined") return;
        for (const link of getTrackedStylesheetLinks(document)) {
          if (existingLinks.has(link) || claimedLinks.has(link)) continue;
          claimedLinks.add(link);
          const href = getTrackedStylesheetHref(link);
          if (!href) continue;
          if (confirmedFailedCss.has(href)) {
            addFailedCss(href);
          }
          link.addEventListener(
            "error",
            () => {
              addFailedCss(href);
            },
            { once: true },
          );
          link.addEventListener(
            "load",
            () => {
              failedCssUrls = failedCssUrls.filter((u) => u !== href);
            },
            { once: true },
          );
        }
      };

      try {
        if (failedCssUrls.length > 0 && typeof document !== "undefined") {
          const toReload = [...failedCssUrls];
          await Promise.all(
            toReload.map(async (href) => {
              await reloadStylesheet(href, document);
              confirmedFailedCss.delete(href);
              failedCssUrls = failedCssUrls.filter((u) => u !== href);
            }),
          );
        }
        existingLinks =
          typeof document !== "undefined" ? new Set(getTrackedStylesheetLinks(document)) : null;
        const loadPromise = loader();
        trackNewLinks();
        return await loadPromise;
      } catch (err) {
        failed = true;
        if (typeof document !== "undefined") {
          trackNewLinks();
          const url = extractFailedCssUrl(err);
          if (url) {
            addFailedCss(url);
          }
        }
        throw err;
      }
    });
  let Inner = make();
  return function RetryableLazy(props: ComponentProps<T>) {
    const retrySeq = useContext(LazyRetryContext);
    if (failed && retrySeq !== lastSeq) {
      failed = false;
      lastSeq = retrySeq;
      Inner = make();
    } else if (!failed) {
      lastSeq = retrySeq;
    }
    return <Inner {...props} />;
  };
}

export interface LazyErrorBoundaryProps {
  children: ReactNode;
  /** Human-readable name of the lazy module, shown in fallback text. */
  label?: string;
  /** Changing this key clears any captured error automatically (e.g. tab switch). */
  resetKey?: string | number;
  /** Compact mode for inline message/status bars. */
  inline?: boolean;
  /** Readable snapshot to keep visible when an inline module is unavailable. */
  inlineFallback?: ReactNode;
  /** Keep selection-only transcript rows free of nested controls. */
  interactive?: boolean;
  /** Optional close handler for lazy modals/drawers. */
  onDismiss?: () => void;
  /** Optional reload handler (defaults to `window.location.reload()`). */
  onReload?: () => void;
}

interface LazyErrorBoundaryState {
  error: Error | null;
  retrySeq: number;
}

export class LazyErrorBoundary extends Component<
  LazyErrorBoundaryProps,
  LazyErrorBoundaryState
> {
  state: LazyErrorBoundaryState = { error: null, retrySeq: 0 };

  static getDerivedStateFromError(error: Error): Partial<LazyErrorBoundaryState> {
    return { error };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    console.warn(`[LazyErrorBoundary] failed to load ${this.props.label ?? "module"}:`, error, info.componentStack);
  }

  componentDidUpdate(prevProps: LazyErrorBoundaryProps) {
    if (this.state.error && prevProps.resetKey !== this.props.resetKey) {
      this.setState((prev) => ({ error: null, retrySeq: prev.retrySeq + 1 }));
    }
  }

  private handleRetry = () => {
    this.setState((prev) => ({ error: null, retrySeq: prev.retrySeq + 1 }));
  };

  private handleReload = () => {
    if (this.props.onReload) {
      this.props.onReload();
    } else if (typeof window !== "undefined") {
      window.location.reload();
    }
  };

  render() {
    const { error, retrySeq } = this.state;
    const { children, label = "模块", inline, onDismiss } = this.props;

    if (!error) {
      return (
        <LazyRetryContext.Provider value={retrySeq}>
          {children}
        </LazyRetryContext.Provider>
      );
    }

    if (inline) {
      const { inlineFallback, interactive = true } = this.props;
      if (!interactive) return inlineFallback ?? <span>{label}加载失败</span>;
      return (
        <div
          role="alert"
          data-testid="lazy-error-inline"
          style={{
            display: "inline-flex",
            alignItems: "center",
            gap: 8,
            padding: "4px 10px",
            borderRadius: 8,
            background: "var(--bg-subtle)",
            border: "1px solid var(--border-color)",
            color: "var(--text-secondary)",
            fontSize: 12,
          }}
        >
          {inlineFallback ?? <span>{label}加载失败</span>}
          <button type="button" className="btn-ghost" onClick={this.handleRetry}>
            重试
          </button>
          <button type="button" className="btn-ghost" onClick={this.handleReload}>
            重新加载新版
          </button>
        </div>
      );
    }

    if (onDismiss) {
      return (
        <ModalDialog label={`无法加载${label}`} onClose={onDismiss}>
          <div
            className="modal"
            role="alert"
            data-testid="lazy-error-modal"
            style={{ maxWidth: 360, padding: 20, display: "flex", flexDirection: "column", gap: 12 }}
          >
            <div style={{ fontWeight: 600, fontSize: 15, color: "var(--text-main)" }}>
              无法加载{label}
            </div>
            <div className="muted" style={{ fontSize: 13 }}>
              当前网络不可用或应用已更新，可重试或重新加载新版。
            </div>
            <div className="row end" style={{ gap: 8 }}>
              <button type="button" className="btn-ghost" onClick={onDismiss}>
                关闭
              </button>
              <button type="button" className="btn-ghost" onClick={this.handleRetry}>
                重试
              </button>
              <button type="button" className="btn-primary" onClick={this.handleReload}>
                重新加载新版
              </button>
            </div>
          </div>
        </ModalDialog>
      );
    }

    return (
      <div
        className="empty-state"
        role="alert"
        data-testid="lazy-error-panel"
        style={{ flex: 1, minWidth: 0, height: "100%" }}
      >
        <div className="empty-title">无法加载{label}</div>
        <div className="empty-hint-sm">当前网络不可用或应用已更新，可重试或重新加载新版。</div>
        <div className="row" style={{ gap: 8, marginTop: 12, justifyContent: "center" }}>
          <button type="button" className="btn-ghost" onClick={this.handleRetry}>
            重试
          </button>
          <button type="button" className="btn-primary" onClick={this.handleReload}>
            重新加载新版
          </button>
        </div>
      </div>
    );
  }
}
