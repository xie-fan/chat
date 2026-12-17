#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
import { collectServerOps } from './collectors/server-ops.mjs';
import { collectHostRuntimeTelemetry } from './collectors/host-runtime.mjs';
import { syncRepoDocs } from './collectors/docs.mjs';
import { collectTestSummary } from './collectors/test-summary.mjs';
import {
  acquireLock,
  appendSyncLog,
  loadState,
  readWorkspaceId,
  REPO_ROOT,
  saveState,
  STATE_PATH,
} from './lib/state.mjs';
import {
  checkStitchStatus,
  fetchContextSchema,
  fetchUploadFileSchema,
  getStitchRunnerInfo,
  uploadGuardedFile,
  upsertContext,
} from './lib/stitch-cli.mjs';

function parseArgs(argv) {
  const positionals = [];
  const flags = {};
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a.startsWith('--')) {
      const eq = a.indexOf('=');
      if (eq > 2) {
        flags[a.slice(2, eq)] = a.slice(eq + 1);
      } else {
        const key = a.slice(2);
        const next = argv[i + 1];
        if (next !== undefined && !next.startsWith('--')) {
          flags[key] = next;
          i += 1;
        } else {
          flags[key] = true;
        }
      }
    } else {
      positionals.push(a);
    }
  }
  return { command: positionals[0] || 'help', positionals: positionals.slice(1), flags };
}

function parseAnnotations(raw) {
  if (!raw || typeof raw !== 'string') return {};
  const out = {};
  for (const pair of raw.split(',')) {
    const idx = pair.indexOf('=');
    if (idx > 0) {
      const k = pair.slice(0, idx).trim();
      const v = pair.slice(idx + 1).trim();
      if (k) out[k] = v;
    }
  }
  return out;
}

function printHelp() {
  console.log(`Stitch Loop Custom Telemetry & Context Sync CLI (xie-fan/chat)

Usage:
  node scripts/stitch-loop/cli.mjs <command> [options]

Commands:
  sync          Run multiple streams (default: server-ops,host-runtime,docs)
                --streams=server-ops,host-runtime,docs[,tests]
                --window=24h        Server log window (default: 24h)
                --dry-run           Validate schema & preview redacted payloads only
                --force             Force update even if content hash is unchanged
                --quiet             Compact JSON summary output

  server-ops    Collect production server logs (WARN/ERROR/panic) + read-only DB/HTTP metrics
                --window=24h --tail=5000 --ttl-days=14 [--dry-run] [--force]

  host-runtime  Collect local host-runtime.db built-in agent telemetry (zero plaintext)
                --db=<path> --ttl-days=14 [--dry-run] [--force]

  docs          Upload/sync key repo docs (CONTEXT.md, GLOSSARY.md, docs/adr/*.md, docs/code-review-*.md)
                --paths=a.md,b.md --no-replace [--dry-run] [--force]

  tests         Collect & upload unit/smoke test summary
                --run=app|server|host-runtime|all  Execute suite(s) and summarize
                --cmd="<shell cmd>"                Execute custom command/smoke script
                --from-log=<path>                  Parse existing test log file
                --suite-name=<name>                Label for --cmd / --from-log
                (Omit --run/--cmd/--from-log for lightweight inventory snapshot)

  push          Generic manual structured context upsert (auto create/edit tracked in .stitch/)
                --slot=<slot-name> --source=<dataSource> --description="<desc>"
                (--file=<json-file> | --data='<json>' | --stdin)
                [--annotations=k=v,k2=v2] [--schema="<schema>"] [--ttl-days=14] [--dry-run]

  upload <path> Generic guarded wrapper for 'stitch upload file' (blocks secrets/.env/.db)
                [--name="<label>"] [--description="<desc>"] [--mime-type="<mime>"]
                [--no-replace] [--dry-run] [--force]

  validate      Verify live Stitch CLI schemas (create/edit context & upload file) and auth status
  status        Show Stitch auth status, workspace ID, and .stitch/loop-state.json entries
`);
}

function ensureValidAuth() {
  const status = checkStitchStatus();
  if (!status.authenticated || status.status !== 'Valid') {
    throw new Error(
      `Stitch authentication is not valid (authenticated=${status.authenticated}, status=${status.status}). Run "stitch login" interactively first.`,
    );
  }
  return status;
}

async function handleServerOps({ workspace, state, flags }) {
  const payload = await collectServerOps({
    logWindow: typeof flags.window === 'string' ? flags.window : '24h',
    logTail: flags.tail ? Number(flags.tail) : 5000,
    ttlDays: flags['ttl-days'] ? Number(flags['ttl-days']) : 14,
  });
  return upsertContext({
    workspace,
    slot: typeof flags.slot === 'string' ? flags.slot : 'server-ops',
    payload,
    state,
    dryRun: Boolean(flags['dry-run']),
    force: Boolean(flags.force),
  });
}

function handleHostRuntime({ workspace, state, flags }) {
  const payload = collectHostRuntimeTelemetry({
    dbPath: typeof flags.db === 'string' ? flags.db : undefined,
    ttlDays: flags['ttl-days'] ? Number(flags['ttl-days']) : 14,
  });
  return upsertContext({
    workspace,
    slot: typeof flags.slot === 'string' ? flags.slot : 'host-runtime',
    payload,
    state,
    dryRun: Boolean(flags['dry-run']),
    force: Boolean(flags.force),
  });
}

function handleDocs({ workspace, state, flags }) {
  const explicitPaths =
    typeof flags.paths === 'string'
      ? flags.paths
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean)
      : undefined;
  return syncRepoDocs({
    workspace,
    state,
    paths: explicitPaths,
    dryRun: Boolean(flags['dry-run']),
    force: Boolean(flags.force),
    replaceOld: !flags['no-replace'],
  });
}

function handleTests({ workspace, state, flags }) {
  const suites =
    typeof flags.run === 'string'
      ? flags.run
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean)
      : [];
  const payload = collectTestSummary({
    suites,
    customCmd: typeof flags.cmd === 'string' ? flags.cmd : null,
    fromLog: typeof flags['from-log'] === 'string' ? flags['from-log'] : null,
    suiteName: typeof flags['suite-name'] === 'string' ? flags['suite-name'] : 'custom',
    ttlDays: flags['ttl-days'] ? Number(flags['ttl-days']) : 14,
  });
  return upsertContext({
    workspace,
    slot: typeof flags.slot === 'string' ? flags.slot : 'test-summary',
    payload,
    state,
    dryRun: Boolean(flags['dry-run']),
    force: Boolean(flags.force),
  });
}

function handlePush({ workspace, state, flags }) {
  const slot = typeof flags.slot === 'string' ? flags.slot.trim() : '';
  const dataSource = typeof flags.source === 'string' ? flags.source.trim() : 'manual';
  const description = typeof flags.description === 'string' ? flags.description.trim() : '';
  if (!slot) throw new Error('push requires --slot=<slot-name>');
  if (!description) throw new Error('push requires --description="<factual summary>"');

  let rawDataText = null;
  if (typeof flags.file === 'string') {
    const abs = path.resolve(REPO_ROOT, flags.file);
    rawDataText = fs.readFileSync(abs, 'utf8');
  } else if (typeof flags.data === 'string') {
    rawDataText = flags.data;
  } else if (flags.stdin) {
    rawDataText = fs.readFileSync(0, 'utf8');
  } else {
    throw new Error('push requires one of --file=<path.json>, --data=\'<json>\', or --stdin');
  }

  let parsedData;
  try {
    parsedData = JSON.parse(rawDataText);
  } catch (err) {
    throw new Error(`Invalid JSON data for push: ${err.message}`);
  }
  if (!parsedData || typeof parsedData !== 'object' || Array.isArray(parsedData)) {
    parsedData = { value: parsedData };
  }

  const ttlDays = flags['ttl-days'] ? Number(flags['ttl-days']) : null;
  const payload = {
    dataSource,
    description,
    data: parsedData,
    schema: typeof flags.schema === 'string' ? flags.schema : undefined,
    annotations: {
      stream: 'manual-push',
      slot,
      sanitized: 'true',
      ...parseAnnotations(flags.annotations),
    },
    expireTime:
      ttlDays && Number.isFinite(ttlDays)
        ? new Date(Date.now() + ttlDays * 24 * 60 * 60 * 1000).toISOString()
        : undefined,
  };

  return upsertContext({
    workspace,
    slot,
    payload,
    state,
    dryRun: Boolean(flags['dry-run']),
    force: Boolean(flags.force),
  });
}

function handleUpload({ workspace, state, positionals, flags }) {
  const target = positionals[0] || (typeof flags.file === 'string' ? flags.file : '');
  if (!target) throw new Error('upload requires a file path: upload <path>');
  return uploadGuardedFile({
    workspace,
    filePath: path.resolve(REPO_ROOT, target),
    name: typeof flags.name === 'string' ? flags.name : undefined,
    description: typeof flags.description === 'string' ? flags.description : undefined,
    mimeType: typeof flags['mime-type'] === 'string' ? flags['mime-type'] : undefined,
    state,
    dryRun: Boolean(flags['dry-run']),
    force: Boolean(flags.force),
    replaceOld: !flags['no-replace'],
  });
}

async function main() {
  const { command, positionals, flags } = parseArgs(process.argv.slice(2));
  if (command === 'help' || flags.help || flags.h) {
    printHelp();
    return;
  }

  const workspace = readWorkspaceId(typeof flags.workspace === 'string' ? flags.workspace : undefined);
  const dryRun = Boolean(flags['dry-run']);

  if (command === 'validate') {
    const auth = ensureValidAuth();
    const createSchema = fetchContextSchema('create');
    const editSchema = fetchContextSchema('edit');
    const uploadSchema = fetchUploadFileSchema();
    console.log(
      JSON.stringify(
        {
          ok: true,
          runner: getStitchRunnerInfo().resolvedPath,
          workspace,
          user: auth.user,
          authStatus: auth.status,
          schemas: {
            createContextBodyKeys: Object.keys(createSchema?.properties?.body?.properties || {}),
            createContextRequired: createSchema?.properties?.body?.required || [],
            editContextBodyKeys: Object.keys(editSchema?.properties?.body?.properties || {}),
            uploadFileFlags: Object.keys(uploadSchema?.properties || {}),
          },
        },
        null,
        2,
      ),
    );
    return;
  }

  if (command === 'status') {
    const auth = checkStitchStatus();
    const state = loadState(workspace);
    console.log(
      JSON.stringify(
        {
          runner: getStitchRunnerInfo().resolvedPath,
          workspace,
          statePath: STATE_PATH,
          auth: {
            authenticated: auth.authenticated,
            status: auth.status,
            user: auth.user,
            expiresAt: auth.expiresAt,
            canAutoRefresh: auth.canAutoRefresh,
          },
          trackedSlots: state.slots,
          trackedFiles: state.files,
          lastRun: state.lastRun,
        },
        null,
        2,
      ),
    );
    return;
  }

  ensureValidAuth();
  const releaseLock = dryRun ? () => {} : acquireLock();
  const state = loadState(workspace);

  try {
    let output;
    if (command === 'server-ops') {
      output = await handleServerOps({ workspace, state, flags });
    } else if (command === 'host-runtime') {
      output = handleHostRuntime({ workspace, state, flags });
    } else if (command === 'docs') {
      output = handleDocs({ workspace, state, flags });
    } else if (command === 'tests') {
      output = handleTests({ workspace, state, flags });
    } else if (command === 'push') {
      output = handlePush({ workspace, state, flags });
    } else if (command === 'upload') {
      output = handleUpload({ workspace, state, positionals, flags });
    } else if (command === 'sync') {
      const requested =
        typeof flags.streams === 'string'
          ? flags.streams
              .split(',')
              .map((s) => s.trim())
              .filter(Boolean)
          : ['server-ops', 'host-runtime', 'docs'];

      const results = {};
      const errors = {};

      for (const stream of requested) {
        try {
          if (stream === 'server-ops') {
            results['server-ops'] = await handleServerOps({ workspace, state, flags });
          } else if (stream === 'host-runtime') {
            results['host-runtime'] = handleHostRuntime({ workspace, state, flags });
          } else if (stream === 'docs') {
            results.docs = handleDocs({ workspace, state, flags });
          } else if (stream === 'tests') {
            results.tests = handleTests({ workspace, state, flags });
          } else {
            throw new Error(`Unknown stream "${stream}"`);
          }
        } catch (err) {
          errors[stream] = err?.message || String(err);
        }
      }

      output = {
        command: 'sync',
        workspace,
        dryRun,
        streams: requested,
        results,
        errors,
        ok: Object.keys(errors).length === 0,
      };
    } else {
      throw new Error(`Unknown command "${command}". Run with --help for usage.`);
    }

    if (!dryRun) {
      state.lastRun = {
        command,
        at: new Date().toISOString(),
        ok: output?.ok !== false,
      };
      saveState(state);
      appendSyncLog({
        command,
        dryRun: false,
        ok: output?.ok !== false,
        summary:
          command === 'sync'
            ? Object.fromEntries(
                Object.entries(output.results || {}).map(([k, v]) => [
                  k,
                  v.action || `uploaded=${v.uploaded},skipped=${v.skippedUnchanged}`,
                ]),
              )
            : output?.action || 'ok',
        errors: output?.errors || null,
      });
    }

    if (flags.quiet) {
      console.log(JSON.stringify({ ok: output?.ok !== false, command, dryRun }));
    } else {
      console.log(JSON.stringify(output, null, 2));
    }

    if (output?.ok === false) {
      process.exitCode = 1;
    }
  } finally {
    releaseLock();
  }
}

main().catch((err) => {
  console.error(`[stitch-loop] ERROR: ${err?.message || err}`);
  process.exit(1);
});
