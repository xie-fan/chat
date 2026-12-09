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
  it("catches lazy CSS preload errors, removes stale link, reloads CSS on retry, and mounts once loaded", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const cssHref = "/assets/ContactsPanel-test.css";
    let shouldFail = true;

    const staleLink = document.createElement("link");
    staleLink.rel = "stylesheet";
    staleLink.href = cssHref;
    document.head.appendChild(staleLink);

    const appendedLinks: HTMLLinkElement[] = [];
    const origAppend = document.head.appendChild.bind(document.head);
    vi.spyOn(document.head, "appendChild").mockImplementation(<T extends Node>(node: T): T => {
      if (node instanceof HTMLLinkElement && node.rel === "stylesheet") {
        appendedLinks.push(node);
        return node;
      }
      return origAppend(node);
    });

    const LazyPanel = retryableLazy(async () => {
      if (shouldFail) {
        throw new Error(`Unable to preload CSS for ${cssHref}`);
      }
      return {
        default: () => <div data-testid="contacts-loaded">我的好友（0）</div>,
      };
    });

    try {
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

      // Stale link must be replaced by a fresh <link>, and panel must wait for CSS load
      expect(staleLink.isConnected).toBe(false);
      expect(appendedLinks).toHaveLength(1);
      const freshLink = appendedLinks[0];
      expect(freshLink.getAttribute("href")).toBe(cssHref);
      expect(freshLink).not.toBe(staleLink);
      expect(host.querySelector('[data-testid="contacts-loaded"]')).toBeNull();

      await act(async () => {
        freshLink.dispatchEvent(new Event("load"));
      });
      await flush();

      expect(host.querySelector('[data-testid="contacts-loaded"]')?.textContent).toBe(
        "我的好友（0）",
      );
      expect(warnSpy).toHaveBeenCalled();
      expect(errSpy).toHaveBeenCalled();
    } finally {
      staleLink.remove();
    }
  });

  it("stays in error boundary when reloaded CSS still fails, then recovers on next retry", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.spyOn(console, "error").mockImplementation(() => {});
    const cssHref = "/assets/ContactsPanel-retry-err.css";
    let firstAttempt = true;

    const appendedLinks: HTMLLinkElement[] = [];
    const origAppend = document.head.appendChild.bind(document.head);
    vi.spyOn(document.head, "appendChild").mockImplementation(<T extends Node>(node: T): T => {
      if (node instanceof HTMLLinkElement && node.rel === "stylesheet") {
        appendedLinks.push(node);
        return node;
      }
      return origAppend(node);
    });

    const LazyPanel = retryableLazy(async () => {
      if (firstAttempt) {
        firstAttempt = false;
        throw new Error(`Unable to preload CSS for ${cssHref}`);
      }
      return {
        default: () => <div data-testid="contacts-recovered">已恢复</div>,
      };
    });

    await act(async () => {
      root.render(
        <LazyErrorBoundary label="联系人" resetKey="contacts">
          <Suspense fallback={null}>
            <LazyPanel />
          </Suspense>
        </LazyErrorBoundary>,
      );
    });
    await flush();
    expect(host.querySelector('[data-testid="lazy-error-panel"]')).toBeTruthy();

    // First retry: CSS still errors
    const retry1 = Array.from(host.querySelectorAll("button")).find(
      (b) => b.textContent === "重试",
    );
    await act(async () => {
      retry1!.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    });
    await flush();

    expect(appendedLinks).toHaveLength(1);
    await act(async () => {
      appendedLinks[0].dispatchEvent(new Event("error"));
    });
    await flush();

    expect(host.querySelector('[data-testid="contacts-recovered"]')).toBeNull();
    expect(host.querySelector('[data-testid="lazy-error-panel"]')).toBeTruthy();

    // Second retry: CSS succeeds
    const retry2 = Array.from(host.querySelectorAll("button")).find(
      (b) => b.textContent === "重试",
    );
    await act(async () => {
      retry2!.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    });
    await flush();

    expect(appendedLinks).toHaveLength(2);
    await act(async () => {
      appendedLinks[1].dispatchEvent(new Event("load"));
    });
    await flush();

    expect(host.querySelector('[data-testid="contacts-recovered"]')?.textContent).toBe("已恢复");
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

  it("renders modal fallback with dismiss, retry, and reload buttons when onDismiss is provided", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.spyOn(console, "error").mockImplementation(() => {});
    const onDismiss = vi.fn();
    const onReload = vi.fn();

    const Broken = () => {
      throw new Error("modal chunk failed");
    };

    await act(async () => {
      root.render(
        <LazyErrorBoundary label="文件预览" onDismiss={onDismiss} onReload={onReload}>
          <Broken />
        </LazyErrorBoundary>,
      );
    });

    const modal = host.querySelector('[data-testid="lazy-error-modal"]');
    expect(modal?.textContent).toContain("无法加载文件预览");
    const closeBtn = Array.from(host.querySelectorAll("button")).find(
      (b) => b.textContent === "关闭",
    );
    const reloadBtn = Array.from(host.querySelectorAll("button")).find(
      (b) => b.textContent === "重新加载新版",
    );
    expect(closeBtn).toBeTruthy();
    expect(reloadBtn).toBeTruthy();
    act(() => {
      reloadBtn!.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    });
    expect(onReload).toHaveBeenCalledTimes(1);
    act(() => {
      closeBtn!.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    });
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });

  it("renders compact inline alert with retry and reload buttons in inline mode", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.spyOn(console, "error").mockImplementation(() => {});
    const onReload = vi.fn();

    const Broken = () => {
      throw new Error("inline chunk failed");
    };

    await act(async () => {
      root.render(
        <LazyErrorBoundary label="审批条" inline onReload={onReload}>
          <Broken />
        </LazyErrorBoundary>,
      );
    });

    const inlineAlert = host.querySelector('[data-testid="lazy-error-inline"]');
    expect(inlineAlert?.textContent).toContain("审批条加载失败");
    const retryBtn = Array.from(host.querySelectorAll("button")).find(
      (b) => b.textContent === "重试",
    );
    const reloadBtn = Array.from(host.querySelectorAll("button")).find(
      (b) => b.textContent === "重新加载新版",
    );
    expect(retryBtn).toBeTruthy();
    expect(reloadBtn).toBeTruthy();
    act(() => {
      reloadBtn!.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    });
    expect(onReload).toHaveBeenCalledTimes(1);
  });

  it("renders 重新加载新版 button in panel fallback to recover from stale hot-deploy chunks", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.spyOn(console, "error").mockImplementation(() => {});
    const onReload = vi.fn();

    const Broken = () => {
      throw new Error("Failed to fetch dynamically imported module");
    };

    await act(async () => {
      root.render(
        <LazyErrorBoundary label="联系人" resetKey="contacts" onReload={onReload}>
          <Broken />
        </LazyErrorBoundary>,
      );
    });

    const panel = host.querySelector('[data-testid="lazy-error-panel"]');
    expect(panel?.textContent).toContain("无法加载联系人");
    const reloadBtn = Array.from(host.querySelectorAll("button")).find(
      (b) => b.textContent === "重新加载新版",
    );
    expect(reloadBtn).toBeTruthy();
    act(() => {
      reloadBtn!.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    });
    expect(onReload).toHaveBeenCalledTimes(1);
  });
});
