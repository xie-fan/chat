import { describe, expect, it, vi } from "vitest";
import swScript from "../public/sw.js?raw";

function normalizeCacheKey(key: string | { url: string }): string {
  const raw = typeof key === "string" ? key : key.url;
  if (raw.startsWith("http://") || raw.startsWith("https://")) return raw;
  return `https://chat.test${raw.startsWith("/") ? raw : `/${raw}`}`;
}

function createSwHarness(options: {
  initialStore: Map<string, string>;
  fetchImpl: (input: string) => Promise<unknown>;
}) {
  const store = new Map(options.initialStore);

  const matchFromStore = async (key: string | { url: string }) => {
    const full = normalizeCacheKey(key);
    if (!store.has(full)) return undefined;
    const body = store.get(full)!;
    return { ok: true, body, text: async () => body };
  };

  const cache = {
    put: vi.fn(async (key: string | { url: string }, res: { body?: unknown; text?: () => Promise<string> }) => {
      const val =
        typeof res?.body === "string"
          ? res.body
          : typeof res?.text === "function"
            ? await res.text()
            : "put";
      store.set(normalizeCacheKey(key), val);
    }),
    match: vi.fn(matchFromStore),
    keys: vi.fn(async () => Array.from(store.keys()).map((url) => ({ url }))),
    delete: vi.fn(async (req: { url: string }) => store.delete(req.url)),
  };

  const cachesMock = {
    open: vi.fn(async () => cache),
    keys: vi.fn(async () => ["chat-shell-v1"]),
    delete: vi.fn(async () => true),
    match: vi.fn(matchFromStore),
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

  return {
    store,
    cache,
    selfMock,
    fetchMock,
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
      // Flush any remaining microtasks
      await Promise.resolve();
      await Promise.resolve();
      return res as { ok?: boolean; status?: number; body?: string };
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

    await expect(harness.triggerInstall()).rejects.toThrow("Precache fetch failed");

    // Failed install must NOT activate or overwrite/delete old shell and old core chunks
    expect(harness.selfMock.skipWaiting).not.toHaveBeenCalled();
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

    await expect(harness.triggerInstall()).rejects.toThrow("Precache manifest fetch failed");

    expect(harness.selfMock.skipWaiting).not.toHaveBeenCalled();
    expect(harness.store.get("https://chat.test/index.html")).toBe("old-html-v1");
    expect(harness.store.get("https://chat.test/assets/index-old.js")).toBe("old-entry");
    expect(harness.cache.delete).not.toHaveBeenCalled();
  });

  it("keeps offline shell atomic across failed precache, online navigation, and subsequent offline reopen", async () => {
    const oldHtml =
      '<!doctype html><script src="/startup.js"></script><script type="module" src="/assets/index-old.js"></script>';
    const newHtml =
      '<!doctype html><script src="/startup.js"></script><script type="module" src="/assets/index-new.js"></script>';
    let offline = false;

    const makeResponse = (body: string, contentType: string) => ({
      ok: true,
      status: 200,
      body,
      headers: { get: (k: string) => (k.toLowerCase() === "content-type" ? contentType : null) },
      clone() {
        return makeResponse(body, contentType);
      },
      text: async () => body,
    });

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
    expect(harness.store.get("https://chat.test/index.html")).toBe(oldHtml);
    expect(harness.store.get("https://chat.test/")).toBe(oldHtml);

    // 2. Subsequent online navigations & startup.js fetch succeed with v2 from network
    const onlineRoot = await harness.triggerFetch({ url: "https://chat.test/", mode: "navigate" });
    expect(onlineRoot.body).toBe(newHtml);
    const onlineRoute = await harness.triggerFetch({ url: "https://chat.test/chat/1", mode: "navigate" });
    expect(onlineRoute.body).toBe(newHtml);
    const onlineStartup = await harness.triggerFetch({ url: "https://chat.test/startup.js", mode: "no-cors" });
    expect(onlineStartup.body).toBe("startup-v2");

    // Precache-owned offline shell entries must NOT have been overwritten by runtime fetches
    expect(harness.store.get("https://chat.test/")).toBe(oldHtml);
    expect(harness.store.get("https://chat.test/index.html")).toBe(oldHtml);
    expect(harness.store.has("https://chat.test/chat/1")).toBe(false);
    expect(harness.store.get("https://chat.test/startup.js")).toBe("startup-v1");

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
      initialStore: new Map([["https://chat.test/index.html", "shell-v1"]]),
      fetchImpl: async (input) => {
        const pathname = new URL(input).pathname;
        if (pathname === "/assets/MePanel-v1.js") {
          return {
            ok: true,
            status: 200,
            body: "me-panel-js",
            headers: { get: () => "application/javascript" },
            clone: () => ({ ok: true, status: 200, body: "me-panel-js" }),
          };
        }
        return {
          ok: true,
          status: 200,
          body: "<!doctype html>fallback",
          headers: { get: () => "text/html; charset=utf-8" },
          clone: () => ({ ok: true, status: 200, body: "<!doctype html>fallback" }),
        };
      },
    });

    const jsRes = await harness.triggerFetch({ url: "https://chat.test/assets/MePanel-v1.js" });
    expect(jsRes.body).toBe("me-panel-js");
    expect(harness.store.get("https://chat.test/assets/MePanel-v1.js")).toBe("me-panel-js");

    const htmlFallback = await harness.triggerFetch({ url: "https://chat.test/assets/missing.js" });
    expect(htmlFallback.body).toBe("<!doctype html>fallback");
    expect(harness.store.has("https://chat.test/assets/missing.js")).toBe(false);
  });

  it("recovers offline shell after a first-time precache failure once network recovers", async () => {
    const v1Html =
      '<!doctype html><script src="/startup.js"></script><script type="module" src="/assets/index-v1.js"></script>';
    let failChatChunk = true;
    let offline = false;

    const makeResponse = (body: string, contentType: string) => ({
      ok: true,
      status: 200,
      body,
      headers: { get: (k: string) => (k.toLowerCase() === "content-type" ? contentType : null) },
      clone() {
        return makeResponse(body, contentType);
      },
      text: async () => body,
    });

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
    expect(harness.store.has("https://chat.test/index.html")).toBe(false);
    expect(harness.store.has("https://chat.test/")).toBe(false);

    // 2. Network recovers: browser retries install on next visit and commits complete offline shell
    failChatChunk = false;
    await harness.triggerInstall();
    expect(harness.selfMock.skipWaiting).toHaveBeenCalledTimes(1);
    expect(harness.store.get("https://chat.test/index.html")).toBe(v1Html);
    expect(harness.store.get("https://chat.test/")).toBe(v1Html);
    expect(harness.store.get("https://chat.test/startup.js")).toBe("startup-v1");
    expect(harness.store.get("https://chat.test/assets/ChatScreen-v1.js")).toBe("asset:/assets/ChatScreen-v1.js");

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

    const makeResponse = (body: string, contentType: string) => ({
      ok: true,
      status: 200,
      body,
      headers: { get: (k: string) => (k.toLowerCase() === "content-type" ? contentType : null) },
      clone() {
        return makeResponse(body, contentType);
      },
      text: async () => body,
    });

    // Active SW already has a complete v1 offline shell; no new install event fires because /sw.js bytes are unchanged
    const harness = createSwHarness({
      initialStore: new Map([
        ["https://chat.test/", v1Html],
        ["https://chat.test/index.html", v1Html],
        ["https://chat.test/startup.js", "startup-v1"],
        ["https://chat.test/sw-precache.json", v1Manifest],
        ["https://chat.test/assets/index-v1.js", "entry-v1"],
        ["https://chat.test/assets/AuthScreen-v1.js", "auth-v1"],
        ["https://chat.test/assets/ChatScreen-v1.js", "chat-v1"],
      ]),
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
    expect(harness.store.get("https://chat.test/index.html")).toBe(v1Html);
    expect(harness.store.get("https://chat.test/assets/ChatScreen-v1.js")).toBe("chat-v1");
    expect(harness.store.get("https://chat.test/sw-precache.json")).toBe(v1Manifest);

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
    expect(harness.store.get("https://chat.test/index.html")).toBe(v2Html);
    expect(harness.store.get("https://chat.test/")).toBe(v2Html);
    expect(harness.store.get("https://chat.test/startup.js")).toBe("startup-v2");
    expect(harness.store.get("https://chat.test/sw-precache.json")).toBe(v2Manifest);
    expect(harness.store.get("https://chat.test/assets/ChatScreen-v2.js")).toBe("v2:/assets/ChatScreen-v2.js");
    // Stale v1 assets evicted after v2 commit
    expect(harness.store.has("https://chat.test/assets/ChatScreen-v1.js")).toBe(false);
    expect(harness.store.has("https://chat.test/assets/index-v1.js")).toBe(false);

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
});
