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
}

export type BundleItemLike = BundleChunkLike | BundleAssetLike;

export interface SwPrecacheManifest {
  precache: string[];
  assets: string[];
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
 * - `precache`: entry chunks + static deps + all web-usable lazy JS/CSS chunks
 *   (including `AcpTurnView` used by web chat's `SubagentDrawer`, excluding
 *   desktop-only `AcpWorkspaceView` and `@tauri-apps/*`).
 * - `assets`: all `/assets/*` files in the current build so the SW retains
 *   runtime-cached assets belonging to the active release.
 */
export function collectWebPrecacheManifest(
  bundle: Record<string, BundleItemLike>,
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

  return {
    precache: [...precache].sort(),
    assets: [...allAssets].sort(),
  };
}

/**
 * Standalone Vite build plugin that emits `/sw-precache.json` for `sw.js`.
 * Does not mutate `sw.js` or `index.html`, so it composes cleanly alongside
 * `criticalCssPlugin` and PR #56's build target split.
 */
export function swPrecacheManifestPlugin(): Plugin {
  return {
    name: "chat-sw-precache-manifest",
    apply: "build",
    generateBundle(_options, bundle) {
      const manifest = collectWebPrecacheManifest(
        bundle as unknown as Record<string, BundleItemLike>,
      );
      this.emitFile({
        type: "asset",
        fileName: "sw-precache.json",
        source: JSON.stringify(manifest, null, 2),
      });
    },
  };
}
