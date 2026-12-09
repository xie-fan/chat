import { describe, expect, it, vi } from "vitest";
import swScript from "../public/sw.js?raw";

describe("Service Worker app-shell precache", () => {
  it("precaches core lazy route chunks from /sw-precache.json and evicts stale build assets", async () => {
    const store = new Map<string, string>([
      ["https://chat.test/assets/old-stale-111.js", "stale"],
      ["https://chat.test/assets/MePanel-cur.js", "current-lazy"],
    ]);

    const cache = {
      put: vi.fn(async (key: string, _res: unknown) => {
        store.set(`https://chat.test${key.startsWith("/") ? key : `/${key}`}`, "put");
      }),
      add: vi.fn(async (url: string) => {
        store.set(`https://chat.test${url}`, "added");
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

    const fetchMock = vi.fn(async (input: string) => {
      if (input === "/index.html") {
        const html =
          '<!doctype html><script type="module" src="/assets/index-cur.js"></script><link rel="stylesheet" href="/assets/index-cur.css">';
        return {
          ok: true,
          clone: () => ({}),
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
      return { ok: false };
    });

    const run = new Function("self", "caches", "fetch", "location", swScript);
    run(selfMock, cachesMock, fetchMock, { origin: "https://chat.test" });

    const install = listeners.get("install");
    expect(install).toBeTypeOf("function");

    let waitPromise: Promise<unknown> | undefined;
    install!({
      waitUntil: (p: Promise<unknown>) => {
        waitPromise = p;
      },
    });
    await waitPromise;

    // Core routes + entry assets + startup.js precached
    expect(store.has("https://chat.test/assets/AuthScreen-cur.js")).toBe(true);
    expect(store.has("https://chat.test/assets/ChatScreen-cur.js")).toBe(true);
    expect(store.has("https://chat.test/assets/index-cur.js")).toBe(true);
    expect(store.has("https://chat.test/assets/index-cur.css")).toBe(true);
    expect(store.has("https://chat.test/startup.js")).toBe(true);
    // Current-build runtime-cached lazy chunk preserved
    expect(store.has("https://chat.test/assets/MePanel-cur.js")).toBe(true);
    // Stale chunk from previous release evicted
    expect(store.has("https://chat.test/assets/old-stale-111.js")).toBe(false);
    expect(selfMock.skipWaiting).toHaveBeenCalledTimes(1);
  });
});
