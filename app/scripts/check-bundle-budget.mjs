import { readdirSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import { gzipSync } from "node:zlib";

const MAX_INITIAL_GZIP_BYTES = Number(process.env.WEB_JS_BUDGET_BYTES ?? 100 * 1024);
const distDir = resolve(process.cwd(), "dist");
const assetsDir = resolve(distDir, "assets");
const indexHtmlPath = resolve(distDir, "index.html");

const FORBIDDEN_MARKERS = [
  { name: "AcpWorkspaceView", pattern: /AcpWorkspaceView|本机直连 Agent（仅桌面端）/ },
  { name: "acpHost", pattern: /acp_host_pair_status|acp_host_local_policy|chat_acp_local_host_v1:/ },
  { name: "hostBridge", pattern: /host_list_agents|仅桌面客户端支持本机宿主直连操作/ },
  { name: "AutostartSetting", pattern: /plugin:autostart|开机自启/ },
  { name: "UpdateSetting", pattern: /download_update_apk|check_install_permission/ },
  { name: "@tauri-apps/*", pattern: /@tauri-apps\/|__TAURI_IPC__|plugin:opener/ },
];

function fmtKb(bytes) {
  return `${(bytes / 1024).toFixed(2)} KB`;
}

const html = readFileSync(indexHtmlPath, "utf8");
const initialJsPaths = new Set();
for (const match of html.matchAll(/(?:src|href)="(\/assets\/[^"]+\.js)"/g)) {
  initialJsPaths.add(match[1]);
}

if (initialJsPaths.size === 0) {
  console.error("[bundle-budget] ERROR: No initial JS assets found in dist/index.html");
  process.exit(1);
}

let totalRaw = 0;
let totalGzip = 0;
const breakdown = [];

for (const assetPath of initialJsPaths) {
  const fullPath = resolve(distDir, assetPath.slice(1));
  const buf = readFileSync(fullPath);
  const gz = gzipSync(buf, { level: 9 }).length;
  totalRaw += buf.length;
  totalGzip += gz;
  breakdown.push({ assetPath, raw: buf.length, gz });
}

console.log("[bundle-budget] Initial web JS chunks (from dist/index.html):");
for (const item of breakdown) {
  console.log(`  - ${item.assetPath}: ${fmtKb(item.raw)} raw / ${fmtKb(item.gz)} gzip`);
}
console.log(
  `[bundle-budget] Total initial JS: ${fmtKb(totalRaw)} raw / ${fmtKb(totalGzip)} gzip (budget: ${fmtKb(MAX_INITIAL_GZIP_BYTES)})`,
);

let failed = false;

if (totalGzip > MAX_INITIAL_GZIP_BYTES) {
  console.error(
    `[bundle-budget] FAIL: Initial gzipped JS (${fmtKb(totalGzip)}) exceeds budget (${fmtKb(MAX_INITIAL_GZIP_BYTES)})`,
  );
  failed = true;
}

const assetFiles = readdirSync(assetsDir).filter((f) => f.endsWith(".js"));
for (const file of assetFiles) {
  const content = readFileSync(resolve(assetsDir, file), "utf8");
  for (const { name, pattern } of FORBIDDEN_MARKERS) {
    if (pattern.test(content)) {
      console.error(`[bundle-budget] FAIL: Forbidden desktop/Tauri code (${name}) found in dist/assets/${file}`);
      failed = true;
    }
  }
}

if (failed) {
  process.exit(1);
}

console.log(
  `[bundle-budget] PASS: Initial gzipped JS (${fmtKb(totalGzip)}) is within budget and zero desktop/Tauri modules found across ${assetFiles.length} JS chunks.`,
);
