// Chat 最小 app-shell Service Worker（T1）：
// network-first；以 /sw-precache.json 清单摘要驱动外壳原子更新（index + 核心路由 /assets/* + /startup.js）。
// 离线 HTML 外壳由预缓存提交独占写入：
// - install 失败时不吞错、不 skipWaiting，保留已有旧工作壳，首次安装失败下次加载自动重试；
// - 普通发布若仅更新资源与清单（/sw.js 字节不变），在线导航触发后台按清单摘要原子更新，失败不覆盖旧壳且下次可重试。
// 服务端停止/不可达时回缓存打开离线界面。/v1 API 一律不缓存（数据由 localStorage 快照兜底）。
const CACHE = "chat-shell-v1";
const PRECACHE_MANIFEST_URL = "/sw-precache.json";
const SHELL_EXTRAS = ["/startup.js"];
const PRECACHE_OWNED_PATHS = new Set([
  "/",
  "/index.html",
  "/startup.js",
  PRECACHE_MANIFEST_URL,
  "/sw.js",
]);

let syncInFlight = null;

function isPrecacheOwnedRequest(request, url) {
  return request.mode === "navigate" || PRECACHE_OWNED_PATHS.has(url.pathname);
}

function isHtmlResponse(res) {
  const ct = res && res.headers && typeof res.headers.get === "function" ? res.headers.get("content-type") : "";
  return typeof ct === "string" && ct.toLowerCase().includes("text/html");
}

function manifestVersionKey(manifest, precache, manifestAssets) {
  if (typeof manifest?.version === "string" && manifest.version.length > 0) {
    return manifest.version;
  }
  return JSON.stringify({ precache, assets: manifestAssets });
}

async function readManifestResponse(res) {
  if (typeof res.text === "function") {
    const text = await res.text();
    return { text, data: JSON.parse(text) };
  }
  const data = await res.json();
  return { text: JSON.stringify(data), data };
}

function createManifestCacheResponse(manifestText) {
  if (typeof Response === "function") {
    return new Response(manifestText, {
      status: 200,
      headers: { "content-type": "application/json; charset=utf-8" },
    });
  }
  return {
    ok: true,
    status: 200,
    body: manifestText,
    text: async () => manifestText,
  };
}

async function readCachedManifestVersion(cache) {
  if (typeof cache.match !== "function") return null;
  const cachedManifest = await cache.match(PRECACHE_MANIFEST_URL);
  if (!cachedManifest) return null;
  try {
    const raw =
      typeof cachedManifest.text === "function"
        ? await cachedManifest.text()
        : typeof cachedManifest.body === "string"
          ? cachedManifest.body
          : null;
    if (!raw) return null;
    const parsed = JSON.parse(raw);
    const precache = Array.isArray(parsed?.precache) ? parsed.precache : [];
    const manifestAssets = Array.isArray(parsed?.assets) ? parsed.assets : [];
    return manifestVersionKey(parsed, precache, manifestAssets);
  } catch {
    return null;
  }
}

async function hasCompleteShell(cache, requiredUrls) {
  if (typeof cache.match !== "function") return false;
  const checks = await Promise.all([
    cache.match("/index.html"),
    cache.match("/"),
    ...requiredUrls.map((u) => cache.match(u)),
  ]);
  return checks.every(Boolean);
}

// 拉取 /sw-precache.json 与 /index.html，仅当所有核心资源全部就绪后
// 才按「带哈希资产 -> 无哈希外壳与清单 -> 清理旧版过期缓存」顺序原子提交；
// 任一环节失败时直接抛错，完全保留现有可用旧缓存不动。
async function runSyncPrecache() {
  const cache = await caches.open(CACHE);
  const manifestRes = await fetch(PRECACHE_MANIFEST_URL, { cache: "no-store" });
  if (!manifestRes.ok) {
    throw new Error(`Precache manifest fetch failed: ${manifestRes.status}`);
  }
  const { text: manifestText, data: manifest } = await readManifestResponse(manifestRes);
  const precache = Array.isArray(manifest?.precache) ? manifest.precache : [];
  const manifestAssets = Array.isArray(manifest?.assets) ? manifest.assets : [];
  if (precache.length === 0) {
    throw new Error("Precache manifest is empty");
  }

  const targetVersion = manifestVersionKey(manifest, precache, manifestAssets);
  const cachedVersion = await readCachedManifestVersion(cache);
  const requiredBaseUrls = [...new Set([...precache, ...SHELL_EXTRAS])];
  if (cachedVersion === targetVersion && (await hasCompleteShell(cache, requiredBaseUrls))) {
    return false;
  }

  const res = await fetch("/index.html", { cache: "no-store" });
  if (!res.ok) {
    throw new Error(`Precache index.html fetch failed: ${res.status}`);
  }
  const indexClone = res.clone();
  const html = await res.text();
  const assets = [...html.matchAll(/(?:src|href)="(\/assets\/[^"]+)"/g)].map((m) => m[1]);
  if (manifestAssets.length > 0 && assets.some((a) => !manifestAssets.includes(a))) {
    throw new Error("Precache manifest does not match index.html");
  }

  const precacheUrls = [...new Set([...assets, ...precache, ...SHELL_EXTRAS])];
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
  // 2. 核心资源全部齐备后，再整体切换外壳（/startup.js、/index.html、/、/sw-precache.json）
  await Promise.all([
    ...shellExtraWrites.map((entry) => cache.put(entry.url, entry.res)),
    cache.put("/index.html", indexClone.clone()),
    cache.put("/", indexClone),
    cache.put(PRECACHE_MANIFEST_URL, createManifestCacheResponse(manifestText)),
  ]);
  // 3. 最后才清理上版过期缓存，避免新版本未齐备时清空可用旧缓存
  const keep = new Set(["/", "/index.html", PRECACHE_MANIFEST_URL, ...precacheUrls, ...manifestAssets]);
  const reqs = await cache.keys();
  await Promise.allSettled(
    reqs.map((r) => (keep.has(new URL(r.url).pathname) ? null : cache.delete(r))),
  );
  return true;
}

function syncPrecache() {
  if (!syncInFlight) {
    syncInFlight = runSyncPrecache().finally(() => {
      syncInFlight = null;
    });
  }
  return syncInFlight;
}

// 安装失败不吞错、不 skipWaiting：已有旧版 SW 保持激活与旧缓存不动；
// 首次安装遇瞬时失败会中止安装，下次页面加载自动重试。
self.addEventListener("install", (e) => {
  e.waitUntil(
    (async () => {
      await syncPrecache();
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
          // 离线 HTML 与外壳关键文件由预缓存原子提交独占写入，运行期导航不覆写离线壳
          if (!precacheOwned && !isHtmlResponse(res)) {
            const copy = res.clone();
            const putPromise = caches
              .open(CACHE)
              .then((c) => c.put(e.request, copy))
              .catch(() => {});
            if (typeof e.waitUntil === "function") e.waitUntil(putPromise);
          } else if (e.request.mode === "navigate") {
            // 普通发布仅更新资源与清单（/sw.js 字节未变）时，由清单摘要驱动后台原子更新；
            // 失败时不覆盖旧壳，下次在线导航自动重试。
            const syncPromise = syncPrecache().catch(() => {});
            if (typeof e.waitUntil === "function") e.waitUntil(syncPromise);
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
