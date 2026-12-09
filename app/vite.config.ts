import { defineConfig, type PluginOption } from "vite";
import react from "@vitejs/plugin-react";
import { swPrecacheManifestPlugin } from "./vite/swPrecacheManifestPlugin";

export { collectWebPrecacheManifest, swPrecacheManifestPlugin } from "./vite/swPrecacheManifestPlugin";

const devApiTarget = process.env.CHAT_API ?? "http://localhost:28080";

// dev 下把 /v1 代理到本机后端；Tauri/生产走登录页填写的服务器地址
// CHAT_API / CHAT_WEB_PORT 供并行 worktree 各用各的后端与端口
// VITE_APP_TARGET=web（或 --mode web）构建纯 Web 产物，编译期剔除桌面端 Tauri/ACP 宿主代码
export default defineConfig(({ command, mode }) => {
  const appTarget = process.env.VITE_APP_TARGET ?? (mode === "web" ? "web" : "desktop");
  const isDesktopTarget = appTarget !== "web";
  // 独立插件入口：后续可在此并列挂载 criticalCssPlugin 等 HTML/CSS 插件，与离线清单同时生效
  const plugins: PluginOption[] = [react(), swPrecacheManifestPlugin()];

  return {
    plugins,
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
