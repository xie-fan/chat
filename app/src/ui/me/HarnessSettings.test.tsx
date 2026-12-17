// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { harnessApi } from "../../api";
import type { HarnessTokenView } from "../../types";
import HarnessSettings from "./HarnessSettings";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const mounted: Array<{ root: Root; host: HTMLDivElement }> = [];
async function mount(node: React.ReactNode): Promise<HTMLDivElement> {
  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  mounted.push({ root, host });
  await act(async () => {
    root.render(node);
  });
  return host;
}

function setNativeValue(el: HTMLInputElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
  setter?.call(el, value);
  el.dispatchEvent(new Event("input", { bubbles: true }));
}

describe("HarnessSettings", () => {
  beforeEach(() => {
    vi.restoreAllMocks();
  });

  afterEach(async () => {
    while (mounted.length) {
      const m = mounted.pop()!;
      await act(async () => m.root.unmount());
      m.host.remove();
    }
    vi.restoreAllMocks();
  });

  it("creates machine tokens, updates cleanup policy, and switches quick-connect tabs", async () => {
    const tok1: HarnessTokenView = {
      id: "tok-1",
      name: "gpu-box",
      token: "ch_harn_111122223333444455556666",
      created_at: "2026-12-16T09:00:00Z",
      last_used_at: null,
      active_sessions: 2,
      waiting_sessions: 1,
    };
    const tok2: HarnessTokenView = {
      id: "tok-2",
      name: "mac-mini",
      token: "ch_harn_aaaabbbbccccddddeeeeffff",
      created_at: "2026-12-16T10:00:00Z",
      last_used_at: null,
      active_sessions: 0,
      waiting_sessions: 0,
    };

    vi.spyOn(harnessApi, "listTokens").mockResolvedValue([tok1]);
    vi.spyOn(harnessApi, "getSettings").mockResolvedValue({
      auto_cleanup_days: 7,
      done_sessions: 3,
    });
    const createSpy = vi.spyOn(harnessApi, "createToken").mockResolvedValue(tok2);
    const updateSpy = vi.spyOn(harnessApi, "updateSettings").mockResolvedValue({
      auto_cleanup_days: 30,
      done_sessions: 3,
    });

    const el = await mount(<HarnessSettings />);

    await vi.waitFor(() => {
      expect(el.querySelector('[data-testid="harness-token-row-gpu-box"]')).not.toBeNull();
    });

    const nameInput = el.querySelector<HTMLInputElement>('[data-testid="harness-token-name-input"]')!;
    await act(async () => {
      setNativeValue(nameInput, "mac-mini");
    });
    await act(async () => {
      el.querySelector<HTMLButtonElement>('[data-testid="harness-token-create-btn"]')!.click();
    });

    await vi.waitFor(() => {
      expect(createSpy).toHaveBeenCalledWith("mac-mini");
      expect(el.querySelector('[data-testid="harness-token-row-mac-mini"]')).not.toBeNull();
    });

    const days30 = [...el.querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent?.trim() === "30 天",
    )!;
    await act(async () => {
      days30.click();
    });
    await vi.waitFor(() => {
      expect(updateSpy).toHaveBeenCalledWith(30);
    });

    const tabs = [...el.querySelectorAll<HTMLButtonElement>('[role="tab"]')];
    expect(tabs[0].getAttribute("aria-selected")).toBe("true");
    await act(async () => {
      tabs[0].dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true }));
    });
    expect(tabs[1].getAttribute("aria-selected")).toBe("true");
  });
});
