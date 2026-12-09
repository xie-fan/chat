// Chat 最小 app-shell Service Worker（T1）：
// network-first；安装时预缓存外壳（index + 核心路由 /assets/* + /startup.js），运行中仅补缓存非外壳的同源静态资源。
// 离线 HTML 外壳由 install 预缓存提交独占写入，避免新版预缓存失败后被运行期在线导航覆写。
// 服务端停止/不可达时回缓存打开离线界面。/v1 API 一律不缓存（数据由 localStorage 快照兜底）。
const CACHE = "chat-shell-v1";
const PRECACHE_OWNED_PATHS = new Set([
  "/",
  "/index.html",
  "/startup.js",
  "/sw-precache.json",
  "/sw.js",
]);

function isPrecacheOwnedRequest(request, url) {
  return request.mode === "navigate" || PRECACHE_OWNED_PATHS.has(url.pathname);
}

function isHtmlResponse(res) {
  const ct = res && res.headers && typeof res.headers.get === "function" ? res.headers.get("content-type") : "";
  return typeof ct === "string" && ct.toLowerCase().includes("text/html");
}

// 安装时抓一次 index.html 与 /sw-precache.json，校验所有核心资源均已成功拉取后
// 才写入新版本壳并清理旧版过期缓存；任一核心资源拉取失败时保留可用的旧缓存不动。
self.addEventListener("install", (e) => {
  e.waitUntil(
    (async () => {
      const cache = await caches.open(CACHE);
      try {
        const res = await fetch("/index.html", { cache: "no-store" });
        if (res.ok) {
          const indexClone = res.clone();
          const html = await res.text();
          const assets = [...html.matchAll(/(?:src|href)="(\/assets\/[^"]+)"/g)].map((m) => m[1]);
          const extras = ["/startup.js"];
          const manifestRes = await fetch("/sw-precache.json", { cache: "no-store" });
          if (manifestRes.ok) {
            const manifest = await manifestRes.json();
            const precache = Array.isArray(manifest?.precache) ? manifest.precache : [];
            const manifestAssets = Array.isArray(manifest?.assets) ? manifest.assets : [];
            const precacheUrls = [...new Set([...assets, ...precache, ...extras])];
            if (precache.length > 0 && precacheUrls.length > 0) {
              const staged = await Promise.all(
                precacheUrls.map(async (u) => {
                  // 内容哈希资源若已在缓存中可直接复用，避免重复拉取
                  if (u.startsWith("/assets/") && typeof cache.match === "function") {
                    const existing = await cache.match(u);
                    if (existing) return { url: u, res: null };
                  }
                  const assetRes = await fetch(u, { cache: "no-store" });
                  if (!assetRes.ok) {
                    throw new Error(`Precache fetch failed for ${u}: ${assetRes.status}`);
                  }
                  return { url: u, res: assetRes };
                }),
              );
              const hashedWrites = staged.filter((entry) => entry.res !== null && entry.url.startsWith("/assets/"));
              const shellExtraWrites = staged.filter((entry) => entry.res !== null && !entry.url.startsWith("/assets/"));
              // 1. 先落盘所有新版本带哈希核心资源
              await Promise.all(hashedWrites.map((entry) => cache.put(entry.url, entry.res)));
              // 2. 核心资源全部齐备后，再整体切换外壳（/startup.js、/index.html、/）
              await Promise.all([
                ...shellExtraWrites.map((entry) => cache.put(entry.url, entry.res)),
                cache.put("/index.html", indexClone.clone()),
                cache.put("/", indexClone),
              ]);
              // 3. 最后才清理上版过期缓存，避免新版本未齐备时清空可用旧缓存
              const keep = new Set(["/", "/index.html", ...precacheUrls, ...manifestAssets]);
              const reqs = await cache.keys();
              await Promise.allSettled(
                reqs.map((r) => (keep.has(new URL(r.url).pathname) ? null : cache.delete(r))),
              );
            }
          }
        }
      } catch {
        // 断网或任一核心资源拉取失败：保留现有可用旧缓存不切换，不阻塞安装
      }
      await self.skipWaiting();
    })(),
  );
});

self.addEventListener("activate", (e) => {
  e.waitUntil(
    caches
      .keys()
      .then((keys) => Promise.all(keys.filter((k) => k !== CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim()),
  );
});

async function cachedShell() {
  return (await caches.match("/index.html")) ?? (await caches.match("/")) ?? null;
}

self.addEventListener("fetch", (e) => {
  const url = new URL(e.request.url);
  if (e.request.method !== "GET" || url.origin !== location.origin) return;
  if (url.pathname.startsWith("/v1/")) return;
  const precacheOwned = isPrecacheOwnedRequest(e.request, url);
  e.respondWith(
    fetch(e.request)
      .then(async (res) => {
        if (res.ok) {
          // 离线 HTML 与外壳关键文件由 install 预缓存独占提交，运行期导航不覆写离线壳
          if (!precacheOwned && !isHtmlResponse(res)) {
            const copy = res.clone();
            caches
              .open(CACHE)
              .then((c) => c.put(e.request, copy))
              .catch(() => {});
          }
          return res;
        }
        // 服务端 5xx 时导航请求也回退到缓存外壳，仍能进入离线界面
        if (e.request.mode === "navigate") return (await cachedShell()) ?? res;
        return res;
      })
      .catch(async () => {
        if (e.request.mode === "navigate") return (await cachedShell()) ?? Response.error();
        const hit = await caches.match(e.request);
        if (hit) return hit;
        return Response.error();
      }),
  );
});
