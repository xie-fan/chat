import { describe, expect, it, vi } from "vitest";
import swScript from "../public/sw.js?raw";

function createSwHarness(options: {
  initialStore: Map<string, string>;
  fetchImpl: (input: string) => Promise<unknown>;
}) {
  const store = new Map(options.initialStore);

  const cache = {
    put: vi.fn(async (key: string, res: { body?: string }) => {
      store.set(`https://chat.test${key.startsWith("/") ? key : `/${key}`}`, res?.body ?? "put");
    }),
    match: vi.fn(async (key: string) => {
      const full = `https://chat.test${key.startsWith("/") ? key : `/${key}`}`;
      return store.has(full) ? { ok: true, body: store.get(full) } : undefined;
    }),
    keys: vi.fn(async () => Array.from(store.keys()).map((url) => ({ url }))),
    delete: vi.fn(async (req: { url: string }) => store.delete(req.url)),
  };

  const cachesMock = {
    open: vi.fn(async () => cache),
    keys: vi.fn(async () => ["chat-shell-v1"]),
    delete: vi.fn(async () => true),
    match: vi.fn(async () => null),
  };

  const listeners = new Map<string, (event: unknown) => void>();
  const selfMock = {
    addEventListener: (type: string, fn: (event: unknown) => void) => {
      listeners.set(type, fn);
    },
    skipWaiting: vi.fn(async () => {}),
    clients: { claim: vi.fn(async () => {}) },
  };

  const fetchMock = vi.fn(options.fetchImpl);
  const run = new Function("self", "caches", "fetch", "location", swScript);
  run(selfMock, cachesMock, fetchMock, { origin: "https://chat.test" });

  return {
    store,
    cache,
    selfMock,
    async triggerInstall() {
      const install = listeners.get("install");
      expect(install).toBeTypeOf("function");
      let waitPromise: Promise<unknown> | undefined;
      install!({
        waitUntil: (p: Promise<unknown>) => {
          waitPromise = p;
        },
      });
      await waitPromise;
    },
  };
}

describe("Service Worker app-shell precache", () => {
  it("precaches core lazy route chunks from /sw-precache.json and evicts stale build assets once complete", async () => {
    const harness = createSwHarness({
      initialStore: new Map([
        ["https://chat.test/", "old-html"],
        ["https://chat.test/index.html", "old-html"],
        ["https://chat.test/assets/old-stale-111.js", "stale"],
        ["https://chat.test/assets/MePanel-cur.js", "current-lazy"],
      ]),
      fetchImpl: async (input: string) => {
        if (input === "/index.html") {
          const html =
            '<!doctype html><script type="module" src="/assets/index-cur.js"></script><link rel="stylesheet" href="/assets/index-cur.css">';
          return {
            ok: true,
            body: html,
            clone() {
              return { ok: true, body: html, clone: () => ({ ok: true, body: html }) };
            },
            text: async () => html,
          };
        }
        if (input === "/sw-precache.json") {
          return {
            ok: true,
            json: async () => ({
              precache: [
                "/assets/AuthScreen-cur.js",
                "/assets/ChatScreen-cur.js",
                "/assets/index-cur.js",
                "/assets/index-cur.css",
              ],
              assets: [
                "/assets/AuthScreen-cur.js",
                "/assets/ChatScreen-cur.js",
                "/assets/MePanel-cur.js",
                "/assets/index-cur.js",
                "/assets/index-cur.css",
              ],
            }),
          };
        }
        return { ok: true, status: 200, body: `asset:${input}` };
      },
    });

    await harness.triggerInstall();

    // Core routes + entry assets + startup.js precached
    expect(harness.store.has("https://chat.test/assets/AuthScreen-cur.js")).toBe(true);
    expect(harness.store.has("https://chat.test/assets/ChatScreen-cur.js")).toBe(true);
    expect(harness.store.has("https://chat.test/assets/index-cur.js")).toBe(true);
    expect(harness.store.has("https://chat.test/assets/index-cur.css")).toBe(true);
    expect(harness.store.has("https://chat.test/startup.js")).toBe(true);
    // Shell switched to new HTML
    expect(harness.store.get("https://chat.test/index.html")).toContain("index-cur.js");
    expect(harness.store.get("https://chat.test/")).toContain("index-cur.js");
    // Current-build runtime-cached lazy chunk preserved
    expect(harness.store.has("https://chat.test/assets/MePanel-cur.js")).toBe(true);
    // Stale chunk from previous release evicted
    expect(harness.store.has("https://chat.test/assets/old-stale-111.js")).toBe(false);
    expect(harness.selfMock.skipWaiting).toHaveBeenCalledTimes(1);
  });

  it("preserves usable old cache intact when any new core asset fails to download", async () => {
    const harness = createSwHarness({
      initialStore: new Map([
        ["https://chat.test/", "old-html-v1"],
        ["https://chat.test/index.html", "old-html-v1"],
        ["https://chat.test/assets/index-old.js", "old-entry"],
        ["https://chat.test/assets/ChatScreen-old.js", "old-chat"],
      ]),
      fetchImpl: async (input: string) => {
        if (input === "/index.html") {
          const html =
            '<!doctype html><script type="module" src="/assets/index-new.js"></script>';
          return {
            ok: true,
            body: html,
            clone() {
              return { ok: true, body: html, clone: () => ({ ok: true, body: html }) };
            },
            text: async () => html,
          };
        }
        if (input === "/sw-precache.json") {
          return {
            ok: true,
            json: async () => ({
              precache: [
                "/assets/AuthScreen-new.js",
                "/assets/ChatScreen-new.js",
                "/assets/index-new.js",
              ],
              assets: [
                "/assets/AuthScreen-new.js",
                "/assets/ChatScreen-new.js",
                "/assets/index-new.js",
              ],
            }),
          };
        }
        if (input === "/assets/ChatScreen-new.js") {
          return { ok: false, status: 503 };
        }
        return { ok: true, status: 200, body: `asset:${input}` };
      },
    });

    await harness.triggerInstall();

    // Old shell and old core chunks must NOT be overwritten or deleted
    expect(harness.store.get("https://chat.test/")).toBe("old-html-v1");
    expect(harness.store.get("https://chat.test/index.html")).toBe("old-html-v1");
    expect(harness.store.get("https://chat.test/assets/index-old.js")).toBe("old-entry");
    expect(harness.store.get("https://chat.test/assets/ChatScreen-old.js")).toBe("old-chat");
    expect(harness.cache.delete).not.toHaveBeenCalled();
  });

  it("preserves usable old cache intact when /sw-precache.json is unavailable", async () => {
    const harness = createSwHarness({
      initialStore: new Map([
        ["https://chat.test/", "old-html-v1"],
        ["https://chat.test/index.html", "old-html-v1"],
        ["https://chat.test/assets/index-old.js", "old-entry"],
      ]),
      fetchImpl: async (input: string) => {
        if (input === "/index.html") {
          const html =
            '<!doctype html><script type="module" src="/assets/index-new.js"></script>';
          return {
            ok: true,
            body: html,
            clone() {
              return { ok: true, body: html, clone: () => ({ ok: true, body: html }) };
            },
            text: async () => html,
          };
        }
        if (input === "/sw-precache.json") {
          return { ok: false, status: 404 };
        }
        return { ok: true, status: 200, body: `asset:${input}` };
      },
    });

    await harness.triggerInstall();

    expect(harness.store.get("https://chat.test/index.html")).toBe("old-html-v1");
    expect(harness.store.get("https://chat.test/assets/index-old.js")).toBe("old-entry");
    expect(harness.cache.delete).not.toHaveBeenCalled();
  });
});
