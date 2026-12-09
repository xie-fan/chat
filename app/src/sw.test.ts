import { describe, expect, it, vi } from "vitest";
import swScript from "../public/sw.js?raw";
import { collectWebPrecacheManifest } from "../vite/swPrecacheManifestPlugin";

function normalizeCacheKey(key: string | { url: string }): string {
  const raw = typeof key === "string" ? key : key.url;
  if (raw.startsWith("http://") || raw.startsWith("https://")) return raw;
  return `https://chat.test${raw.startsWith("/") ? raw : `/${raw}`}`;
}

function createSwHarness(options: {
  initialStore?: Map<string, string>;
  initialCaches?: Record<string, Map<string, string>>;
  fetchImpl: (input: string) => Promise<unknown>;
  onPut?: (cacheName: string, normalizedUrl: string) => void | Promise<void>;
}) {
  const buckets = new Map<string, Map<string, string>>();
  if (options.initialCaches) {
    for (const [name, map] of Object.entries(options.initialCaches)) {
      buckets.set(name, new Map(map));
    }
  } else if (options.initialStore && options.initialStore.size > 0) {
    buckets.set("chat-shell-v1", new Map(options.initialStore));
  }

  const cacheHandles = new Map<string, ReturnType<typeof makeCacheHandle>>();

  function makeCacheHandle(name: string) {
    const getMap = () => {
      let map = buckets.get(name);
      if (!map) {
        map = new Map<string, string>();
        buckets.set(name, map);
      }
      return map;
    };

    const match = vi.fn(async (key: string | { url: string }) => {
      const map = buckets.get(name);
      if (!map) return undefined;
      const full = normalizeCacheKey(key);
      if (!map.has(full)) return undefined;
      const body = map.get(full)!;
      const makeCachedRes = () => ({
        ok: true,
        status: 200,
        body,
        text: async () => body,
        clone: () => makeCachedRes(),
      });
      return makeCachedRes();
    });

    const put = vi.fn(
      async (
        key: string | { url: string },
        res: { body?: unknown; text?: () => Promise<string> },
      ) => {
        const full = normalizeCacheKey(key);
        if (options.onPut) {
          await options.onPut(name, full);
        }
        const val =
          typeof res?.body === "string"
            ? res.body
            : typeof res?.text === "function"
              ? await res.text()
              : "put";
        getMap().set(full, val);
      },
    );

    const keys = vi.fn(async () => Array.from(getMap().keys()).map((url) => ({ url })));
    const del = vi.fn(async (req: { url: string } | string) => {
      const full = normalizeCacheKey(req);
      return getMap().delete(full);
    });

    return { put, match, keys, delete: del };
  }

  const cachesMock = {
    open: vi.fn(async (name: string) => {
      if (!buckets.has(name)) {
        buckets.set(name, new Map<string, string>());
      }
      let handle = cacheHandles.get(name);
      if (!handle) {
        handle = makeCacheHandle(name);
        cacheHandles.set(name, handle);
      }
      return handle;
    }),
    keys: vi.fn(async () => Array.from(buckets.keys())),
    delete: vi.fn(async (name: string) => {
      cacheHandles.delete(name);
      return buckets.delete(name);
    }),
    match: vi.fn(async (key: string | { url: string }) => {
      const full = normalizeCacheKey(key);
      for (const map of buckets.values()) {
        if (map.has(full)) {
          const body = map.get(full)!;
          return { ok: true, status: 200, body, text: async () => body };
        }
      }
      return undefined;
    }),
  };

  const listeners = new Map<string, (event: unknown) => void>();
  const selfMock = {
    addEventListener: (type: string, fn: (event: unknown) => void) => {
      listeners.set(type, fn);
    },
    skipWaiting: vi.fn(async () => {}),
    clients: { claim: vi.fn(async () => {}) },
  };

  const fetchMock = vi.fn((input: string | { url: string }) =>
    options.fetchImpl(typeof input === "string" ? input : input.url),
  );
  const run = new Function("self", "caches", "fetch", "location", swScript);
  run(selfMock, cachesMock, fetchMock, { origin: "https://chat.test" });

  function getActiveMarker(): { version: string; cacheName: string } | null {
    const meta = buckets.get("chat-shell-meta-v1");
    const raw = meta?.get("https://chat.test/__sw_active_version__");
    if (!raw) return null;
    try {
      return JSON.parse(raw) as { version: string; cacheName: string };
    } catch {
      return null;
    }
  }

  function getActiveStore(): Map<string, string> {
    const marker = getActiveMarker();
    if (marker) return buckets.get(marker.cacheName) ?? new Map();
    return buckets.get("chat-shell-v1") ?? new Map();
  }

  return {
    buckets,
    cachesMock,
    selfMock,
    fetchMock,
    getActiveMarker,
    getActiveStore,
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
    async triggerActivate() {
      const activate = listeners.get("activate");
      expect(activate).toBeTypeOf("function");
      let waitPromise: Promise<unknown> | undefined;
      activate!({
        waitUntil: (p: Promise<unknown>) => {
          waitPromise = p;
        },
      });
      await waitPromise;
    },
    async triggerFetch(request: { url: string; method?: string; mode?: string }) {
      const onFetch = listeners.get("fetch");
      expect(onFetch).toBeTypeOf("function");
      let responsePromise: Promise<unknown> | undefined;
      const waitPromises: Promise<unknown>[] = [];
      onFetch!({
        request: { method: "GET", mode: "cors", ...request },
        respondWith: (p: Promise<unknown>) => {
          responsePromise = p;
        },
        waitUntil: (p: Promise<unknown>) => {
          waitPromises.push(p);
        },
      });
      expect(responsePromise).toBeDefined();
      const res = await responsePromise;
      await Promise.all(waitPromises);
      await Promise.resolve();
      await Promise.resolve();
      return res as { ok?: boolean; status?: number; body?: string };
    },
  };
}

function makeResponse(body: string, contentType: string) {
  return {
    ok: true,
    status: 200,
    body,
    headers: { get: (k: string) => (k.toLowerCase() === "content-type" ? contentType : null) },
    clone() {
      return makeResponse(body, contentType);
    },
    text: async () => body,
  };
}

describe("Service Worker app-shell precache", () => {
  it("precaches core lazy route chunks from /sw-precache.json into a versioned cache and evicts legacy/stale caches once complete", async () => {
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
          return makeResponse(html, "text/html; charset=utf-8");
        }
        if (input === "/sw-precache.json") {
          return {
            ok: true,
            json: async () => ({
              version: "cur-digest-0001",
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
        return makeResponse(`asset:${input}`, "application/javascript");
      },
    });

    await harness.triggerInstall();

    const marker = harness.getActiveMarker();
    expect(marker).toEqual({
      version: "cur-digest-0001",
      cacheName: "chat-shell-release-cur-digest-0001",
    });

    const activeStore = harness.getActiveStore();
    // Core routes + entry assets + startup.js precached
    expect(activeStore.has("https://chat.test/assets/AuthScreen-cur.js")).toBe(true);
    expect(activeStore.has("https://chat.test/assets/ChatScreen-cur.js")).toBe(true);
    expect(activeStore.has("https://chat.test/assets/index-cur.js")).toBe(true);
    expect(activeStore.has("https://chat.test/assets/index-cur.css")).toBe(true);
    expect(activeStore.has("https://chat.test/startup.js")).toBe(true);
    // Shell switched to new HTML
    expect(activeStore.get("https://chat.test/index.html")).toContain("index-cur.js");
    expect(activeStore.get("https://chat.test/")).toContain("index-cur.js");
    // Current-build runtime-cached lazy chunk carried forward
    expect(activeStore.get("https://chat.test/assets/MePanel-cur.js")).toBe("current-lazy");
    // Legacy cache and stale chunk from previous release evicted
    expect(harness.buckets.has("chat-shell-v1")).toBe(false);
    expect(activeStore.has("https://chat.test/assets/old-stale-111.js")).toBe(false);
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
          return makeResponse(html, "text/html; charset=utf-8");
        }
        if (input === "/sw-precache.json") {
          return {
            ok: true,
            json: async () => ({
              version: "new-digest-0002",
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
        return makeResponse(`asset:${input}`, "application/javascript");
      },
    });

    await expect(harness.triggerInstall()).rejects.toThrow("Precache fetch failed");

    // Failed install must NOT activate or overwrite/delete old shell and old core chunks
    expect(harness.selfMock.skipWaiting).not.toHaveBeenCalled();
    expect(harness.getActiveMarker()).toBeNull();
    expect(harness.buckets.has("chat-shell-release-new-digest-0002")).toBe(false);
    expect(harness.getActiveStore().get("https://chat.test/")).toBe("old-html-v1");
    expect(harness.getActiveStore().get("https://chat.test/index.html")).toBe("old-html-v1");
    expect(harness.getActiveStore().get("https://chat.test/assets/index-old.js")).toBe("old-entry");
    expect(harness.getActiveStore().get("https://chat.test/assets/ChatScreen-old.js")).toBe("old-chat");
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
          return makeResponse(html, "text/html; charset=utf-8");
        }
        if (input === "/sw-precache.json") {
          return { ok: false, status: 404 };
        }
        return makeResponse(`asset:${input}`, "application/javascript");
      },
    });

    await expect(harness.triggerInstall()).rejects.toThrow("Precache manifest fetch failed");

    expect(harness.selfMock.skipWaiting).not.toHaveBeenCalled();
    expect(harness.getActiveStore().get("https://chat.test/index.html")).toBe("old-html-v1");
    expect(harness.getActiveStore().get("https://chat.test/assets/index-old.js")).toBe("old-entry");
  });

  it("keeps offline shell atomic across failed precache, online navigation, and subsequent offline reopen", async () => {
    const oldHtml =
      '<!doctype html><script src="/startup.js"></script><script type="module" src="/assets/index-old.js"></script>';
    const newHtml =
      '<!doctype html><script src="/startup.js"></script><script type="module" src="/assets/index-new.js"></script>';
    let offline = false;

    const harness = createSwHarness({
      initialStore: new Map([
        ["https://chat.test/", oldHtml],
        ["https://chat.test/index.html", oldHtml],
        ["https://chat.test/startup.js", "startup-v1"],
        ["https://chat.test/assets/index-old.js", "entry-v1"],
        ["https://chat.test/assets/ChatScreen-old.js", "chat-v1"],
      ]),
      fetchImpl: async (input) => {
        if (offline) {
          throw new TypeError("Failed to fetch");
        }
        const pathname = input.startsWith("http") ? new URL(input).pathname : input;
        if (pathname === "/" || pathname === "/index.html" || pathname === "/chat/1") {
          return makeResponse(newHtml, "text/html; charset=utf-8");
        }
        if (pathname === "/startup.js") {
          return makeResponse("startup-v2", "application/javascript");
        }
        if (pathname === "/sw-precache.json") {
          return {
            ok: true,
            status: 200,
            json: async () => ({
              version: "v2-digest-0002",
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
        if (pathname === "/assets/ChatScreen-new.js") {
          return { ok: false, status: 503 };
        }
        return makeResponse(`asset:${pathname}`, "application/javascript");
      },
    });

    // 1. New version precache fails midway (ChatScreen-new.js -> 503) and rejects install
    await expect(harness.triggerInstall()).rejects.toThrow("Precache fetch failed");
    expect(harness.selfMock.skipWaiting).not.toHaveBeenCalled();
    expect(harness.getActiveStore().get("https://chat.test/index.html")).toBe(oldHtml);
    expect(harness.getActiveStore().get("https://chat.test/")).toBe(oldHtml);

    // 2. Subsequent online navigations & startup.js fetch succeed with v2 from network
    const onlineRoot = await harness.triggerFetch({ url: "https://chat.test/", mode: "navigate" });
    expect(onlineRoot.body).toBe(newHtml);
    const onlineRoute = await harness.triggerFetch({ url: "https://chat.test/chat/1", mode: "navigate" });
    expect(onlineRoute.body).toBe(newHtml);
    const onlineStartup = await harness.triggerFetch({ url: "https://chat.test/startup.js", mode: "no-cors" });
    expect(onlineStartup.body).toBe("startup-v2");

    // Precache-owned offline shell entries must NOT have been overwritten by runtime fetches
    expect(harness.getActiveStore().get("https://chat.test/")).toBe(oldHtml);
    expect(harness.getActiveStore().get("https://chat.test/index.html")).toBe(oldHtml);
    expect(harness.getActiveStore().has("https://chat.test/chat/1")).toBe(false);
    expect(harness.getActiveStore().get("https://chat.test/startup.js")).toBe("startup-v1");

    // 3. Server goes offline: reopening the app still serves intact v1 HTML and all v1 assets
    offline = true;
    const offlineRoot = await harness.triggerFetch({ url: "https://chat.test/", mode: "navigate" });
    expect(offlineRoot.body).toBe(oldHtml);
    const offlineRoute = await harness.triggerFetch({ url: "https://chat.test/chat/1", mode: "navigate" });
    expect(offlineRoute.body).toBe(oldHtml);

    const offlineStartup = await harness.triggerFetch({ url: "https://chat.test/startup.js" });
    expect(offlineStartup.body).toBe("startup-v1");
    const offlineEntry = await harness.triggerFetch({ url: "https://chat.test/assets/index-old.js" });
    expect(offlineEntry.body).toBe("entry-v1");
    const offlineChat = await harness.triggerFetch({ url: "https://chat.test/assets/ChatScreen-old.js" });
    expect(offlineChat.body).toBe("chat-v1");
  });

  it("still caches runtime non-HTML lazy assets while skipping HTML fallbacks", async () => {
    const harness = createSwHarness({
      initialCaches: {
        "chat-shell-meta-v1": new Map([
          [
            "https://chat.test/__sw_active_version__",
            JSON.stringify({ version: "v1", cacheName: "chat-shell-release-v1" }),
          ],
        ]),
        "chat-shell-release-v1": new Map([["https://chat.test/index.html", "shell-v1"]]),
      },
      fetchImpl: async (input) => {
        const pathname = new URL(input).pathname;
        if (pathname === "/assets/MePanel-v1.js") {
          return makeResponse("me-panel-js", "application/javascript");
        }
        return makeResponse("<!doctype html>fallback", "text/html; charset=utf-8");
      },
    });

    const jsRes = await harness.triggerFetch({ url: "https://chat.test/assets/MePanel-v1.js" });
    expect(jsRes.body).toBe("me-panel-js");
    expect(harness.getActiveStore().get("https://chat.test/assets/MePanel-v1.js")).toBe("me-panel-js");

    const htmlFallback = await harness.triggerFetch({ url: "https://chat.test/assets/missing.js" });
    expect(htmlFallback.body).toBe("<!doctype html>fallback");
    expect(harness.getActiveStore().has("https://chat.test/assets/missing.js")).toBe(false);
  });

  it("recovers offline shell after a first-time precache failure once network recovers", async () => {
    const v1Html =
      '<!doctype html><script src="/startup.js"></script><script type="module" src="/assets/index-v1.js"></script>';
    let failChatChunk = true;
    let offline = false;

    const manifestJson = JSON.stringify({
      version: "digest-v1-000001",
      precache: ["/assets/AuthScreen-v1.js", "/assets/ChatScreen-v1.js", "/assets/index-v1.js"],
      assets: ["/assets/AuthScreen-v1.js", "/assets/ChatScreen-v1.js", "/assets/index-v1.js"],
    });

    const harness = createSwHarness({
      initialStore: new Map(),
      fetchImpl: async (input) => {
        if (offline) throw new TypeError("Failed to fetch");
        const pathname = input.startsWith("http") ? new URL(input).pathname : input;
        if (pathname === "/" || pathname === "/index.html" || pathname === "/chat/1") {
          return makeResponse(v1Html, "text/html; charset=utf-8");
        }
        if (pathname === "/sw-precache.json") {
          return makeResponse(manifestJson, "application/json");
        }
        if (pathname === "/startup.js") {
          return makeResponse("startup-v1", "application/javascript");
        }
        if (pathname === "/assets/ChatScreen-v1.js" && failChatChunk) {
          return { ok: false, status: 503 };
        }
        return makeResponse(`asset:${pathname}`, "application/javascript");
      },
    });

    // 1. First-time install fails on transient 503: must reject and NOT activate an empty SW
    await expect(harness.triggerInstall()).rejects.toThrow("Precache fetch failed");
    expect(harness.selfMock.skipWaiting).not.toHaveBeenCalled();
    expect(harness.getActiveMarker()).toBeNull();
    expect(harness.getActiveStore().has("https://chat.test/index.html")).toBe(false);
    expect(harness.getActiveStore().has("https://chat.test/")).toBe(false);

    // 2. Network recovers: browser retries install on next visit and commits complete offline shell
    failChatChunk = false;
    await harness.triggerInstall();
    expect(harness.selfMock.skipWaiting).toHaveBeenCalledTimes(1);
    expect(harness.getActiveMarker()).toEqual({
      version: "digest-v1-000001",
      cacheName: "chat-shell-release-digest-v1-000001",
    });
    expect(harness.getActiveStore().get("https://chat.test/index.html")).toBe(v1Html);
    expect(harness.getActiveStore().get("https://chat.test/")).toBe(v1Html);
    expect(harness.getActiveStore().get("https://chat.test/startup.js")).toBe("startup-v1");
    expect(harness.getActiveStore().get("https://chat.test/assets/ChatScreen-v1.js")).toBe(
      "asset:/assets/ChatScreen-v1.js",
    );

    // 3. Network goes offline: reopening the app works completely from cache
    offline = true;
    const offlineRoot = await harness.triggerFetch({ url: "https://chat.test/", mode: "navigate" });
    expect(offlineRoot.body).toBe(v1Html);
    const offlineRoute = await harness.triggerFetch({ url: "https://chat.test/chat/1", mode: "navigate" });
    expect(offlineRoute.body).toBe(v1Html);
    const offlineChat = await harness.triggerFetch({ url: "https://chat.test/assets/ChatScreen-v1.js" });
    expect(offlineChat.body).toBe("asset:/assets/ChatScreen-v1.js");
    const offlineAuth = await harness.triggerFetch({ url: "https://chat.test/assets/AuthScreen-v1.js" });
    expect(offlineAuth.body).toBe("asset:/assets/AuthScreen-v1.js");
  });

  it("updates offline shell on asset/manifest-only release without sw.js changes and retries after failure", async () => {
    const v1Html =
      '<!doctype html><script src="/startup.js"></script><script type="module" src="/assets/index-v1.js"></script>';
    const v2Html =
      '<!doctype html><script src="/startup.js"></script><script type="module" src="/assets/index-v2.js"></script>';
    const v1Manifest = JSON.stringify({
      version: "digest-v1-000001",
      precache: ["/assets/AuthScreen-v1.js", "/assets/ChatScreen-v1.js", "/assets/index-v1.js"],
      assets: ["/assets/AuthScreen-v1.js", "/assets/ChatScreen-v1.js", "/assets/index-v1.js"],
    });
    const v2Manifest = JSON.stringify({
      version: "digest-v2-000002",
      precache: ["/assets/AuthScreen-v2.js", "/assets/ChatScreen-v2.js", "/assets/index-v2.js"],
      assets: ["/assets/AuthScreen-v2.js", "/assets/ChatScreen-v2.js", "/assets/index-v2.js"],
    });

    let failV2Chat = true;
    let offline = false;

    // Active SW already has a complete v1 offline shell; no new install event fires because /sw.js bytes are unchanged
    const harness = createSwHarness({
      initialCaches: {
        "chat-shell-meta-v1": new Map([
          [
            "https://chat.test/__sw_active_version__",
            JSON.stringify({
              version: "digest-v1-000001",
              cacheName: "chat-shell-release-digest-v1-000001",
            }),
          ],
        ]),
        "chat-shell-release-digest-v1-000001": new Map([
          ["https://chat.test/", v1Html],
          ["https://chat.test/index.html", v1Html],
          ["https://chat.test/startup.js", "startup-v1"],
          ["https://chat.test/sw-precache.json", v1Manifest],
          ["https://chat.test/assets/index-v1.js", "entry-v1"],
          ["https://chat.test/assets/AuthScreen-v1.js", "auth-v1"],
          ["https://chat.test/assets/ChatScreen-v1.js", "chat-v1"],
        ]),
      },
      fetchImpl: async (input) => {
        if (offline) throw new TypeError("Failed to fetch");
        const pathname = input.startsWith("http") ? new URL(input).pathname : input;
        if (pathname === "/" || pathname === "/index.html" || pathname === "/chat/2") {
          return makeResponse(v2Html, "text/html; charset=utf-8");
        }
        if (pathname === "/sw-precache.json") {
          return makeResponse(v2Manifest, "application/json");
        }
        if (pathname === "/startup.js") {
          return makeResponse("startup-v2", "application/javascript");
        }
        if (pathname === "/assets/ChatScreen-v2.js" && failV2Chat) {
          return { ok: false, status: 503 };
        }
        return makeResponse(`v2:${pathname}`, "application/javascript");
      },
    });

    // 1. Online navigation sees v2 manifest, but ChatScreen-v2.js fails transiently:
    //    online user gets v2 HTML, while offline shell stays intact on v1
    const firstNav = await harness.triggerFetch({ url: "https://chat.test/", mode: "navigate" });
    expect(firstNav.body).toBe(v2Html);
    expect(harness.getActiveMarker()?.version).toBe("digest-v1-000001");
    expect(harness.getActiveStore().get("https://chat.test/index.html")).toBe(v1Html);
    expect(harness.getActiveStore().get("https://chat.test/assets/ChatScreen-v1.js")).toBe("chat-v1");
    expect(harness.getActiveStore().get("https://chat.test/sw-precache.json")).toBe(v1Manifest);

    // Going offline right now still opens intact v1
    offline = true;
    const offlineV1 = await harness.triggerFetch({ url: "https://chat.test/", mode: "navigate" });
    expect(offlineV1.body).toBe(v1Html);
    expect((await harness.triggerFetch({ url: "https://chat.test/assets/ChatScreen-v1.js" })).body).toBe("chat-v1");

    // 2. Network & v2 asset recover: next online navigation retries background sync and atomically switches to v2
    offline = false;
    failV2Chat = false;
    const secondNav = await harness.triggerFetch({ url: "https://chat.test/", mode: "navigate" });
    expect(secondNav.body).toBe(v2Html);
    expect(harness.getActiveMarker()).toEqual({
      version: "digest-v2-000002",
      cacheName: "chat-shell-release-digest-v2-000002",
    });
    expect(harness.getActiveStore().get("https://chat.test/index.html")).toBe(v2Html);
    expect(harness.getActiveStore().get("https://chat.test/")).toBe(v2Html);
    expect(harness.getActiveStore().get("https://chat.test/startup.js")).toBe("startup-v2");
    expect(harness.getActiveStore().get("https://chat.test/sw-precache.json")).toBe(v2Manifest);
    expect(harness.getActiveStore().get("https://chat.test/assets/ChatScreen-v2.js")).toBe(
      "v2:/assets/ChatScreen-v2.js",
    );
    // Old v1 cache evicted after v2 pointer commit
    expect(harness.buckets.has("chat-shell-release-digest-v1-000001")).toBe(false);

    // 3. Subsequent online navigation with same digest skips redundant /index.html & asset downloads
    harness.fetchMock.mockClear();
    await harness.triggerFetch({ url: "https://chat.test/chat/2", mode: "navigate" });
    const fetchedPaths = harness.fetchMock.mock.calls.map(([arg]) =>
      typeof arg === "string" ? arg : (arg as { url: string }).url,
    );
    expect(fetchedPaths).toContain("/sw-precache.json");
    expect(fetchedPaths).not.toContain("/index.html");
    expect(fetchedPaths).not.toContain("/assets/ChatScreen-v2.js");

    // 4. Going offline now opens the newly deployed v2 shell & v2 core assets
    offline = true;
    const offlineV2 = await harness.triggerFetch({ url: "https://chat.test/chat/2", mode: "navigate" });
    expect(offlineV2.body).toBe(v2Html);
    expect((await harness.triggerFetch({ url: "https://chat.test/startup.js" })).body).toBe("startup-v2");
    expect((await harness.triggerFetch({ url: "https://chat.test/assets/index-v2.js" })).body).toBe(
      "v2:/assets/index-v2.js",
    );
    expect((await harness.triggerFetch({ url: "https://chat.test/assets/ChatScreen-v2.js" })).body).toBe(
      "v2:/assets/ChatScreen-v2.js",
    );
  });

  it("prevents mixed versions when all resources fetch successfully but a cache.put write is rejected, and recovers on retry", async () => {
    const v1Html =
      '<!doctype html><script src="/startup.js"></script><script type="module" src="/assets/index-v1.js"></script>';
    const v2Html =
      '<!doctype html><script src="/startup.js"></script><script type="module" src="/assets/index-v2.js"></script>';
    const v1Manifest = JSON.stringify({
      version: "digest-v1-000001",
      precache: ["/assets/AuthScreen-v1.js", "/assets/ChatScreen-v1.js", "/assets/index-v1.js"],
      assets: ["/assets/AuthScreen-v1.js", "/assets/ChatScreen-v1.js", "/assets/index-v1.js"],
    });
    const v2Manifest = JSON.stringify({
      version: "digest-v2-000002",
      precache: ["/assets/AuthScreen-v2.js", "/assets/ChatScreen-v2.js", "/assets/index-v2.js"],
      assets: ["/assets/AuthScreen-v2.js", "/assets/ChatScreen-v2.js", "/assets/index-v2.js"],
    });

    let offline = false;
    let rejectPutTarget: { cacheName: string; url: string } | null = {
      cacheName: "chat-shell-release-digest-v2-000002",
      url: "https://chat.test/index.html",
    };

    const harness = createSwHarness({
      initialCaches: {
        "chat-shell-meta-v1": new Map([
          [
            "https://chat.test/__sw_active_version__",
            JSON.stringify({
              version: "digest-v1-000001",
              cacheName: "chat-shell-release-digest-v1-000001",
            }),
          ],
        ]),
        "chat-shell-release-digest-v1-000001": new Map([
          ["https://chat.test/", v1Html],
          ["https://chat.test/index.html", v1Html],
          ["https://chat.test/startup.js", "startup-v1"],
          ["https://chat.test/sw-precache.json", v1Manifest],
          ["https://chat.test/assets/index-v1.js", "entry-v1"],
          ["https://chat.test/assets/AuthScreen-v1.js", "auth-v1"],
          ["https://chat.test/assets/ChatScreen-v1.js", "chat-v1"],
        ]),
      },
      onPut: async (cacheName, normalizedUrl) => {
        if (
          rejectPutTarget &&
          cacheName === rejectPutTarget.cacheName &&
          normalizedUrl === rejectPutTarget.url
        ) {
          throw new Error(`QuotaExceededError writing ${normalizedUrl}`);
        }
      },
      fetchImpl: async (input) => {
        if (offline) throw new TypeError("Failed to fetch");
        const pathname = input.startsWith("http") ? new URL(input).pathname : input;
        if (pathname === "/" || pathname === "/index.html" || pathname === "/chat/3") {
          return makeResponse(v2Html, "text/html; charset=utf-8");
        }
        if (pathname === "/sw-precache.json") {
          return makeResponse(v2Manifest, "application/json");
        }
        if (pathname === "/startup.js") {
          return makeResponse("startup-v2", "application/javascript");
        }
        return makeResponse(`v2:${pathname}`, "application/javascript");
      },
    });

    // 1. All fetches return 200 OK, but writing /index.html to the staged v2 cache rejects
    //    (while sibling parallel writes like /sw-precache.json and /startup.js succeed).
    await expect(harness.triggerInstall()).rejects.toThrow("QuotaExceededError");
    expect(harness.selfMock.skipWaiting).not.toHaveBeenCalled();

    // Active pointer MUST remain on v1, staged v2 cache MUST be cleaned up, and v1 cache MUST be untouched
    expect(harness.getActiveMarker()).toEqual({
      version: "digest-v1-000001",
      cacheName: "chat-shell-release-digest-v1-000001",
    });
    expect(harness.buckets.has("chat-shell-release-digest-v2-000002")).toBe(false);
    expect(harness.getActiveStore().get("https://chat.test/index.html")).toBe(v1Html);
    expect(harness.getActiveStore().get("https://chat.test/sw-precache.json")).toBe(v1Manifest);
    expect(harness.getActiveStore().get("https://chat.test/startup.js")).toBe("startup-v1");

    // 2. Also verify failure when writing the active version pointer itself in META_CACHE
    rejectPutTarget = {
      cacheName: "chat-shell-meta-v1",
      url: "https://chat.test/__sw_active_version__",
    };
    await harness.triggerFetch({ url: "https://chat.test/", mode: "navigate" });
    expect(harness.getActiveMarker()).toEqual({
      version: "digest-v1-000001",
      cacheName: "chat-shell-release-digest-v1-000001",
    });
    expect(harness.buckets.has("chat-shell-release-digest-v2-000002")).toBe(false);

    // Going offline right now still opens a 100% consistent v1 release (no mixed version!)
    offline = true;
    expect((await harness.triggerFetch({ url: "https://chat.test/", mode: "navigate" })).body).toBe(v1Html);
    expect((await harness.triggerFetch({ url: "https://chat.test/startup.js" })).body).toBe("startup-v1");
    expect((await harness.triggerFetch({ url: "https://chat.test/assets/index-v1.js" })).body).toBe("entry-v1");

    // 3. Storage recovers: next online navigation retries cleanly and atomically flips to v2
    offline = false;
    rejectPutTarget = null;
    await harness.triggerFetch({ url: "https://chat.test/chat/3", mode: "navigate" });
    expect(harness.getActiveMarker()).toEqual({
      version: "digest-v2-000002",
      cacheName: "chat-shell-release-digest-v2-000002",
    });
    expect(harness.buckets.has("chat-shell-release-digest-v1-000001")).toBe(false);

    // Offline reopen now serves 100% consistent v2
    offline = true;
    expect((await harness.triggerFetch({ url: "https://chat.test/chat/3", mode: "navigate" })).body).toBe(v2Html);
    expect((await harness.triggerFetch({ url: "https://chat.test/startup.js" })).body).toBe("startup-v2");
    expect((await harness.triggerFetch({ url: "https://chat.test/assets/index-v2.js" })).body).toBe(
      "v2:/assets/index-v2.js",
    );
  });

  it("preserves unrelated same-origin caches during version switch and activate cleanup", async () => {
    let releaseVersion = "digest-v1-000001";
    const makeHtml = (v: string) =>
      `<!doctype html><script src="/startup.js"></script><script type="module" src="/assets/index-${v}.js"></script>`;
    const makeManifest = (v: string) =>
      JSON.stringify({
        version: v,
        precache: [`/assets/AuthScreen-${v}.js`, `/assets/ChatScreen-${v}.js`, `/assets/index-${v}.js`],
        assets: [`/assets/AuthScreen-${v}.js`, `/assets/ChatScreen-${v}.js`, `/assets/index-${v}.js`],
      });

    const harness = createSwHarness({
      initialCaches: {
        // Legacy & stale caches owned by this app (should be cleaned up)
        "chat-shell-v1": new Map([["https://chat.test/index.html", "legacy-html"]]),
        "chat-shell-release-stale-0000": new Map([["https://chat.test/index.html", "stale-html"]]),
        // Unrelated caches from other apps on the same origin (MUST be preserved)
        "other-app-cache-v1": new Map([["https://chat.test/other/index.html", "other-app-html"]]),
        "workbox-precache-v2": new Map([["https://chat.test/docs/app.js", "docs-js"]]),
        "chat-shell-other": new Map([["https://chat.test/sidecar/index.html", "sidecar-html"]]),
      },
      fetchImpl: async (input) => {
        const pathname = input.startsWith("http") ? new URL(input).pathname : input;
        if (pathname === "/" || pathname === "/index.html") {
          return makeResponse(makeHtml(releaseVersion), "text/html; charset=utf-8");
        }
        if (pathname === "/sw-precache.json") {
          return makeResponse(makeManifest(releaseVersion), "application/json");
        }
        if (pathname === "/startup.js") {
          return makeResponse(`startup-${releaseVersion}`, "application/javascript");
        }
        return makeResponse(`asset:${pathname}`, "application/javascript");
      },
    });

    // 1. Install switches to v1: owned legacy/stale caches are evicted, unrelated caches remain untouched
    await harness.triggerInstall();
    expect(harness.buckets.has("chat-shell-release-digest-v1-000001")).toBe(true);
    expect(harness.buckets.has("chat-shell-meta-v1")).toBe(true);
    expect(harness.buckets.has("chat-shell-v1")).toBe(false);
    expect(harness.buckets.has("chat-shell-release-stale-0000")).toBe(false);
    expect(harness.buckets.get("other-app-cache-v1")?.get("https://chat.test/other/index.html")).toBe(
      "other-app-html",
    );
    expect(harness.buckets.get("workbox-precache-v2")?.get("https://chat.test/docs/app.js")).toBe("docs-js");
    expect(harness.buckets.get("chat-shell-other")?.get("https://chat.test/sidecar/index.html")).toBe(
      "sidecar-html",
    );

    // 2. Activate cleanup: evicts orphaned owned release/legacy caches, preserves unrelated caches
    harness.buckets.set("chat-shell-release-orphan-9999", new Map([["https://chat.test/index.html", "orphan"]]));
    harness.buckets.set("chat-shell-v1", new Map([["https://chat.test/index.html", "legacy-again"]]));
    await harness.triggerActivate();
    expect(harness.buckets.has("chat-shell-release-digest-v1-000001")).toBe(true);
    expect(harness.buckets.has("chat-shell-meta-v1")).toBe(true);
    expect(harness.buckets.has("chat-shell-release-orphan-9999")).toBe(false);
    expect(harness.buckets.has("chat-shell-v1")).toBe(false);
    expect(harness.buckets.get("other-app-cache-v1")?.get("https://chat.test/other/index.html")).toBe(
      "other-app-html",
    );
    expect(harness.buckets.get("workbox-precache-v2")?.get("https://chat.test/docs/app.js")).toBe("docs-js");
    expect(harness.buckets.get("chat-shell-other")?.get("https://chat.test/sidecar/index.html")).toBe(
      "sidecar-html",
    );

    // 3. Background version switch (v1 -> v2 via online navigation) also preserves unrelated caches
    releaseVersion = "digest-v2-000002";
    await harness.triggerFetch({ url: "https://chat.test/", mode: "navigate" });
    expect(harness.buckets.has("chat-shell-release-digest-v2-000002")).toBe(true);
    expect(harness.buckets.has("chat-shell-release-digest-v1-000001")).toBe(false);
    expect(harness.buckets.get("other-app-cache-v1")?.get("https://chat.test/other/index.html")).toBe(
      "other-app-html",
    );
    expect(harness.buckets.get("workbox-precache-v2")?.get("https://chat.test/docs/app.js")).toBe("docs-js");
    expect(harness.buckets.get("chat-shell-other")?.get("https://chat.test/sidecar/index.html")).toBe(
      "sidecar-html",
    );
  });
});

describe("swPrecacheManifestPlugin (unified #56 + #61 manifest)", () => {
  it("selects all web-usable lazy JS/CSS chunks, excludes desktop-only ACP/Tauri chunks, and hashes index.html Critical CSS into version", () => {
    const baseBundle = {
      "index.html": {
        type: "asset" as const,
        fileName: "index.html",
        source: "<!doctype html><style>:root{--bg:#fff}</style><script src='/assets/index-aaa.js'></script>",
      },
      "assets/index-aaa.js": {
        type: "chunk" as const,
        fileName: "assets/index-aaa.js",
        isEntry: true,
        imports: ["assets/react-vendor-000.js"],
        viteMetadata: { importedCss: new Set(["assets/index-aaa.css"]) },
      },
      "assets/react-vendor-000.js": {
        type: "chunk" as const,
        fileName: "assets/react-vendor-000.js",
        isEntry: false,
      },
      "assets/index-aaa.css": {
        type: "asset" as const,
        fileName: "assets/index-aaa.css",
      },
      "assets/ContactsPanel-bbb.js": {
        type: "chunk" as const,
        fileName: "assets/ContactsPanel-bbb.js",
        isEntry: false,
        facadeModuleId: "/app/src/ui/ContactsPanel.tsx",
        viteMetadata: { importedCss: new Set(["assets/ContactsPanel-bbb.css"]) },
      },
      "assets/ContactsPanel-bbb.css": {
        type: "asset" as const,
        fileName: "assets/ContactsPanel-bbb.css",
      },
      "assets/AcpTurnView-ggg.js": {
        type: "chunk" as const,
        fileName: "assets/AcpTurnView-ggg.js",
        isEntry: false,
        facadeModuleId: "/app/src/ui/acp/AcpTurnView.tsx",
        viteMetadata: { importedCss: new Set(["assets/AcpTurnView-ggg.css"]) },
      },
      "assets/AcpTurnView-ggg.css": {
        type: "asset" as const,
        fileName: "assets/AcpTurnView-ggg.css",
      },
      "assets/AcpWorkspaceView-fff.js": {
        type: "chunk" as const,
        fileName: "assets/AcpWorkspaceView-fff.js",
        isEntry: false,
        facadeModuleId: "/app/src/ui/acp/AcpWorkspaceView.tsx",
        viteMetadata: { importedCss: new Set(["assets/AcpWorkspaceView-fff.css"]) },
      },
      "assets/AcpWorkspaceView-fff.css": {
        type: "asset" as const,
        fileName: "assets/AcpWorkspaceView-fff.css",
      },
      "assets/core-hhh.js": {
        type: "chunk" as const,
        fileName: "assets/core-hhh.js",
        isEntry: false,
        moduleIds: ["/app/node_modules/@tauri-apps/api/core.js"],
      },
    };

    const manifest1 = collectWebPrecacheManifest(baseBundle);
    expect(manifest1.version).toMatch(/^[a-f0-9]{16}$/);
    expect(manifest1.precache).toEqual([
      "/assets/AcpTurnView-ggg.css",
      "/assets/AcpTurnView-ggg.js",
      "/assets/ContactsPanel-bbb.css",
      "/assets/ContactsPanel-bbb.js",
      "/assets/index-aaa.css",
      "/assets/index-aaa.js",
      "/assets/react-vendor-000.js",
    ]);
    expect(manifest1.precache.some((a) => /AcpWorkspaceView|core-hhh/.test(a))).toBe(false);
    expect(manifest1.assets).toContain("/assets/AcpWorkspaceView-fff.js");

    // Changing inlined Critical CSS in index.html must produce a different version digest
    const manifest2 = collectWebPrecacheManifest({
      ...baseBundle,
      "index.html": {
        ...baseBundle["index.html"],
        source: "<!doctype html><style>:root{--bg:#000}</style><script src='/assets/index-aaa.js'></script>",
      },
    });
    expect(manifest2.version).toMatch(/^[a-f0-9]{16}$/);
    expect(manifest2.version).not.toBe(manifest1.version);
  });
});
