// @vitest-environment happy-dom
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { gzipSync } from "node:zlib";
import { expect, it, vi } from "vitest";
import html from "../index.html?raw";
import startupScript from "../public/startup.js?raw";
import swScript from "../public/sw.js?raw";
import config from "../src-tauri/tauri.conf.json";
import macConfig from "../src-tauri/tauri.macos.conf.json";
import { collectWebPrecacheAssets, injectSwPrecacheList } from "../vite.config";
import { waitForAsyncStyles } from "./asyncStyles";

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

it("keeps inline critical CSS well under the 14 KB gzipped budget and covers theme, auth, and shell primitives", () => {
  expect(gzipSync(criticalCss).byteLength).toBeLessThan(14 * 1024);
  expect(criticalCss).toContain(":root");
  expect(criticalCss).toContain(':root[data-theme="dark"]');
  expect(criticalCss).toContain("#startup");
  expect(criticalCss).toContain(".boot");
  expect(criticalCss).toContain('[data-critical="shell"]');
  expect(criticalCss).toContain(".auth-showcase");
  expect(criticalCss).toContain(".auth-submit");
});

it("activates non-blocking async stylesheets via startup.js without inline event handlers", () => {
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
    link.remove();
  }
});

it("waits for pending async entry stylesheets even past 5s and activates media=all on load", async () => {
  vi.useFakeTimers();
  try {
    // No pending async links -> resolves immediately
    await expect(waitForAsyncStyles(document)).resolves.toBeUndefined();

    const link = document.createElement("link");
    link.rel = "stylesheet";
    link.href = "/assets/index-delayed.css";
    link.media = "print";
    link.setAttribute("data-async-css", "");
    document.head.appendChild(link);

    try {
      let resolved = false;
      const p = waitForAsyncStyles(document).then(() => {
        resolved = true;
      });
      await vi.advanceTimersByTimeAsync(10_000);
      expect(resolved).toBe(false);
      expect(link.media).toBe("print");

      link.dispatchEvent(new Event("load"));
      await p;
      expect(resolved).toBe(true);
      expect(link.media).toBe("all");
    } finally {
      link.remove();
    }
  } finally {
    vi.useRealTimers();
  }
});

it("resolves waitForAsyncStyles if an async stylesheet fires error before or during wait", async () => {
  const errLink = document.createElement("link");
  errLink.rel = "stylesheet";
  errLink.href = "/assets/index-broken.css";
  errLink.media = "print";
  errLink.setAttribute("data-async-css", "");
  document.head.appendChild(errLink);
  try {
    const p = waitForAsyncStyles(document);
    errLink.dispatchEvent(new Event("error"));
    await expect(p).resolves.toBeUndefined();
    expect(errLink.hasAttribute("data-async-css-error")).toBe(true);
  } finally {
    errLink.remove();
  }

  // Error recorded by startup.js before waitForAsyncStyles() runs
  const preFailedLink = document.createElement("link");
  preFailedLink.rel = "stylesheet";
  preFailedLink.href = "/assets/index-early-err.css";
  preFailedLink.media = "print";
  preFailedLink.setAttribute("data-async-css", "");
  document.head.appendChild(preFailedLink);
  try {
    const run = new Function("window", "navigator", "document", startupScript);
    run({}, { userAgent: "Linux" }, document);
    preFailedLink.dispatchEvent(new Event("error"));
    expect(preFailedLink.getAttribute("data-async-css-error")).toBe("1");
    await expect(waitForAsyncStyles(document)).resolves.toBeUndefined();
  } finally {
    preFailedLink.remove();
  }
});

it("collects web-usable lazy chunks for sw.js precache while excluding desktop-only ACP and Tauri chunks", () => {
  const assets = collectWebPrecacheAssets({
    "assets/index-aaa.js": {
      type: "chunk",
      fileName: "assets/index-aaa.js",
      isEntry: true,
      viteMetadata: { importedCss: new Set(["assets/index-aaa.css"]) },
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

  expect(assets).toEqual([
    "/assets/AcpTurnView-ggg.css",
    "/assets/AcpTurnView-ggg.js",
    "/assets/ContactsPanel-bbb.css",
    "/assets/ContactsPanel-bbb.js",
    "/assets/FilePreview-eee.css",
    "/assets/FilePreview-eee.js",
    "/assets/MePanel-ccc.css",
    "/assets/MePanel-ccc.js",
    "/assets/SettingsShell-ddd.css",
  ]);
  expect(assets.some((a) => /AcpWorkspaceView|core-hhh/.test(a))).toBe(false);
});

it("precaches injected lazy chunks in sw.js install and serves them offline", async () => {
  const lazyAssets = [
    "/assets/ContactsPanel-bbb.css",
    "/assets/ContactsPanel-bbb.js",
    "/assets/MePanel-ccc.css",
  ];
  const builtSw = injectSwPrecacheList(swScript, lazyAssets);

  const store = new Map<string, Response>([
    ["https://chat.test/assets/stale-old.js", new Response("stale")],
  ]);
  const fakeCache = {
    put: async (req: Request | string, res: Response) => {
      const key = typeof req === "string" ? new URL(req, "https://chat.test").href : req.url;
      store.set(key, res);
    },
    add: async (url: string) => {
      const full = new URL(url, "https://chat.test").href;
      store.set(full, new Response(`cached:${url}`, { status: 200 }));
    },
    match: async (req: Request | string) => {
      const key = typeof req === "string" ? new URL(req, "https://chat.test").href : req.url;
      return store.get(key);
    },
    keys: async () => Array.from(store.keys()).map((u) => new Request(u)),
    delete: async (req: Request) => store.delete(req.url),
  };

  const listeners = new Map<string, (e: unknown) => void>();
  const fakeSelf = {
    addEventListener: (type: string, fn: (e: unknown) => void) => listeners.set(type, fn),
    skipWaiting: vi.fn().mockResolvedValue(undefined),
    clients: { claim: vi.fn().mockResolvedValue(undefined) },
  };
  const fakeCaches = {
    open: vi.fn().mockResolvedValue(fakeCache),
    match: (req: Request | string) => fakeCache.match(req),
    keys: vi.fn().mockResolvedValue(["chat-shell-v1"]),
    delete: vi.fn().mockResolvedValue(true),
  };

  let online = true;
  const fakeFetch = vi.fn(async (input: Request | string) => {
    if (!online) throw new TypeError("Failed to fetch");
    const url = typeof input === "string" ? input : input.url;
    if (url.endsWith("/index.html")) {
      return new Response(
        '<script type="module" src="/assets/index-aaa.js"></script><link rel="stylesheet" href="/assets/index-aaa.css" media="print" data-async-css>',
        { status: 200 },
      );
    }
    return new Response("ok", { status: 200 });
  });

  const runSw = new Function("self", "caches", "fetch", "location", builtSw);
  runSw(fakeSelf, fakeCaches, fakeFetch, new URL("https://chat.test/"));

  // Run install event
  let installPromise: Promise<unknown> | undefined;
  listeners.get("install")?.({
    waitUntil: (p: Promise<unknown>) => {
      installPromise = p;
    },
  });
  await installPromise;

  // Verify entry assets, startup.js, and lazy chunks are all cached while stale asset was evicted
  expect(store.has("https://chat.test/assets/index-aaa.js")).toBe(true);
  expect(store.has("https://chat.test/assets/index-aaa.css")).toBe(true);
  expect(store.has("https://chat.test/startup.js")).toBe(true);
  expect(store.has("https://chat.test/assets/ContactsPanel-bbb.css")).toBe(true);
  expect(store.has("https://chat.test/assets/ContactsPanel-bbb.js")).toBe(true);
  expect(store.has("https://chat.test/assets/MePanel-ccc.css")).toBe(true);
  expect(store.has("https://chat.test/assets/stale-old.js")).toBe(false);

  // Go offline and verify ContactsPanel CSS is served from cache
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
