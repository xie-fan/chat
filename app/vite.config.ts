import { defineConfig, type Plugin } from "vite";
import react from "@vitejs/plugin-react";

const devApiTarget = process.env.CHAT_API ?? "http://localhost:28080";

const CORE_SW_ROUTE_SUFFIXES = ["/src/ui/AuthScreen.tsx", "/src/ui/ChatScreen.tsx"];

/** 生成 /sw-precache.json 供 Service Worker 在 install 时预缓存核心路由 chunk 及保留当前版本资产 */
function swPrecacheManifestPlugin(): Plugin {
  return {
    name: "chat-sw-precache-manifest",
    apply: "build",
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

      this.emitFile({
        type: "asset",
        fileName: "sw-precache.json",
        source: JSON.stringify(
          {
            precache: [...precache].sort(),
            assets: [...allAssets].sort(),
          },
          null,
          2,
        ),
      });
    },
  };
}

// dev 下把 /v1 代理到本机后端；Tauri/生产走登录页填写的服务器地址
// CHAT_API / CHAT_WEB_PORT 供并行 worktree 各用各的后端与端口
// VITE_APP_TARGET=web（或 --mode web）构建纯 Web 产物，编译期剔除桌面端 Tauri/ACP 宿主代码
export default defineConfig(({ command, mode }) => {
  const appTarget = process.env.VITE_APP_TARGET ?? (mode === "web" ? "web" : "desktop");
  const isDesktopTarget = appTarget !== "web";

  return {
    plugins: [react(), swPrecacheManifestPlugin()],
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
