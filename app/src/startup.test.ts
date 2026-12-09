// @vitest-environment happy-dom
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { gzipSync } from "node:zlib";
import { expect, it, vi } from "vitest";
import html from "../index.html?raw";
import startupScript from "../public/startup.js?raw";
import config from "../src-tauri/tauri.conf.json";
import macConfig from "../src-tauri/tauri.macos.conf.json";

const criticalCss = readFileSync(resolve(process.cwd(), "src/styles/critical.css"), "utf8");

it("reveals the desktop window from the loading HTML without the React entry point", () => {
  const page = new DOMParser().parseFromString(html, "text/html");
  const placeholder = page.querySelector("#startup");
  const reveal = placeholder?.parentElement?.nextElementSibling;
  expect(placeholder?.textContent).toBe("正在启动 Chat…");
  expect(reveal?.tagName).toBe("SCRIPT");
  // 外链脚本满足 server WEB_CSP 与 Tauri CSP 的 script-src 'self'，避免内联脚本被拦截
  expect(reveal?.getAttribute("src")).toBe("/startup.js");
  expect(reveal?.textContent?.trim()).toBe("");
  expect(reveal?.nextElementSibling?.getAttribute("type")).toBe("module");

  const run = new Function("window", "navigator", startupScript);
  const invoke = vi.fn().mockResolvedValue(undefined);
  const native = { __TAURI_INTERNALS__: { invoke } };
  run({}, { userAgent: "Linux" });
  run(native, { userAgent: "Android" });
  expect(invoke).not.toHaveBeenCalled();
  for (const userAgent of ["Windows NT", "Linux", "Mac OS X"]) {
    run(native, { userAgent });
  }
  expect(invoke.mock.calls).toEqual(Array.from({ length: 3 }, () => ["show_startup_window"]));
});

it("uses the macOS window background before the loading HTML paints", () => {
  expect(config.app.macOSPrivateApi).toBe(true);
  expect(macConfig.app.windows[0]).toMatchObject({
    visible: false,
    backgroundColor: "#f8fafc",
  });
});

it("keeps inline critical CSS well under the 14 KB gzipped budget and covers theme, auth, and shell primitives", () => {
  expect(gzipSync(criticalCss).byteLength).toBeLessThan(14 * 1024);
  expect(criticalCss).toContain(":root");
  expect(criticalCss).toContain(':root[data-theme="dark"]');
  expect(criticalCss).toContain("#startup");
  expect(criticalCss).toContain(".boot");
  expect(criticalCss).toContain('[data-critical="shell"]');
  expect(criticalCss).toContain(".auth-showcase");
  expect(criticalCss).toContain(".auth-submit");
});

it("activates non-blocking async stylesheets via startup.js without inline event handlers", () => {
  const link = document.createElement("link");
  link.rel = "stylesheet";
  link.href = "/assets/index-test.css";
  link.media = "print";
  link.setAttribute("data-async-css", "");
  document.head.appendChild(link);
  try {
    const run = new Function("window", "navigator", "document", startupScript);
    run({}, { userAgent: "Linux" }, document);
    expect(link.media).toBe("print");
    link.dispatchEvent(new Event("load"));
    expect(link.media).toBe("all");
  } finally {
    link.remove();
  }
});
