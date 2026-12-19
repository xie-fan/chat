// @vitest-environment happy-dom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { THEME_KEY } from "../theme";
import EmptyState from "./EmptyState";

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  localStorage.clear();
});

afterEach(() => {
  localStorage.clear();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function renderEmpty(el: React.ReactElement) {
  const container = document.createElement("div");
  const root = createRoot(container);
  act(() => root.render(el));
  return {
    container,
    unmount: () => act(() => root.unmount()),
  };
}

describe("EmptyState", () => {
  it("renders dual-theme home artwork with high priority for the active light theme", () => {
    localStorage.setItem(THEME_KEY, "light");
    const { container, unmount } = renderEmpty(
      <EmptyState variant="home" title="选择一个会话开始聊天" detail="从左侧列表打开会话" testId="chat-empty" />,
    );
    try {
      const root = container.querySelector('[data-testid="chat-empty"]');
      expect(root?.classList.contains("empty-state-home")).toBe(true);
      const light = container.querySelector<HTMLImageElement>("img.empty-art-light");
      const dark = container.querySelector<HTMLImageElement>("img.empty-art-dark");
      expect(light).not.toBeNull();
      expect(dark).not.toBeNull();
      expect(light?.getAttribute("fetchpriority")).toBe("high");
      expect(light?.getAttribute("loading")).toBeNull();
      expect(dark?.getAttribute("fetchpriority")).toBe("low");
      expect(dark?.getAttribute("loading")).toBe("lazy");
    } finally {
      unmount();
    }
  });

  it("flips initial fetch priority to the dark artwork when dark theme is active", () => {
    localStorage.setItem(THEME_KEY, "dark");
    const { container, unmount } = renderEmpty(
      <EmptyState variant="home" title="选择一个会话开始聊天" />,
    );
    try {
      const light = container.querySelector<HTMLImageElement>("img.empty-art-light");
      const dark = container.querySelector<HTMLImageElement>("img.empty-art-dark");
      expect(dark?.getAttribute("fetchpriority")).toBe("high");
      expect(dark?.getAttribute("loading")).toBeNull();
      expect(light?.getAttribute("fetchpriority")).toBe("low");
      expect(light?.getAttribute("loading")).toBe("lazy");
    } finally {
      unmount();
    }
  });

  it("renders compact icon badges for secondary variants without artwork images", () => {
    const { container, unmount } = renderEmpty(
      <EmptyState variant="search" title="没有匹配的用户" hint="换个关键词试试" testId="empty-search" />,
    );
    try {
      expect(container.querySelector("img")).toBeNull();
      expect(container.querySelector(".empty-icon svg")).not.toBeNull();
    } finally {
      unmount();
    }
  });
});
