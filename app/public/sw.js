// Chat 最小 app-shell Service Worker（T1）：
// network-first；安装时预缓存外壳（index + /sw-precache.json 清单），运行中同源 GET 继续补缓存。
// 服务端停止/不可达时回缓存打开离线界面。/v1 API 一律不缓存（数据由 localStorage 快照兜底）。
const CACHE = "chat-shell-v1";
const PRECACHE_CONCURRENCY = 4;
let syncInFlight = null;

async function fetchStagedAsset(cache, u) {
  // 内容哈希资源若已在缓存中可直接复用，避免重复拉取
  if (u.startsWith("/assets/") && typeof cache.match === "function") {
    const existing = await cache.match(u);
    if (existing) return { url: u, res: null };
  }
  const assetRes = await fetch(u, { cache: "no-store" });
  if (!assetRes.ok) {
    throw new Error(`Precache fetch failed for ${u}: ${assetRes.status}`);
  }
  // 立即消费响应体释放 HTTP/1.1 连接，避免并发预缓存占满同源连接池导致死锁
  const buf = await assetRes.arrayBuffer();
  const headers = new Headers(assetRes.headers);
  headers.delete("content-encoding");
  headers.delete("content-length");
  return {
    url: u,
    res: new Response(buf, {
      status: assetRes.status,
      statusText: assetRes.statusText,
      headers,
    }),
  };
}

async function stagePrecacheUrls(cache, urls) {
  const staged = new Array(urls.length);
  let nextIdx = 0;
  let failed = false;
  const worker = async () => {
    while (!failed) {
      const idx = nextIdx++;
      if (idx >= urls.length) return;
      try {
        staged[idx] = await fetchStagedAsset(cache, urls[idx]);
      } catch (err) {
        failed = true;
        throw err;
      }
    }
  };
  const workerCount = Math.min(PRECACHE_CONCURRENCY, urls.length);
  await Promise.all(Array.from({ length: workerCount }, () => worker()));
  return staged;
}

// 抓取 index.html 与 /sw-precache.json，校验所有核心资源均已成功拉取后
// 才写入新版本壳并清理旧版过期缓存；任一核心资源拉取失败时保留可用的旧缓存不动。
async function syncPrecache(cache, prefetchedIndexRes) {
  const res = prefetchedIndexRes ?? (await fetch("/index.html", { cache: "no-store" }));
  if (!res || !res.ok) return;
  const html = await res.text();
  const assets = [...html.matchAll(/(?:src|href)="(\/assets\/[^"]+)"/g)].map((m) => m[1]);
  const extras = ["/startup.js"];
  const manifestRes = await fetch("/sw-precache.json", { cache: "no-store" });
  if (!manifestRes.ok) return;
  const manifest = await manifestRes.json();
  const precache = Array.isArray(manifest?.precache) ? manifest.precache : [];
  const manifestAssets = Array.isArray(manifest?.assets) ? manifest.assets : [];
  const precacheUrls = [...new Set([...assets, ...precache, ...extras])];
  if (precache.length === 0 || precacheUrls.length === 0) return;

  // 若外壳 HTML 未变化且清单资源均已缓存，无需重复写入
  if (typeof cache.match === "function") {
    const cachedIndex = await cache.match("/index.html");
    let cachedHtml = null;
    if (cachedIndex && !cachedIndex.bodyUsed) {
      try {
        cachedHtml = await cachedIndex.clone().text();
      } catch {
        cachedHtml = null;
      }
    }
    if (cachedHtml === html) {
      const checks = await Promise.all(precacheUrls.map((u) => cache.match(u)));
      if (checks.every(Boolean)) return;
    }
  }

  const staged = await stagePrecacheUrls(cache, precacheUrls);
  // 1. 先落盘所有新版本核心资源
  await Promise.all(
    staged
      .filter((entry) => entry && entry.res !== null)
      .map((entry) => cache.put(entry.url, entry.res)),
  );
  // 2. 核心资源全部齐备后，再切换外壳 index.html 与 /
  const indexHeaders = new Headers(res.headers);
  indexHeaders.delete("content-encoding");
  indexHeaders.delete("content-length");
  const makeIndexRes = () =>
    new Response(html, {
      status: res.status,
      statusText: res.statusText,
      headers: indexHeaders,
    });
  await Promise.all([
    cache.put("/index.html", makeIndexRes()),
    cache.put("/", makeIndexRes()),
  ]);
  // 3. 最后才清理上版过期缓存，避免新版本未齐备时清空可用旧缓存
  const keep = new Set(["/", "/index.html", ...precacheUrls, ...manifestAssets]);
  const reqs = await cache.keys();
  await Promise.allSettled(
    reqs.map((r) => (keep.has(new URL(r.url).pathname) ? null : cache.delete(r))),
  );
}

function runSyncPrecache(prefetchedIndexRes) {
  if (syncInFlight) return syncInFlight;
  syncInFlight = (async () => {
    try {
      const cache = await caches.open(CACHE);
      await syncPrecache(cache, prefetchedIndexRes);
    } catch {
      // 断网或任一核心资源拉取失败：保留现有可用旧缓存不切换，不阻塞安装或导航
    } finally {
      syncInFlight = null;
    }
  })();
  return syncInFlight;
}

self.addEventListener("install", (e) => {
  e.waitUntil(
    (async () => {
      await runSyncPrecache();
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
  const isNavOrIndex =
    e.request.mode === "navigate" || url.pathname === "/" || url.pathname === "/index.html";
  e.respondWith(
    fetch(e.request)
      .then(async (res) => {
        if (res.ok) {
          if (isNavOrIndex) {
            // 新版发布但 sw.js 字节未变时，已激活的 SW 仍通过在线导航同步最新 /sw-precache.json
            const syncPromise = syncInFlight ?? runSyncPrecache(res.clone());
            if (typeof e.waitUntil === "function") e.waitUntil(syncPromise);
            return res;
          }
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
