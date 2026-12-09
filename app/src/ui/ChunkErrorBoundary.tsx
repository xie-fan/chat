import { Component, type ErrorInfo, type ReactNode } from "react";

interface Props {
  children: ReactNode;
  fallbackTitle?: string;
}

interface State {
  error: Error | null;
}

/** 捕获懒加载 chunk 失败（发版后旧哈希 404 或断网），提供重载与重试入口 */
export class ChunkErrorBoundary extends Component<Props, State> {
  state: State = { error: null };

  static getDerivedStateFromError(error: Error): State {
    return { error };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    console.error("Chunk load error:", error, info.componentStack);
  }

  render() {
    if (!this.state.error) return this.props.children;
    return (
      <div className="boot" role="alert">
        <div
          className="boot-pill"
          style={{ flexDirection: "column", gap: 10, padding: "16px 20px", maxWidth: 360, textAlign: "center" }}
        >
          <strong>{this.props.fallbackTitle ?? "页面模块加载失败"}</strong>
          <span className="muted" style={{ fontSize: 12.5 }}>
            可能是应用已更新或网络中断，请刷新页面重试。
          </span>
          <div className="row" style={{ gap: 8, justifyContent: "center" }}>
            <button
              type="button"
              className="primary"
              onClick={() => window.location.reload()}
            >
              重新加载
            </button>
            <button
              type="button"
              className="btn-ghost"
              onClick={() => this.setState({ error: null })}
            >
              重试
            </button>
          </div>
        </div>
      </div>
    );
  }
}

export function LazyFallback({ label = "正在加载…" }: { label?: string }) {
  return (
    <div className="boot" role="status">
      <div className="boot-pill">
        <span className="spinner-dot" />
        <span>{label}</span>
      </div>
    </div>
  );
}
