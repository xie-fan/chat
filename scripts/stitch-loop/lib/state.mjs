import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const THIS_DIR = path.dirname(fileURLToPath(import.meta.url));
export const REPO_ROOT = path.resolve(THIS_DIR, '..', '..', '..');
export const STITCH_CONFIG_PATH = path.join(REPO_ROOT, '.stitch.json');
export const STITCH_DIR = path.join(REPO_ROOT, '.stitch');
export const STATE_PATH = path.join(STITCH_DIR, 'loop-state.json');
export const LOGS_DIR = path.join(STITCH_DIR, 'logs');
export const SYNC_LOG_PATH = path.join(LOGS_DIR, 'sync.jsonl');
export const LOCK_PATH = path.join(STITCH_DIR, 'loop-sync.lock');

export function readWorkspaceId(overrideId) {
  if (overrideId && String(overrideId).trim()) return String(overrideId).trim();
  if (process.env.STITCH_WORKSPACE && process.env.STITCH_WORKSPACE.trim()) {
    return process.env.STITCH_WORKSPACE.trim();
  }
  if (!fs.existsSync(STITCH_CONFIG_PATH)) {
    throw new Error(`Missing .stitch.json at ${STITCH_CONFIG_PATH}`);
  }
  const parsed = JSON.parse(fs.readFileSync(STITCH_CONFIG_PATH, 'utf8'));
  if (!parsed?.workspace) {
    throw new Error(`No "workspace" field found in ${STITCH_CONFIG_PATH}`);
  }
  return String(parsed.workspace);
}

export function sha256(input) {
  return crypto.createHash('sha256').update(input).digest('hex');
}

export function loadState(workspaceId) {
  const empty = {
    version: 1,
    workspace: workspaceId,
    slots: {},
    files: {},
    lastRun: null,
  };
  if (!fs.existsSync(STATE_PATH)) return empty;
  try {
    const raw = JSON.parse(fs.readFileSync(STATE_PATH, 'utf8'));
    return {
      version: 1,
      workspace: raw.workspace || workspaceId,
      slots: raw.slots && typeof raw.slots === 'object' ? raw.slots : {},
      files: raw.files && typeof raw.files === 'object' ? raw.files : {},
      lastRun: raw.lastRun || null,
    };
  } catch {
    return empty;
  }
}

export function saveState(state) {
  fs.mkdirSync(STITCH_DIR, { recursive: true });
  const tmpPath = `${STATE_PATH}.${process.pid}.tmp`;
  fs.writeFileSync(tmpPath, JSON.stringify(state, null, 2) + '\n', 'utf8');
  fs.renameSync(tmpPath, STATE_PATH);
}

export function appendSyncLog(entry, maxLines = 200) {
  fs.mkdirSync(LOGS_DIR, { recursive: true });
  const line = JSON.stringify({
    timestamp: new Date().toISOString(),
    ...entry,
  });
  let existing = [];
  if (fs.existsSync(SYNC_LOG_PATH)) {
    existing = fs
      .readFileSync(SYNC_LOG_PATH, 'utf8')
      .split(/\r?\n/)
      .filter(Boolean);
  }
  existing.push(line);
  if (existing.length > maxLines) {
    existing = existing.slice(existing.length - maxLines);
  }
  fs.writeFileSync(SYNC_LOG_PATH, existing.join('\n') + '\n', 'utf8');
}

export function acquireLock(staleMs = 15 * 60 * 1000) {
  fs.mkdirSync(STITCH_DIR, { recursive: true });
  if (fs.existsSync(LOCK_PATH)) {
    try {
      const stat = fs.statSync(LOCK_PATH);
      if (Date.now() - stat.mtimeMs > staleMs) {
        fs.unlinkSync(LOCK_PATH);
      }
    } catch {
      // ignore race
    }
  }
  let fd;
  try {
    fd = fs.openSync(LOCK_PATH, 'wx');
  } catch (err) {
    if (err && err.code === 'EEXIST') {
      throw new Error(`Another Stitch Loop sync appears to be running (lock: ${LOCK_PATH})`);
    }
    throw err;
  }
  fs.writeFileSync(fd, JSON.stringify({ pid: process.pid, startedAt: new Date().toISOString() }) + '\n');
  fs.closeSync(fd);
  return () => {
    try {
      fs.unlinkSync(LOCK_PATH);
    } catch {
      // ignore
    }
  };
}
