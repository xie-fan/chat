import { createHash } from "node:crypto";
import { existsSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import type { Plugin } from "vite";

export interface BundleChunkLike {
  type: "chunk";
  fileName: string;
  isEntry: boolean;
  imports?: string[];
  facadeModuleId?: string | null;
  moduleIds?: string[];
  viteMetadata?: { importedCss?: Set<string> };
}

export interface BundleAssetLike {
  type: "asset";
  fileName: string;
  source?: string | Uint8Array;
}

export type BundleItemLike = BundleChunkLike | BundleAssetLike;

export interface SwPrecacheManifest {
  version: string;
  indexHash?: string;
  precache: string[];
  assets: string[];
}

export interface CollectWebPrecacheManifestOptions {
  publicDir?: string;
  extraInputs?: Array<string | Uint8Array>;
}

function isDesktopOnlyChunk(chunk: BundleChunkLike): boolean {
  if (/(?:^|\/)AcpWorkspaceView-/.test(chunk.fileName)) return true;
  if (
    chunk.facadeModuleId &&
    /[\\/]src[\\/]ui[\\/]acp[\\/]AcpWorkspaceView\./.test(chunk.facadeModuleId)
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

/**
 * Collects `/sw-precache.json` manifest entries for the Service Worker:
 * - `version`: deterministic 16-char SHA-256 digest over sorted `precache`,
 *   sorted `assets`, `index.html` (including any inlined Critical CSS), and
 *   `public/startup.js` so asset/HTML-only releases trigger atomic SW updates.
 * - `precache`: entry chunks + static deps + all web-usable lazy JS/CSS chunks
 *   (including `AcpTurnView` used by web chat's `SubagentDrawer`, excluding
 *   desktop-only `AcpWorkspaceView` and `@tauri-apps/*`).
 * - `assets`: all `/assets/*` files in the current build so the SW retains
 *   runtime-cached assets belonging to the active release.
 */
export function collectWebPrecacheManifest(
  bundle: Record<string, BundleItemLike>,
  options: CollectWebPrecacheManifestOptions = {},
): SwPrecacheManifest {
  const precache = new Set<string>();
  const allAssets = new Set<string>();
  const excludedCss = new Set<string>();
  const visited = new Set<string>();

  const addWithStaticDeps = (fileName: string) => {
    if (visited.has(fileName)) return;
    visited.add(fileName);
    const item = bundle[fileName];
    if (!item) return;
    precache.add(`/${fileName}`);
    if (item.type === "chunk") {
      for (const imp of item.imports ?? []) {
        addWithStaticDeps(imp);
      }
      const cssSet = item.viteMetadata?.importedCss;
      if (cssSet) {
        for (const css of cssSet) precache.add(`/${css}`);
      }
    }
  };

  for (const [fileName, item] of Object.entries(bundle)) {
    if (fileName.startsWith("assets/")) {
      allAssets.add(`/${fileName}`);
    }
    if (item.type !== "chunk") continue;
    if (item.isEntry) {
      addWithStaticDeps(fileName);
      continue;
    }
    if (isDesktopOnlyChunk(item)) {
      const cssSet = item.viteMetadata?.importedCss;
      if (cssSet) for (const css of cssSet) excludedCss.add(css);
      continue;
    }
    addWithStaticDeps(fileName);
  }

  for (const item of Object.values(bundle)) {
    if (item.type !== "asset" || !item.fileName.endsWith(".css")) continue;
    if (excludedCss.has(item.fileName)) continue;
    if (/(?:^|\/)AcpWorkspaceView-/.test(item.fileName)) continue;
    precache.add(`/${item.fileName}`);
  }

  const sortedPrecache = [...precache].sort();
  const sortedAssets = [...allAssets].sort();

  const digest = createHash("sha256");
  digest.update(JSON.stringify({ precache: sortedPrecache, assets: sortedAssets }));
  let indexHash: string | undefined;
  const indexAsset = bundle["index.html"];
  if (indexAsset && indexAsset.type === "asset" && indexAsset.source !== undefined) {
    const indexBytes =
      typeof indexAsset.source === "string"
        ? Buffer.from(indexAsset.source, "utf8")
        : Buffer.from(indexAsset.source);
    digest.update(indexBytes);
    indexHash = createHash("sha256").update(indexBytes).digest("hex");
  }
  if (options.publicDir) {
    const startupPath = resolve(options.publicDir, "startup.js");
    if (existsSync(startupPath)) {
      digest.update(readFileSync(startupPath));
    }
  }
  for (const extra of options.extraInputs ?? []) {
    digest.update(typeof extra === "string" ? extra : Buffer.from(extra));
  }
  const version = digest.digest("hex").slice(0, 16);

  return {
    version,
    ...(indexHash ? { indexHash } : {}),
    precache: sortedPrecache,
    assets: sortedAssets,
  };
}

/**
 * Standalone Vite build plugin that emits `/sw-precache.json` for `sw.js`.
 * Runs `generateBundle` in `post` order so `bundle["index.html"]` already
 * contains inlined Critical CSS and async stylesheet links from `criticalCssPlugin`,
 * and composes cleanly alongside PR #56's build target split.
 */
export function swPrecacheManifestPlugin(): Plugin {
  let publicDir = "";

  return {
    name: "chat-sw-precache-manifest",
    apply: "build",
    configResolved(config) {
      publicDir = config.publicDir;
    },
    generateBundle: {
      order: "post",
      handler(_options, bundle) {
        const manifest = collectWebPrecacheManifest(
          bundle as unknown as Record<string, BundleItemLike>,
          { publicDir },
        );
        this.emitFile({
          type: "asset",
          fileName: "sw-precache.json",
          source: JSON.stringify(manifest, null, 2),
        });
      },
    },
  };
}
