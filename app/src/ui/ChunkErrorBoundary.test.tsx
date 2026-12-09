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
});
