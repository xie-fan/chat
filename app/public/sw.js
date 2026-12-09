// Chat 最小 app-shell Service Worker（T1）：
// network-first；以 /sw-precache.json 清单摘要驱动独立版本缓存原子切换（index + Web 预缓存 /assets/* + /startup.js）。
// 离线 HTML 外壳由预缓存提交独占写入：
// - 每次更新先写入独立的版本缓存（chat-shell-release-<version>），校验齐全后再切换单一活动版本标记；
// - 任一拉取或写入被拒绝时自动清理未激活的版本缓存，完全保留旧活动版本不受影响，杜绝混合版本；
// - install 失败时不吞错、不 skipWaiting，保留已有旧工作壳，首次安装失败下次加载自动重试；
// - 普通发布若仅更新资源、Critical CSS 或清单（/sw.js 字节不变），在线导航触发后台按清单摘要原子更新，失败不覆盖旧壳且下次可重试；
// - 预缓存采用受限并发并立即消费响应体，避免 HTTP/1.1 同源连接池死锁。
// 服务端停止/不可达时回缓存打开离线界面。/v1 API 一律不缓存（数据由 localStorage 快照兜底）。
const LEGACY_CACHE = "chat-shell-v1";
const LEGACY_CACHES = new Set([LEGACY_CACHE]);
const META_CACHE = "chat-shell-meta-v1";
const VERSION_CACHE_PREFIX = "chat-shell-release-";
const ACTIVE_VERSION_URL = "/__sw_active_version__";
const PRECACHE_MANIFEST_URL = "/sw-precache.json";
const SHELL_EXTRAS = ["/startup.js"];
const PRECACHE_CONCURRENCY = 4;
const PRECACHE_OWNED_PATHS = new Set([
  "/",
  "/index.html",
  "/startup.js",
  PRECACHE_MANIFEST_URL,
  ACTIVE_VERSION_URL,
  "/sw.js",
]);

let syncInFlight = null;
const verifiedClientVersions = new Map();

function normalizeClientId(clientId) {
  return typeof clientId === "string" && clientId.length > 0 ? clientId : null;
}

function isPrecacheOwnedRequest(request, url) {
  return request.mode === "navigate" || PRECACHE_OWNED_PATHS.has(url.pathname);
}

function isHtmlResponse(res) {
  const ct = res && res.headers && typeof res.headers.get === "function" ? res.headers.get("content-type") : "";
  return typeof ct === "string" && ct.toLowerCase().includes("text/html");
}

function isHtmlAppShell(res, html) {
  const ct = res && res.headers && typeof res.headers.get === "function" ? res.headers.get("content-type") : "";
  const hasCt = typeof ct === "string" && ct.length > 0;
  if (hasCt && !ct.toLowerCase().includes("text/html") && !ct.toLowerCase().startsWith("text/plain")) {
    return false;
  }
  const trimmed = typeof html === "string" ? html.trimStart() : "";
  if (!trimmed || trimmed.startsWith("{") || trimmed.startsWith("[")) return false;
  return /<(!doctype\s+html|html\b|head\b|body\b|script\b)|id=["']root["']/i.test(trimmed);
}

function isOwnedCacheName(cacheName) {
  return (
    typeof cacheName === "string" &&
    (cacheName === META_CACHE ||
      LEGACY_CACHES.has(cacheName) ||
      cacheName.startsWith(VERSION_CACHE_PREFIX))
  );
}

async function navigationMatchesActiveRelease(navigationResponse, activeCache, expectedHtml = null) {
  if (!navigationResponse) return false;
  try {
    const navHtml = await readResponseText(navigationResponse);
    if (!isHtmlAppShell(navigationResponse, navHtml)) return false;
    let activeHtml = expectedHtml;
    if (typeof activeHtml !== "string" || activeHtml.length === 0) {
      if (!activeCache || typeof activeCache.match !== "function") return false;
      const cachedIndex = await activeCache.match("/index.html");
      activeHtml = await readResponseText(cachedIndex);
    }
    if (typeof activeHtml !== "string" || activeHtml.length === 0) return false;
    return navHtml === activeHtml;
  } catch {
    return false;
  }
}

async function evictStaleCaches(
  activeCacheName,
  { activeVersion = null, verifiedClientId = null } = {},
) {
  if (typeof caches.keys !== "function" || typeof caches.delete !== "function") return;
  const normalizedVerifiedId = normalizeClientId(verifiedClientId);
  if (normalizedVerifiedId && activeVersion) {
    verifiedClientVersions.set(normalizedVerifiedId, activeVersion);
  }
  let windowClients = [];
  if (self.clients && typeof self.clients.matchAll === "function") {
    try {
      windowClients = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
    } catch {
      return;
    }
  }
  const liveIds = new Set(windowClients.map((c) => normalizeClientId(c?.id)).filter(Boolean));
  for (const id of verifiedClientVersions.keys()) {
    if (!liveIds.has(id) && id !== normalizedVerifiedId) {
      verifiedClientVersions.delete(id);
    }
  }
  if (windowClients.length > 0) {
    if (!activeVersion) return;
    const allClientsOnActiveVersion = windowClients.every((c) => {
      const id = normalizeClientId(c?.id);
      return Boolean(id) && verifiedClientVersions.get(id) === activeVersion;
    });
    if (!allClientsOnActiveVersion) return;
  }
  const keepCaches = new Set([META_CACHE]);
  if (activeCacheName) keepCaches.add(activeCacheName);
  const allCacheKeys = await caches.keys();
  await Promise.allSettled(
    allCacheKeys
      .filter((k) => isOwnedCacheName(k) && !keepCaches.has(k))
      .map((k) => caches.delete(k)),
  );
}

// Vite emits content-hashed filenames. Never borrow stable entry paths or
// ordinary responses from another release (e.g. startup.js and navigation).
function isVersionedAssetPath(pathname) {
  return /^\/assets\/[^/]+-[A-Za-z0-9_-]{8,}\.[^/]+$/.test(pathname);
}

async function matchCachedAsset(request, pathname) {
  const activeCache = await openActiveCache();
  const activeHit = activeCache ? await activeCache.match(request) : null;
  if (activeHit) return activeHit;
  if (!isVersionedAssetPath(pathname) || typeof caches.keys !== "function") {
    return null;
  }
  const keys = await caches.keys();
  for (const key of keys) {
    if (!LEGACY_CACHES.has(key) && !key.startsWith(VERSION_CACHE_PREFIX)) continue;
    const cache = await caches.open(key);
    const hit = cache && typeof cache.match === "function" ? await cache.match(request) : null;
    if (hit) return hit;
  }
  return null;
}

function hashString(str) {
  let h1 = 0x811c9dc5;
  let h2 = 0x9e3779b9;
  for (let i = 0; i < str.length; i++) {
    const c = str.charCodeAt(i);
    h1 = Math.imul(h1 ^ c, 0x01000193) >>> 0;
    h2 = Math.imul(h2 ^ c, 0x85ebca6b) >>> 0;
  }
  return h1.toString(16).padStart(8, "0") + h2.toString(16).padStart(8, "0");
}

async function sha256Hex(str) {
  if (
    typeof crypto !== "undefined" &&
    crypto &&
    crypto.subtle &&
    typeof crypto.subtle.digest === "function" &&
    typeof TextEncoder === "function"
  ) {
    const bytes = new TextEncoder().encode(str);
    const digest = await crypto.subtle.digest("SHA-256", bytes);
    return Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, "0")).join("");
  }
  return null;
}

function manifestVersionKey(manifest, precache, manifestAssets) {
  if (typeof manifest?.version === "string" && manifest.version.length > 0) {
    return manifest.version;
  }
  return hashString(JSON.stringify({ precache, assets: manifestAssets }));
}

function versionCacheName(version) {
  const safe = String(version).replace(/[^a-zA-Z0-9._-]/g, "_");
  return `${VERSION_CACHE_PREFIX}${safe}`;
}

function cloneResponse(res) {
  return typeof res?.clone === "function" ? res.clone() : res;
}

async function readManifestResponse(res) {
  if (typeof res.text === "function") {
    const text = await res.text();
    return { text, data: JSON.parse(text) };
  }
  const data = await res.json();
  return { text: JSON.stringify(data), data };
}

function createJsonCacheResponse(jsonText) {
  if (typeof Response === "function") {
    return new Response(jsonText, {
      status: 200,
      headers: { "content-type": "application/json; charset=utf-8" },
    });
  }
  return {
    ok: true,
    status: 200,
    body: jsonText,
    text: async () => jsonText,
  };
}

async function readResponseText(res) {
  if (!res) return null;
  const target = cloneResponse(res);
  if (typeof target.text === "function") return target.text();
  if (typeof target.body === "string") return target.body;
  return null;
}

async function readActiveRelease() {
  const metaCache = await caches.open(META_CACHE);
  if (typeof metaCache.match !== "function") return null;
  const marker = await metaCache.match(ACTIVE_VERSION_URL);
  if (!marker) return null;
  try {
    const raw = await readResponseText(marker);
    if (!raw) return null;
    const parsed = JSON.parse(raw);
    if (
      typeof parsed?.version === "string" &&
      parsed.version.length > 0 &&
      typeof parsed?.cacheName === "string" &&
      parsed.cacheName.length > 0
    ) {
      return { version: parsed.version, cacheName: parsed.cacheName };
    }
    return null;
  } catch {
    return null;
  }
}

async function openActiveCache() {
  const active = await readActiveRelease();
  if (active) {
    return caches.open(active.cacheName);
  }
  // 兼容从旧单缓存 chat-shell-v1 升级期间尚未写入活动版本标记的场景
  if (typeof caches.keys === "function") {
    const keys = await caches.keys();
    if (keys.includes(LEGACY_CACHE)) {
      return caches.open(LEGACY_CACHE);
    }
  }
  return null;
}

async function hasCompleteShell(cache, requiredUrls) {
  if (!cache || typeof cache.match !== "function") return false;
  const checks = await Promise.all([
    cache.match("/index.html"),
    cache.match("/"),
    cache.match(PRECACHE_MANIFEST_URL),
    ...requiredUrls.map((u) => cache.match(u)),
  ]);
  return checks.every(Boolean);
}

async function fetchStagedAsset(prevCache, u) {
  // 内容哈希资源若已在当前活动缓存中可直接复用，避免重复拉取
  if (u.startsWith("/assets/") && prevCache && typeof prevCache.match === "function") {
    const existing = await prevCache.match(u);
    if (existing && !isHtmlResponse(existing)) return { url: u, res: cloneResponse(existing) };
  }
  const assetRes = await fetch(u, { cache: "no-store" });
  if (!assetRes.ok) {
    throw new Error(`Precache fetch failed for ${u}: ${assetRes.status}`);
  }
  if (isHtmlResponse(assetRes)) {
    throw new Error(`Precache asset returned HTML: ${u}`);
  }
  // 立即消费响应体释放 HTTP/1.1 连接，避免并发预缓存占满同源连接池导致死锁
  if (typeof assetRes.arrayBuffer === "function" && typeof Response === "function") {
    const buf = await assetRes.arrayBuffer();
    const headers = typeof Headers === "function" ? new Headers(assetRes.headers) : undefined;
    if (headers) {
      headers.delete("content-encoding");
      headers.delete("content-length");
    }
    return {
      url: u,
      res: new Response(buf, {
        status: assetRes.status ?? 200,
        statusText: assetRes.statusText ?? "",
        headers,
      }),
    };
  }
  return { url: u, res: assetRes };
}

async function stagePrecacheUrls(prevCache, urls) {
  const staged = new Array(urls.length);
  let nextIdx = 0;
  let failed = false;
  const worker = async () => {
    while (!failed) {
      const idx = nextIdx++;
      if (idx >= urls.length) return;
      try {
        staged[idx] = await fetchStagedAsset(prevCache, urls[idx]);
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

// 拉取 /sw-precache.json 与 /index.html，先写入独立的版本缓存并校验齐全，
// 再在 META_CACHE 中原子切换单一活动版本标记，最后清理旧版过期缓存；
// 任一拉取、写入或校验失败时清理未激活的版本缓存并抛错，完全保留旧活动版本不动。
async function runSyncPrecache({ navigationResponse = null, navigationClientId = null } = {}) {
  const navClientId = normalizeClientId(navigationClientId);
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
  const requiredBaseUrls = [...new Set([...precache, ...SHELL_EXTRAS])];
  const active = await readActiveRelease();
  if (active && active.version === targetVersion) {
    const activeCache = await caches.open(active.cacheName);
    if (await hasCompleteShell(activeCache, requiredBaseUrls)) {
      const matched = await navigationMatchesActiveRelease(
        navigationResponse,
        activeCache,
      );
      if (!matched && navClientId) {
        verifiedClientVersions.delete(navClientId);
      }
      await evictStaleCaches(active.cacheName, {
        activeVersion: active.version,
        verifiedClientId: matched ? navClientId : null,
      });
      return false;
    }
  }

  const res = await fetch("/index.html", { cache: "no-store" });
  if (!res.ok) {
    throw new Error(`Precache index.html fetch failed: ${res.status}`);
  }
  const canReconstructResponse = typeof Response === "function" && res instanceof Response;
  const indexClone = !canReconstructResponse ? cloneResponse(res) : null;
  const html = await res.text();
  if (!isHtmlAppShell(res, html)) {
    throw new Error("Precache index.html is not a valid HTML app shell");
  }
  if (typeof manifest?.indexHash === "string" && manifest.indexHash.length > 0) {
    const expectedHash = manifest.indexHash.toLowerCase();
    const actualHash = await sha256Hex(html);
    if (
      actualHash &&
      actualHash !== expectedHash &&
      !(expectedHash.length < actualHash.length && actualHash.startsWith(expectedHash))
    ) {
      throw new Error("Precache manifest indexHash does not match index.html");
    }
  }
  const assets = [...html.matchAll(/(?:src|href)="(\/assets\/[^"]+)"/g)].map((m) => m[1]);
  if (manifestAssets.length > 0 && assets.some((a) => !manifestAssets.includes(a))) {
    throw new Error("Precache manifest does not match index.html");
  }

  let makeIndexRes;
  if (canReconstructResponse) {
    const indexHeaders = typeof Headers === "function" ? new Headers(res.headers) : undefined;
    if (indexHeaders) {
      indexHeaders.delete("content-encoding");
      indexHeaders.delete("content-length");
    }
    makeIndexRes = () =>
      new Response(html, {
        status: res.status ?? 200,
        statusText: res.statusText ?? "",
        headers: indexHeaders,
      });
  } else {
    makeIndexRes = () => cloneResponse(indexClone);
  }

  const precacheUrls = [...new Set([...assets, ...precache, ...SHELL_EXTRAS])];
  const prevCache = await openActiveCache();
  const staged = await stagePrecacheUrls(prevCache, precacheUrls);

  // 继承上一版本中运行期已缓存且仍属于当前版本的带哈希按需资产
  const precacheSet = new Set(precacheUrls);
  const carriedRuntimeAssets = [];
  if (prevCache && typeof prevCache.match === "function") {
    for (const assetUrl of manifestAssets) {
      if (precacheSet.has(assetUrl) || !assetUrl.startsWith("/assets/")) continue;
      const existing = await prevCache.match(assetUrl);
      if (existing && !isHtmlResponse(existing)) {
        carriedRuntimeAssets.push({ url: assetUrl, res: cloneResponse(existing) });
      }
    }
  }

  const baseCacheName = versionCacheName(targetVersion);
  const stageCacheName =
    active?.cacheName === baseCacheName ? `${baseCacheName}-${Date.now()}` : baseCacheName;
  if (stageCacheName !== active?.cacheName && typeof caches.delete === "function") {
    await caches.delete(stageCacheName).catch(() => {});
  }

  try {
    // 1. 先完整写入独立的版本缓存（绝不就地改写当前活动版本缓存）；
    //    等待所有并行写入全部 settle 后再检查失败，避免失败清理与在途写入竞态。
    const stageCache = await caches.open(stageCacheName);
    const writeResults = await Promise.allSettled([
      ...staged.map((entry) => stageCache.put(entry.url, entry.res)),
      ...carriedRuntimeAssets.map((entry) => stageCache.put(entry.url, entry.res)),
      stageCache.put("/index.html", makeIndexRes()),
      stageCache.put("/", makeIndexRes()),
      stageCache.put(PRECACHE_MANIFEST_URL, createJsonCacheResponse(manifestText)),
    ]);
    const firstRejected = writeResults.find((r) => r.status === "rejected");
    if (firstRejected) {
      throw firstRejected.reason;
    }

    // 2. 校验独立版本缓存内所有必需键齐全
    const verified = await hasCompleteShell(stageCache, precacheUrls);
    if (!verified) {
      throw new Error("Precache verification failed: incomplete version cache");
    }

    // 3. 单一原子提交：切换活动版本标记
    const metaCache = await caches.open(META_CACHE);
    await metaCache.put(
      ACTIVE_VERSION_URL,
      createJsonCacheResponse(
        JSON.stringify({ version: targetVersion, cacheName: stageCacheName }),
      ),
    );
  } catch (err) {
    if (typeof caches.delete === "function") {
      await caches.delete(stageCacheName).catch(() => {});
    }
    throw err;
  }

  // 4. 活动版本已切换后，仅清理本应用旧版本与遗留缓存（不触碰同源其他应用缓存），
  //    且仅在核对所有存活窗口身份均已加载活动版本（或无存活窗口）时执行：
  //    - install/activate 期间或窗口身份未知时，只要存在存活窗口就保留旧缓存；
  //    - 在线 HTML 导航触发同步时，必须确认该导航实际返回了活动版本 HTML 并核对 resultingClientId，
  //      若触发更新的新标签已关闭、仅剩未刷新的旧标签，仍保留旧版缓存。
  const matched = await navigationMatchesActiveRelease(navigationResponse, null, html);
  if (!matched && navClientId) {
    verifiedClientVersions.delete(navClientId);
  }
  await evictStaleCaches(stageCacheName, {
    activeVersion: targetVersion,
    verifiedClientId: matched ? navClientId : null,
  });
  return true;
}

function syncPrecache({ navigationResponse = null, navigationClientId = null } = {}) {
  const navClientId = normalizeClientId(navigationClientId);
  if (!syncInFlight) {
    syncInFlight = runSyncPrecache({
      navigationResponse,
      navigationClientId: navClientId,
    }).finally(() => {
      syncInFlight = null;
    });
    return syncInFlight;
  }
  if (navigationResponse) {
    return syncInFlight.then(async (result) => {
      const active = await readActiveRelease();
      if (active?.cacheName) {
        const activeCache = await caches.open(active.cacheName);
        const matched = await navigationMatchesActiveRelease(
          navigationResponse,
          activeCache,
        );
        if (!matched && navClientId) {
          verifiedClientVersions.delete(navClientId);
        }
        await evictStaleCaches(active.cacheName, {
          activeVersion: active.version,
          verifiedClientId: matched ? navClientId : null,
        });
      }
      return result;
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
    (async () => {
      const active = await readActiveRelease();
      await evictStaleCaches(active?.cacheName, {
        activeVersion: active?.version ?? null,
      });
      await self.clients.claim();
    })(),
  );
});

async function cachedShell() {
  const cache = await openActiveCache();
  if (!cache) return null;
  return (await cache.match("/index.html")) ?? (await cache.match("/")) ?? null;
}

self.addEventListener("fetch", (e) => {
  const url = new URL(e.request.url);
  if (e.request.method !== "GET" || url.origin !== location.origin) return;
  if (url.pathname.startsWith("/v1/")) return;
  const precacheOwned = isPrecacheOwnedRequest(e.request, url);
  e.respondWith(
    fetch(e.request)
      .then(async (res) => {
        // A served-but-retired hash often gets a 404 or SPA HTML response,
        // not a failed network request. Live old clients still need its bytes.
        if (!precacheOwned && isVersionedAssetPath(url.pathname) &&
            (res.status === 404 || res.status === 410 || res.status >= 500 || isHtmlResponse(res))) {
          const hit = await matchCachedAsset(e.request, url.pathname);
          if (hit) return hit;
        }
        if (res.ok) {
          // 离线 HTML 与外壳关键文件由预缓存原子提交独占写入，运行期导航不覆写离线壳
          if (!precacheOwned && !isHtmlResponse(res)) {
            const copy = res.clone();
            const putPromise = openActiveCache()
              .then((c) => (c ? c.put(e.request, copy) : undefined))
              .catch(() => {});
            if (typeof e.waitUntil === "function") e.waitUntil(putPromise);
          } else if (e.request.mode === "navigate" && isHtmlResponse(res)) {
            // 普通发布仅更新资源、Critical CSS 或清单（/sw.js 字节未变）时，由清单摘要驱动后台原子更新；
            // 仅在确认是 HTML 导航响应时触发，避免访问 /sw-precache.json 等非 HTML 路径触发或污染外壳缓存。
            // 传入导航响应副本与 resultingClientId，仅在确认所有存活窗口均已加载活动版本 HTML 后才清理旧缓存。
            const navCopy = cloneResponse(res);
            const syncPromise = syncPrecache({
              navigationResponse: navCopy,
              navigationClientId: normalizeClientId(e.resultingClientId),
            }).catch(() => {});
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
        const hit = await matchCachedAsset(e.request, url.pathname);
        if (hit) return hit;
        return Response.error();
      }),
  );
});
