import { spawnSync } from 'node:child_process';
import { fingerprintError, redactText, stripAnsi } from '../lib/redactor.mjs';

const SERVER_OPS_SCHEMA =
  'v1: { collectedAt, target, publicProbe, adminOverview, containers, logs, caddyAccess, database }';

const DEFAULT_BASE_URL = 'https://chat.287152.xyz';
const DEFAULT_SSH_HOST = 'fan@192.168.6.212';
const DEFAULT_CADDY_SSH_HOST = 'tencent';
const DEFAULT_CADDY_LOG_PATH = '/var/log/caddy/chat.log';
const DEFAULT_SERVER_CONTAINER = 'chat-server-1';
const DEFAULT_DB_CONTAINER = 'chat-db-1';

async function probePublicServer(baseUrl) {
  const url = `${baseUrl.replace(/\/+$/, '')}/v1/server-info`;
  const started = Date.now();
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 8000);
  try {
    const res = await fetch(url, {
      method: 'GET',
      headers: { accept: 'application/json' },
      signal: controller.signal,
    });
    const latencyMs = Date.now() - started;
    let payload = null;
    try {
      payload = await res.json();
    } catch {
      payload = null;
    }
    // Whitelist only non-sensitive server capability fields
    const safeInfo =
      payload && typeof payload === 'object'
        ? {
            registrationMode: payload.registration_mode ?? null,
            pushAvailable: Boolean(payload.push_available ?? payload.push_enabled),
            androidFcmAvailable: Boolean(payload.android_fcm_available),
            meetingConfigured: Boolean(payload.meeting_base_url ?? payload.meeting_url),
          }
        : null;
    return {
      reachable: res.ok,
      httpStatus: res.status,
      latencyMs,
      serverInfo: safeInfo,
      error: null,
    };
  } catch (err) {
    return {
      reachable: false,
      httpStatus: null,
      latencyMs: Date.now() - started,
      serverInfo: null,
      error: fingerprintError(err?.message || String(err), 160),
    };
  } finally {
    clearTimeout(timer);
  }
}

async function fetchAdminOverview(baseUrl, adminToken) {
  if (!adminToken || !String(adminToken).trim()) {
    return { enabled: false, source: 'not-configured', metrics: null, error: null };
  }
  const url = `${baseUrl.replace(/\/+$/, '')}/v1/admin/overview`;
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 8000);
  try {
    const res = await fetch(url, {
      method: 'GET',
      headers: {
        accept: 'application/json',
        authorization: `Bearer ${String(adminToken).trim()}`,
      },
      signal: controller.signal,
    });
    if (!res.ok) {
      return {
        enabled: true,
        source: '/v1/admin/overview',
        metrics: null,
        error: `HTTP ${res.status}`,
      };
    }
    const j = await res.json();
    return {
      enabled: true,
      source: '/v1/admin/overview',
      metrics: {
        userCount: Number(j.user_count ?? 0),
        adminCount: Number(j.admin_count ?? 0),
        disabledCount: Number(j.disabled_count ?? 0),
        messageCount: Number(j.message_count ?? 0),
        dmCount: Number(j.dm_count ?? 0),
        groupCount: Number(j.group_count ?? 0),
        attachmentCount: Number(j.attachment_count ?? 0),
        attachmentBytes: Number(j.attachment_bytes ?? 0),
        onlineUsers: Number(j.online_users ?? 0),
        onlineConns: Number(j.online_conns ?? 0),
      },
      error: null,
    };
  } catch (err) {
    return {
      enabled: true,
      source: '/v1/admin/overview',
      metrics: null,
      error: fingerprintError(err?.message || String(err), 160),
    };
  } finally {
    clearTimeout(timer);
  }
}

function runSsh(sshHost, remoteCmd, { stdinText = undefined, timeoutMs = 20000 } = {}) {
  const res = spawnSync(
    'ssh',
    ['-o', 'BatchMode=yes', '-o', 'ConnectTimeout=8', sshHost, remoteCmd],
    {
      input: stdinText,
      encoding: 'utf8',
      windowsHide: true,
      timeout: timeoutMs,
      maxBuffer: 16 * 1024 * 1024,
    },
  );
  if (res.error) {
    return { ok: false, status: 1, stdout: '', stderr: res.error.message };
  }
  return {
    ok: res.status === 0,
    status: res.status ?? 1,
    stdout: res.stdout || '',
    stderr: res.stderr || '',
  };
}

function parseServerLogs(rawLogs, windowLabel) {
  const lines = stripAnsi(rawLogs).split(/\r?\n/);
  const counts = { totalLines: 0, info: 0, warn: 0, error: 0, panic: 0 };
  const byTarget = {};
  const fingerprints = new Map();

  // Example docker --timestamps + tracing_subscriber line:
  // 2026-12-17T02:14:41.444342982Z 2026-12-17T02:14:41.443229Z  WARN chat_server::ws: message...
  const tracingRe =
    /^(?:(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z)\s+)?(?:\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z\s+)?(TRACE|DEBUG|INFO|WARN|ERROR)\s+([^:\s]+(?:::[^:\s]+)*):\s*(.*)$/;
  const panicRe = /(?:thread\s+'[^']+'\s+panicked\s+at|panicked\s+at|fatal runtime error)/i;

  for (const rawLine of lines) {
    const line = rawLine.trim();
    if (!line) continue;
    counts.totalLines += 1;

    let level = null;
    let ts = null;
    let target = 'unknown';
    let message = line;

    const m = line.match(tracingRe);
    if (m) {
      ts = m[1] || null;
      const lvl = m[2];
      target = m[3] || 'unknown';
      message = m[4] || '';
      if (lvl === 'INFO') {
        counts.info += 1;
        if (!panicRe.test(message)) continue;
        level = 'PANIC';
      } else if (lvl === 'WARN') {
        counts.warn += 1;
        level = 'WARN';
      } else if (lvl === 'ERROR') {
        counts.error += 1;
        level = 'ERROR';
      } else {
        continue;
      }
    } else if (panicRe.test(line)) {
      const tsMatch = line.match(/^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z)\s+(.*)$/);
      if (tsMatch) {
        ts = tsMatch[1];
        message = tsMatch[2];
      }
      level = 'PANIC';
      target = 'rust-panic';
      counts.panic += 1;
    } else if (/\bERROR\b/.test(line)) {
      level = 'ERROR';
      counts.error += 1;
    } else if (/\bWARN\b/.test(line)) {
      level = 'WARN';
      counts.warn += 1;
    } else {
      continue;
    }

    if (level === 'PANIC' && m) {
      counts.panic += 1;
    }

    const safeTarget = redactText(target, { maxLength: 80 });
    byTarget[safeTarget] = (byTarget[safeTarget] || 0) + 1;

    const sig = fingerprintError(message, 200);
    const key = `${level}|${safeTarget}|${sig}`;
    const prev = fingerprints.get(key);
    if (!prev) {
      fingerprints.set(key, {
        level,
        target: safeTarget,
        signature: sig,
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

  const topFingerprints = [...fingerprints.values()]
    .sort((a, b) => {
      const rank = (lvl) => (lvl === 'PANIC' ? 3 : lvl === 'ERROR' ? 2 : 1);
      return rank(b.level) - rank(a.level) || b.count - a.count;
    })
    .slice(0, 20);

  return {
    window: windowLabel,
    counts,
    byTarget,
    topFingerprints,
  };
}

function buildReadOnlyAggregateSql(existingTables) {
  const parts = [];

  if (existingTables.has('users')) {
    parts.push(`'users', (
      SELECT json_build_object(
        'total', count(*),
        'admins', count(*) FILTER (WHERE role = 'admin'),
        'disabled', count(*) FILTER (WHERE disabled_at IS NOT NULL),
        'humans', count(*) FILTER (WHERE account_kind = 'human'),
        'supervisors', count(*) FILTER (WHERE account_kind = 'supervisor'),
        'bots', count(*) FILTER (WHERE bot_owner_id IS NOT NULL),
        'active24h', count(*) FILTER (WHERE last_seen_at >= now() - interval '24 hours'),
        'active7d', count(*) FILTER (WHERE last_seen_at >= now() - interval '7 days')
      ) FROM users
    )`);
  }

  if (existingTables.has('conversations')) {
    parts.push(`'conversations', (
      SELECT json_build_object(
        'total', count(*),
        'active', count(*) FILTER (WHERE dissolved_at IS NULL),
        'dm', count(*) FILTER (WHERE type = 'dm'),
        'group', count(*) FILTER (WHERE type = 'group'),
        'self', count(*) FILTER (WHERE type = 'self')
      ) FROM conversations
    )`);
  }

  if (existingTables.has('messages')) {
    parts.push(`'messages', (
      SELECT json_build_object(
        'total', count(*),
        'last24h', count(*) FILTER (WHERE created_at >= now() - interval '24 hours'),
        'last7d', count(*) FILTER (WHERE created_at >= now() - interval '7 days'),
        'deleted', count(*) FILTER (WHERE deleted_at IS NOT NULL),
        'byKind', COALESCE((
          SELECT json_object_agg(kind, c)
          FROM (SELECT COALESCE(kind, 'text') AS kind, count(*) AS c FROM messages GROUP BY 1) k
        ), '{}'::json)
      ) FROM messages
    )`);
  }

  if (existingTables.has('attachments')) {
    parts.push(`'attachments', (
      SELECT json_build_object(
        'total', count(*),
        'totalBytes', COALESCE(sum(size), 0)::bigint,
        'activeCount', count(*) FILTER (WHERE recalled_at IS NULL),
        'activeBytes', COALESCE(sum(size) FILTER (WHERE recalled_at IS NULL), 0)::bigint,
        'last24hCount', count(*) FILTER (WHERE created_at >= now() - interval '24 hours')
      ) FROM attachments
    )`);
  }

  if (existingTables.has('sessions')) {
    parts.push(`'sessions', (
      SELECT json_build_object(
        'active', count(*) FILTER (WHERE revoked_at IS NULL),
        'used24h', count(*) FILTER (WHERE revoked_at IS NULL AND last_used_at >= now() - interval '24 hours'),
        'used7d', count(*) FILTER (WHERE revoked_at IS NULL AND last_used_at >= now() - interval '7 days')
      ) FROM sessions
    )`);
  }

  if (existingTables.has('bots')) {
    parts.push(`'bots', (
      SELECT json_build_object(
        'total', count(*),
        'withWebhook', count(*) FILTER (WHERE webhook_url IS NOT NULL AND btrim(webhook_url) <> '')
      ) FROM bots
    )`);
  }

  if (existingTables.has('push_devices') || existingTables.has('android_fcm_devices')) {
    const ntfyExpr = existingTables.has('push_devices') ? '(SELECT count(*) FROM push_devices)' : '0';
    const fcmExpr = existingTables.has('android_fcm_devices') ? '(SELECT count(*) FROM android_fcm_devices)' : '0';
    parts.push(`'push', json_build_object('ntfyDevices', ${ntfyExpr}, 'androidFcmDevices', ${fcmExpr})`);
  }

  if (existingTables.has('acp_hosts')) {
    parts.push(`'hosts', (
      SELECT json_build_object(
        'total', count(*),
        'online', count(*) FILTER (WHERE online IS TRUE)
      ) FROM acp_hosts
    )`);
  }

  if (existingTables.has('supervisors')) {
    parts.push(`'supervisors', (
      SELECT json_build_object(
        'total', count(*),
        'enabled', count(*) FILTER (WHERE disabled_at IS NULL)
      ) FROM supervisors
    )`);
  }

  if (existingTables.has('supervisor_tasks')) {
    parts.push(`'supervisorTasks', (
      SELECT json_build_object(
        'total', count(*),
        'byState', COALESCE((
          SELECT json_object_agg(state, c)
          FROM (SELECT COALESCE(state, 'unknown') AS state, count(*) AS c FROM supervisor_tasks GROUP BY 1) s
        ), '{}'::json)
      ) FROM supervisor_tasks
    )`);
  }

  if (existingTables.has('harness_sessions')) {
    parts.push(`'harnessSessions', (
      SELECT json_build_object(
        'total', count(*)
      ) FROM harness_sessions
    )`);
  }

  return [
    'BEGIN TRANSACTION READ ONLY;',
    `SELECT json_build_object(${parts.join(',\n')});`,
    'COMMIT;',
  ].join('\n');
}

function collectRemoteViaSsh({
  sshHost,
  serverContainer,
  dbContainer,
  logWindow,
  logTail,
}) {
  // 1. Containers health & uptime (anchored prefix so unrelated containers like wechat-* are excluded)
  const psRes = runSsh(
    sshHost,
    'docker ps --filter "name=^/chat-" --format "{{.Names}}\\t{{.Status}}"',
  );
  if (!psRes.ok) {
    return {
      sshReachable: false,
      sshError: fingerprintError(psRes.stderr || psRes.stdout || 'ssh failed', 180),
      containers: [],
      logs: null,
      database: null,
    };
  }

  const containers = psRes.stdout
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean)
    .map((l) => {
      const [name, ...rest] = l.split('\t');
      return { name, status: rest.join(' ') };
    });

  // 2. Server container logs (WARN/ERROR/panic redacted aggregation)
  const logsCmd = `docker logs --since ${logWindow} --tail ${logTail} --timestamps ${serverContainer} 2>&1`;
  const logsRes = runSsh(sshHost, logsCmd, { timeoutMs: 25000 });
  const logs = logsRes.ok
    ? parseServerLogs(logsRes.stdout, logWindow)
    : {
        window: logWindow,
        error: fingerprintError(logsRes.stderr || 'docker logs failed', 160),
      };

  // 3. Read-only Postgres aggregate stats (strictly counts/bytes, zero message/user content)
  let database = null;
  const tablesRes = runSsh(
    sshHost,
    `docker exec -i ${dbContainer} psql -U chat -d chat -v ON_ERROR_STOP=1 -At`,
    {
      stdinText:
        "BEGIN TRANSACTION READ ONLY;\nSELECT tablename FROM pg_tables WHERE schemaname = 'public' ORDER BY tablename;\nCOMMIT;\n",
      timeoutMs: 15000,
    },
  );

  if (!tablesRes.ok) {
    database = {
      reachable: false,
      error: fingerprintError(tablesRes.stderr || 'psql table list failed', 160),
    };
  } else {
    const existingTables = new Set(
      tablesRes.stdout
        .split(/\r?\n/)
        .map((s) => s.trim())
        .filter((s) => s && s !== 'BEGIN' && s !== 'COMMIT'),
    );
    const aggSql = buildReadOnlyAggregateSql(existingTables);
    const aggRes = runSsh(
      sshHost,
      `docker exec -i ${dbContainer} psql -U chat -d chat -v ON_ERROR_STOP=1 -At`,
      { stdinText: aggSql + '\n', timeoutMs: 20000 },
    );

    if (!aggRes.ok) {
      database = {
        reachable: false,
        tableCount: existingTables.size,
        error: fingerprintError(aggRes.stderr || 'psql aggregate failed', 180),
      };
    } else {
      const jsonLine = aggRes.stdout
        .split(/\r?\n/)
        .map((l) => l.trim())
        .find((l) => l.startsWith('{') && l.endsWith('}'));
      let stats = null;
      if (jsonLine) {
        try {
          stats = JSON.parse(jsonLine);
        } catch {
          stats = null;
        }
      }
      database = {
        reachable: true,
        readOnly: true,
        tableCount: existingTables.size,
        hasHarnessSessionsTable: existingTables.has('harness_sessions'),
        stats,
      };
    }
  }

  return {
    sshReachable: true,
    sshError: null,
    containers,
    logs,
    database,
  };
}

function parseWindowSeconds(windowLabel) {
  const m = String(windowLabel || '24h').trim().match(/^(\d+)([smhd])$/i);
  if (!m) return 24 * 3600;
  const n = Number(m[1]);
  const unit = m[2].toLowerCase();
  if (unit === 's') return n;
  if (unit === 'm') return n * 60;
  if (unit === 'h') return n * 3600;
  if (unit === 'd') return n * 86400;
  return 24 * 3600;
}

function percentile(sortedNums, p) {
  if (sortedNums.length === 0) return null;
  const idx = Math.min(sortedNums.length - 1, Math.max(0, Math.ceil((p / 100) * sortedNums.length) - 1));
  return Math.round(sortedNums[idx]);
}

function normalizeRoutePath(rawUri) {
  const withoutQuery = String(rawUri || '/').split('?')[0];
  if (withoutQuery.startsWith('/assets/')) return '/assets/*';
  return withoutQuery
    .replace(/\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/gi, ':id')
    .replace(/\/[0-9a-f]{24,}(?=\/|$)/gi, '/:hash')
    .replace(/\/\d{3,}(?=\/|$)/g, '/:num')
    .slice(0, 140);
}

function isLongPollOrUpgrade(routePath, status) {
  return (
    status === 101 ||
    routePath === '/v1/ws' ||
    routePath.endsWith('/bot/updates') ||
    routePath.endsWith('/wait')
  );
}

function collectCaddyAccessSummary({ caddySshHost, caddyLogPath, logWindow, logTail }) {
  if (!caddySshHost) {
    return { reachable: false, enabled: false, error: null };
  }
  const cmd = `sudo tail -n ${Math.max(100, Number(logTail) || 5000)} ${caddyLogPath} 2>/dev/null || true`;
  const res = runSsh(caddySshHost, cmd, { timeoutMs: 15000 });
  if (!res.ok) {
    return {
      reachable: false,
      enabled: true,
      window: logWindow,
      error: fingerprintError(res.stderr || res.stdout || 'caddy ssh failed', 160),
    };
  }

  const nowSec = Date.now() / 1000;
  const cutoffSec = nowSec - parseWindowSeconds(logWindow);
  const byStatusClass = { '1xx': 0, '2xx': 0, '3xx': 0, '4xx': 0, '5xx': 0, other: 0 };
  const gatewayErrors = { '502': 0, '503': 0, '504': 0 };
  const latenciesMs = [];
  const errorRoutes = new Map();
  const slowRoutes = new Map();
  let totalRequests = 0;
  let slowRequestsCount = 0;
  let parseErrors = 0;

  for (const rawLine of res.stdout.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || !line.startsWith('{')) continue;
    let obj;
    try {
      obj = JSON.parse(line);
    } catch {
      parseErrors += 1;
      continue;
    }

    const ts = Number(obj.ts);
    if (Number.isFinite(ts) && ts < cutoffSec) continue;

    totalRequests += 1;
    const status = Number(obj.status || 0);
    const method = String(obj.request?.method || 'UNKNOWN').toUpperCase().slice(0, 12);
    const routePath = normalizeRoutePath(obj.request?.uri || '/');
    const durationMs = Number.isFinite(obj.duration) ? Math.round(obj.duration * 1000) : null;

    if (status >= 100 && status < 200) byStatusClass['1xx'] += 1;
    else if (status >= 200 && status < 300) byStatusClass['2xx'] += 1;
    else if (status >= 300 && status < 400) byStatusClass['3xx'] += 1;
    else if (status >= 400 && status < 500) byStatusClass['4xx'] += 1;
    else if (status >= 500 && status < 600) byStatusClass['5xx'] += 1;
    else byStatusClass.other += 1;

    if (status === 502) gatewayErrors['502'] += 1;
    else if (status === 503) gatewayErrors['503'] += 1;
    else if (status === 504) gatewayErrors['504'] += 1;

    const longPoll = isLongPollOrUpgrade(routePath, status);
    if (durationMs !== null && !longPoll) {
      latenciesMs.push(durationMs);
      if (durationMs >= 1000) {
        slowRequestsCount += 1;
        const slowKey = `${method} ${routePath}`;
        const prevSlow = slowRoutes.get(slowKey);
        if (!prevSlow) {
          slowRoutes.set(slowKey, { method, path: routePath, count: 1, samples: [durationMs], maxMs: durationMs });
        } else {
          prevSlow.count += 1;
          if (prevSlow.samples.length < 200) prevSlow.samples.push(durationMs);
          if (durationMs > prevSlow.maxMs) prevSlow.maxMs = durationMs;
        }
      }
    }

    if (status >= 400) {
      const errKey = `${status}|${method}|${routePath}`;
      const prevErr = errorRoutes.get(errKey);
      if (!prevErr) {
        errorRoutes.set(errKey, { method, path: routePath, status, count: 1, maxMs: durationMs ?? 0 });
      } else {
        prevErr.count += 1;
        if (durationMs !== null && durationMs > prevErr.maxMs) prevErr.maxMs = durationMs;
      }
    }
  }

  latenciesMs.sort((a, b) => a - b);
  const avgMs =
    latenciesMs.length > 0
      ? Math.round(latenciesMs.reduce((acc, v) => acc + v, 0) / latenciesMs.length)
      : null;

  const topErrorRoutes = [...errorRoutes.values()]
    .sort((a, b) => b.status - a.status || b.count - a.count)
    .slice(0, 15);

  const topSlowRoutes = [...slowRoutes.values()]
    .map((item) => {
      item.samples.sort((a, b) => a - b);
      return {
        method: item.method,
        path: item.path,
        count: item.count,
        p95Ms: percentile(item.samples, 95),
        maxMs: item.maxMs,
      };
    })
    .sort((a, b) => b.count - a.count || (b.p95Ms ?? 0) - (a.p95Ms ?? 0))
    .slice(0, 10);

  return {
    reachable: true,
    enabled: true,
    window: logWindow,
    totalRequests,
    parseErrors,
    byStatusClass,
    gatewayErrors,
    latencyMs: {
      sampleCount: latenciesMs.length,
      avg: avgMs,
      p50: percentile(latenciesMs, 50),
      p95: percentile(latenciesMs, 95),
      max: latenciesMs.length > 0 ? latenciesMs[latenciesMs.length - 1] : null,
    },
    slowRequestsCount,
    topErrorRoutes,
    topSlowRoutes,
  };
}

export async function collectServerOps({
  baseUrl = process.env.STITCH_CHAT_BASE_URL || DEFAULT_BASE_URL,
  sshHost = process.env.STITCH_CHAT_SSH_HOST || DEFAULT_SSH_HOST,
  caddySshHost = process.env.STITCH_CHAT_CADDY_SSH_HOST || DEFAULT_CADDY_SSH_HOST,
  caddyLogPath = process.env.STITCH_CHAT_CADDY_LOG_PATH || DEFAULT_CADDY_LOG_PATH,
  serverContainer = process.env.STITCH_CHAT_SERVER_CONTAINER || DEFAULT_SERVER_CONTAINER,
  dbContainer = process.env.STITCH_CHAT_DB_CONTAINER || DEFAULT_DB_CONTAINER,
  adminToken = process.env.CHAT_ADMIN_TOKEN || '',
  logWindow = '24h',
  logTail = 5000,
  ttlDays = 14,
} = {}) {
  const collectedAt = new Date().toISOString();
  const expireTime = new Date(Date.now() + ttlDays * 24 * 60 * 60 * 1000).toISOString();

  const [publicProbe, adminOverview] = await Promise.all([
    probePublicServer(baseUrl),
    fetchAdminOverview(baseUrl, adminToken),
  ]);

  const remote = collectRemoteViaSsh({
    sshHost,
    serverContainer,
    dbContainer,
    logWindow,
    logTail,
  });

  const caddyAccess = collectCaddyAccessSummary({
    caddySshHost,
    caddyLogPath,
    logWindow,
    logTail,
  });

  const warnCount = remote.logs?.counts?.warn ?? 0;
  const errCount = remote.logs?.counts?.error ?? 0;
  const panicCount = remote.logs?.counts?.panic ?? 0;
  const msg24h = remote.database?.stats?.messages?.last24h ?? null;
  const usersTotal = remote.database?.stats?.users?.total ?? adminOverview.metrics?.userCount ?? null;

  const summaryParts = [
    `http=${publicProbe.httpStatus ?? 'down'}`,
    `ssh=${remote.sshReachable ? 'ok' : 'unreachable'}`,
    `warn=${warnCount}`,
    `error=${errCount}`,
    `panic=${panicCount}`,
  ];
  if (caddyAccess.reachable) {
    summaryParts.push(
      `caddyReq=${caddyAccess.totalRequests}`,
      `caddy4xx=${caddyAccess.byStatusClass['4xx']}`,
      `caddy5xx=${caddyAccess.byStatusClass['5xx']}`,
    );
    if (caddyAccess.latencyMs?.p95 !== null) summaryParts.push(`caddyP95=${caddyAccess.latencyMs.p95}ms`);
  }
  if (usersTotal !== null) summaryParts.push(`users=${usersTotal}`);
  if (msg24h !== null) summaryParts.push(`msg24h=${msg24h}`);

  return {
    dataSource: 'chat-prod-server-ops',
    description: `Production server health, sanitized WARN/ERROR/panic logs + Caddy access summary (${logWindow}), and read-only aggregate metrics for ${baseUrl} (${summaryParts.join(', ')}; zero chat plaintext)`,
    schema: SERVER_OPS_SCHEMA,
    annotations: {
      stream: 'server-ops',
      environment: 'prod',
      service: 'chat-server',
      window: String(logWindow),
      sanitized: 'true',
    },
    expireTime,
    data: {
      collectedAt,
      target: {
        baseUrl,
        sshReachable: remote.sshReachable,
        sshError: remote.sshError,
        caddySshReachable: caddyAccess.reachable,
      },
      publicProbe,
      adminOverview,
      containers: remote.containers,
      logs: remote.logs,
      caddyAccess,
      database: remote.database,
    },
  };
}
