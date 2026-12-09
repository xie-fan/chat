import { createHash } from "node:crypto";
import { existsSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import type { Plugin } from "vite";

const CORE_SW_ROUTE_SUFFIXES = ["/src/ui/AuthScreen.tsx", "/src/ui/ChatScreen.tsx"];

/**
 * 独立构建插件：生成 /sw-precache.json 供 Service Worker 预缓存核心路由 chunk 及保留当前版本资产。
 * 仅在 generateBundle 阶段产清单（含内容摘要 version），不改写 index.html 或 sw.js，
 * 可与 criticalCssPlugin 等 HTML 转换插件并列生效。
 */
export function swPrecacheManifestPlugin(): Plugin {
  let publicDir = "";

  return {
    name: "chat-sw-precache-manifest",
    apply: "build",
    configResolved(config) {
      publicDir = config.publicDir;
    },
    generateBundle(_options, bundle) {
      const precache = new Set<string>();
      const allAssets = new Set<string>();
      const visited = new Set<string>();

      const addWithStaticDeps = (fileName: string) => {
        if (visited.has(fileName)) return;
        visited.add(fileName);
        const item = bundle[fileName];
        if (!item) return;
        precache.add(`/${fileName}`);
        if (item.type === "chunk") {
          for (const imp of item.imports) {
            addWithStaticDeps(imp);
          }
          const css = item.viteMetadata?.importedCss;
          if (css) {
            for (const c of css) precache.add(`/${c}`);
          }
        }
      };

      for (const [fileName, item] of Object.entries(bundle)) {
        if (fileName.startsWith("assets/")) {
          allAssets.add(`/${fileName}`);
        }
        if (item.type === "chunk") {
          const isCoreRoute =
            item.isEntry ||
            item.moduleIds.some((id) => {
              const norm = id.replace(/\\/g, "/");
              return CORE_SW_ROUTE_SUFFIXES.some((s) => norm.endsWith(s));
            });
          if (isCoreRoute) {
            addWithStaticDeps(fileName);
          }
        }
      }

      const sortedPrecache = [...precache].sort();
      const sortedAssets = [...allAssets].sort();
      const digest = createHash("sha256");
      digest.update(JSON.stringify({ precache: sortedPrecache, assets: sortedAssets }));
      const indexAsset = bundle["index.html"];
      if (indexAsset && indexAsset.type === "asset") {
        digest.update(
          typeof indexAsset.source === "string"
            ? indexAsset.source
            : Buffer.from(indexAsset.source),
        );
      }
      if (publicDir) {
        const startupPath = resolve(publicDir, "startup.js");
        if (existsSync(startupPath)) {
          digest.update(readFileSync(startupPath));
        }
      }
      const version = digest.digest("hex").slice(0, 16);

      this.emitFile({
        type: "asset",
        fileName: "sw-precache.json",
        source: JSON.stringify(
          {
            version,
            precache: sortedPrecache,
            assets: sortedAssets,
          },
          null,
          2,
        ),
      });
    },
  };
}
