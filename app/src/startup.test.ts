// @vitest-environment happy-dom
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { gzipSync } from "node:zlib";
import { expect, it, vi } from "vitest";
import html from "../index.html?raw";
import startupScript from "../public/startup.js?raw";
import swScript from "../public/sw.js?raw";
import config from "../src-tauri/tauri.conf.json";
import macConfig from "../src-tauri/tauri.macos.conf.json";
import { collectWebPrecacheManifest } from "../vite/swPrecacheManifestPlugin";
import {
  DEFAULT_ASYNC_STYLE_TIMEOUT_MS,
  mountWithAsyncStyles,
  waitForAsyncStyles,
} from "./asyncStyles";

const criticalCss = readFileSync(resolve(process.cwd(), "src/styles/critical.css"), "utf8");

it("reveals the desktop window from the loading HTML without the React entry point", () => {
  const page = new DOMParser().parseFromString(html, "text/html");
  const placeholder = page.querySelector("#startup");
  const reveal = placeholder?.parentElement?.nextElementSibling;
  expect(placeholder?.textContent).toBe("正在启动 Chat…");
  expect(reveal?.tagName).toBe("SCRIPT");
  // 外链脚本满足 server WEB_CSP 与 Tauri CSP 的 script-src 'self'，避免内联脚本被拦截
  expect(reveal?.getAttribute("src")).toBe("/startup.js");
  expect(reveal?.textContent?.trim()).toBe("");
  expect(reveal?.nextElementSibling?.getAttribute("type")).toBe("module");

  const run = new Function("window", "navigator", startupScript);
  const invoke = vi.fn().mockResolvedValue(undefined);
  const native = { __TAURI_INTERNALS__: { invoke } };
  run({}, { userAgent: "Linux" });
  run(native, { userAgent: "Android" });
  expect(invoke).not.toHaveBeenCalled();
  for (const userAgent of ["Windows NT", "Linux", "Mac OS X"]) {
    run(native, { userAgent });
  }
  expect(invoke.mock.calls).toEqual(Array.from({ length: 3 }, () => ["show_startup_window"]));
});

it("uses the macOS window background before the loading HTML paints", () => {
  expect(config.app.macOSPrivateApi).toBe(true);
  expect(macConfig.app.windows[0]).toMatchObject({
    visible: false,
    backgroundColor: "#f8fafc",
  });
});

it("keeps inline critical CSS well under the 14 KB gzipped budget and covers theme, auth, startup, and shell primitives", () => {
  expect(gzipSync(criticalCss).byteLength).toBeLessThan(14 * 1024);
  expect(criticalCss).toContain(":root");
  expect(criticalCss).toContain(':root[data-theme="dark"]');
  expect(criticalCss).toContain("#startup");
  expect(criticalCss).toContain(".startup-box");
  expect(criticalCss).toContain(".boot");
  expect(criticalCss).toContain('[data-critical="shell"]');
  expect(criticalCss).toContain(".auth-showcase");
  expect(criticalCss).toContain(".auth-submit");
});

it("activates non-blocking async stylesheets via startup.js without inline event handlers", () => {
  const readyStateSpy = vi.spyOn(document, "readyState", "get").mockReturnValue("interactive");
  const link = document.createElement("link");
  link.rel = "stylesheet";
  link.href = "/assets/index-test.css";
  link.media = "print";
  link.setAttribute("data-async-css", "");
  document.head.appendChild(link);
  try {
    const run = new Function("window", "navigator", "document", startupScript);
    run({}, { userAgent: "Linux" }, document);
    expect(link.media).toBe("print");
    link.dispatchEvent(new Event("load"));
    expect(link.media).toBe("all");
  } finally {
    readyStateSpy.mockRestore();
    link.remove();
  }
});

it("waits for slow async entry stylesheets past 5s without resolving early, then activates media=all on load", async () => {
  vi.useFakeTimers();
  const readyStateSpy = vi.spyOn(document, "readyState", "get").mockReturnValue("interactive");
  try {
    // No pending async links -> resolves ok immediately
    await expect(waitForAsyncStyles(document)).resolves.toEqual({ ok: true });

    const link = document.createElement("link");
    link.rel = "stylesheet";
    link.href = "/assets/index-delayed.css";
    link.media = "print";
    link.setAttribute("data-async-css", "");
    document.head.appendChild(link);

    try {
      let resolved = false;
      const p = waitForAsyncStyles(document, DEFAULT_ASYNC_STYLE_TIMEOUT_MS).then((res) => {
        resolved = true;
        return res;
      });
      await vi.advanceTimersByTimeAsync(7_200);
      expect(resolved).toBe(false);
      expect(link.media).toBe("print");

      link.dispatchEvent(new Event("load"));
      await expect(p).resolves.toEqual({ ok: true });
      expect(resolved).toBe(true);
      expect(link.media).toBe("all");
    } finally {
      link.remove();
    }
  } finally {
    readyStateSpy.mockRestore();
    vi.useRealTimers();
  }
});

it("provides a bounded retryable failure state when entry CSS fails BEFORE startup.js executes", async () => {
  vi.useFakeTimers();
  const readyStateSpy = vi.spyOn(document, "readyState", "get").mockReturnValue("interactive");
  const root = document.createElement("div");
  root.id = "root";
  const startup = document.createElement("div");
  startup.id = "startup";
  startup.setAttribute("role", "status");
  startup.textContent = "正在启动 Chat…";
  root.appendChild(startup);
  document.body.appendChild(root);

  const link = document.createElement("link");
  link.rel = "stylesheet";
  link.href = "/assets/index-prefail.css";
  link.media = "print";
  link.setAttribute("data-async-css", "");
  document.head.appendChild(link);

  try {
    // 1. CSS fails BEFORE startup.js attaches any listeners (link.sheet stays null, no future error event)
    link.dispatchEvent(new Event("error"));

    // 2. startup.js executes afterward
    const run = new Function("window", "navigator", "document", startupScript);
    run({}, { userAgent: "Linux" }, document);
    expect(link.hasAttribute("data-async-css-error")).toBe(false);
    expect(link.media).toBe("print");

    // 3. React bootstrap awaits async styles with bounded timeout
    const mount = vi.fn();
    const onReload = vi.fn();
    const bootPromise = mountWithAsyncStyles(mount, {
      doc: document,
      timeoutMs: DEFAULT_ASYNC_STYLE_TIMEOUT_MS,
      onReload,
    });

    // Still waiting at 7s (does not mount unstyled)
    await vi.advanceTimersByTimeAsync(7_000);
    expect(mount).not.toHaveBeenCalled();
    expect(document.querySelector('[data-testid="startup-css-error"]')).toBeNull();

    // Bounded timeout reached -> transitions to retryable failure UI instead of hanging forever
    await vi.advanceTimersByTimeAsync(DEFAULT_ASYNC_STYLE_TIMEOUT_MS);
    await bootPromise;

    expect(mount).not.toHaveBeenCalled();
    const errBox = document.querySelector('[data-testid="startup-css-error"]');
    expect(errBox?.textContent).toContain("启动样式加载超时");
    const reloadBtn = document.querySelector<HTMLButtonElement>('[data-testid="startup-reload"]');
    const retryBtn = document.querySelector<HTMLButtonElement>('[data-testid="startup-retry"]');
    expect(reloadBtn).toBeTruthy();
    expect(retryBtn).toBeTruthy();

    reloadBtn!.click();
    expect(onReload).toHaveBeenCalledTimes(1);

    // 4. Click Retry -> replaces failed <link> with a fresh <link> and restores loading state
    retryBtn!.click();
    expect(link.isConnected).toBe(false);
    expect(startup.textContent).toBe("正在启动 Chat…");

    const freshLink = document.head.querySelector<HTMLLinkElement>(
      'link[rel="stylesheet"][data-async-css]',
    );
    expect(freshLink).toBeTruthy();
    expect(freshLink).not.toBe(link);
    expect(freshLink!.getAttribute("href")).toBe("/assets/index-prefail.css");

    // 5. Fresh stylesheet loads -> activates media="all" and mounts React
    freshLink!.dispatchEvent(new Event("load"));
    await vi.advanceTimersByTimeAsync(0);
    expect(freshLink!.media).toBe("all");
    expect(mount).toHaveBeenCalledTimes(1);
    freshLink?.remove();
  } finally {
    readyStateSpy.mockRestore();
    link.remove();
    root.remove();
    vi.useRealTimers();
  }
});

it("immediately enters retryable failure state when resource timing reports HTTP >= 400 before startup.js", async () => {
  const root = document.createElement("div");
  root.id = "root";
  const startup = document.createElement("div");
  startup.id = "startup";
  startup.textContent = "正在启动 Chat…";
  root.appendChild(startup);
  document.body.appendChild(root);

  const link = document.createElement("link");
  link.rel = "stylesheet";
  link.href = "/assets/index-404.css";
  link.media = "print";
  link.setAttribute("data-async-css", "");
  document.head.appendChild(link);

  try {
    const fakePerf = {
      getEntriesByName: (name: string) =>
        name === link.href ? [{ responseStatus: 404 }] : [],
    } as unknown as Performance;

    const mount = vi.fn();
    await mountWithAsyncStyles(mount, {
      doc: document,
      timeoutMs: 60_000,
      perf: fakePerf,
    });

    expect(mount).not.toHaveBeenCalled();
    expect(link.getAttribute("data-async-css-error")).toBe("1");
    expect(document.querySelector('[data-testid="startup-css-error"]')?.textContent).toContain(
      "启动样式加载失败",
    );
  } finally {
    link.remove();
    root.remove();
  }
});

it("detects pre-listener CSS failure immediately on document.readyState === complete, window load, or completed resource timing without responseStatus", async () => {
  const root = document.createElement("div");
  root.id = "root";
  const startup = document.createElement("div");
  startup.id = "startup";
  startup.textContent = "正在启动 Chat…";
  root.appendChild(startup);
  document.body.appendChild(root);

  // Case 1: completed resource timing entry without responseStatus (e.g. WebKit / network error)
  const link1 = document.createElement("link");
  link1.rel = "stylesheet";
  link1.href = "/assets/index-neterr.css";
  link1.media = "print";
  link1.setAttribute("data-async-css", "");
  document.head.appendChild(link1);

  const interactiveSpy1 = vi.spyOn(document, "readyState", "get").mockReturnValue("interactive");
  try {
    const fakePerf = {
      getEntriesByName: (name: string, type?: string) =>
        name === link1.href && type === "resource" ? [{ responseEnd: 42 }] : [],
    } as unknown as Performance;
    const res1 = await waitForAsyncStyles(document, 60_000, fakePerf);
    expect(res1.ok).toBe(false);
    if (!res1.ok) {
      expect(res1.reason).toBe("error");
      expect(res1.failedLinks).toContain(link1);
    }
  } finally {
    interactiveSpy1.mockRestore();
    link1.remove();
  }

  // Case 2: document.readyState is already "complete" and !link.sheet -> settles immediately
  const link2 = document.createElement("link");
  link2.rel = "stylesheet";
  link2.href = "/assets/index-complete-fail.css";
  link2.media = "print";
  link2.setAttribute("data-async-css", "");
  document.head.appendChild(link2);

  const readyStateSpy = vi.spyOn(document, "readyState", "get").mockReturnValue("complete");
  try {
    const mount = vi.fn();
    await mountWithAsyncStyles(mount, { doc: document, timeoutMs: 60_000 });
    expect(mount).not.toHaveBeenCalled();
    expect(link2.getAttribute("data-async-css-error")).toBe("1");
    expect(document.querySelector('[data-testid="startup-css-error"]')?.textContent).toContain(
      "启动样式加载失败",
    );

    // Clicking Retry while readyState is still "complete" must NOT immediately fail the fresh reloading link
    const retryBtn = document.querySelector<HTMLButtonElement>('[data-testid="startup-retry"]');
    retryBtn!.click();
    const freshLink = document.head.querySelector<HTMLLinkElement>(
      'link[rel="stylesheet"][data-async-css]',
    );
    expect(freshLink).toBeTruthy();
    expect(freshLink).not.toBe(link2);
    expect(freshLink!.hasAttribute("data-async-css-error")).toBe(false);
    freshLink!.dispatchEvent(new Event("load"));
    await Promise.resolve();
    await Promise.resolve();
    expect(mount).toHaveBeenCalledTimes(1);
    freshLink?.remove();
  } finally {
    readyStateSpy.mockRestore();
    link2.remove();
  }

  // Case 3: window "load" fires while link still has !link.sheet -> settles immediately without waiting for timeout
  const link3 = document.createElement("link");
  link3.rel = "stylesheet";
  link3.href = "/assets/index-winload-fail.css";
  link3.media = "print";
  link3.setAttribute("data-async-css", "");
  document.head.appendChild(link3);

  const interactiveSpy3 = vi.spyOn(document, "readyState", "get").mockReturnValue("interactive");
  try {
    const waitPromise = waitForAsyncStyles(document, 60_000);
    window.dispatchEvent(new Event("load"));
    const res3 = await waitPromise;
    expect(res3.ok).toBe(false);
    if (!res3.ok) {
      expect(res3.reason).toBe("error");
      expect(res3.failedLinks).toContain(link3);
    }
  } finally {
    interactiveSpy3.mockRestore();
    link3.remove();
    root.remove();
  }
});

it("auto-mounts if a very slow stylesheet finishes loading after the bounded timeout UI is shown", async () => {
  vi.useFakeTimers();
  const readyStateSpy = vi.spyOn(document, "readyState", "get").mockReturnValue("interactive");
  const root = document.createElement("div");
  root.id = "root";
  const startup = document.createElement("div");
  startup.id = "startup";
  startup.textContent = "正在启动 Chat…";
  root.appendChild(startup);
  document.body.appendChild(root);

  const link = document.createElement("link");
  link.rel = "stylesheet";
  link.href = "/assets/index-very-slow.css";
  link.media = "print";
  link.setAttribute("data-async-css", "");
  document.head.appendChild(link);

  try {
    const mount = vi.fn();
    const bootPromise = mountWithAsyncStyles(mount, {
      doc: document,
      timeoutMs: 5_000,
    });

    await vi.advanceTimersByTimeAsync(5_000);
    await bootPromise;
    expect(mount).not.toHaveBeenCalled();
    expect(document.querySelector('[data-testid="startup-css-error"]')).toBeTruthy();

    // Very slow stylesheet eventually arrives -> auto-activates and mounts
    link.dispatchEvent(new Event("load"));
    expect(link.media).toBe("all");
    expect(mount).toHaveBeenCalledTimes(1);
  } finally {
    readyStateSpy.mockRestore();
    link.remove();
    root.remove();
    vi.useRealTimers();
  }
});

it("collects /sw-precache.json manifest with web-usable lazy chunks while excluding desktop-only ACP and Tauri chunks", () => {
  const manifest = collectWebPrecacheManifest({
    "assets/index-aaa.js": {
      type: "chunk",
      fileName: "assets/index-aaa.js",
      isEntry: true,
      imports: ["assets/react-vendor-000.js"],
      viteMetadata: { importedCss: new Set(["assets/index-aaa.css"]) },
    },
    "assets/react-vendor-000.js": {
      type: "chunk",
      fileName: "assets/react-vendor-000.js",
      isEntry: false,
    },
    "assets/index-aaa.css": {
      type: "asset",
      fileName: "assets/index-aaa.css",
    },
    "assets/ContactsPanel-bbb.js": {
      type: "chunk",
      fileName: "assets/ContactsPanel-bbb.js",
      isEntry: false,
      facadeModuleId: "/app/src/ui/ContactsPanel.tsx",
      viteMetadata: { importedCss: new Set(["assets/ContactsPanel-bbb.css"]) },
    },
    "assets/ContactsPanel-bbb.css": {
      type: "asset",
      fileName: "assets/ContactsPanel-bbb.css",
    },
    "assets/MePanel-ccc.js": {
      type: "chunk",
      fileName: "assets/MePanel-ccc.js",
      isEntry: false,
      facadeModuleId: "/app/src/ui/me/MePanel.tsx",
      viteMetadata: { importedCss: new Set(["assets/MePanel-ccc.css", "assets/SettingsShell-ddd.css"]) },
    },
    "assets/MePanel-ccc.css": {
      type: "asset",
      fileName: "assets/MePanel-ccc.css",
    },
    "assets/SettingsShell-ddd.css": {
      type: "asset",
      fileName: "assets/SettingsShell-ddd.css",
    },
    "assets/FilePreview-eee.js": {
      type: "chunk",
      fileName: "assets/FilePreview-eee.js",
      isEntry: false,
      facadeModuleId: "/app/src/ui/FilePreview.tsx",
      viteMetadata: { importedCss: new Set(["assets/FilePreview-eee.css"]) },
    },
    "assets/FilePreview-eee.css": {
      type: "asset",
      fileName: "assets/FilePreview-eee.css",
    },
    "assets/AcpWorkspaceView-fff.js": {
      type: "chunk",
      fileName: "assets/AcpWorkspaceView-fff.js",
      isEntry: false,
      facadeModuleId: "/app/src/ui/acp/AcpWorkspaceView.tsx",
    },
    "assets/AcpTurnView-ggg.js": {
      type: "chunk",
      fileName: "assets/AcpTurnView-ggg.js",
      isEntry: false,
      facadeModuleId: "/app/src/ui/acp/AcpTurnView.tsx",
      viteMetadata: { importedCss: new Set(["assets/AcpTurnView-ggg.css"]) },
    },
    "assets/AcpTurnView-ggg.css": {
      type: "asset",
      fileName: "assets/AcpTurnView-ggg.css",
    },
    "assets/core-hhh.js": {
      type: "chunk",
      fileName: "assets/core-hhh.js",
      isEntry: false,
      moduleIds: ["/app/node_modules/@tauri-apps/api/core.js"],
    },
  });

  expect(manifest.version).toMatch(/^[0-9a-f]{16}$/);
  expect(manifest.precache).toEqual([
    "/assets/AcpTurnView-ggg.css",
    "/assets/AcpTurnView-ggg.js",
    "/assets/ContactsPanel-bbb.css",
    "/assets/ContactsPanel-bbb.js",
    "/assets/FilePreview-eee.css",
    "/assets/FilePreview-eee.js",
    "/assets/MePanel-ccc.css",
    "/assets/MePanel-ccc.js",
    "/assets/SettingsShell-ddd.css",
    "/assets/index-aaa.css",
    "/assets/index-aaa.js",
    "/assets/react-vendor-000.js",
  ]);
  expect(manifest.precache.some((a) => /AcpWorkspaceView|core-hhh/.test(a))).toBe(false);
  expect(manifest.assets).toContain("/assets/AcpWorkspaceView-fff.js");
  expect(manifest.assets).toContain("/assets/ContactsPanel-bbb.css");

  // Changing inlined Critical CSS in index.html or startup.js changes the version digest
  const withCriticalV1 = collectWebPrecacheManifest(
    {
      "assets/index-aaa.js": { type: "chunk", fileName: "assets/index-aaa.js", isEntry: true },
      "index.html": { type: "asset", fileName: "index.html", source: "<style>:root{--bg:#fff}</style>" },
    },
    { extraInputs: ["startup-v1"] },
  );
  const withCriticalV2 = collectWebPrecacheManifest(
    {
      "assets/index-aaa.js": { type: "chunk", fileName: "assets/index-aaa.js", isEntry: true },
      "index.html": { type: "asset", fileName: "index.html", source: "<style>:root{--bg:#f8fafc}</style>" },
    },
    { extraInputs: ["startup-v1"] },
  );
  const withStartupV2 = collectWebPrecacheManifest(
    {
      "assets/index-aaa.js": { type: "chunk", fileName: "assets/index-aaa.js", isEntry: true },
      "index.html": { type: "asset", fileName: "index.html", source: "<style>:root{--bg:#f8fafc}</style>" },
    },
    { extraInputs: ["startup-v2"] },
  );
  const withCriticalV1Again = collectWebPrecacheManifest(
    {
      "assets/index-aaa.js": { type: "chunk", fileName: "assets/index-aaa.js", isEntry: true },
      "index.html": { type: "asset", fileName: "index.html", source: "<style>:root{--bg:#fff}</style>" },
    },
    { extraInputs: ["startup-v1"] },
  );
  const withAssetHashV2 = collectWebPrecacheManifest(
    {
      "assets/index-bbb.js": { type: "chunk", fileName: "assets/index-bbb.js", isEntry: true },
      "index.html": { type: "asset", fileName: "index.html", source: "<style>:root{--bg:#fff}</style>" },
    },
    { extraInputs: ["startup-v1"] },
  );
  expect(withCriticalV1.version).toMatch(/^[0-9a-f]{16}$/);
  expect(withCriticalV1.indexHash).toBe(
    createHash("sha256").update("<style>:root{--bg:#fff}</style>").digest("hex"),
  );
  expect(withCriticalV2.indexHash).toBe(
    createHash("sha256").update("<style>:root{--bg:#f8fafc}</style>").digest("hex"),
  );
  expect(withCriticalV1Again.version).toBe(withCriticalV1.version);
  expect(withCriticalV1Again.indexHash).toBe(withCriticalV1.indexHash);
  expect(withAssetHashV2.version).not.toBe(withCriticalV1.version);
  expect(withCriticalV2.version).not.toBe(withCriticalV1.version);
  expect(withCriticalV2.indexHash).not.toBe(withCriticalV1.indexHash);
  expect(withStartupV2.version).not.toBe(withCriticalV2.version);
});

function createMultiCacheStorage(initial?: Record<string, Map<string, Response>>) {
  const buckets = new Map<string, Map<string, Response>>(
    Object.entries(initial ?? {}),
  );
  const openBucket = (name: string) => {
    let map = buckets.get(name);
    if (!map) {
      map = new Map<string, Response>();
      buckets.set(name, map);
    }
    return {
      put: async (req: Request | string, res: Response) => {
        const key = typeof req === "string" ? new URL(req, "https://chat.test").href : req.url;
        map!.set(key, res);
      },
      match: async (req: Request | string) => {
        const key = typeof req === "string" ? new URL(req, "https://chat.test").href : req.url;
        return map!.get(key)?.clone();
      },
      keys: async () => Array.from(map!.keys()).map((u) => new Request(u)),
      delete: async (req: Request) => map!.delete(req.url),
    };
  };
  const fakeCaches = {
    open: vi.fn(async (name: string) => openBucket(name)),
    keys: vi.fn(async () => Array.from(buckets.keys())),
    delete: vi.fn(async (name: string) => buckets.delete(name)),
    match: async (req: Request | string) => {
      const key = typeof req === "string" ? new URL(req, "https://chat.test").href : req.url;
      for (const map of buckets.values()) {
        const hit = map.get(key);
        if (hit) return hit.clone();
      }
      return undefined;
    },
  };
  return { buckets, fakeCaches };
}

it("precaches /sw-precache.json manifest atomically in versioned SW cache, serves lazy CSS offline, and rejects install on failure without skipWaiting", async () => {
  expect(swScript).not.toContain("PRECACHE_LAZY_ASSETS");
  expect(swScript).toContain("/sw-precache.json");

  const manifest = {
    version: "a1b2c3d4e5f60708",
    precache: [
      "/assets/index-aaa.js",
      "/assets/index-aaa.css",
      "/assets/ContactsPanel-bbb.css",
      "/assets/ContactsPanel-bbb.js",
      "/assets/AcpTurnView-ggg.css",
    ],
    assets: [
      "/assets/index-aaa.js",
      "/assets/index-aaa.css",
      "/assets/ContactsPanel-bbb.css",
      "/assets/ContactsPanel-bbb.js",
      "/assets/AcpTurnView-ggg.css",
    ],
  };

  const legacyStore = new Map<string, Response>([
    ["https://chat.test/index.html", new Response("old-shell")],
    ["https://chat.test/assets/stale-old.js", new Response("stale")],
  ]);
  const { buckets, fakeCaches } = createMultiCacheStorage({ "chat-shell-v1": legacyStore });

  const listeners = new Map<string, (e: unknown) => void>();
  const fakeSelf = {
    addEventListener: (type: string, fn: (e: unknown) => void) => listeners.set(type, fn),
    skipWaiting: vi.fn().mockResolvedValue(undefined),
    clients: { claim: vi.fn().mockResolvedValue(undefined) },
  };

  let online = true;
  let failUrl: string | null = "/assets/ContactsPanel-bbb.css";
  const fakeFetch = vi.fn(async (input: Request | string) => {
    if (!online) throw new TypeError("Failed to fetch");
    const url = typeof input === "string" ? input : input.url;
    if (failUrl && url.endsWith(failUrl)) {
      return new Response("error", { status: 500 });
    }
    if (url.endsWith("/index.html")) {
      return new Response(
        '<script type="module" src="/assets/index-aaa.js"></script><link rel="stylesheet" href="/assets/index-aaa.css" media="print" data-async-css>',
        { status: 200 },
      );
    }
    if (url.endsWith("/sw-precache.json")) {
      return new Response(JSON.stringify(manifest), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }
    return new Response(`cached:${url}`, { status: 200 });
  });

  const runSw = new Function("self", "caches", "fetch", "location", swScript);
  runSw(fakeSelf, fakeCaches, fakeFetch, new URL("https://chat.test/"));

  // 1. Failed precache asset -> rejects install, does NOT skipWaiting, preserves old legacy cache untouched
  let installPromise: Promise<unknown> | undefined;
  listeners.get("install")?.({
    waitUntil: (p: Promise<unknown>) => {
      installPromise = p;
    },
  });
  await expect(installPromise).rejects.toThrow("Precache fetch failed");
  expect(fakeSelf.skipWaiting).not.toHaveBeenCalled();
  expect(await buckets.get("chat-shell-v1")?.get("https://chat.test/index.html")?.clone().text()).toBe("old-shell");
  expect(buckets.get("chat-shell-v1")?.has("https://chat.test/assets/stale-old.js")).toBe(true);
  expect(buckets.has("chat-shell-release-a1b2c3d4e5f60708")).toBe(false);

  // 2. All precache assets succeed -> commits versioned cache, updates active pointer, evicts legacy cache, skipWaiting
  failUrl = null;
  listeners.get("install")?.({
    waitUntil: (p: Promise<unknown>) => {
      installPromise = p;
    },
  });
  await installPromise;

  expect(fakeSelf.skipWaiting).toHaveBeenCalledTimes(1);
  expect(buckets.has("chat-shell-v1")).toBe(false);
  const releaseStore = buckets.get("chat-shell-release-a1b2c3d4e5f60708");
  expect(releaseStore).toBeDefined();
  expect(releaseStore!.has("https://chat.test/sw-precache.json")).toBe(true);
  expect(releaseStore!.has("https://chat.test/assets/index-aaa.js")).toBe(true);
  expect(releaseStore!.has("https://chat.test/assets/index-aaa.css")).toBe(true);
  expect(releaseStore!.has("https://chat.test/startup.js")).toBe(true);
  expect(releaseStore!.has("https://chat.test/assets/ContactsPanel-bbb.css")).toBe(true);
  expect(releaseStore!.has("https://chat.test/assets/ContactsPanel-bbb.js")).toBe(true);
  expect(releaseStore!.has("https://chat.test/assets/AcpTurnView-ggg.css")).toBe(true);

  // 3. Offline fetch serves ContactsPanel CSS from active release cache
  online = false;
  let fetchResponse: Promise<Response> | undefined;
  listeners.get("fetch")?.({
    request: new Request("https://chat.test/assets/ContactsPanel-bbb.css"),
    respondWith: (p: Promise<Response>) => {
      fetchResponse = p;
    },
  });
  const offlineRes = await fetchResponse;
  expect(offlineRes?.status).toBe(200);
  expect(await offlineRes?.text()).toBe("cached:/assets/ContactsPanel-bbb.css");
});

it("syncs updated /sw-precache.json by version digest on online navigation with unchanged sw.js, bounds staging concurrency, skips redundant downloads on unchanged digest, and serves v2 offline", async () => {
  const v1Manifest = {
    version: "1111111111111111",
    precache: [
      "/assets/index-v1.js",
      "/assets/index-v1.css",
      "/assets/ContactsPanel-v1Hash001.css",
      "/assets/ContactsPanel-v1Hash001.js",
    ],
    assets: [
      "/assets/index-v1.js",
      "/assets/index-v1.css",
      "/assets/ContactsPanel-v1Hash001.css",
      "/assets/ContactsPanel-v1Hash001.js",
    ],
  };
  const v2Manifest = {
    version: "2222222222222222",
    precache: [
      "/assets/index-v2.js",
      "/assets/index-v2.css",
      "/assets/ContactsPanel-v2Hash001.css",
      "/assets/ContactsPanel-v2Hash001.js",
      "/assets/MePanel-v2Hash001.css",
      "/assets/SettingsShell-v2.css",
      "/assets/AcpTurnView-v2.css",
    ],
    assets: [
      "/assets/index-v2.js",
      "/assets/index-v2.css",
      "/assets/ContactsPanel-v2Hash001.css",
      "/assets/ContactsPanel-v2Hash001.js",
      "/assets/MePanel-v2Hash001.css",
      "/assets/SettingsShell-v2.css",
      "/assets/AcpTurnView-v2.css",
    ],
  };

  let version: "v1" | "v2" = "v1";
  let online = true;
  let activeAssetFetches = 0;
  let maxConcurrentAssetFetches = 0;

  const { buckets, fakeCaches } = createMultiCacheStorage();

  const listeners = new Map<string, (e: unknown) => void>();
  const fakeSelf = {
    addEventListener: (type: string, fn: (e: unknown) => void) => listeners.set(type, fn),
    skipWaiting: vi.fn().mockResolvedValue(undefined),
    clients: { claim: vi.fn().mockResolvedValue(undefined) },
  };

  const fakeFetch = vi.fn(async (input: Request | string) => {
    if (!online) throw new TypeError("Failed to fetch");
    const url = typeof input === "string" ? input : input.url;
    const pathname = new URL(url, "https://chat.test").pathname;
    if (pathname === "/" || pathname === "/index.html") {
      return new Response(
        `<script type="module" src="/assets/index-${version}.js"></script><link rel="stylesheet" href="/assets/index-${version}.css" media="print" data-async-css>`,
        { status: 200, headers: { "content-type": "text/html" } },
      );
    }
    if (pathname === "/sw-precache.json") {
      const manifest = version === "v1" ? v1Manifest : v2Manifest;
      return new Response(JSON.stringify(manifest), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }
    activeAssetFetches += 1;
    maxConcurrentAssetFetches = Math.max(maxConcurrentAssetFetches, activeAssetFetches);
    await new Promise((r) => setTimeout(r, 5));
    activeAssetFetches -= 1;
    return new Response(`body:${pathname}`, { status: 200 });
  });

  const runSw = new Function("self", "caches", "fetch", "location", swScript);
  runSw(fakeSelf, fakeCaches, fakeFetch, new URL("https://chat.test/"));

  // 1. Deploy v1: SW installs and precaches v1 into versioned cache
  let installPromise: Promise<unknown> | undefined;
  listeners.get("install")?.({
    waitUntil: (p: Promise<unknown>) => {
      installPromise = p;
    },
  });
  await installPromise;
  expect(buckets.get("chat-shell-release-1111111111111111")?.has("https://chat.test/assets/ContactsPanel-v1Hash001.css")).toBe(true);
  expect(buckets.has("chat-shell-release-2222222222222222")).toBe(false);

  // 2. Deploy v2 (identical sw.js, NO new install event): user refreshes online
  version = "v2";
  maxConcurrentAssetFetches = 0;
  let navResponse: Promise<Response> | undefined;
  const waitUntilPromises: Promise<unknown>[] = [];
  const navReq = new Request("https://chat.test/");
  Object.defineProperty(navReq, "mode", { value: "navigate" });
  listeners.get("fetch")?.({
    request: navReq,
    respondWith: (p: Promise<Response>) => {
      navResponse = p;
    },
    waitUntil: (p: Promise<unknown>) => {
      waitUntilPromises.push(p);
    },
  });
  const onlineRes = await navResponse;
  expect(onlineRes?.status).toBe(200);
  expect(await onlineRes?.text()).toContain("/assets/index-v2.js");
  await Promise.all(waitUntilPromises);

  // Bounded concurrency <= 4 during staging; v2 cache activated and v1 cache evicted
  expect(maxConcurrentAssetFetches).toBeGreaterThan(0);
  expect(maxConcurrentAssetFetches).toBeLessThanOrEqual(4);
  expect(buckets.has("chat-shell-release-1111111111111111")).toBe(false);
  const v2Store = buckets.get("chat-shell-release-2222222222222222");
  expect(v2Store?.has("https://chat.test/assets/ContactsPanel-v2Hash001.css")).toBe(true);
  expect(v2Store?.has("https://chat.test/assets/MePanel-v2Hash001.css")).toBe(true);
  expect(v2Store?.has("https://chat.test/assets/AcpTurnView-v2.css")).toBe(true);

  // 3. Subsequent online navigation with same version digest skips /index.html & asset downloads
  fakeFetch.mockClear();
  const waitUntilSame: Promise<unknown>[] = [];
  listeners.get("fetch")?.({
    request: navReq,
    respondWith: (p: Promise<Response>) => {
      navResponse = p;
    },
    waitUntil: (p: Promise<unknown>) => {
      waitUntilSame.push(p);
    },
  });
  await navResponse;
  await Promise.all(waitUntilSame);
  const fetchedUrls = fakeFetch.mock.calls.map(([arg]) =>
    typeof arg === "string" ? arg : (arg as Request).url,
  );
  expect(fetchedUrls).toContain("/sw-precache.json");
  expect(fetchedUrls).not.toContain("/index.html");
  expect(fetchedUrls).not.toContain("/assets/ContactsPanel-v2Hash001.css");

  // 4. Go offline and navigate + open ContactsPanel (v2 hashed CSS)
  online = false;
  let offlineNavRes: Promise<Response> | undefined;
  listeners.get("fetch")?.({
    request: navReq,
    respondWith: (p: Promise<Response>) => {
      offlineNavRes = p;
    },
  });
  expect(await (await offlineNavRes)?.text()).toContain("/assets/index-v2.js");

  let offlineCssRes: Promise<Response> | undefined;
  listeners.get("fetch")?.({
    request: new Request("https://chat.test/assets/ContactsPanel-v2Hash001.css"),
    respondWith: (p: Promise<Response>) => {
      offlineCssRes = p;
    },
  });
  const cssRes = await offlineCssRes;
  expect(cssRes?.status).toBe(200);
  expect(await cssRes?.text()).toBe("body:/assets/ContactsPanel-v2Hash001.css");
});

it("does not overwrite cached / or /index.html when navigating to non-HTML paths like /sw-precache.json", async () => {
  const manifest = {
    version: "aaaa1111bbbb2222",
    precache: ["/assets/index-aaa.js", "/assets/index-aaa.css"],
    assets: ["/assets/index-aaa.js", "/assets/index-aaa.css"],
  };
  const shellHtml =
    '<!doctype html><html><body><div id="root"></div><script type="module" src="/assets/index-aaa.js"></script><link rel="stylesheet" href="/assets/index-aaa.css"></body></html>';

  let online = true;
  const { fakeCaches } = createMultiCacheStorage();
  const listeners = new Map<string, (e: unknown) => void>();
  const fakeSelf = {
    addEventListener: (type: string, fn: (e: unknown) => void) => listeners.set(type, fn),
    skipWaiting: vi.fn().mockResolvedValue(undefined),
    clients: {
      claim: vi.fn().mockResolvedValue(undefined),
      matchAll: vi.fn().mockResolvedValue([{ id: "tab-1" }]),
    },
  };

  const fakeFetch = vi.fn(async (input: Request | string) => {
    if (!online) throw new TypeError("Failed to fetch");
    const url = typeof input === "string" ? input : input.url;
    const pathname = new URL(url, "https://chat.test").pathname;
    if (pathname === "/" || pathname === "/index.html") {
      return new Response(shellHtml, {
        status: 200,
        headers: { "content-type": "text/html; charset=utf-8" },
      });
    }
    if (pathname === "/sw-precache.json") {
      return new Response(JSON.stringify(manifest), {
        status: 200,
        headers: { "content-type": "application/json; charset=utf-8" },
      });
    }
    return new Response(`body:${pathname}`, { status: 200 });
  });

  const runSw = new Function("self", "caches", "fetch", "location", swScript);
  runSw(fakeSelf, fakeCaches, fakeFetch, new URL("https://chat.test/"));

  let installPromise: Promise<unknown> | undefined;
  listeners.get("install")?.({
    waitUntil: (p: Promise<unknown>) => {
      installPromise = p;
    },
  });
  await installPromise;

  // User navigates directly to /sw-precache.json in the address bar (mode === "navigate")
  const jsonNavReq = new Request("https://chat.test/sw-precache.json");
  Object.defineProperty(jsonNavReq, "mode", { value: "navigate" });
  let jsonNavRes: Promise<Response> | undefined;
  const waitUntilPromises: Promise<unknown>[] = [];
  listeners.get("fetch")?.({
    request: jsonNavReq,
    respondWith: (p: Promise<Response>) => {
      jsonNavRes = p;
    },
    waitUntil: (p: Promise<unknown>) => {
      waitUntilPromises.push(p);
    },
  });
  const liveJsonRes = await jsonNavRes;
  expect(liveJsonRes?.status).toBe(200);
  expect(await liveJsonRes?.text()).toContain("aaaa1111bbbb2222");
  await Promise.all(waitUntilPromises);

  // Go offline and navigate to / and /index.html -> both MUST remain valid HTML, never raw JSON
  online = false;
  for (const path of ["/", "/index.html"]) {
    const req = new Request(`https://chat.test${path}`);
    Object.defineProperty(req, "mode", { value: "navigate" });
    let offlineRes: Promise<Response> | undefined;
    listeners.get("fetch")?.({
      request: req,
      respondWith: (p: Promise<Response>) => {
        offlineRes = p;
      },
    });
    const res = await offlineRes;
    expect(res?.status).toBe(200);
    const body = await res?.text();
    expect(body).toContain('id="root"');
    expect(body).not.toContain("aaaa1111bbbb2222");
  }
});

it("preserves previous-version cached assets while multiple window clients are open during v1 -> v2 sync, and evicts once only 1 client remains", async () => {
  const v1Manifest = {
    version: "1111aaaa1111aaaa",
    precache: ["/assets/index-v1.js", "/assets/ContactsPanel-v1Hash001.css"],
    assets: ["/assets/index-v1.js", "/assets/ContactsPanel-v1Hash001.css"],
  };
  const v2Manifest = {
    version: "2222bbbb2222bbbb",
    precache: ["/assets/index-v2.js", "/assets/ContactsPanel-v2Hash001.css"],
    assets: ["/assets/index-v2.js", "/assets/ContactsPanel-v2Hash001.css"],
  };

  let version: "v1" | "v2" = "v1";
  let online = true;
  let openClients = [{ id: "tab-1" }];

  const { buckets, fakeCaches } = createMultiCacheStorage();
  const listeners = new Map<string, (e: unknown) => void>();
  const fakeSelf = {
    addEventListener: (type: string, fn: (e: unknown) => void) => listeners.set(type, fn),
    skipWaiting: vi.fn().mockResolvedValue(undefined),
    clients: {
      claim: vi.fn().mockResolvedValue(undefined),
      matchAll: vi.fn(async () => openClients),
    },
  };

  const fakeFetch = vi.fn(async (input: Request | string) => {
    if (!online) throw new TypeError("Failed to fetch");
    const url = typeof input === "string" ? input : input.url;
    const pathname = new URL(url, "https://chat.test").pathname;
    if (pathname === "/" || pathname === "/index.html") {
      return new Response(
        `<!doctype html><html><body><div id="root"></div><script type="module" src="/assets/index-${version}.js"></script></body></html>`,
        { status: 200, headers: { "content-type": "text/html" } },
      );
    }
    if (pathname === "/sw-precache.json") {
      return new Response(JSON.stringify(version === "v1" ? v1Manifest : v2Manifest), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }
    return new Response(`body:${pathname}`, { status: 200 });
  });

  const runSw = new Function("self", "caches", "fetch", "location", swScript);
  runSw(fakeSelf, fakeCaches, fakeFetch, new URL("https://chat.test/"));

  // 1. Install v1
  let installPromise: Promise<unknown> | undefined;
  listeners.get("install")?.({
    waitUntil: (p: Promise<unknown>) => {
      installPromise = p;
    },
  });
  await installPromise;
  expect(buckets.has("chat-shell-release-1111aaaa1111aaaa")).toBe(true);

  // 2. Deploy v2 while 2 window tabs are open (Tab 1 still on v1, Tab 2 navigates online)
  version = "v2";
  openClients = [{ id: "tab-1" }, { id: "tab-2" }];
  const navReq = new Request("https://chat.test/");
  Object.defineProperty(navReq, "mode", { value: "navigate" });
  let navRes: Promise<Response> | undefined;
  const waitUntilMulti: Promise<unknown>[] = [];
  listeners.get("fetch")?.({
    request: navReq,
    respondWith: (p: Promise<Response>) => {
      navRes = p;
    },
    waitUntil: (p: Promise<unknown>) => {
      waitUntilMulti.push(p);
    },
  });
  await navRes;
  await Promise.all(waitUntilMulti);

  // Both v2 AND v1 caches are retained while 2 tabs are open
  expect(buckets.get("chat-shell-release-2222bbbb2222bbbb")?.has("https://chat.test/assets/ContactsPanel-v2Hash001.css")).toBe(true);
  expect(buckets.get("chat-shell-release-1111aaaa1111aaaa")?.has("https://chat.test/assets/ContactsPanel-v1Hash001.css")).toBe(true);

  // 3. Go offline: BOTH Tab 2 (v2) and Tab 1 (v1) can load their lazy CSS offline
  online = false;
  for (const cssPath of ["/assets/ContactsPanel-v2Hash001.css", "/assets/ContactsPanel-v1Hash001.css"]) {
    let resPromise: Promise<Response> | undefined;
    listeners.get("fetch")?.({
      request: new Request(`https://chat.test${cssPath}`),
      respondWith: (p: Promise<Response>) => {
        resPromise = p;
      },
    });
    const res = await resPromise;
    expect(res?.status).toBe(200);
    expect(await res?.text()).toBe(`body:${cssPath}`);
  }

  // 4. Close Tab 1 (only 1 window client remains) and navigate online -> v1 cache is now evicted
  online = true;
  openClients = [{ id: "tab-2" }];
  const waitUntilSingle: Promise<unknown>[] = [];
  listeners.get("fetch")?.({
    request: navReq,
    resultingClientId: "tab-2",
    respondWith: (p: Promise<Response>) => {
      navRes = p;
    },
    waitUntil: (p: Promise<unknown>) => {
      waitUntilSingle.push(p);
    },
  });
  await navRes;
  await Promise.all(waitUntilSingle);

  expect(buckets.has("chat-shell-release-1111aaaa1111aaaa")).toBe(false);
  expect(buckets.get("chat-shell-release-2222bbbb2222bbbb")?.has("https://chat.test/assets/ContactsPanel-v2Hash001.css")).toBe(true);
});

it("rejects mid-deploy skew when v2 manifest arrives before v2 HTML (unchanged asset URLs, updated Critical CSS), then commits v2 once HTML matches indexHash", async () => {
  const v1Html =
    '<!doctype html><html><head><style>:root{--bg:#ffffff}</style></head><body><div id="root"></div><script type="module" src="/assets/index-same.js"></script></body></html>';
  const v2Html =
    '<!doctype html><html><head><style>:root{--bg:#f8fafc}</style></head><body><div id="root"></div><script type="module" src="/assets/index-same.js"></script></body></html>';
  const v1Manifest = {
    version: "1111cccc1111cccc",
    indexHash: createHash("sha256").update(v1Html).digest("hex"),
    precache: ["/assets/index-same.js"],
    assets: ["/assets/index-same.js"],
  };
  const v2Manifest = {
    version: "2222dddd2222dddd",
    indexHash: createHash("sha256").update(v2Html).digest("hex"),
    precache: ["/assets/index-same.js"],
    assets: ["/assets/index-same.js"],
  };

  let servedManifest = v1Manifest;
  let servedHtml = v1Html;
  let online = true;

  const { buckets, fakeCaches } = createMultiCacheStorage();
  const listeners = new Map<string, (e: unknown) => void>();
  const fakeSelf = {
    addEventListener: (type: string, fn: (e: unknown) => void) => listeners.set(type, fn),
    skipWaiting: vi.fn().mockResolvedValue(undefined),
    clients: {
      claim: vi.fn().mockResolvedValue(undefined),
      matchAll: vi.fn().mockResolvedValue([{ id: "tab-1" }]),
    },
  };

  const fakeFetch = vi.fn(async (input: Request | string) => {
    if (!online) throw new TypeError("Failed to fetch");
    const url = typeof input === "string" ? input : input.url;
    const pathname = new URL(url, "https://chat.test").pathname;
    if (pathname === "/" || pathname === "/index.html") {
      return new Response(servedHtml, {
        status: 200,
        headers: { "content-type": "text/html; charset=utf-8" },
      });
    }
    if (pathname === "/sw-precache.json") {
      return new Response(JSON.stringify(servedManifest), {
        status: 200,
        headers: { "content-type": "application/json; charset=utf-8" },
      });
    }
    return new Response(`body:${pathname}`, { status: 200 });
  });

  const runSw = new Function("self", "caches", "fetch", "location", swScript);
  runSw(fakeSelf, fakeCaches, fakeFetch, new URL("https://chat.test/"));

  // 1. Install v1
  let installPromise: Promise<unknown> | undefined;
  listeners.get("install")?.({
    waitUntil: (p: Promise<unknown>) => {
      installPromise = p;
    },
  });
  await installPromise;
  expect(buckets.has("chat-shell-release-1111cccc1111cccc")).toBe(true);

  // 2. Mid-deploy skew: v2 manifest is live, but /index.html still returns v1 HTML (same asset URLs)
  servedManifest = v2Manifest;
  servedHtml = v1Html;
  const navReq = new Request("https://chat.test/");
  Object.defineProperty(navReq, "mode", { value: "navigate" });

  let skewNavRes: Promise<Response> | undefined;
  const skewWaitUntil: Promise<unknown>[] = [];
  listeners.get("fetch")?.({
    request: navReq,
    respondWith: (p: Promise<Response>) => {
      skewNavRes = p;
    },
    waitUntil: (p: Promise<unknown>) => {
      skewWaitUntil.push(p);
    },
  });
  await skewNavRes;
  await Promise.all(skewWaitUntil);

  // Must NOT commit v1 HTML under v2 version; v1 stays active
  expect(buckets.has("chat-shell-release-2222dddd2222dddd")).toBe(false);
  expect(buckets.has("chat-shell-release-1111cccc1111cccc")).toBe(true);

  // 3. v2 /index.html finishes rolling out -> next online navigation commits v2 cleanly
  servedHtml = v2Html;
  let v2NavRes: Promise<Response> | undefined;
  const v2WaitUntil: Promise<unknown>[] = [];
  listeners.get("fetch")?.({
    request: navReq,
    resultingClientId: "tab-1",
    respondWith: (p: Promise<Response>) => {
      v2NavRes = p;
    },
    waitUntil: (p: Promise<unknown>) => {
      v2WaitUntil.push(p);
    },
  });
  await v2NavRes;
  await Promise.all(v2WaitUntil);

  expect(buckets.has("chat-shell-release-2222dddd2222dddd")).toBe(true);
  expect(buckets.has("chat-shell-release-1111cccc1111cccc")).toBe(false);

  // 4. Offline navigation serves v2 HTML with updated Critical CSS
  online = false;
  let offlineRes: Promise<Response> | undefined;
  listeners.get("fetch")?.({
    request: navReq,
    respondWith: (p: Promise<Response>) => {
      offlineRes = p;
    },
  });
  const body = await (await offlineRes)?.text();
  expect(body).toContain("--bg:#f8fafc");
  expect(body).not.toContain("--bg:#ffffff");
});

it("preserves v1 release cache during byte-changed sw.js install + activate when 2 window clients are open, and evicts once only 1 client remains", async () => {
  const v1Manifest = {
    version: "1111eeee1111eeee",
    precache: ["/assets/index-v1.js", "/assets/ContactsPanel-v1Hash001.css"],
    assets: ["/assets/index-v1.js", "/assets/ContactsPanel-v1Hash001.css"],
  };
  const v2Manifest = {
    version: "2222ffff2222ffff",
    precache: ["/assets/index-v2.js", "/assets/ContactsPanel-v2Hash001.css"],
    assets: ["/assets/index-v2.js", "/assets/ContactsPanel-v2Hash001.css"],
  };

  // Seed shared CacheStorage with an already-installed v1 release cache and active pointer
  const v1Store = new Map<string, Response>([
    [
      "https://chat.test/index.html",
      new Response(
        '<!doctype html><html><body><div id="root"></div><script type="module" src="/assets/index-v1.js"></script></body></html>',
        { status: 200, headers: { "content-type": "text/html" } },
      ),
    ],
    [
      "https://chat.test/",
      new Response(
        '<!doctype html><html><body><div id="root"></div><script type="module" src="/assets/index-v1.js"></script></body></html>',
        { status: 200, headers: { "content-type": "text/html" } },
      ),
    ],
    [
      "https://chat.test/sw-precache.json",
      new Response(JSON.stringify(v1Manifest), {
        status: 200,
        headers: { "content-type": "application/json" },
      }),
    ],
    ["https://chat.test/startup.js", new Response("startup-v1", { status: 200 })],
    ["https://chat.test/assets/index-v1.js", new Response("body:/assets/index-v1.js", { status: 200 })],
    [
      "https://chat.test/assets/ContactsPanel-v1Hash001.css",
      new Response("body:/assets/ContactsPanel-v1Hash001.css", { status: 200 }),
    ],
  ]);
  const metaStore = new Map<string, Response>([
    [
      "https://chat.test/__sw_active_version__",
      new Response(
        JSON.stringify({
          version: v1Manifest.version,
          cacheName: `chat-shell-release-${v1Manifest.version}`,
        }),
        { status: 200, headers: { "content-type": "application/json" } },
      ),
    ],
  ]);
  const { buckets, fakeCaches } = createMultiCacheStorage({
    [`chat-shell-release-${v1Manifest.version}`]: v1Store,
    "chat-shell-meta-v1": metaStore,
  });

  // Simulate a newly installing byte-changed sw.js (not yet controlling any clients until claim())
  let claimed = false;
  let online = true;
  let openClients = [{ id: "tab-v1" }, { id: "tab-v2" }];
  const listeners = new Map<string, (e: unknown) => void>();
  const fakeSelf = {
    addEventListener: (type: string, fn: (e: unknown) => void) => listeners.set(type, fn),
    skipWaiting: vi.fn().mockResolvedValue(undefined),
    clients: {
      claim: vi.fn(async () => {
        claimed = true;
      }),
      matchAll: vi.fn(async (opts?: { type?: string; includeUncontrolled?: boolean }) => {
        if (!claimed && !opts?.includeUncontrolled) return [];
        return openClients;
      }),
    },
  };

  const fakeFetch = vi.fn(async (input: Request | string) => {
    if (!online) throw new TypeError("Failed to fetch");
    const url = typeof input === "string" ? input : input.url;
    const pathname = new URL(url, "https://chat.test").pathname;
    if (pathname === "/" || pathname === "/index.html") {
      return new Response(
        '<!doctype html><html><body><div id="root"></div><script type="module" src="/assets/index-v2.js"></script></body></html>',
        { status: 200, headers: { "content-type": "text/html" } },
      );
    }
    if (pathname === "/sw-precache.json") {
      return new Response(JSON.stringify(v2Manifest), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }
    return new Response(`body:${pathname}`, { status: 200 });
  });

  const runSw = new Function("self", "caches", "fetch", "location", swScript);
  runSw(fakeSelf, fakeCaches, fakeFetch, new URL("https://chat.test/"));

  // 1. Byte-changed v2 SW installs while 2 uncontrolled window clients (v1 & v2 tabs) are open
  let installPromise: Promise<unknown> | undefined;
  listeners.get("install")?.({
    waitUntil: (p: Promise<unknown>) => {
      installPromise = p;
    },
  });
  await installPromise;
  expect(fakeSelf.skipWaiting).toHaveBeenCalledTimes(1);
  expect(fakeSelf.clients.matchAll).toHaveBeenCalledWith({
    type: "window",
    includeUncontrolled: true,
  });
  expect(buckets.has(`chat-shell-release-${v2Manifest.version}`)).toBe(true);
  expect(buckets.has(`chat-shell-release-${v1Manifest.version}`)).toBe(true);

  // 2. v2 SW activates (still pre-claim when evictStaleCaches runs) -> v1 release cache MUST remain
  let activatePromise: Promise<unknown> | undefined;
  listeners.get("activate")?.({
    waitUntil: (p: Promise<unknown>) => {
      activatePromise = p;
    },
  });
  await activatePromise;
  expect(fakeSelf.clients.claim).toHaveBeenCalledTimes(1);
  expect(buckets.has(`chat-shell-release-${v2Manifest.version}`)).toBe(true);
  expect(buckets.has(`chat-shell-release-${v1Manifest.version}`)).toBe(true);

  // 3. Offline: v1 tab can still load v1 lazy CSS and v2 tab can load v2 lazy CSS
  online = false;
  for (const cssPath of ["/assets/ContactsPanel-v1Hash001.css", "/assets/ContactsPanel-v2Hash001.css"]) {
    let resPromise: Promise<Response> | undefined;
    listeners.get("fetch")?.({
      request: new Request(`https://chat.test${cssPath}`),
      respondWith: (p: Promise<Response>) => {
        resPromise = p;
      },
    });
    const res = await resPromise;
    expect(res?.status).toBe(200);
    expect(await res?.text()).toBe(`body:${cssPath}`);
  }

  // 4. Close v1 tab so only 1 window client remains -> next online navigation evicts v1 cache
  online = true;
  openClients = [{ id: "tab-v2" }];
  const navReq = new Request("https://chat.test/");
  Object.defineProperty(navReq, "mode", { value: "navigate" });
  let navRes: Promise<Response> | undefined;
  const waitUntilSingle: Promise<unknown>[] = [];
  listeners.get("fetch")?.({
    request: navReq,
    resultingClientId: "tab-v2",
    respondWith: (p: Promise<Response>) => {
      navRes = p;
    },
    waitUntil: (p: Promise<unknown>) => {
      waitUntilSingle.push(p);
    },
  });
  await navRes;
  await Promise.all(waitUntilSingle);

  expect(buckets.has(`chat-shell-release-${v1Manifest.version}`)).toBe(false);
  expect(buckets.has(`chat-shell-release-${v2Manifest.version}`)).toBe(true);
});

it("preserves v1 release cache during byte-changed sw.js install + activate when a single un-reloaded v1 tab is open, and evicts after an online HTML navigation reload", async () => {
  const v1Manifest = {
    version: "1111aaaa9999aaaa",
    precache: ["/assets/index-v1.js", "/assets/ContactsPanel-v1Hash001.css"],
    assets: ["/assets/index-v1.js", "/assets/ContactsPanel-v1Hash001.css"],
  };
  const v2Manifest = {
    version: "2222bbbb8888bbbb",
    precache: ["/assets/index-v2.js", "/assets/ContactsPanel-v2Hash001.css"],
    assets: ["/assets/index-v2.js", "/assets/ContactsPanel-v2Hash001.css"],
  };

  // Seed shared CacheStorage with an already-installed v1 release cache and active pointer
  const v1Store = new Map<string, Response>([
    [
      "https://chat.test/index.html",
      new Response(
        '<!doctype html><html><body><div id="root"></div><script type="module" src="/assets/index-v1.js"></script></body></html>',
        { status: 200, headers: { "content-type": "text/html" } },
      ),
    ],
    [
      "https://chat.test/",
      new Response(
        '<!doctype html><html><body><div id="root"></div><script type="module" src="/assets/index-v1.js"></script></body></html>',
        { status: 200, headers: { "content-type": "text/html" } },
      ),
    ],
    [
      "https://chat.test/sw-precache.json",
      new Response(JSON.stringify(v1Manifest), {
        status: 200,
        headers: { "content-type": "application/json" },
      }),
    ],
    ["https://chat.test/startup.js", new Response("startup-v1", { status: 200 })],
    ["https://chat.test/assets/index-v1.js", new Response("body:/assets/index-v1.js", { status: 200 })],
    [
      "https://chat.test/assets/ContactsPanel-v1Hash001.css",
      new Response("body:/assets/ContactsPanel-v1Hash001.css", { status: 200 }),
    ],
  ]);
  const metaStore = new Map<string, Response>([
    [
      "https://chat.test/__sw_active_version__",
      new Response(
        JSON.stringify({
          version: v1Manifest.version,
          cacheName: `chat-shell-release-${v1Manifest.version}`,
        }),
        { status: 200, headers: { "content-type": "application/json" } },
      ),
    ],
  ]);
  const { buckets, fakeCaches } = createMultiCacheStorage({
    [`chat-shell-release-${v1Manifest.version}`]: v1Store,
    "chat-shell-meta-v1": metaStore,
  });

  // Only 1 open v1 window client (never reloaded) when byte-changed v2 sw.js installs + activates
  let claimed = false;
  let online = true;
  const openClients = [{ id: "tab-v1" }];
  const listeners = new Map<string, (e: unknown) => void>();
  const fakeSelf = {
    addEventListener: (type: string, fn: (e: unknown) => void) => listeners.set(type, fn),
    skipWaiting: vi.fn().mockResolvedValue(undefined),
    clients: {
      claim: vi.fn(async () => {
        claimed = true;
      }),
      matchAll: vi.fn(async (opts?: { type?: string; includeUncontrolled?: boolean }) => {
        if (!claimed && !opts?.includeUncontrolled) return [];
        return openClients;
      }),
    },
  };

  const fakeFetch = vi.fn(async (input: Request | string) => {
    if (!online) throw new TypeError("Failed to fetch");
    const url = typeof input === "string" ? input : input.url;
    const pathname = new URL(url, "https://chat.test").pathname;
    if (pathname === "/" || pathname === "/index.html") {
      return new Response(
        '<!doctype html><html><body><div id="root"></div><script type="module" src="/assets/index-v2.js"></script></body></html>',
        { status: 200, headers: { "content-type": "text/html" } },
      );
    }
    if (pathname === "/sw-precache.json") {
      return new Response(JSON.stringify(v2Manifest), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }
    return new Response(`body:${pathname}`, { status: 200 });
  });

  const runSw = new Function("self", "caches", "fetch", "location", swScript);
  runSw(fakeSelf, fakeCaches, fakeFetch, new URL("https://chat.test/"));

  // 1. Byte-changed v2 SW installs while 1 un-reloaded v1 tab is open -> v1 cache MUST be preserved
  let installPromise: Promise<unknown> | undefined;
  listeners.get("install")?.({
    waitUntil: (p: Promise<unknown>) => {
      installPromise = p;
    },
  });
  await installPromise;
  expect(fakeSelf.skipWaiting).toHaveBeenCalledTimes(1);
  expect(buckets.has(`chat-shell-release-${v2Manifest.version}`)).toBe(true);
  expect(buckets.has(`chat-shell-release-${v1Manifest.version}`)).toBe(true);

  // 2. Byte-changed v2 SW activates (controllerchange) -> v1 cache MUST STILL be preserved
  let activatePromise: Promise<unknown> | undefined;
  listeners.get("activate")?.({
    waitUntil: (p: Promise<unknown>) => {
      activatePromise = p;
    },
  });
  await activatePromise;
  expect(fakeSelf.clients.claim).toHaveBeenCalledTimes(1);
  expect(buckets.has(`chat-shell-release-${v2Manifest.version}`)).toBe(true);
  expect(buckets.has(`chat-shell-release-${v1Manifest.version}`)).toBe(true);

  // 3. Go offline without reloading: the un-reloaded v1 tab opens Contacts -> v1 lazy CSS is served from cache
  online = false;
  let v1CssPromise: Promise<Response> | undefined;
  listeners.get("fetch")?.({
    request: new Request("https://chat.test/assets/ContactsPanel-v1Hash001.css"),
    respondWith: (p: Promise<Response>) => {
      v1CssPromise = p;
    },
  });
  const v1CssRes = await v1CssPromise;
  expect(v1CssRes?.status).toBe(200);
  expect(await v1CssRes?.text()).toBe("body:/assets/ContactsPanel-v1Hash001.css");

  // 4. Back online and reload that single tab (HTML navigation to v2) -> v1 release cache is now evicted
  online = true;
  const navReq = new Request("https://chat.test/");
  Object.defineProperty(navReq, "mode", { value: "navigate" });
  let navRes: Promise<Response> | undefined;
  const waitUntilReload: Promise<unknown>[] = [];
  listeners.get("fetch")?.({
    request: navReq,
    resultingClientId: "tab-v1",
    respondWith: (p: Promise<Response>) => {
      navRes = p;
    },
    waitUntil: (p: Promise<unknown>) => {
      waitUntilReload.push(p);
    },
  });
  await navRes;
  await Promise.all(waitUntilReload);

  expect(buckets.has(`chat-shell-release-${v1Manifest.version}`)).toBe(false);
  expect(buckets.has(`chat-shell-release-${v2Manifest.version}`)).toBe(true);
});

it("preserves same-origin caches belonging to other apps during install, activate, and navigation eviction", async () => {
  const v1Manifest = {
    version: "3333aaaa3333aaaa",
    precache: ["/assets/index-v1.js"],
    assets: ["/assets/index-v1.js"],
  };
  const v2Manifest = {
    version: "4444bbbb4444bbbb",
    precache: ["/assets/index-v2.js"],
    assets: ["/assets/index-v2.js"],
  };

  const foreignAppStore = new Map<string, Response>([
    ["https://chat.test/other-app/bundle.js", new Response("other-app-bundle", { status: 200 })],
  ]);
  const legacyChatStore = new Map<string, Response>([
    ["https://chat.test/index.html", new Response("legacy-shell", { status: 200 })],
  ]);
  const { buckets, fakeCaches } = createMultiCacheStorage({
    "chat-shell-v1": legacyChatStore,
    "other-app-cache-v1": foreignAppStore,
  });

  let version: "v1" | "v2" = "v1";
  let openClients: { id: string }[] = [];
  const listeners = new Map<string, (e: unknown) => void>();
  const fakeSelf = {
    addEventListener: (type: string, fn: (e: unknown) => void) => listeners.set(type, fn),
    skipWaiting: vi.fn().mockResolvedValue(undefined),
    clients: {
      claim: vi.fn().mockResolvedValue(undefined),
      matchAll: vi.fn(async () => openClients),
    },
  };

  const fakeFetch = vi.fn(async (input: Request | string) => {
    const url = typeof input === "string" ? input : input.url;
    const pathname = new URL(url, "https://chat.test").pathname;
    if (pathname === "/" || pathname === "/index.html") {
      return new Response(
        `<!doctype html><html><body><div id="root"></div><script type="module" src="/assets/index-${version}.js"></script></body></html>`,
        { status: 200, headers: { "content-type": "text/html" } },
      );
    }
    if (pathname === "/sw-precache.json") {
      return new Response(JSON.stringify(version === "v1" ? v1Manifest : v2Manifest), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }
    return new Response(`body:${pathname}`, { status: 200 });
  });

  const runSw = new Function("self", "caches", "fetch", "location", swScript);
  runSw(fakeSelf, fakeCaches, fakeFetch, new URL("https://chat.test/"));

  // 1. Install + activate v1 with 0 open clients -> legacy Chat cache evicted, foreign app cache preserved
  let installPromise: Promise<unknown> | undefined;
  listeners.get("install")?.({
    waitUntil: (p: Promise<unknown>) => {
      installPromise = p;
    },
  });
  await installPromise;

  let activatePromise: Promise<unknown> | undefined;
  listeners.get("activate")?.({
    waitUntil: (p: Promise<unknown>) => {
      activatePromise = p;
    },
  });
  await activatePromise;

  expect(buckets.has("chat-shell-v1")).toBe(false);
  expect(buckets.has(`chat-shell-release-${v1Manifest.version}`)).toBe(true);
  expect(buckets.has("other-app-cache-v1")).toBe(true);
  expect(
    await buckets.get("other-app-cache-v1")?.get("https://chat.test/other-app/bundle.js")?.clone().text(),
  ).toBe("other-app-bundle");

  // 2. Single-client online navigation to v2 -> old Chat v1 release cache evicted, foreign app cache STILL preserved
  version = "v2";
  openClients = [{ id: "tab-1" }];
  const navReq = new Request("https://chat.test/");
  Object.defineProperty(navReq, "mode", { value: "navigate" });
  let navRes: Promise<Response> | undefined;
  const waitUntilNav: Promise<unknown>[] = [];
  listeners.get("fetch")?.({
    request: navReq,
    resultingClientId: "tab-1",
    respondWith: (p: Promise<Response>) => {
      navRes = p;
    },
    waitUntil: (p: Promise<unknown>) => {
      waitUntilNav.push(p);
    },
  });
  await navRes;
  await Promise.all(waitUntilNav);

  expect(buckets.has(`chat-shell-release-${v1Manifest.version}`)).toBe(false);
  expect(buckets.has(`chat-shell-release-${v2Manifest.version}`)).toBe(true);
  expect(buckets.has("other-app-cache-v1")).toBe(true);
  expect(
    await buckets.get("other-app-cache-v1")?.get("https://chat.test/other-app/bundle.js")?.clone().text(),
  ).toBe("other-app-bundle");
});

it("preserves v1 release cache when a single-tab navigation to / still receives stale v1 HTML while v2 manifest and /index.html are active, and evicts once / delivers v2 HTML", async () => {
  const v1Html =
    '<!doctype html><html><body><div id="root"></div><script type="module" src="/assets/index-v1.js"></script></body></html>';
  const v2Html =
    '<!doctype html><html><body><div id="root"></div><script type="module" src="/assets/index-v2.js"></script></body></html>';
  const v1Manifest = {
    version: "5555aaaa5555aaaa",
    indexHash: createHash("sha256").update(v1Html).digest("hex"),
    precache: ["/assets/index-v1.js", "/assets/ContactsPanel-v1Hash001.css"],
    assets: ["/assets/index-v1.js", "/assets/ContactsPanel-v1Hash001.css"],
  };
  const v2Manifest = {
    version: "6666bbbb6666bbbb",
    indexHash: createHash("sha256").update(v2Html).digest("hex"),
    precache: ["/assets/index-v2.js", "/assets/ContactsPanel-v2Hash001.css"],
    assets: ["/assets/index-v2.js", "/assets/ContactsPanel-v2Hash001.css"],
  };

  const v1Store = new Map<string, Response>([
    ["https://chat.test/index.html", new Response(v1Html, { status: 200, headers: { "content-type": "text/html" } })],
    ["https://chat.test/", new Response(v1Html, { status: 200, headers: { "content-type": "text/html" } })],
    [
      "https://chat.test/sw-precache.json",
      new Response(JSON.stringify(v1Manifest), { status: 200, headers: { "content-type": "application/json" } }),
    ],
    ["https://chat.test/startup.js", new Response("startup-v1", { status: 200 })],
    ["https://chat.test/assets/index-v1.js", new Response("body:/assets/index-v1.js", { status: 200 })],
    ["https://chat.test/assets/ContactsPanel-v1Hash001.css", new Response("body:/assets/ContactsPanel-v1Hash001.css", { status: 200 })],
  ]);
  const metaStore = new Map<string, Response>([
    [
      "https://chat.test/__sw_active_version__",
      new Response(
        JSON.stringify({
          version: v1Manifest.version,
          cacheName: `chat-shell-release-${v1Manifest.version}`,
        }),
        { status: 200, headers: { "content-type": "application/json" } },
      ),
    ],
  ]);
  const { buckets, fakeCaches } = createMultiCacheStorage({
    [`chat-shell-release-${v1Manifest.version}`]: v1Store,
    "chat-shell-meta-v1": metaStore,
  });

  let online = true;
  let rootServesV2 = false;
  const openClients = [{ id: "tab-1" }];
  const listeners = new Map<string, (e: unknown) => void>();
  const fakeSelf = {
    addEventListener: (type: string, fn: (e: unknown) => void) => listeners.set(type, fn),
    skipWaiting: vi.fn().mockResolvedValue(undefined),
    clients: {
      claim: vi.fn().mockResolvedValue(undefined),
      matchAll: vi.fn(async () => openClients),
    },
  };

  const fakeFetch = vi.fn(async (input: Request | string) => {
    if (!online) throw new TypeError("Failed to fetch");
    const url = typeof input === "string" ? input : input.url;
    const pathname = new URL(url, "https://chat.test").pathname;
    if (pathname === "/") {
      return new Response(rootServesV2 ? v2Html : v1Html, {
        status: 200,
        headers: { "content-type": "text/html" },
      });
    }
    if (pathname === "/index.html") {
      return new Response(v2Html, {
        status: 200,
        headers: { "content-type": "text/html" },
      });
    }
    if (pathname === "/sw-precache.json") {
      return new Response(JSON.stringify(v2Manifest), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }
    return new Response(`body:${pathname}`, { status: 200 });
  });

  const runSw = new Function("self", "caches", "fetch", "location", swScript);
  runSw(fakeSelf, fakeCaches, fakeFetch, new URL("https://chat.test/"));

  // 1. Updated SW installs + activates v2 while single tab is open -> v1 cache preserved
  let installPromise: Promise<unknown> | undefined;
  listeners.get("install")?.({ waitUntil: (p: Promise<unknown>) => { installPromise = p; } });
  await installPromise;
  let activatePromise: Promise<unknown> | undefined;
  listeners.get("activate")?.({ waitUntil: (p: Promise<unknown>) => { activatePromise = p; } });
  await activatePromise;
  expect(buckets.has(`chat-shell-release-${v2Manifest.version}`)).toBe(true);
  expect(buckets.has(`chat-shell-release-${v1Manifest.version}`)).toBe(true);

  // 2. Single tab reloads /, but / still returns stale v1 HTML while v2 manifest & /index.html are active
  const navReq = new Request("https://chat.test/");
  Object.defineProperty(navReq, "mode", { value: "navigate" });
  let staleNavRes: Promise<Response> | undefined;
  const waitUntilStale: Promise<unknown>[] = [];
  listeners.get("fetch")?.({
    request: navReq,
    respondWith: (p: Promise<Response>) => { staleNavRes = p; },
    waitUntil: (p: Promise<unknown>) => { waitUntilStale.push(p); },
  });
  expect(await (await staleNavRes)?.text()).toContain("/assets/index-v1.js");
  await Promise.all(waitUntilStale);

  // v1 cache MUST STILL be preserved because the window actually received v1 HTML
  expect(buckets.has(`chat-shell-release-${v1Manifest.version}`)).toBe(true);

  // 3. Go offline -> the tab running v1 HTML can still load v1 ContactsPanel CSS from cache
  online = false;
  let offlineCss: Promise<Response> | undefined;
  listeners.get("fetch")?.({
    request: new Request("https://chat.test/assets/ContactsPanel-v1Hash001.css"),
    respondWith: (p: Promise<Response>) => { offlineCss = p; },
  });
  const v1CssRes = await offlineCss;
  expect(v1CssRes?.status).toBe(200);
  expect(await v1CssRes?.text()).toBe("body:/assets/ContactsPanel-v1Hash001.css");

  // 4. Back online and / now returns v2 HTML -> v1 release cache is evicted
  online = true;
  rootServesV2 = true;
  let freshNavRes: Promise<Response> | undefined;
  const waitUntilFresh: Promise<unknown>[] = [];
  listeners.get("fetch")?.({
    request: navReq,
    resultingClientId: "tab-1",
    respondWith: (p: Promise<Response>) => { freshNavRes = p; },
    waitUntil: (p: Promise<unknown>) => { waitUntilFresh.push(p); },
  });
  expect(await (await freshNavRes)?.text()).toContain("/assets/index-v2.js");
  await Promise.all(waitUntilFresh);

  expect(buckets.has(`chat-shell-release-${v1Manifest.version}`)).toBe(false);
  expect(buckets.has(`chat-shell-release-${v2Manifest.version}`)).toBe(true);
});

it("preserves v1 release cache when the new tab that triggered v2 update closes before eviction leaving only an un-reloaded v1 tab, and when navigation client identity is unknown", async () => {
  const v1Html =
    '<!doctype html><html><body><div id="root"></div><script type="module" src="/assets/index-v1.js"></script></body></html>';
  const v2Html =
    '<!doctype html><html><body><div id="root"></div><script type="module" src="/assets/index-v2.js"></script></body></html>';
  const v1Manifest = {
    version: "7777aaaa7777aaaa",
    indexHash: createHash("sha256").update(v1Html).digest("hex"),
    precache: ["/assets/index-v1.js", "/assets/ContactsPanel-v1Hash001.css"],
    assets: ["/assets/index-v1.js", "/assets/ContactsPanel-v1Hash001.css"],
  };
  const v2Manifest = {
    version: "8888bbbb8888bbbb",
    indexHash: createHash("sha256").update(v2Html).digest("hex"),
    precache: ["/assets/index-v2.js", "/assets/ContactsPanel-v2Hash001.css"],
    assets: ["/assets/index-v2.js", "/assets/ContactsPanel-v2Hash001.css"],
  };

  let version: "v1" | "v2" = "v1";
  let online = true;
  let openClients = [{ id: "tab-v1" }];
  let closeNewTabOnAssetFetch = false;

  const { buckets, fakeCaches } = createMultiCacheStorage();
  const listeners = new Map<string, (e: unknown) => void>();
  const fakeSelf = {
    addEventListener: (type: string, fn: (e: unknown) => void) => listeners.set(type, fn),
    skipWaiting: vi.fn().mockResolvedValue(undefined),
    clients: {
      claim: vi.fn().mockResolvedValue(undefined),
      matchAll: vi.fn(async () => openClients),
    },
  };

  const fakeFetch = vi.fn(async (input: Request | string) => {
    if (!online) throw new TypeError("Failed to fetch");
    const url = typeof input === "string" ? input : input.url;
    const pathname = new URL(url, "https://chat.test").pathname;
    if (pathname === "/" || pathname === "/index.html") {
      return new Response(version === "v1" ? v1Html : v2Html, {
        status: 200,
        headers: { "content-type": "text/html" },
      });
    }
    if (pathname === "/sw-precache.json") {
      return new Response(JSON.stringify(version === "v1" ? v1Manifest : v2Manifest), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }
    if (closeNewTabOnAssetFetch && pathname === "/assets/ContactsPanel-v2Hash001.css") {
      // Simulate the new v2 tab closing while v2 precache is still staging, leaving only tab-v1 open
      closeNewTabOnAssetFetch = false;
      openClients = [{ id: "tab-v1" }];
    }
    return new Response(`body:${pathname}`, { status: 200 });
  });

  const runSw = new Function("self", "caches", "fetch", "location", swScript);
  runSw(fakeSelf, fakeCaches, fakeFetch, new URL("https://chat.test/"));

  // 1. Install v1
  let installPromise: Promise<unknown> | undefined;
  listeners.get("install")?.({ waitUntil: (p: Promise<unknown>) => { installPromise = p; } });
  await installPromise;
  expect(buckets.has(`chat-shell-release-${v1Manifest.version}`)).toBe(true);

  // 2. Deploy v2: a new tab (tab-v2) navigates online and receives v2 HTML, then closes before eviction
  //    leaving ONLY the un-reloaded old tab (tab-v1) open.
  version = "v2";
  openClients = [{ id: "tab-v1" }, { id: "tab-v2" }];
  closeNewTabOnAssetFetch = true;
  const navReq = new Request("https://chat.test/");
  Object.defineProperty(navReq, "mode", { value: "navigate" });
  let navRes: Promise<Response> | undefined;
  const waitUntilClosedNewTab: Promise<unknown>[] = [];
  listeners.get("fetch")?.({
    request: navReq,
    resultingClientId: "tab-v2",
    respondWith: (p: Promise<Response>) => { navRes = p; },
    waitUntil: (p: Promise<unknown>) => { waitUntilClosedNewTab.push(p); },
  });
  expect(await (await navRes)?.text()).toContain("/assets/index-v2.js");
  await Promise.all(waitUntilClosedNewTab);

  // Even though only 1 window client remains (tab-v1), it is NOT tab-v2 -> v1 cache MUST be preserved
  expect(buckets.has(`chat-shell-release-${v2Manifest.version}`)).toBe(true);
  expect(buckets.has(`chat-shell-release-${v1Manifest.version}`)).toBe(true);

  // 3. Go offline -> remaining un-reloaded tab-v1 can still load its unvisited v1 lazy CSS
  online = false;
  let offlineCss: Promise<Response> | undefined;
  listeners.get("fetch")?.({
    request: new Request("https://chat.test/assets/ContactsPanel-v1Hash001.css"),
    respondWith: (p: Promise<Response>) => { offlineCss = p; },
  });
  const v1CssRes = await offlineCss;
  expect(v1CssRes?.status).toBe(200);
  expect(await v1CssRes?.text()).toBe("body:/assets/ContactsPanel-v1Hash001.css");

  // 4. Back online: a navigation with unknown client identity (empty resultingClientId) STILL preserves v1 cache
  online = true;
  const waitUntilUnknownId: Promise<unknown>[] = [];
  listeners.get("fetch")?.({
    request: navReq,
    resultingClientId: "",
    respondWith: (p: Promise<Response>) => { navRes = p; },
    waitUntil: (p: Promise<unknown>) => { waitUntilUnknownId.push(p); },
  });
  await navRes;
  await Promise.all(waitUntilUnknownId);
  expect(buckets.has(`chat-shell-release-${v1Manifest.version}`)).toBe(true);

  // 5. Once the remaining tab actually reloads to v2 with a verified resultingClientId, v1 cache is evicted
  openClients = [{ id: "tab-v1-reloaded" }];
  const waitUntilVerified: Promise<unknown>[] = [];
  listeners.get("fetch")?.({
    request: navReq,
    resultingClientId: "tab-v1-reloaded",
    respondWith: (p: Promise<Response>) => { navRes = p; },
    waitUntil: (p: Promise<unknown>) => { waitUntilVerified.push(p); },
  });
  await navRes;
  await Promise.all(waitUntilVerified);

  expect(buckets.has(`chat-shell-release-${v1Manifest.version}`)).toBe(false);
  expect(buckets.has(`chat-shell-release-${v2Manifest.version}`)).toBe(true);
});

it("uses retained Chat caches for old content-hashed assets removed from the online release", async () => {
  const base = "https://chat.test";
  const currentCss = "/assets/ContactsPanel-newHash001.css";
  const retiredCss = "/assets/ContactsPanel-oldHash001.css";
  const retiredJs = "/assets/ContactsPanel-legacyHash001.js";
  const unrelated = "/assets/foreign-Hash0012.js";
  const stable = "/assets/static.css";
  const { fakeCaches } = createMultiCacheStorage({
    "chat-shell-meta-v1": new Map([
      [`${base}/__sw_active_version__`, Response.json({
        version: "new", cacheName: "chat-shell-release-new",
      })],
    ]),
    "chat-shell-release-new": new Map([[base + currentCss, new Response("new release CSS")]]),
    "chat-shell-release-old": new Map([
      [base + retiredCss, new Response("old release CSS")],
      [base + "/status", new Response("old application status")],
      [base + stable, new Response("stale stable filename")],
    ]),
    "chat-shell-v1": new Map([[base + retiredJs, new Response("legacy JS")]]),
    "foreign-app-cache": new Map([[base + unrelated, new Response("foreign JS")]]),
  });
  const listeners = new Map<string, (event: unknown) => void>();
  const route = async (request: Request) => {
    const path = new URL(request.url).pathname;
    if (path === retiredJs) {
      return new Response("<!doctype html><title>New shell</title>", {
        headers: { "content-type": "text/html" },
      });
    }
    return new Response("not found", { status: 404 });
  };
  new Function("self", "caches", "fetch", "location", swScript)({
    addEventListener: (type: string, fn: (event: unknown) => void) => listeners.set(type, fn),
  }, fakeCaches, route, new URL(base));
  const get = async (path: string) => {
    let response: Promise<Response> | undefined;
    listeners.get("fetch")!({
      request: new Request(base + path),
      respondWith: (p: Promise<Response>) => { response = p; },
    });
    return response;
  };

  expect(await (await get(retiredCss))?.text()).toBe("old release CSS");
  expect(await (await get(retiredJs))?.text()).toBe("legacy JS");
  expect(await (await get(currentCss))?.text()).toBe("new release CSS");
  expect((await get(unrelated))?.status).toBe(404);
  expect((await get(stable))?.status).toBe(404);
  expect((await get("/status"))?.status).toBe(404);
});

it("does not replace the prior complete offline release when a new lazy asset returns an HTML fallback", async () => {
  const base = "https://chat.test";
  const priorHtml = '<!doctype html><div id="root">old shell</div>';
  const newHtml = '<!doctype html><div id="root">new shell</div>';
  const lazy = "/assets/ContactsPanel-newHash001.js";
  const priorVersion = "1111222233334444";
  const attemptedVersion = "5555666677778888";
  const previousName = `chat-shell-release-${priorVersion}`;
  const { buckets, fakeCaches } = createMultiCacheStorage({
    "chat-shell-meta-v1": new Map([
      [`${base}/__sw_active_version__`, Response.json({
        version: priorVersion, cacheName: previousName,
      })],
    ]),
    [previousName]: new Map([
      [base + "/index.html", new Response(priorHtml, { headers: { "content-type": "text/html" } })],
      [base + "/assets/ContactsPanel-oldHash001.js", new Response("old lazy JS")],
    ]),
  });
  const listeners = new Map<string, (event: unknown) => void>();
  let offline = false;
  const skipWaiting = vi.fn();
  const route = async (request: Request | string) => {
    if (offline) throw new TypeError("offline");
    const path = new URL(typeof request === "string" ? request : request.url, base).pathname;
    if (path === "/sw-precache.json") {
      return Response.json({
        version: attemptedVersion,
        precache: [lazy],
        assets: [lazy],
        indexHash: createHash("sha256").update(newHtml).digest("hex"),
      });
    }
    if (path === "/index.html" || path === lazy) {
      return new Response(newHtml, { headers: { "content-type": "text/html" } });
    }
    if (path === "/startup.js") return new Response("/* new startup script */");
    return new Response(null, { status: 404 });
  };
  new Function("self", "caches", "fetch", "location", swScript)({
    addEventListener: (type: string, fn: (event: unknown) => void) => listeners.set(type, fn),
    skipWaiting,
  }, fakeCaches, route, new URL(base));
  let install: Promise<unknown> | undefined;
  listeners.get("install")!({ waitUntil: (p: Promise<unknown>) => { install = p; } });
  await expect(install).rejects.toThrow("Precache asset returned HTML");
  expect(skipWaiting).not.toHaveBeenCalled();
  expect(buckets.has(`chat-shell-release-${attemptedVersion}`)).toBe(false);
  expect(await buckets.get("chat-shell-meta-v1")?.get(`${base}/__sw_active_version__`)?.clone().json()).toEqual({
    version: priorVersion, cacheName: previousName,
  });
  offline = true;
  const getOffline = async (path: string, mode?: "navigate") => {
    const request = new Request(base + path);
    if (mode) Object.defineProperty(request, "mode", { value: mode });
    let response: Promise<Response> | undefined;
    listeners.get("fetch")!({ request, respondWith: (p: Promise<Response>) => { response = p; } });
    return (await response)?.text();
  };
  expect(await getOffline("/", "navigate")).toBe(priorHtml);
  expect(await getOffline("/assets/ContactsPanel-oldHash001.js")).toBe("old lazy JS");
});
