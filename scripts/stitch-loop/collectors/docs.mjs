import fs from 'node:fs';
import path from 'node:path';
import { REPO_ROOT } from '../lib/state.mjs';
import { uploadGuardedFile } from '../lib/stitch-cli.mjs';

export function discoverDefaultDocPaths(repoRoot = REPO_ROOT) {
  const paths = [];
  for (const rel of ['CONTEXT.md', 'GLOSSARY.md']) {
    const abs = path.join(repoRoot, rel);
    if (fs.existsSync(abs)) paths.push(abs);
  }

  const adrDir = path.join(repoRoot, 'docs', 'adr');
  if (fs.existsSync(adrDir)) {
    const entries = fs
      .readdirSync(adrDir)
      .filter((f) => f.toLowerCase().endsWith('.md'))
      .sort();
    for (const f of entries) {
      paths.push(path.join(adrDir, f));
    }
  }

  const docsDir = path.join(repoRoot, 'docs');
  if (fs.existsSync(docsDir)) {
    const reviews = fs
      .readdirSync(docsDir)
      .filter((f) => /^code-review.*\.md$/i.test(f))
      .sort();
    for (const f of reviews) {
      paths.push(path.join(docsDir, f));
    }
  }

  return paths;
}

export function syncRepoDocs({
  workspace,
  state,
  paths: explicitPaths,
  dryRun = false,
  force = false,
  replaceOld = true,
} = {}) {
  const targetPaths =
    explicitPaths && explicitPaths.length > 0
      ? explicitPaths.map((p) => path.resolve(REPO_ROOT, p))
      : discoverDefaultDocPaths(REPO_ROOT);

  const results = [];
  for (const absPath of targetPaths) {
    const rel = path.relative(REPO_ROOT, absPath).replace(/\\/g, '/');
    const kind = rel.startsWith('docs/adr/')
      ? 'ADR'
      : /^docs\/code-review/i.test(rel)
        ? 'Code Review'
        : 'Domain Spec';

    const r = uploadGuardedFile({
      workspace,
      filePath: absPath,
      name: rel,
      description: `${kind} document from xie-fan/chat (${rel})`,
      mimeType: rel.toLowerCase().endsWith('.md') ? 'text/markdown' : undefined,
      state,
      dryRun,
      force,
      replaceOld,
    });
    results.push(r);
  }

  return {
    stream: 'docs',
    totalFiles: results.length,
    uploaded: results.filter((r) => r.action === 'uploaded' || r.action.startsWith('dry-run:upload')).length,
    skippedUnchanged: results.filter((r) => r.action.includes('skipped-unchanged')).length,
    items: results,
  };
}
