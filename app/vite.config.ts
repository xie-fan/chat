import fs from "node:fs";
import path from "node:path";
import type { Plugin, PluginOption } from "vite";
import { defineConfig } from "vitest/config";
import react from "@vitejs/plugin-react";
import { swPrecacheManifestPlugin } from "./vite/swPrecacheManifestPlugin";

export { collectWebPrecacheManifest, swPrecacheManifestPlugin } from "./vite/swPrecacheManifestPlugin";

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

// dev 下把 /v1 代理到本机后端；Tauri/生产走登录页填写的服务器地址
// CHAT_API / CHAT_WEB_PORT 供并行 worktree 各用各的后端与端口
// VITE_APP_TARGET=web（或 --mode web）构建纯 Web 产物，编译期剔除桌面端 Tauri/ACP 宿主代码
export default defineConfig(({ command, mode }) => {
  const appTarget = process.env.VITE_APP_TARGET ?? (mode === "web" ? "web" : "desktop");
  const isDesktopTarget = appTarget !== "web";
  const plugins: PluginOption[] = [
    react(),
    criticalCssPlugin(command === "build"),
    swPrecacheManifestPlugin(),
  ];

  return {
    plugins,
    // Contrast fixtures and rendered controls must resolve identical, real
    // CSS Module class names. Keep the production CSS transform in tests too.
    test: {
      css: {
        include: [/\.module\.css(?:\?inline)?$/],
        modules: { classNameStrategy: "scoped" },
      },
    },
    define: {
      __CHAT_DEV_API_TARGET__: JSON.stringify(command === "serve" ? devApiTarget : ""),
      __IS_DESKTOP_TARGET__: JSON.stringify(isDesktopTarget),
    },
    build: {
      rollupOptions: {
        output: {
          manualChunks(id) {
            if (
              id.includes("node_modules/react/") ||
              id.includes("node_modules/react-dom/") ||
              id.includes("node_modules/scheduler/")
            ) {
              return "react-vendor";
            }
          },
        },
      },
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
  };
});
