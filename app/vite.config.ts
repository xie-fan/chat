import fs from "node:fs";
import path from "node:path";
import { defineConfig, type Plugin } from "vite";
import react from "@vitejs/plugin-react";

const devApiTarget = process.env.CHAT_API ?? "http://localhost:28080";
const criticalCssPath = path.resolve(__dirname, "src/styles/critical.css");

function minifyCss(css: string): string {
  return css
    .replace(/\/\*[\s\S]*?\*\//g, "")
    .replace(/\s+/g, " ")
    .replace(/\s*([{}:;,])\s*/g, "$1")
    .replace(/;}/g, "}")
    .trim();
}

function criticalCssPlugin(isBuild: boolean): Plugin {
  return {
    name: "chat-critical-css",
    configureServer(server) {
      server.watcher.add(criticalCssPath);
    },
    transformIndexHtml: {
      order: "post",
      handler(html) {
        const rawCss = fs.readFileSync(criticalCssPath, "utf8");
        const inlinedCss = isBuild ? minifyCss(rawCss) : rawCss.trim();

        let nextHtml = html.replace(
          /<style>[\s\S]*?<\/style>/,
          `<style>${inlinedCss}</style>`,
        );

        if (isBuild) {
          // Convert render-blocking stylesheet links into non-blocking async links.
          // /startup.js flips media="print" -> "all" once loaded (CSP script-src 'self' safe).
          // href="/assets/..." stays intact so /sw.js continues to precache all assets.
          nextHtml = nextHtml.replace(
            /<link rel="stylesheet"([^>]*?)href="(\/assets\/[^"]+\.css)"([^>]*?)>/g,
            (_match, before: string, href: string, after: string) =>
              `<link rel="stylesheet"${before}href="${href}"${after} media="print" data-async-css><noscript><link rel="stylesheet"${before}href="${href}"${after}></noscript>`,
          );
        }

        return nextHtml;
      },
    },
  };
}

interface BundleChunkLike {
  type: "chunk";
  fileName: string;
  isEntry: boolean;
  facadeModuleId?: string | null;
  moduleIds?: string[];
  viteMetadata?: { importedCss?: Set<string> };
}

interface BundleAssetLike {
  type: "asset";
  fileName: string;
}

type BundleItemLike = BundleChunkLike | BundleAssetLike;

function isDesktopOnlyChunk(chunk: BundleChunkLike): boolean {
  if (/(?:^|\/)Acp(?:WorkspaceView|TurnView)-/.test(chunk.fileName)) return true;
  if (
    chunk.facadeModuleId &&
    /[\\/]src[\\/]ui[\\/]acp[\\/]Acp(?:WorkspaceView|TurnView)\./.test(chunk.facadeModuleId)
  ) {
    return true;
  }
  const mods = chunk.moduleIds ?? [];
  if (
    mods.length > 0 &&
    mods.every((id) => /[\\/]node_modules[\\/]@tauri-apps[\\/]/.test(id))
  ) {
    return true;
  }
  return false;
}

export function collectWebPrecacheAssets(
  bundle: Record<string, BundleItemLike>,
): string[] {
  const entryCss = new Set<string>();
  const excludedCss = new Set<string>();
  const included = new Set<string>();

  for (const item of Object.values(bundle)) {
    if (item.type !== "chunk") continue;
    const cssSet = item.viteMetadata?.importedCss;
    if (item.isEntry) {
      if (cssSet) for (const css of cssSet) entryCss.add(css);
      continue;
    }
    if (isDesktopOnlyChunk(item)) {
      if (cssSet) for (const css of cssSet) excludedCss.add(css);
      continue;
    }
    included.add(`/${item.fileName}`);
    if (cssSet) {
      for (const css of cssSet) {
        if (!entryCss.has(css)) included.add(`/${css}`);
      }
    }
  }

  for (const item of Object.values(bundle)) {
    if (item.type !== "asset" || !item.fileName.endsWith(".css")) continue;
    if (entryCss.has(item.fileName) || excludedCss.has(item.fileName)) continue;
    if (/(?:^|\/)(?:index|Acp(?:WorkspaceView|TurnView))-/.test(item.fileName)) continue;
    included.add(`/${item.fileName}`);
  }

  return Array.from(included).sort();
}

export function injectSwPrecacheList(swSource: string, assets: string[]): string {
  const marker = "const PRECACHE_LAZY_ASSETS = [];";
  if (!swSource.includes(marker)) {
    throw new Error("sw.js is missing PRECACHE_LAZY_ASSETS placeholder");
  }
  return swSource.replace(marker, `const PRECACHE_LAZY_ASSETS = ${JSON.stringify(assets)};`);
}

function swPrecachePlugin(): Plugin {
  let outDir = path.resolve(__dirname, "dist");
  let precacheAssets: string[] = [];

  return {
    name: "chat-sw-precache",
    apply: "build",
    configResolved(config) {
      outDir = path.resolve(config.root, config.build.outDir);
    },
    generateBundle(_options, bundle) {
      precacheAssets = collectWebPrecacheAssets(
        bundle as unknown as Record<string, BundleItemLike>,
      );
    },
    closeBundle() {
      const swPath = path.join(outDir, "sw.js");
      if (!fs.existsSync(swPath)) return;
      const swSource = fs.readFileSync(swPath, "utf8");
      fs.writeFileSync(swPath, injectSwPrecacheList(swSource, precacheAssets), "utf8");
    },
  };
}

// dev 下把 /v1 代理到本机后端；Tauri/生产走登录页填写的服务器地址
// CHAT_API / CHAT_WEB_PORT 供并行 worktree 各用各的后端与端口
export default defineConfig(({ command }) => ({
  plugins: [react(), criticalCssPlugin(command === "build"), swPrecachePlugin()],
  define: {
    __CHAT_DEV_API_TARGET__: JSON.stringify(command === "serve" ? devApiTarget : ""),
  },
  server: {
    port: Number(process.env.CHAT_WEB_PORT ?? 5173),
    // Windows 上 Node 默认只监听 ::1，走 127.0.0.1 的浏览器（如 Claude 预览面板）连不上
    host: "127.0.0.1",
    proxy: {
      "/v1": {
        target: devApiTarget,
        changeOrigin: true,
        ws: true,
      },
    },
  },
}));
