// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ChunkErrorBoundary } from "./ChunkErrorBoundary";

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
  it("catches chunk load failures and allows retry recovery", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    let shouldFail = true;
    function FlakyView() {
      if (shouldFail) throw new Error("Failed to fetch dynamically imported module");
      return <div data-testid="recovered">ok</div>;
    }

    host = document.createElement("div");
    document.body.appendChild(host);
    root = createRoot(host);

    await act(async () => {
      root!.render(
        <ChunkErrorBoundary fallbackTitle="模块加载失败">
          <FlakyView />
        </ChunkErrorBoundary>,
      );
    });

    expect(host.textContent).toContain("模块加载失败");
    expect(host.textContent).toContain("重新加载");

    shouldFail = false;
    const retryBtn = Array.from(host.querySelectorAll("button")).find(
      (b) => b.textContent === "重试",
    )!;
    await act(async () => {
      retryBtn.click();
    });

    expect(host.querySelector('[data-testid="recovered"]')?.textContent).toBe("ok");
  });
});
