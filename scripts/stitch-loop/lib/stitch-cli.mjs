import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { assertNoSecrets, assertSafeUploadPath, redactValue } from './redactor.mjs';
import { REPO_ROOT, sha256 } from './state.mjs';

const MAX_WIN_ARG_CHARS = 28000;
let cachedStitchEntry = undefined;
const schemaCache = new Map();

function resolveStitchEntry() {
  if (cachedStitchEntry !== undefined) return cachedStitchEntry;

  const candidates = [];
  if (process.env.STITCH_CLI_JS) {
    candidates.push(process.env.STITCH_CLI_JS);
  }
  if (process.platform === 'win32' && process.env.APPDATA) {
    candidates.push(
      path.join(process.env.APPDATA, 'npm', 'node_modules', '@google', 'stitch', 'dist', 'stitch.js'),
    );
  }
  if (process.env.NPM_CONFIG_PREFIX) {
    candidates.push(
      path.join(process.env.NPM_CONFIG_PREFIX, 'node_modules', '@google', 'stitch', 'dist', 'stitch.js'),
      path.join(process.env.NPM_CONFIG_PREFIX, 'lib', 'node_modules', '@google', 'stitch', 'dist', 'stitch.js'),
    );
  }

  for (const p of candidates) {
    if (p && fs.existsSync(p)) {
      cachedStitchEntry = { command: process.execPath, prefixArgs: [p], resolvedPath: p };
      return cachedStitchEntry;
    }
  }

  // Fallback via `npm root -g`
  const rootRes =
    process.platform === 'win32'
      ? spawnSync('npm.cmd root -g', { encoding: 'utf8', windowsHide: true, shell: true })
      : spawnSync('npm', ['root', '-g'], { encoding: 'utf8', windowsHide: true });
  if (rootRes.status === 0 && rootRes.stdout) {
    const jsPath = path.join(rootRes.stdout.trim(), '@google', 'stitch', 'dist', 'stitch.js');
    if (fs.existsSync(jsPath)) {
      cachedStitchEntry = { command: process.execPath, prefixArgs: [jsPath], resolvedPath: jsPath };
      return cachedStitchEntry;
    }
  }

  cachedStitchEntry = {
    command: process.platform === 'win32' ? 'stitch.cmd' : 'stitch',
    prefixArgs: [],
    resolvedPath: 'PATH:stitch',
  };
  return cachedStitchEntry;
}

export function getStitchRunnerInfo() {
  return resolveStitchEntry();
}

export function runStitch(args, { cwd = REPO_ROOT, timeoutMs = 60000 } = {}) {
  const entry = resolveStitchEntry();
  const fullArgs = [...entry.prefixArgs, ...args];
  const res = spawnSync(entry.command, fullArgs, {
    cwd,
    encoding: 'utf8',
    windowsHide: true,
    timeout: timeoutMs,
    maxBuffer: 16 * 1024 * 1024,
  });

  if (res.error) {
    throw new Error(`Failed to invoke stitch CLI: ${res.error.message}`);
  }

  const stdout = (res.stdout || '').trim();
  const stderr = (res.stderr || '').trim();
  let json = null;
  if (stdout) {
    try {
      json = JSON.parse(stdout);
    } catch {
      const start = stdout.indexOf('{');
      const end = stdout.lastIndexOf('}');
      if (start >= 0 && end > start) {
        try {
          json = JSON.parse(stdout.slice(start, end + 1));
        } catch {
          // leave null
        }
      }
    }
  }

  return {
    status: res.status ?? 1,
    stdout,
    stderr,
    json,
  };
}

export function checkStitchStatus() {
  const res = runStitch(['status', '--json']);
  if (res.status !== 0 || !res.json) {
    throw new Error(`stitch status failed (exit ${res.status}): ${res.stderr || res.stdout}`);
  }
  return res.json;
}

export function fetchContextSchema(verb = 'create') {
  const key = `${verb}:context`;
  if (schemaCache.has(key)) return schemaCache.get(key);

  const res = runStitch([verb, 'context', '--schema']);
  if (res.status !== 0 || !res.json) {
    throw new Error(`stitch ${verb} context --schema failed: ${res.stderr || res.stdout}`);
  }
  schemaCache.set(key, res.json);
  return res.json;
}

export function fetchUploadFileSchema() {
  const key = 'upload:file';
  if (schemaCache.has(key)) return schemaCache.get(key);

  const res = runStitch(['upload', 'file', '--schema']);
  if (res.status !== 0 || !res.json) {
    throw new Error(`stitch upload file --schema failed: ${res.stderr || res.stdout}`);
  }
  schemaCache.set(key, res.json);
  return res.json;
}

export function validateContextBodyAgainstSchema(body, verb = 'create') {
  const schema = fetchContextSchema(verb);
  const bodySchema = schema?.properties?.body;
  if (!bodySchema || !bodySchema.properties) {
    throw new Error(`Unexpected schema returned by stitch ${verb} context --schema`);
  }

  const allowedKeys = new Set(Object.keys(bodySchema.properties));
  const errors = [];

  for (const k of Object.keys(body)) {
    if (bodySchema.additionalProperties === false && !allowedKeys.has(k)) {
      errors.push(`Unsupported body field "${k}" (allowed: ${[...allowedKeys].join(', ')})`);
    }
  }

  if (verb === 'create') {
    for (const reqKey of bodySchema.required || []) {
      if (body[reqKey] === undefined || body[reqKey] === null || body[reqKey] === '') {
        errors.push(`Missing required field "${reqKey}"`);
      }
    }
  }

  if (body.annotations !== undefined) {
    if (typeof body.annotations !== 'object' || Array.isArray(body.annotations) || body.annotations === null) {
      errors.push('"annotations" must be a string-to-string map');
    } else {
      for (const [ak, av] of Object.entries(body.annotations)) {
        if (typeof av !== 'string') {
          errors.push(`Annotation "${ak}" must be a string, got ${typeof av}`);
        }
      }
    }
  }

  if (body.data !== undefined) {
    const isObj = typeof body.data === 'object' && body.data !== null && !Array.isArray(body.data);
    const isStr = typeof body.data === 'string' && body.data.length > 0;
    if (!isObj && !isStr) {
      errors.push('"data" must be a JSON object or non-empty JSON string');
    }
  }

  if (body.expireTime !== undefined && typeof body.expireTime !== 'string') {
    errors.push('"expireTime" must be an RFC 3339 timestamp string');
  }

  if (errors.length > 0) {
    throw new Error(`Schema validation failed for ${verb} context:\n- ${errors.join('\n- ')}`);
  }

  return schema;
}

function extractContextId(responseJson) {
  if (!responseJson || typeof responseJson !== 'object') return null;
  const candidates = [
    responseJson?.data?.id,
    responseJson?.data?.context?.id,
    responseJson?.id,
    responseJson?.contextId,
    responseJson?.context?.id,
  ];
  for (const c of candidates) {
    if (typeof c === 'string' && c.trim()) return c.trim();
  }
  const nameCandidates = [
    responseJson?.data?.name,
    responseJson?.data?.context?.name,
    responseJson?.name,
  ];
  for (const n of nameCandidates) {
    if (typeof n === 'string' && n.includes('/contexts/')) {
      return n.split('/contexts/').pop();
    }
  }
  return null;
}

export function normalizePayload(rawPayload) {
  const clean = {};
  if (rawPayload.dataSource) clean.dataSource = String(rawPayload.dataSource);
  if (rawPayload.description) clean.description = String(rawPayload.description);
  if (rawPayload.data !== undefined) clean.data = redactValue(rawPayload.data, { maskIp: true, maskEmail: true });
  if (rawPayload.schema) clean.schema = String(rawPayload.schema);
  if (rawPayload.annotations && Object.keys(rawPayload.annotations).length > 0) {
    const ann = {};
    for (const [k, v] of Object.entries(rawPayload.annotations)) {
      if (v !== undefined && v !== null) ann[String(k)] = String(v);
    }
    clean.annotations = redactValue(ann, { maskIp: true, maskEmail: true });
  }
  if (rawPayload.expireTime) clean.expireTime = String(rawPayload.expireTime);
  return clean;
}

export function upsertContext({
  workspace,
  slot,
  payload,
  state,
  dryRun = false,
  force = false,
}) {
  const body = normalizePayload(payload);
  const serialized = JSON.stringify(body);
  assertNoSecrets(serialized, `context slot "${slot}"`);

  if (process.platform === 'win32' && serialized.length > MAX_WIN_ARG_CHARS) {
    throw new Error(
      `Payload for slot "${slot}" is ${serialized.length} chars (exceeds Windows safe CLI arg budget ${MAX_WIN_ARG_CHARS}); trim payload or use "upload" for large files.`,
    );
  }

  const existing = state.slots?.[slot];
  const verb = existing?.contextId ? 'edit' : 'create';
  validateContextBodyAgainstSchema(body, verb);

  // Hash stable body (ignoring collectedAt/expireTime jitter when checking unchanged?
  // For rolling telemetry, callers typically want fresh timestamps, so only skip if caller passes identical data + !force.)
  const hash = sha256(serialized);
  if (!dryRun && !force && existing?.contextId && existing?.lastHash === hash) {
    return {
      slot,
      action: 'skipped-unchanged',
      contextId: existing.contextId,
      bytes: Buffer.byteLength(serialized, 'utf8'),
      body,
    };
  }

  const invoke = (targetVerb, targetId) => {
    const args =
      targetVerb === 'edit'
        ? ['edit', 'context', targetId, '-w', workspace, '--json', serialized]
        : ['create', 'context', '-w', workspace, '--json', serialized];
    if (dryRun) args.push('--dry-run');
    return runStitch(args);
  };

  let usedVerb = verb;
  let res = invoke(usedVerb, existing?.contextId);

  // If edit failed because context was deleted remotely, fall back to create (live mode only)
  if (!dryRun && usedVerb === 'edit' && res.status !== 0 && /not.?found|404/i.test(`${res.stderr} ${res.stdout}`)) {
    validateContextBodyAgainstSchema(body, 'create');
    usedVerb = 'create';
    res = invoke('create', null);
  }

  if (res.status !== 0) {
    throw new Error(
      `stitch ${usedVerb} context failed for slot "${slot}" (exit ${res.status}): ${res.stderr || res.stdout}`,
    );
  }

  const returnedId = dryRun ? (existing?.contextId || null) : (extractContextId(res.json) || existing?.contextId || null);

  if (!dryRun && returnedId) {
    state.slots[slot] = {
      contextId: returnedId,
      dataSource: body.dataSource || 'manual',
      description: body.description,
      lastHash: hash,
      bytes: Buffer.byteLength(serialized, 'utf8'),
      updatedAt: new Date().toISOString(),
    };
  }

  return {
    slot,
    action: dryRun ? `dry-run:${usedVerb}` : usedVerb,
    contextId: returnedId,
    bytes: Buffer.byteLength(serialized, 'utf8'),
    body,
    cliResponse: res.json || res.stdout,
  };
}

export function uploadGuardedFile({
  workspace,
  filePath,
  name,
  description,
  mimeType,
  state,
  dryRun = false,
  force = false,
  replaceOld = true,
}) {
  const resolved = assertSafeUploadPath(filePath);
  if (!fs.existsSync(resolved)) {
    throw new Error(`File not found: ${resolved}`);
  }
  const stat = fs.statSync(resolved);
  if (!stat.isFile()) {
    throw new Error(`Not a regular file: ${resolved}`);
  }

  const buf = fs.readFileSync(resolved);
  const ext = path.extname(resolved).toLowerCase();
  const isTextLike = ['.md', '.txt', '.json', '.xml', '.csv', '.yaml', '.yml', '.log'].includes(ext);
  if (isTextLike) {
    assertNoSecrets(buf.toString('utf8'), `file "${path.basename(resolved)}"`);
  }

  // Validate against upload file CLI schema presence
  fetchUploadFileSchema();

  const fileHash = sha256(buf);
  const relKey = path.relative(REPO_ROOT, resolved).replace(/\\/g, '/');
  const existing = state.files?.[relKey];

  if (!force && existing?.sha256 === fileHash && existing?.contextId) {
    return {
      path: relKey,
      action: dryRun ? 'dry-run:skipped-unchanged' : 'skipped-unchanged',
      contextId: existing.contextId,
      sizeBytes: stat.size,
      sha256: fileHash,
    };
  }

  const displayName = name || relKey;
  const desc = description || `Repository document: ${relKey}`;
  const args = ['upload', 'file', resolved, '-w', workspace, '--name', displayName, '--description', desc, '--json'];
  if (mimeType) args.push('--mime-type', mimeType);
  if (dryRun) args.push('--dry-run');

  const res = runStitch(args);
  if (res.status !== 0) {
    throw new Error(`stitch upload file failed for "${relKey}" (exit ${res.status}): ${res.stderr || res.stdout}`);
  }

  const newId = dryRun ? null : extractContextId(res.json);
  let replacedOldId = null;

  if (!dryRun && replaceOld && existing?.contextId && newId && existing.contextId !== newId) {
    const delRes = runStitch(['delete', 'context', '--id', existing.contextId, '-w', workspace, '--yes', '--json']);
    if (delRes.status === 0) {
      replacedOldId = existing.contextId;
    }
  }

  if (!dryRun) {
    state.files[relKey] = {
      contextId: newId,
      sha256: fileHash,
      sizeBytes: stat.size,
      displayName,
      description: desc,
      updatedAt: new Date().toISOString(),
    };
  }

  return {
    path: relKey,
    action: dryRun ? (existing?.contextId ? 'dry-run:upload-replace' : 'dry-run:upload') : 'uploaded',
    contextId: newId,
    replacedOldId,
    sizeBytes: stat.size,
    sha256: fileHash,
    cliResponse: res.json || res.stdout,
  };
}
