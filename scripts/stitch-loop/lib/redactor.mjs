import path from 'node:path';

// eslint-disable-next-line no-control-regex
const ANSI_RE = /\x1B(?:[@-Z\\-_]|\[[0-?]*[ -/]*[@-~])/g;

const BLOCKED_BASENAMES = new Set([
  '.env',
  'credentials.json',
  'host-auth.json',
  'id_rsa',
  'id_dsa',
  'id_ecdsa',
  'id_ed25519',
  'shadow',
  'gshadow',
  'master.passwd',
  '.e2e-state.json',
]);

const BLOCKED_DIR_SEGMENTS = new Set([
  'secrets',
  '.ssh',
  '.gnupg',
  '.aws',
  '.kube',
  '.stitch',
  'pgdata',
]);

const BLOCKED_EXTENSIONS = new Set([
  '.pem',
  '.key',
  '.p12',
  '.pfx',
  '.jks',
  '.kdbx',
  '.db',
  '.db-wal',
  '.db-shm',
  '.sqlite',
  '.sqlite3',
]);

const SECRET_TEXT_RULES = [
  { name: 'pem-block', re: /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----/g, rep: '<REDACTED_PRIVATE_KEY>' },
  { name: 'jwt', re: /\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b/g, rep: '<REDACTED_JWT>' },
  { name: 'harness-token', re: /\bch_harn_[A-Za-z0-9_-]{8,}\b/g, rep: '<REDACTED_HARNESS_TOKEN>' },
  { name: 'bot-token', re: /\bch_bot_[A-Za-z0-9_-]{8,}\b/g, rep: '<REDACTED_BOT_TOKEN>' },
  { name: 'bearer', re: /\b(Bearer\s+)[A-Za-z0-9._~+/=-]{12,}/gi, rep: '$1<REDACTED_TOKEN>' },
  { name: 'basic-auth', re: /\b(Basic\s+)[A-Za-z0-9+/=]{12,}/gi, rep: '$1<REDACTED_BASIC_AUTH>' },
  { name: 'url-creds', re: /\b((?:postgres(?:ql)?|mysql|redis|amqp|https?):\/\/)([^:/\s@]+):([^@\s]+)@/gi, rep: '$1<USER>:<REDACTED>@' },
  { name: 'provider-key', re: /\b(?:sk-[A-Za-z0-9_-]{16,}|AIza[0-9A-Za-z_-]{20,}|gh[pousr]_[A-Za-z0-9]{20,}|AKIA[0-9A-Z]{16})\b/g, rep: '<REDACTED_API_KEY>' },
  { name: 'kv-secret', re: /(\b(?:password|passwd|pwd|secret|jwt_secret|api_key|apikey|access_token|refresh_token|bot_token|authorization|cookie|set-cookie|client_secret)\b\s*[:=]\s*["']?)([^\s"',;}\]]{4,})/gi, rep: '$1<REDACTED>' },
  { name: 'query-secret', re: /([?&](?:t|token|ticket|access_token|api_key|key|secret|password)=)([^&\s"']+)/gi, rep: '$1<REDACTED>' },
  { name: 'win-user-path', re: /[A-Za-z]:\\Users\\[^\\/\s"']+/g, rep: '<USER_HOME>' },
  { name: 'unix-home-path', re: /\/(?:home|Users)\/[^/\s"']+/g, rep: '<USER_HOME>' },
  { name: 'email', re: /\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b/g, rep: '<REDACTED_EMAIL>' },
  { name: 'ipv4', re: /\b(?:\d{1,3}\.){3}\d{1,3}\b/g, rep: '<IP>' },
];

const HARD_LEAK_DETECTORS = [
  { name: 'private-key', re: /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----/ },
  { name: 'jwt', re: /\beyJ[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}\b/ },
  { name: 'harness-token', re: /\bch_harn_[A-Za-z0-9_-]{8,}\b/ },
  { name: 'bearer-raw', re: /\bBearer\s+(?!<REDACTED)[A-Za-z0-9._~+/=-]{20,}/i },
  { name: 'url-creds', re: /\b(?:postgres(?:ql)?|mysql|redis):\/\/[^:/\s@]+:(?!<REDACTED)[^@\s]{3,}@/i },
  { name: 'provider-key', re: /\b(?:sk-(?!<)[A-Za-z0-9_-]{20,}|AIza[0-9A-Za-z_-]{20,}|gh[pousr]_[A-Za-z0-9]{20,}|AKIA[0-9A-Z]{16})\b/ },
  { name: 'env-jwt-secret', re: /\bJWT_SECRET\s*=\s*(?!<REDACTED|\$\{)[^\s"'`]{8,}/ },
];

export function stripAnsi(text) {
  return String(text ?? '').replace(ANSI_RE, '');
}

export function redactText(text, { maskIp = true, maskEmail = true, maxLength = 0 } = {}) {
  let out = stripAnsi(text);
  for (const rule of SECRET_TEXT_RULES) {
    if (!maskIp && rule.name === 'ipv4') continue;
    if (!maskEmail && rule.name === 'email') continue;
    out = out.replace(rule.re, rule.rep);
  }
  if (maxLength > 0 && out.length > maxLength) {
    out = out.slice(0, maxLength - 3) + '...';
  }
  return out;
}

/**
 * Normalizes variable IDs/timestamps inside error lines so repeated errors
 * collapse into a single deduplicated fingerprint.
 */
export function fingerprintError(text, maxLength = 220) {
  let s = redactText(text, { maskIp: true, maskEmail: true });
  s = s
    .replace(/\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?Z?\b/g, '<TS>')
    .replace(/\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/gi, '<UUID>')
    .replace(/\b0x[0-9a-f]{6,}\b/gi, '<HEX>')
    .replace(/\b[0-9a-f]{32,}\b/gi, '<HASH>')
    .replace(/\b\d{5,}\b/g, '<NUM>')
    .replace(/\s+/g, ' ')
    .trim();
  if (s.length > maxLength) {
    s = s.slice(0, maxLength - 3) + '...';
  }
  return s;
}

export function redactValue(value, options = {}) {
  if (value === null || value === undefined) return value;
  if (typeof value === 'string') return redactText(value, options);
  if (typeof value === 'number' || typeof value === 'boolean') return value;
  if (Array.isArray(value)) return value.map((item) => redactValue(item, options));
  if (typeof value === 'object') {
    const out = {};
    for (const [k, v] of Object.entries(value)) {
      out[k] = redactValue(v, options);
    }
    return out;
  }
  return value;
}

export function assertSafeUploadPath(filePath) {
  const resolved = path.resolve(filePath);
  const normalized = resolved.replace(/\\/g, '/');
  const segments = normalized.split('/').filter(Boolean).map((s) => s.toLowerCase());
  const base = segments[segments.length - 1] ?? '';
  const ext = path.extname(base).toLowerCase();

  if (BLOCKED_BASENAMES.has(base) || base.startsWith('.env.')) {
    throw new Error(`Blocked sensitive file path: ${filePath}`);
  }
  if (BLOCKED_EXTENSIONS.has(ext)) {
    throw new Error(`Blocked sensitive file extension (${ext}): ${filePath}`);
  }
  for (const seg of segments.slice(0, -1)) {
    if (BLOCKED_DIR_SEGMENTS.has(seg)) {
      throw new Error(`Blocked sensitive directory segment (${seg}): ${filePath}`);
    }
  }
  return resolved;
}

export function scanForSecrets(serializedText) {
  const hits = [];
  for (const d of HARD_LEAK_DETECTORS) {
    if (d.re.test(serializedText)) {
      hits.push(d.name);
    }
  }
  return hits;
}

export function assertNoSecrets(serializedText, label = 'payload') {
  const hits = scanForSecrets(serializedText);
  if (hits.length > 0) {
    throw new Error(
      `Refusing to send ${label}: detected unredacted secret patterns [${hits.join(', ')}]`,
    );
  }
}
