// @vitest-environment happy-dom
import { act, lazy, Suspense } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ChunkErrorBoundary, LazyFallback } from "./ChunkErrorBoundary";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let root: Root | null = null;
let host: HTMLDivElement | null = null;

afterEach(async () => {
  if (root) {
    await act(async () => root!.unmount());
    root = null;
  }
  host?.remove();
  host = null;
  vi.restoreAllMocks();
});

describe("ChunkErrorBoundary", () => {
  it("catches React.lazy chunk load failure and triggers full reload recovery", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    const onReload = vi.fn();
    const BrokenLazy = lazy(async () => {
      throw new Error("Failed to fetch dynamically imported module");
    });

    host = document.createElement("div");
    document.body.appendChild(host);
    root = createRoot(host);

    await act(async () => {
      root!.render(
        <ChunkErrorBoundary fallbackTitle="模块加载失败" onReload={onReload}>
          <Suspense fallback={<LazyFallback />}>
            <BrokenLazy />
          </Suspense>
        </ChunkErrorBoundary>,
      );
      await new Promise((r) => setTimeout(r, 0));
    });

    expect(host.textContent).toContain("模块加载失败");
    const buttons = Array.from(host.querySelectorAll("button"));
    expect(buttons.map((b) => b.textContent)).toEqual(["重新加载"]);

    await act(async () => {
      buttons[0]!.click();
    });

    expect(onReload).toHaveBeenCalledTimes(1);
  });

  it("isolates a failing message-row lazy component with inline fallback without tripping outer page boundary", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    const BrokenMessageWidget = lazy(async () => {
      throw new Error("Offline: chunk not cached");
    });

    host = document.createElement("div");
    document.body.appendChild(host);
    root = createRoot(host);

    await act(async () => {
      root!.render(
        <ChunkErrorBoundary fallbackTitle="主界面加载失败">
          <div data-testid="chat-timeline">
            <div data-testid="msg-1">
              <ChunkErrorBoundary fallback={<span data-testid="msg-1-fallback">历史消息原文内容</span>}>
                <Suspense fallback={<span>加载中…</span>}>
                  <BrokenMessageWidget />
                </Suspense>
              </ChunkErrorBoundary>
            </div>
            <div data-testid="msg-2">另一条正常历史消息</div>
          </div>
        </ChunkErrorBoundary>,
      );
      await new Promise((r) => setTimeout(r, 0));
    });

    expect(host.textContent).not.toContain("主界面加载失败");
    expect(host.querySelector('[data-testid="msg-1-fallback"]')?.textContent).toBe("历史消息原文内容");
    expect(host.querySelector('[data-testid="msg-2"]')?.textContent).toBe("另一条正常历史消息");
  });
});
