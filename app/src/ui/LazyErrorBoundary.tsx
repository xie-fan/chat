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

/**
 * Wraps `React.lazy` so a failed dynamic import is re-attempted when
 * `LazyErrorBoundary` retries or resets (incrementing `LazyRetryContext`),
 * without looping during the initial rejection unwind.
 */
// eslint-disable-next-line @typescript-eslint/no-explicit-any
export function retryableLazy<T extends ComponentType<any>>(
  loader: () => Promise<{ default: T }>,
): ComponentType<ComponentProps<T>> {
  let failed = false;
  let lastSeq = 0;
  const make = () =>
    lazy(() =>
      loader().catch((err) => {
        failed = true;
        throw err;
      }),
    );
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
              当前网络不可用或资源未缓存，请检查网络连接后重试。
            </div>
            <div className="row end" style={{ gap: 8 }}>
              <button type="button" className="btn-ghost" onClick={onDismiss}>
                关闭
              </button>
              <button type="button" className="btn-primary" onClick={this.handleRetry}>
                重试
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
        <div className="empty-hint-sm">当前网络不可用或资源未缓存，请检查网络连接后重试。</div>
        <button
          type="button"
          className="btn-primary"
          onClick={this.handleRetry}
          style={{ marginTop: 12 }}
        >
          重试
        </button>
      </div>
    );
  }
}
