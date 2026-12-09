// Chat 最小 app-shell Service Worker（T1）：
// network-first；安装时预缓存外壳（index + /sw-precache.json 清单），运行中同源 GET 继续补缓存。
// 服务端停止/不可达时回缓存打开离线界面。/v1 API 一律不缓存（数据由 localStorage 快照兜底）。
const CACHE = "chat-shell-v1";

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
              // 1. 先落盘所有新版本核心资源
              await Promise.all(
                staged
                  .filter((entry) => entry.res !== null)
                  .map((entry) => cache.put(entry.url, entry.res)),
              );
              // 2. 核心资源全部齐备后，再切换外壳 index.html 与 /
              await Promise.all([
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

async function cachedShell(request) {
  return (
    (await caches.match(request)) ??
    (await caches.match("/index.html")) ??
    (await caches.match("/")) ??
    null
  );
}

self.addEventListener("fetch", (e) => {
  const url = new URL(e.request.url);
  if (e.request.method !== "GET" || url.origin !== location.origin) return;
  if (url.pathname.startsWith("/v1/")) return;
  e.respondWith(
    fetch(e.request)
      .then(async (res) => {
        if (res.ok) {
          const copy = res.clone();
          caches
            .open(CACHE)
            .then((c) => c.put(e.request, copy))
            .catch(() => {});
          return res;
        }
        // 服务端 5xx 时导航请求也回退到缓存外壳，仍能进入离线界面
        if (e.request.mode === "navigate") return (await cachedShell(e.request)) ?? res;
        return res;
      })
      .catch(async () => {
        const hit = await caches.match(e.request);
        if (hit) return hit;
        if (e.request.mode === "navigate") return (await cachedShell(e.request)) ?? Response.error();
        return Response.error();
      }),
  );
});
