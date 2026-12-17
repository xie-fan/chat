import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fingerprintError, stripAnsi } from '../lib/redactor.mjs';
import { REPO_ROOT } from '../lib/state.mjs';

const TEST_SCHEMA =
  'v1: { collectedAt, git, mode, suites: [{ name, command, status, exitCode, durationMs, passed, failed, skipped, failedTests, errorSample }] }';

function getGitMeta() {
  const runGit = (args) => {
    const res = spawnSync('git', args, { cwd: REPO_ROOT, encoding: 'utf8', windowsHide: true });
    return res.status === 0 ? (res.stdout || '').trim() : null;
  };
  const branch = runGit(['rev-parse', '--abbrev-ref', 'HEAD']);
  const commit = runGit(['rev-parse', '--short', 'HEAD']);
  const statusOut = runGit(['status', '--porcelain']) || '';
  const dirtyFilesCount = statusOut ? statusOut.split(/\r?\n/).filter(Boolean).length : 0;
  return { branch, commit, dirtyFilesCount };
}

function parseCargoTestOutput(raw) {
  const clean = stripAnsi(raw);
  let passed = 0;
  let failed = 0;
  let skipped = 0;
  const failedTests = [];

  for (const line of clean.split(/\r?\n/)) {
    const summary = line.match(/test result:\s+\w+\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored/);
    if (summary) {
      passed += Number(summary[1]);
      failed += Number(summary[2]);
      skipped += Number(summary[3]);
    }
    const failMatch = line.match(/^test\s+([^\s]+)\s+\.\.\.\s+FAILED\s*$/);
    if (failMatch && failedTests.length < 30) {
      failedTests.push(failMatch[1]);
    }
  }
  return { passed, failed, skipped, failedTests };
}

function parseVitestOutput(raw) {
  const clean = stripAnsi(raw);
  let passed = 0;
  let failed = 0;
  let skipped = 0;
  const failedTests = [];

  for (const line of clean.split(/\r?\n/)) {
    if (/^\s*Tests\s+/i.test(line)) {
      const mPass = line.match(/(\d+)\s+passed/i);
      const mFail = line.match(/(\d+)\s+failed/i);
      const mSkip = line.match(/(\d+)\s+(?:skipped|todo)/i);
      if (mPass) passed = Number(mPass[1]);
      if (mFail) failed = Number(mFail[1]);
      if (mSkip) skipped = Number(mSkip[1]);
    }
    const failLine = line.match(/^\s*(?:FAIL|×|✗)\s+(.+)$/);
    if (failLine && failedTests.length < 30) {
      failedTests.push(fingerprintError(failLine[1], 140));
    }
  }
  return { passed, failed, skipped, failedTests };
}

function parseSmokeOutput(raw) {
  const clean = stripAnsi(raw);
  let passed = 0;
  let failed = 0;
  const failedTests = [];
  for (const line of clean.split(/\r?\n/)) {
    if (/^\s*[✓✔]\s+/.test(line)) passed += 1;
    const failMatch = line.match(/^\s*[✗✘×]\s+(.+)$/);
    if (failMatch) {
      failed += 1;
      if (failedTests.length < 30) failedTests.push(fingerprintError(failMatch[1], 140));
    }
  }
  return { passed, failed, skipped: 0, failedTests };
}

function parseGenericOutput(raw, parserHint = 'auto') {
  if (parserHint === 'cargo') return parseCargoTestOutput(raw);
  if (parserHint === 'vitest') return parseVitestOutput(raw);
  if (parserHint === 'smoke') return parseSmokeOutput(raw);
  const cargo = parseCargoTestOutput(raw);
  if (cargo.passed + cargo.failed + cargo.skipped > 0) return cargo;
  const vitest = parseVitestOutput(raw);
  if (vitest.passed + vitest.failed + vitest.skipped > 0) return vitest;
  return parseSmokeOutput(raw);
}

const SUITE_SPECS = {
  app: {
    name: 'app-unit',
    label: 'pnpm -F app test',
    cmd: process.platform === 'win32' ? 'pnpm.cmd' : 'pnpm',
    args: ['-F', 'app', 'test'],
    parser: 'vitest',
    shell: process.platform === 'win32',
  },
  server: {
    name: 'server-cargo-test',
    label: 'cargo test --manifest-path server/Cargo.toml',
    cmd: 'cargo',
    args: ['test', '--manifest-path', 'server/Cargo.toml'],
    parser: 'cargo',
  },
  'host-runtime': {
    name: 'host-runtime-cargo-test',
    label: 'cargo test --manifest-path crates/host-runtime/Cargo.toml',
    cmd: 'cargo',
    args: ['test', '--manifest-path', 'crates/host-runtime/Cargo.toml'],
    parser: 'cargo',
  },
};

function runSuiteSpec(spec, timeoutMs = 10 * 60 * 1000) {
  const start = Date.now();
  const spawnOpts = {
    cwd: REPO_ROOT,
    encoding: 'utf8',
    windowsHide: true,
    timeout: timeoutMs,
    maxBuffer: 32 * 1024 * 1024,
  };
  const res =
    spec.shell === true
      ? spawnSync([spec.cmd, ...(spec.args || [])].join(' '), { ...spawnOpts, shell: true })
      : spawnSync(spec.cmd, spec.args || [], spawnOpts);
  const durationMs = Date.now() - start;
  const combined = `${res.stdout || ''}\n${res.stderr || ''}`;
  const parsed = parseGenericOutput(combined, spec.parser);
  const exitCode = res.status ?? 1;
  const status = res.error ? 'error' : exitCode === 0 ? 'passed' : 'failed';

  const errorSample =
    status === 'passed'
      ? []
      : [
          ...(res.error ? [fingerprintError(`spawn error: ${res.error.message}`, 200)] : []),
          ...stripAnsi(combined)
            .split(/\r?\n/)
            .filter((l) => /error|fail|panic|exception|✗|×/i.test(l))
            .slice(-10)
            .map((l) => fingerprintError(l, 200)),
        ];

  return {
    name: spec.name,
    command: spec.label,
    status,
    exitCode,
    durationMs,
    passed: parsed.passed,
    failed: parsed.failed,
    skipped: parsed.skipped,
    failedTests: parsed.failedTests,
    errorSample,
  };
}

export function collectTestSummary({
  suites = [],
  customCmd = null,
  fromLog = null,
  suiteName = 'custom-log',
  ttlDays = 14,
} = {}) {
  const collectedAt = new Date().toISOString();
  const expireTime = new Date(Date.now() + ttlDays * 24 * 60 * 60 * 1000).toISOString();
  const git = getGitMeta();
  const results = [];
  let mode = 'inventory';

  if (fromLog) {
    mode = 'from-log';
    const resolved = path.resolve(REPO_ROOT, fromLog);
    const raw = fs.readFileSync(resolved, 'utf8');
    const parsed = parseGenericOutput(raw, 'auto');
    results.push({
      name: suiteName,
      command: `log:${path.basename(resolved)}`,
      status: parsed.failed > 0 ? 'failed' : 'passed',
      exitCode: parsed.failed > 0 ? 1 : 0,
      durationMs: null,
      passed: parsed.passed,
      failed: parsed.failed,
      skipped: parsed.skipped,
      failedTests: parsed.failedTests,
      errorSample:
        parsed.failed > 0
          ? stripAnsi(raw)
              .split(/\r?\n/)
              .filter((l) => /error|fail|panic|✗|×/i.test(l))
              .slice(-10)
              .map((l) => fingerprintError(l, 200))
          : [],
    });
  } else if (customCmd) {
    mode = 'custom-cmd';
    results.push(
      runSuiteSpec({
        name: suiteName || 'custom',
        label: customCmd,
        cmd: customCmd,
        args: [],
        parser: 'auto',
        shell: true,
      }),
    );
  } else if (suites.length > 0) {
    mode = 'executed';
    const expanded = suites.includes('all') ? ['app', 'server', 'host-runtime'] : suites;
    for (const s of expanded) {
      const spec = SUITE_SPECS[s];
      if (!spec) {
        throw new Error(`Unknown test suite "${s}". Available: ${Object.keys(SUITE_SPECS).join(', ')}, all`);
      }
      results.push(runSuiteSpec(spec));
    }
  } else {
    // Lightweight inventory mode (no heavy build/test execution)
    const smokeScripts = ['scripts/e2e.mjs', 'scripts/rt-smoke.mjs', 'scripts/ui-smoke.mjs'].filter((p) =>
      fs.existsSync(path.join(REPO_ROOT, p)),
    );
    results.push({
      name: 'available-test-targets',
      command: 'inventory-only',
      status: 'not-executed',
      exitCode: null,
      durationMs: 0,
      passed: null,
      failed: null,
      skipped: null,
      failedTests: [],
      availableSuites: Object.keys(SUITE_SPECS),
      smokeScripts,
      errorSample: [],
    });
  }

  const totalPassed = results.reduce((acc, r) => acc + (Number.isFinite(r.passed) ? r.passed : 0), 0);
  const totalFailed = results.reduce((acc, r) => acc + (Number.isFinite(r.failed) ? r.failed : 0), 0);
  const overallStatus =
    mode === 'inventory'
      ? 'inventory'
      : results.every((r) => r.status === 'passed')
        ? 'passed'
        : 'failed';

  return {
    dataSource: 'chat-test-summary',
    description:
      mode === 'inventory'
        ? `Test suite inventory snapshot for xie-fan/chat (${git.branch || 'unknown'}@${git.commit || 'unknown'})`
        : `Test & smoke run summary (${overallStatus}: passed=${totalPassed}, failed=${totalFailed}, ${git.branch || 'unknown'}@${git.commit || 'unknown'})`,
    schema: TEST_SCHEMA,
    annotations: {
      stream: 'test-summary',
      environment: 'local',
      status: overallStatus,
      sanitized: 'true',
    },
    expireTime,
    data: {
      collectedAt,
      git,
      mode,
      overallStatus,
      suites: results,
    },
  };
}
