// @chat-hook-notify v1
import { readFileSync, writeSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

function readConfig() {
  const dir = path.dirname(fileURLToPath(import.meta.url));
  return readFileSync(path.join(dir, "local-mcp.json"), "utf8");
}

function option(name) {
  const index = process.argv.indexOf(name, 2);
  const value = index < 0 ? "" : process.argv[index + 1]?.trim() ?? "";
  return value.startsWith("--") ? "" : value;
}

async function readInput() {
  if (process.stdin.isTTY) return {};
  const chunks = [];
  let size = 0;
  const timer = setTimeout(() => process.stdin.destroy(), 750);
  try {
    for await (const chunk of process.stdin) {
      size += chunk.length;
      if (size > 512 * 1024) return {};
      chunks.push(chunk);
    }
    const input = JSON.parse(Buffer.concat(chunks).toString("utf8"));
    return input && typeof input === "object" && !Array.isArray(input) ? input : {};
  } catch {
    return {};
  } finally {
    clearTimeout(timer);
  }
}

try {
  await notify(option("--harness"), option("--kind"), await readInput(), option("--event"));
} finally {
  try {
    if (process.argv.includes("--antigravity")) writeSync(1, "{}\n");
  } finally {
    process.exit(0);
  }
}
