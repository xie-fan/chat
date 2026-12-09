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

const LazyRetryContext = createContext(0);

const VITE_CSS_PRELOAD_RE = /^Unable to preload CSS for (.+)$/;

function matchesLinkHref(link: HTMLLinkElement, href: string): boolean {
  return link.getAttribute("href") === href || link.href === href;
}

function isEmptyOrMissingSheet(link: HTMLLinkElement): boolean {
  if (!link.sheet) return true;
  try {
    return link.sheet.cssRules.length === 0;
  } catch {
    return false;
  }
}

function extractFailedCssUrls(err: unknown, doc: Document): string[] {
  const msg = err instanceof Error ? err.message : typeof err === "string" ? err : "";
  const match = VITE_CSS_PRELOAD_RE.exec(msg);
  if (!match?.[1]) return [];

  const urls = new Set<string>([match[1].trim()]);
  for (const link of Array.from(doc.querySelectorAll<HTMLLinkElement>('link[rel="stylesheet"]'))) {
    if (link.hasAttribute("data-async-css") || !isEmptyOrMissingSheet(link)) continue;
    const href = link.getAttribute("href");
    if (href && !Array.from(urls).some((u) => matchesLinkHref(link, u))) {
      urls.add(href);
    }
  }
  return Array.from(urls);
}

function reloadStylesheet(href: string, doc: Document): Promise<void> {
  const existing = Array.from(doc.querySelectorAll<HTMLLinkElement>('link[rel="stylesheet"]')).filter(
    (link) => matchesLinkHref(link, href),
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
 * Also reloads any failed Vite-preloaded CSS `<link>` tags on retry, since
 * Vite marks failed CSS URLs as seen and skips re-fetching them on subsequent imports.
 */
// eslint-disable-next-line @typescript-eslint/no-explicit-any
export function retryableLazy<T extends ComponentType<any>>(
  loader: () => Promise<{ default: T }>,
): ComponentType<ComponentProps<T>> {
  let failed = false;
  let lastSeq = 0;
  let failedCssUrls: string[] = [];
  const make = () =>
    lazy(async () => {
      try {
        if (failedCssUrls.length > 0 && typeof document !== "undefined") {
          const toReload = failedCssUrls;
          await Promise.all(toReload.map((href) => reloadStylesheet(href, document)));
          failedCssUrls = [];
        }
        return await loader();
      } catch (err) {
        failed = true;
        if (typeof document !== "undefined") {
          const urls = extractFailedCssUrls(err, document);
          if (urls.length > 0) {
            failedCssUrls = Array.from(new Set([...failedCssUrls, ...urls]));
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
          <span>{label}加载失败</span>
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
        <div className="modal-mask" onClick={onDismiss}>
          <div
            className="modal"
            role="alert"
            data-testid="lazy-error-modal"
            onClick={(e) => e.stopPropagation()}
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
        </div>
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
