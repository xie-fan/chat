// @vitest-environment happy-dom
import { Suspense, act, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import ModalDialog from "./ModalDialog";
import { LazyErrorBoundary, resetConfirmedFailedCss, retryableLazy } from "./LazyErrorBoundary";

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
  resetConfirmedFailedCss();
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

  it("does not remove or disturb another module's in-flight stylesheet link when retrying a failed module", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.spyOn(console, "error").mockImplementation(() => {});
    const contactsCss = "/assets/ContactsPanel-404.css";
    const settingsCss = "/assets/MePanel-inflight.css";
    let shouldFail = true;

    const failedContactsLink = document.createElement("link");
    failedContactsLink.rel = "stylesheet";
    failedContactsLink.href = contactsCss;
    document.head.appendChild(failedContactsLink);

    // Another module's CSS is still downloading (no .sheet yet, Vite has a load listener on it)
    const inflightSettingsLink = document.createElement("link");
    inflightSettingsLink.rel = "stylesheet";
    inflightSettingsLink.href = settingsCss;
    const settingsLoadSpy = vi.fn();
    inflightSettingsLink.addEventListener("load", settingsLoadSpy, { once: true });
    document.head.appendChild(inflightSettingsLink);
    // happy-dom disables external CSS loading and synchronously dispatches a synthetic
    // error event on appendChild; reset so the simulated link represents an in-flight load.
    resetConfirmedFailedCss();

    const appendedLinks: HTMLLinkElement[] = [];
    const origAppend = document.head.appendChild.bind(document.head);
    vi.spyOn(document.head, "appendChild").mockImplementation(<T extends Node>(node: T): T => {
      if (node instanceof HTMLLinkElement && node.rel === "stylesheet") {
        appendedLinks.push(node);
        return node;
      }
      return origAppend(node);
    });

    const LazyContacts = retryableLazy(async () => {
      if (shouldFail) {
        throw new Error(`Unable to preload CSS for ${contactsCss}`);
      }
      return {
        default: () => <div data-testid="contacts-ok">联系人已恢复</div>,
      };
    });

    try {
      await act(async () => {
        root.render(
          <LazyErrorBoundary label="联系人" resetKey="contacts">
            <Suspense fallback={null}>
              <LazyContacts />
            </Suspense>
          </LazyErrorBoundary>,
        );
      });
      await flush();
      expect(host.querySelector('[data-testid="lazy-error-panel"]')).toBeTruthy();

      // Retry Contacts while Settings CSS is still in-flight
      shouldFail = false;
      const retryBtn = Array.from(host.querySelectorAll("button")).find(
        (b) => b.textContent === "重试",
      );
      await act(async () => {
        retryBtn!.dispatchEvent(new MouseEvent("click", { bubbles: true }));
      });
      await flush();

      // Only Contacts' failed link should be replaced; Settings' in-flight link MUST remain untouched
      expect(failedContactsLink.isConnected).toBe(false);
      expect(inflightSettingsLink.isConnected).toBe(true);
      expect(appendedLinks).toHaveLength(1);
      expect(appendedLinks[0].getAttribute("href")).toBe(contactsCss);

      // Contacts finishes reloading
      await act(async () => {
        appendedLinks[0].dispatchEvent(new Event("load"));
      });
      await flush();
      expect(host.querySelector('[data-testid="contacts-ok"]')?.textContent).toBe("联系人已恢复");

      // Settings' original in-flight link still delivers its load event to Vite
      inflightSettingsLink.dispatchEvent(new Event("load"));
      expect(settingsLoadSpy).toHaveBeenCalledTimes(1);
    } finally {
      failedContactsLink.remove();
      inflightSettingsLink.remove();
    }
  });

  it("reloads all confirmed-failed CSS files for a multi-CSS lazy view on retry while leaving unrelated in-flight links untouched", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.spyOn(console, "error").mockImplementation(() => {});
    const shellCss = "/assets/SettingsShell-404.css";
    const meCss = "/assets/MePanel-404.css";
    const inflightContactsCss = "/assets/ContactsPanel-inflight2.css";
    let shouldFail = true;

    const failedShellLink = document.createElement("link");
    failedShellLink.rel = "stylesheet";
    failedShellLink.href = shellCss;

    const failedMeLink = document.createElement("link");
    failedMeLink.rel = "stylesheet";
    failedMeLink.href = meCss;

    // Unrelated module's CSS is still downloading (no error event fired)
    const inflightContactsLink = document.createElement("link");
    inflightContactsLink.rel = "stylesheet";
    inflightContactsLink.href = inflightContactsCss;
    const contactsLoadSpy = vi.fn();
    inflightContactsLink.addEventListener("load", contactsLoadSpy, { once: true });
    document.head.appendChild(inflightContactsLink);
    // Clear happy-dom's synchronous disableCSSFileLoading errors before simulating real failures.
    resetConfirmedFailedCss();

    const appendedLinks: HTMLLinkElement[] = [];
    const origAppend = document.head.appendChild.bind(document.head);
    vi.spyOn(document.head, "appendChild").mockImplementation(<T extends Node>(node: T): T => {
      if (node instanceof HTMLLinkElement && node.rel === "stylesheet") {
        appendedLinks.push(node);
        return node;
      }
      return origAppend(node);
    });

    // Vite only puts the first failed CSS URL in the thrown error message
    const LazySettings = retryableLazy(async () => {
      if (shouldFail) {
        origAppend(failedShellLink);
        origAppend(failedMeLink);
        resetConfirmedFailedCss();
        failedShellLink.dispatchEvent(new Event("error"));
        throw new Error(`Unable to preload CSS for ${shellCss}`);
      }
      return {
        default: () => <div data-testid="settings-ok">设置已恢复</div>,
      };
    });

    try {
      await act(async () => {
        root.render(
          <LazyErrorBoundary label="设置" resetKey="me">
            <Suspense fallback={null}>
              <LazySettings />
            </Suspense>
          </LazyErrorBoundary>,
        );
      });
      await flush();

      // Second CSS chunk fails right after Vite rejected on the first one
      failedMeLink.dispatchEvent(new Event("error"));
      expect(host.querySelector('[data-testid="lazy-error-panel"]')).toBeTruthy();

      // Recover and click Retry
      shouldFail = false;
      const retryBtn = Array.from(host.querySelectorAll("button")).find(
        (b) => b.textContent === "重试",
      );
      await act(async () => {
        retryBtn!.dispatchEvent(new MouseEvent("click", { bubbles: true }));
      });
      await flush();

      // Both confirmed-failed Settings stylesheets must be replaced & reloaded
      expect(failedShellLink.isConnected).toBe(false);
      expect(failedMeLink.isConnected).toBe(false);
      expect(appendedLinks.map((l) => l.getAttribute("href")).sort()).toEqual([
        meCss,
        shellCss,
      ]);

      // Unrelated in-flight Contacts link must remain completely untouched
      expect(inflightContactsLink.isConnected).toBe(true);
      inflightContactsLink.dispatchEvent(new Event("load"));
      expect(contactsLoadSpy).toHaveBeenCalledTimes(1);

      // View waits until BOTH reloaded stylesheets finish loading
      await act(async () => {
        appendedLinks[0].dispatchEvent(new Event("load"));
      });
      await flush();
      expect(host.querySelector('[data-testid="settings-ok"]')).toBeNull();

      await act(async () => {
        appendedLinks[1].dispatchEvent(new Event("load"));
      });
      await flush();
      expect(host.querySelector('[data-testid="settings-ok"]')?.textContent).toBe("设置已恢复");
    } finally {
      failedShellLink.remove();
      failedMeLink.remove();
      inflightContactsLink.remove();
    }
  });

  it("scopes failed CSS tracking per retryableLazy loader so recovering ContactsPanel is not blocked when MePanel CSS still 404s", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.spyOn(console, "error").mockImplementation(() => {});
    const contactsCss = "/assets/ContactsPanel-isolated-404.css";
    const meCss = "/assets/MePanel-isolated-404.css";
    let contactsShouldFail = true;
    const meShouldFail = true;

    const failedContactsLink = document.createElement("link");
    failedContactsLink.rel = "stylesheet";
    failedContactsLink.href = contactsCss;

    const failedMeLink = document.createElement("link");
    failedMeLink.rel = "stylesheet";
    failedMeLink.href = meCss;

    const appendedLinks: HTMLLinkElement[] = [];
    const origAppend = document.head.appendChild.bind(document.head);
    vi.spyOn(document.head, "appendChild").mockImplementation(<T extends Node>(node: T): T => {
      if (node instanceof HTMLLinkElement && node.rel === "stylesheet") {
        appendedLinks.push(node);
        return node;
      }
      return origAppend(node);
    });

    const LazyContacts = retryableLazy(async () => {
      if (contactsShouldFail) {
        origAppend(failedContactsLink);
        failedContactsLink.dispatchEvent(new Event("error"));
        throw new Error(`Unable to preload CSS for ${contactsCss}`);
      }
      return {
        default: () => <div data-testid="contacts-isolated-ok">联系人已恢复</div>,
      };
    });

    const LazyMe = retryableLazy(async () => {
      if (meShouldFail) {
        origAppend(failedMeLink);
        failedMeLink.dispatchEvent(new Event("error"));
        throw new Error(`Unable to preload CSS for ${meCss}`);
      }
      return {
        default: () => <div data-testid="me-isolated-ok">设置已恢复</div>,
      };
    });

    try {
      await act(async () => {
        root.render(
          <div>
            <div data-testid="contacts-slot">
              <LazyErrorBoundary label="联系人" resetKey="contacts">
                <Suspense fallback={null}>
                  <LazyContacts />
                </Suspense>
              </LazyErrorBoundary>
            </div>
            <div data-testid="me-slot">
              <LazyErrorBoundary label="设置" resetKey="me">
                <Suspense fallback={null}>
                  <LazyMe />
                </Suspense>
              </LazyErrorBoundary>
            </div>
          </div>,
        );
      });
      await flush();

      const contactsSlot = host.querySelector('[data-testid="contacts-slot"]')!;
      const meSlot = host.querySelector('[data-testid="me-slot"]')!;
      expect(contactsSlot.querySelector('[data-testid="lazy-error-panel"]')).toBeTruthy();
      expect(meSlot.querySelector('[data-testid="lazy-error-panel"]')).toBeTruthy();

      // Recover ONLY ContactsPanel CSS while MePanel CSS still 404s
      contactsShouldFail = false;
      const contactsRetryBtn = Array.from(contactsSlot.querySelectorAll("button")).find(
        (b) => b.textContent === "重试",
      );
      expect(contactsRetryBtn).toBeTruthy();
      await act(async () => {
        contactsRetryBtn!.dispatchEvent(new MouseEvent("click", { bubbles: true }));
      });
      await flush();

      // ONLY ContactsPanel CSS must be reloaded; MePanel's failed CSS must NOT be reloaded or block ContactsPanel
      expect(appendedLinks.map((l) => l.getAttribute("href"))).toEqual([contactsCss]);
      expect(failedContactsLink.isConnected).toBe(false);
      expect(failedMeLink.isConnected).toBe(true);

      await act(async () => {
        appendedLinks[0].dispatchEvent(new Event("load"));
      });
      await flush();

      expect(contactsSlot.querySelector('[data-testid="contacts-isolated-ok"]')?.textContent).toBe(
        "联系人已恢复",
      );
      expect(meSlot.querySelector('[data-testid="lazy-error-panel"]')).toBeTruthy();
    } finally {
      failedContactsLink.remove();
      failedMeLink.remove();
    }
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

  it("gives a failed lazy overlay first Escape and restores focus inside its parent dialog", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.spyOn(console, "error").mockImplementation(() => {});
    const closeParent = vi.fn();
    const Broken = () => { throw new Error("preview CSS chunk unavailable"); };
    function NestedOverlay() {
      const [open, setOpen] = useState(false);
      return (
        <ModalDialog label="附件详情" onClose={closeParent}>
          <button type="button" onClick={() => setOpen(true)}>打开预览</button>
          {open && (
            <LazyErrorBoundary label="文件预览" onDismiss={() => setOpen(false)}>
              <Broken />
            </LazyErrorBoundary>
          )}
        </ModalDialog>
      );
    }
    await act(async () => root.render(<NestedOverlay />));
    const trigger = host.querySelector("button")!;
    await act(async () => { trigger.focus(); trigger.click(); });
    const dialog = host.querySelector<HTMLDialogElement>('dialog[open][aria-label="无法加载文件预览"]');
    expect(dialog).toBeTruthy();
    await act(async () => {
      dialog!.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(closeParent).not.toHaveBeenCalled();
    expect(host.querySelector("dialog[open]")?.getAttribute("aria-label")).toBe("附件详情");
    expect(host.querySelector('[data-testid="lazy-error-modal"]')).toBeNull();
    expect(document.activeElement).toBe(trigger);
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
