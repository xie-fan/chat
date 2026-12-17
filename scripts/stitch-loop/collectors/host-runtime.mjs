import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { fingerprintError } from '../lib/redactor.mjs';

const COLLECTOR_SCHEMA =
  'v1: { collectedAt, host, database, brainRuns, pendingReplies, brainEvents, schedules, pendingWakeups }';

export function resolveHostRuntimeDbPath(customPath) {
  if (customPath && String(customPath).trim()) {
    return path.resolve(String(customPath).trim());
  }
  const envDir = process.env.CHAT_HOST_DATA_DIR?.trim();
  if (envDir) {
    return path.join(envDir, 'host-runtime.db');
  }
  if (process.platform === 'win32') {
    const localAppData = process.env.LOCALAPPDATA || path.join(os.homedir(), 'AppData', 'Local');
    return path.join(localAppData, 'chat-acp-host', 'host-runtime.db');
  }
  if (process.platform === 'darwin') {
    return path.join(os.homedir(), 'Library', 'Application Support', 'chat-acp-host', 'host-runtime.db');
  }
  const xdg = process.env.XDG_DATA_HOME || path.join(os.homedir(), '.local', 'share');
  return path.join(xdg, 'chat-acp-host', 'host-runtime.db');
}

function parseTimestampMs(raw) {
  if (raw === null || raw === undefined) return null;
  if (typeof raw === 'number' && Number.isFinite(raw)) {
    return raw > 1e12 ? raw : raw * 1000;
  }
  const str = String(raw).trim();
  if (!str) return null;
  if (/^\d+$/.test(str)) {
    const n = Number(str);
    return n > 1e12 ? n : n * 1000;
  }
  const ms = Date.parse(str);
  return Number.isFinite(ms) ? ms : null;
}

function percentile(sortedNums, p) {
  if (sortedNums.length === 0) return null;
  const idx = Math.min(sortedNums.length - 1, Math.max(0, Math.ceil((p / 100) * sortedNums.length) - 1));
  return Math.round(sortedNums[idx]);
}

function groupErrorFingerprints(rows, { timeField = 'started_at', limit = 15 } = {}) {
  const map = new Map();
  for (const row of rows) {
    const raw = row.error_text;
    if (!raw || !String(raw).trim()) continue;
    const fp = fingerprintError(String(raw), 200);
    if (!fp) continue;
    const ts = row[timeField] ? String(row[timeField]) : null;
    const prev = map.get(fp);
    if (!prev) {
      map.set(fp, {
        signature: fp,
        count: 1,
        firstSeen: ts,
        lastSeen: ts,
      });
    } else {
      prev.count += 1;
      if (ts && (!prev.firstSeen || ts < prev.firstSeen)) prev.firstSeen = ts;
      if (ts && (!prev.lastSeen || ts > prev.lastSeen)) prev.lastSeen = ts;
    }
  }
  return [...map.values()]
    .sort((a, b) => b.count - a.count || String(b.lastSeen || '').localeCompare(String(a.lastSeen || '')))
    .slice(0, limit);
}

function rowsToCountMap(rows, keyCol) {
  const out = {};
  for (const r of rows) {
    const k = r[keyCol] === null || r[keyCol] === undefined || r[keyCol] === '' ? '(empty)' : String(r[keyCol]);
    out[k] = Number(r.c || 0);
  }
  return out;
}

export function collectHostRuntimeTelemetry({ dbPath: customDbPath, ttlDays = 14 } = {}) {
  const dbPath = resolveHostRuntimeDbPath(customDbPath);
  const collectedAt = new Date().toISOString();
  const expireTime = new Date(Date.now() + ttlDays * 24 * 60 * 60 * 1000).toISOString();

  const hostMeta = {
    platform: os.platform(),
    arch: os.arch(),
    release: os.release(),
    nodeVersion: process.version,
  };

  if (!fs.existsSync(dbPath)) {
    return {
      dataSource: 'chat-host-runtime-sqlite',
      description: 'Local host-runtime built-in agent telemetry (database not initialized on this machine)',
      schema: COLLECTOR_SCHEMA,
      annotations: {
        stream: 'host-runtime',
        environment: 'local',
        platform: os.platform(),
        sanitized: 'true',
      },
      expireTime,
      data: {
        collectedAt,
        host: hostMeta,
        database: {
          exists: false,
          sizeBytes: 0,
          schemaVersion: null,
        },
        brainRuns: null,
        pendingReplies: null,
        brainEvents: null,
        schedules: null,
        pendingWakeups: null,
      },
    };
  }

  const stat = fs.statSync(dbPath);
  const db = new DatabaseSync(dbPath, { readOnly: true });

  try {
    const tables = new Set(
      db
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
        .all()
        .map((r) => String(r.name)),
    );

    const schemaVersion = tables.has('schema_migrations')
      ? Number(db.prepare('SELECT COALESCE(MAX(version), 0) AS v FROM schema_migrations').get()?.v || 0)
      : null;

    const nowMs = Date.now();
    const cutoff24h = nowMs - 24 * 60 * 60 * 1000;
    const cutoff7d = nowMs - 7 * 24 * 60 * 60 * 1000;

    // 1. brain_runs (strictly metadata + redacted error fingerprints; NEVER final_text or conversation_id)
    let brainRuns = null;
    if (tables.has('brain_runs')) {
      const runs = db
        .prepare(
          'SELECT status, trigger_kind, model, thinking_requested, thinking_actual, resumed, error_text, started_at, finished_at FROM brain_runs ORDER BY started_at DESC LIMIT 2000',
        )
        .all();

      const totalCount = Number(db.prepare('SELECT COUNT(*) AS c FROM brain_runs').get()?.c || 0);
      const byStatus = rowsToCountMap(
        db.prepare('SELECT status, COUNT(*) AS c FROM brain_runs GROUP BY status').all(),
        'status',
      );
      const byTrigger = rowsToCountMap(
        db.prepare('SELECT trigger_kind, COUNT(*) AS c FROM brain_runs GROUP BY trigger_kind').all(),
        'trigger_kind',
      );
      const byModel = rowsToCountMap(
        db.prepare('SELECT model, COUNT(*) AS c FROM brain_runs GROUP BY model').all(),
        'model',
      );

      let last24hTotal = 0;
      let last24hFailed = 0;
      let last7dTotal = 0;
      let last7dFailed = 0;
      let resumedCount = 0;
      const durationsMs = [];

      for (const r of runs) {
        const startMs = parseTimestampMs(r.started_at);
        const endMs = parseTimestampMs(r.finished_at);
        const isFail =
          String(r.status || '').toLowerCase().includes('fail') ||
          String(r.status || '').toLowerCase().includes('error') ||
          Boolean(r.error_text && String(r.error_text).trim());

        if (Number(r.resumed || 0) > 0) resumedCount += 1;
        if (startMs !== null) {
          if (startMs >= cutoff24h) {
            last24hTotal += 1;
            if (isFail) last24hFailed += 1;
          }
          if (startMs >= cutoff7d) {
            last7dTotal += 1;
            if (isFail) last7dFailed += 1;
          }
        }
        if (startMs !== null && endMs !== null && endMs >= startMs) {
          durationsMs.push(endMs - startMs);
        }
      }

      durationsMs.sort((a, b) => a - b);
      const avgMs =
        durationsMs.length > 0
          ? Math.round(durationsMs.reduce((acc, v) => acc + v, 0) / durationsMs.length)
          : null;

      brainRuns = {
        totalCount,
        sampledCount: runs.length,
        resumedCount,
        last24h: { total: last24hTotal, failed: last24hFailed },
        last7d: { total: last7dTotal, failed: last7dFailed },
        byStatus,
        byTrigger,
        byModel,
        durationMs: {
          sampleCount: durationsMs.length,
          avg: avgMs,
          p50: percentile(durationsMs, 50),
          p95: percentile(durationsMs, 95),
          max: durationsMs.length > 0 ? Math.round(durationsMs[durationsMs.length - 1]) : null,
        },
        topErrors: groupErrorFingerprints(runs, { timeField: 'started_at', limit: 15 }),
      };
    }

    // 2. pending_replies (status, retries, redacted error fingerprints; NEVER content or attachment_path)
    let pendingReplies = null;
    if (tables.has('pending_replies')) {
      const totalCount = Number(db.prepare('SELECT COUNT(*) AS c FROM pending_replies').get()?.c || 0);
      const byStatus = rowsToCountMap(
        db.prepare('SELECT status, COUNT(*) AS c FROM pending_replies GROUP BY status').all(),
        'status',
      );
      const retryStats = db
        .prepare(
          'SELECT COUNT(*) AS retried, COALESCE(MAX(attempts), 0) AS max_attempts, AVG(attempts) AS avg_attempts FROM pending_replies WHERE attempts > 1',
        )
        .get();
      const overallMax = db.prepare('SELECT COALESCE(MAX(attempts), 0) AS max_attempts FROM pending_replies').get();
      const errorRows = db
        .prepare(
          'SELECT error_text, updated_at FROM pending_replies WHERE error_text IS NOT NULL AND TRIM(error_text) != \'\' ORDER BY updated_at DESC LIMIT 500',
        )
        .all();

      const unsyncedOldest = db
        .prepare(
          "SELECT MIN(created_at) AS oldest FROM pending_replies WHERE status NOT IN ('synced', 'delivered', 'done')",
        )
        .get();

      pendingReplies = {
        totalCount,
        byStatus,
        retriedCount: Number(retryStats?.retried || 0),
        maxAttempts: Number(overallMax?.max_attempts || 0),
        oldestUnsyncedAt: unsyncedOldest?.oldest ? String(unsyncedOldest.oldest) : null,
        topErrors: groupErrorFingerprints(errorRows, { timeField: 'updated_at', limit: 10 }),
      };
    }

    // 3. brain_events (kind distribution only; NEVER payload_json)
    let brainEvents = null;
    if (tables.has('brain_events')) {
      const totalCount = Number(db.prepare('SELECT COUNT(*) AS c FROM brain_events').get()?.c || 0);
      const byKind = rowsToCountMap(
        db.prepare('SELECT kind, COUNT(*) AS c FROM brain_events GROUP BY kind ORDER BY c DESC').all(),
        'kind',
      );
      const recentRows = db
        .prepare('SELECT kind, created_at FROM brain_events ORDER BY id DESC LIMIT 2000')
        .all();
      let last24hTotal = 0;
      let last24hErrors = 0;
      let last7dTotal = 0;
      let last7dErrors = 0;
      for (const r of recentRows) {
        const ms = parseTimestampMs(r.created_at);
        if (ms === null) continue;
        const isErr = String(r.kind || '').toLowerCase() === 'error';
        if (ms >= cutoff24h) {
          last24hTotal += 1;
          if (isErr) last24hErrors += 1;
        }
        if (ms >= cutoff7d) {
          last7dTotal += 1;
          if (isErr) last7dErrors += 1;
        }
      }
      brainEvents = {
        totalCount,
        byKind,
        last24h: { total: last24hTotal, errors: last24hErrors },
        last7d: { total: last7dTotal, errors: last7dErrors },
      };
    }

    // 4. schedules & pending_wakeups (counts only; NEVER prompt or payload_json)
    let schedules = null;
    if (tables.has('schedules')) {
      const row = db
        .prepare(
          'SELECT COUNT(*) AS total, SUM(CASE WHEN enabled != 0 THEN 1 ELSE 0 END) AS enabled, COALESCE(SUM(run_count), 0) AS total_runs FROM schedules',
        )
        .get();
      schedules = {
        totalCount: Number(row?.total || 0),
        enabledCount: Number(row?.enabled || 0),
        totalExecutions: Number(row?.total_runs || 0),
      };
    }

    const getTableColumns = (tableName) =>
      new Set(
        db
          .prepare(`PRAGMA table_info(${tableName})`)
          .all()
          .map((c) => String(c.name)),
      );

    let pendingWakeups = null;
    if (tables.has('pending_wakeups')) {
      const wakeupCols = getTableColumns('pending_wakeups');
      const totalCount = Number(db.prepare('SELECT COUNT(*) AS c FROM pending_wakeups').get()?.c || 0);
      const byTriggerKind = wakeupCols.has('trigger_kind')
        ? rowsToCountMap(
            db.prepare('SELECT trigger_kind, COUNT(*) AS c FROM pending_wakeups GROUP BY trigger_kind').all(),
            'trigger_kind',
          )
        : null;
      pendingWakeups = { totalCount, byTriggerKind };
    }

    const totalRuns = brainRuns?.totalCount ?? 0;
    const errEvents = brainEvents?.byKind?.error ?? 0;
    const totalReplies = pendingReplies?.totalCount ?? 0;

    return {
      dataSource: 'chat-host-runtime-sqlite',
      description: `Local host-runtime built-in agent telemetry snapshot (brain_runs=${totalRuns}, pending_replies=${totalReplies}, error_events=${errEvents}; metadata & redacted errors only, zero plaintext)`,
      schema: COLLECTOR_SCHEMA,
      annotations: {
        stream: 'host-runtime',
        environment: 'local',
        platform: os.platform(),
        sanitized: 'true',
      },
      expireTime,
      data: {
        collectedAt,
        host: hostMeta,
        database: {
          exists: true,
          sizeBytes: stat.size,
          lastModifiedAt: stat.mtime.toISOString(),
          schemaVersion,
        },
        brainRuns,
        pendingReplies,
        brainEvents,
        schedules,
        pendingWakeups,
      },
    };
  } finally {
    db.close();
  }
}
