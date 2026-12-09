// @vitest-environment happy-dom
import { Suspense, act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { LazyErrorBoundary, retryableLazy } from "./LazyErrorBoundary";

(globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;

let host: HTMLDivElement;
let root: Root;

beforeEach(() => {
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});

afterEach(() => {
  act(() => root.unmount());
  host.remove();
  vi.restoreAllMocks();
});

const flush = async () => {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
};

describe("LazyErrorBoundary", () => {
  it("catches lazy chunk load errors, keeps sibling shell intact, and recovers on retry", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    let shouldFail = true;

    const LazyPanel = retryableLazy(async () => {
      if (shouldFail) {
        throw new Error("Unable to preload CSS for /assets/ContactsPanel-test.css");
      }
      return {
        default: () => <div data-testid="contacts-loaded">我的好友（0）</div>,
      };
    });

    await act(async () => {
      root.render(
        <div>
          <nav data-testid="nav-rail">主导航</nav>
          <LazyErrorBoundary label="联系人" resetKey="contacts">
            <Suspense fallback={null}>
              <LazyPanel />
            </Suspense>
          </LazyErrorBoundary>
        </div>,
      );
    });
    await flush();

    const alert = host.querySelector('[data-testid="lazy-error-panel"]');
    expect(alert?.textContent).toContain("无法加载联系人");
    // App shell / nav rail must remain intact
    expect(host.querySelector('[data-testid="nav-rail"]')?.textContent).toBe("主导航");

    // Simulate network recovery and click retry
    shouldFail = false;
    const retryBtn = Array.from(host.querySelectorAll("button")).find(
      (b) => b.textContent === "重试",
    );
    expect(retryBtn).toBeTruthy();
    await act(async () => {
      retryBtn!.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    });
    await flush();

    expect(host.querySelector('[data-testid="contacts-loaded"]')?.textContent).toBe(
      "我的好友（0）",
    );
    expect(warnSpy).toHaveBeenCalled();
    expect(errSpy).toHaveBeenCalled();
  });

  it("resets error state when resetKey changes", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.spyOn(console, "error").mockImplementation(() => {});

    const Broken = () => {
      throw new Error("chunk failed");
    };
    const Healthy = () => <div data-testid="healthy-panel">正常面板</div>;

    await act(async () => {
      root.render(
        <LazyErrorBoundary label="联系人" resetKey="contacts">
          <Broken />
        </LazyErrorBoundary>,
      );
    });

    expect(host.querySelector('[data-testid="lazy-error-panel"]')).toBeTruthy();

    await act(async () => {
      root.render(
        <LazyErrorBoundary label="设置" resetKey="me">
          <Healthy />
        </LazyErrorBoundary>,
      );
    });

    expect(host.querySelector('[data-testid="healthy-panel"]')?.textContent).toBe("正常面板");
  });

  it("renders modal fallback with dismiss and retry buttons when onDismiss is provided", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.spyOn(console, "error").mockImplementation(() => {});
    const onDismiss = vi.fn();

    const Broken = () => {
      throw new Error("modal chunk failed");
    };

    await act(async () => {
      root.render(
        <LazyErrorBoundary label="文件预览" onDismiss={onDismiss}>
          <Broken />
        </LazyErrorBoundary>,
      );
    });

    const modal = host.querySelector('[data-testid="lazy-error-modal"]');
    expect(modal?.textContent).toContain("无法加载文件预览");
    const closeBtn = Array.from(host.querySelectorAll("button")).find(
      (b) => b.textContent === "关闭",
    );
    expect(closeBtn).toBeTruthy();
    act(() => {
      closeBtn!.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    });
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });

  it("renders compact inline alert in inline mode", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.spyOn(console, "error").mockImplementation(() => {});

    const Broken = () => {
      throw new Error("inline chunk failed");
    };

    await act(async () => {
      root.render(
        <LazyErrorBoundary label="审批条" inline>
          <Broken />
        </LazyErrorBoundary>,
      );
    });

    const inlineAlert = host.querySelector('[data-testid="lazy-error-inline"]');
    expect(inlineAlert?.textContent).toContain("审批条加载失败");
    const retryBtn = Array.from(host.querySelectorAll("button")).find(
      (b) => b.textContent === "重试",
    );
    expect(retryBtn).toBeTruthy();
  });
});
