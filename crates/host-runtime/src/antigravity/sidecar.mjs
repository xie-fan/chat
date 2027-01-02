// @chat-sidecar-managed v1
// Controlled Chat Personal Agent Sidecar for Antigravity Desktop App.
// Runs inside ~/.gemini/config/sidecars/chat-personal-agent/ (started by Antigravity Automations).
// Communicates strictly over authenticated loopback IPC with Chat HostRuntime; never uses shell/cmd.exe.

import { execFile } from "node:child_process";
import { accessSync, constants as fsConstants, readFileSync, realpathSync, statSync } from "node:fs";
import path from "node:path";
import { promisify } from "node:util";

const execFileAsync = promisify(execFile);
const BRIDGE_CONFIG_PATH = __CHAT_BRIDGE_CONFIG__;
const SIDECAR_ID = "chat-personal-agent";
const SIDECAR_VERSION = "1";
const POLL_TIMEOUT_MS = 20_000;
const AGENTAPI_META_TIMEOUT_MS = 15_000;
const AGENTAPI_SEND_TIMEOUT_MS = 30_000;
const MAX_PROCESSED_OPS = 512;

let stopping = false;
const processedOps = new Map();

function rememberOp(opId, result) {
  if (processedOps.size >= MAX_PROCESSED_OPS) {
    const firstKey = processedOps.keys().next().value;
    if (firstKey !== undefined) processedOps.delete(firstKey);
  }
  processedOps.set(opId, result);
}

function readBridgeConfig() {
  try {
    const raw = readFileSync(BRIDGE_CONFIG_PATH, "utf8");
    const parsed = JSON.parse(raw);
    if (
      !parsed ||
      typeof parsed !== "object" ||
      parsed.protocol !== "chat_ag_sidecar_v1" ||
      !Number.isInteger(parsed.port) ||
      parsed.port < 1 ||
      parsed.port > 65535 ||
      typeof parsed.secret !== "string" ||
      parsed.secret.length < 32
    ) {
      return null;
    }
    return { port: parsed.port, secret: parsed.secret };
  } catch {
    return null;
  }
}

function stripVerbatimPrefix(rawPath) {
  const s = String(rawPath ?? "").replace(/\\/g, "/");
  if (!s) return "";
  if (/^\/\/\?\/unc\//i.test(s)) {
    return "//" + s.slice(8);
  }
  if (/^\/\/\?\/[A-Za-z]:(?:\/|$)/.test(s)) {
    return s.slice(4);
  }
  if (s.startsWith("//?/")) {
    return s.slice(4);
  }
  return s;
}

function normalizePathKey(raw) {
  if (typeof raw !== "string") return "";
  let s = raw.trim();
  if (!s) return "";
  if (s.toLowerCase().startsWith("file://")) {
    try {
      const u = new URL(s);
      const pathname = decodeURIComponent(u.pathname || "");
      if (u.hostname && u.hostname.toLowerCase() !== "localhost") {
        s = `//${u.hostname}${pathname}`;
      } else {
        s = pathname;
        if (/^\/[A-Za-z]:(?:\/|$)/.test(s)) {
          s = s.slice(1);
        }
      }
    } catch {
      // fall through to raw path cleanup
    }
  }
  s = stripVerbatimPrefix(s);
  if (!s) return "";
  if (!/^\/\//.test(s)) {
    try {
      const real =
        typeof realpathSync.native === "function"
          ? realpathSync.native(s)
          : realpathSync(s);
      if (typeof real === "string" && real) {
        s = stripVerbatimPrefix(real);
      }
    } catch {
      // Fall back to lexical normalization when the path does not exist on disk.
    }
  }
  if (!s) return "";
  if (!s.startsWith("//")) {
    s = s.replace(/\/+/g, "/");
  } else {
    s = "//" + s.slice(2).replace(/\/+/g, "/");
  }
  while (s.length > 1 && s.endsWith("/")) {
    if (s === "//") break;
    if (s.length === 3 && /^[A-Za-z]:\/$/.test(s)) break;
    s = s.slice(0, -1);
  }
  if (/^[A-Za-z]:/.test(s) || process.platform === "win32") {
    return s.toLowerCase();
  }
  return s;
}

function pathsCompatible(aRaw, bRaw) {
  const a = normalizePathKey(aRaw);
  const b = normalizePathKey(bRaw);
  if (!a || !b) return false;
  if (a === b) return true;
  const within = (child, root) => {
    if (root.endsWith("/")) return child.startsWith(root);
    return child.startsWith(root + "/");
  };
  return within(a, b) || within(b, a);
}

function isTrustedWindowsLanguageServerPath(realExePath) {
  if (!/^[A-Za-z]:[\\/]/.test(realExePath)) return false;
  const segments = realExePath
    .replace(/\\/g, "/")
    .split("/")
    .filter(Boolean)
    .map((s) => s.toLowerCase());
  if (segments.length < 4) return false;
  if (segments[segments.length - 1] !== "language_server.exe") return false;
  if (segments[segments.length - 2] !== "bin") return false;
  const ancestorSlice = segments.slice(Math.max(0, segments.length - 5), segments.length - 2);
  return ancestorSlice.includes("antigravity");
}

function verifyWindowsAgentApiBat(batPath) {
  let content;
  try {
    const st = statSync(batPath);
    if (!st.isFile() || st.size === 0 || st.size > 4096) {
      return { ok: false, code: "agentapi_wrapper_untrusted", error: "agentapi.bat 文件大小异常，已拒绝通过 cmd.exe 执行" };
    }
    content = readFileSync(batPath, "utf8");
  } catch {
    return { ok: false, code: "agentapi_wrapper_untrusted", error: "无法读取 agentapi.bat 包装文件" };
  }
  const stripped = content.replace(/^\uFEFF/, "");
  const lines = stripped
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => l.length > 0);
  if (lines.length !== 2 || lines[0].toLowerCase() !== "@echo off") {
    return {
      ok: false,
      code: "agentapi_wrapper_untrusted",
      error: "agentapi.bat 包装格式不符合官方两行 @echo off 规范，拒绝经 cmd.exe 执行",
    };
  }
  const match = lines[1].match(/^"([^"\r\n]+)"\s+agentapi\s+%\*$/i);
  if (!match) {
    return {
      ok: false,
      code: "agentapi_wrapper_untrusted",
      error: "agentapi.bat 第 2 行不符合受信任的 language_server.exe agentapi %* 格式，已拒绝执行",
    };
  }
  const rawExe = match[1];
  if (/[&|<>^%\0]/.test(rawExe) || !/^[A-Za-z]:[\\/]/.test(rawExe)) {
    return {
      ok: false,
      code: "agentapi_wrapper_untrusted",
      error: "agentapi.bat 指向的目标路径不安全，已拒绝执行",
    };
  }
  const rawParts = rawExe.replace(/\\/g, "/").split("/");
  if (rawParts.includes("..")) {
    return {
      ok: false,
      code: "agentapi_wrapper_untrusted",
      error: "agentapi.bat 指向的目标路径包含非法穿越片段，已拒绝执行",
    };
  }
  let realExe;
  try {
    realExe = realpathSync(rawExe);
    if (!statSync(realExe).isFile()) {
      return { ok: false, code: "agentapi_wrapper_untrusted", error: "agentapi.bat 指向的 language_server.exe 不存在" };
    }
  } catch {
    return { ok: false, code: "agentapi_wrapper_untrusted", error: "无法定位 agentapi.bat 指向的受信任可执行文件" };
  }
  if (!isTrustedWindowsLanguageServerPath(realExe)) {
    return {
      ok: false,
      code: "agentapi_wrapper_untrusted",
      error: "agentapi.bat 指向的可执行文件不在受信任的 Antigravity 应用目录中，已拒绝执行",
    };
  }
  return {
    ok: true,
    mode: "windows_bat_direct_exe",
    command: realExe,
    prefixArgs: ["agentapi"],
  };
}

function resolveAgentApi(envPath = process.env.PATH || "", platform = process.platform) {
  const sep = platform === "win32" ? ";" : ":";
  const dirs = String(envPath)
    .split(sep)
    .map((entry) => entry.trim().replace(/^"(.*)"$/, "$1"))
    .filter(Boolean);

  for (const dir of dirs) {
    if (platform === "win32") {
      const exePath = path.join(dir, "agentapi.exe");
      try {
        if (statSync(exePath).isFile()) {
          return {
            ok: true,
            mode: "windows_native_exe",
            command: realpathSync(exePath),
            prefixArgs: [],
          };
        }
      } catch {
        // continue
      }
      const batPath = path.join(dir, "agentapi.bat");
      try {
        if (statSync(batPath).isFile()) {
          return verifyWindowsAgentApiBat(batPath);
        }
      } catch {
        // continue
      }
    } else {
      const binPath = path.join(dir, "agentapi");
      try {
        if (statSync(binPath).isFile()) {
          accessSync(binPath, fsConstants.X_OK);
          return {
            ok: true,
            mode: "native_binary",
            command: realpathSync(binPath),
            prefixArgs: [],
          };
        }
      } catch {
        // continue
      }
    }
  }
  return {
    ok: false,
    code: "agentapi_unavailable",
    error: "当前 Sidecar 环境中未找到 Antigravity 注入的 agentapi",
  };
}

async function runAgentApi(resolved, subArgs, timeoutMs) {
  const argv = [...resolved.prefixArgs, ...subArgs];
  for (const arg of argv) {
    if (typeof arg !== "string" || arg.includes("\0")) {
      return { ok: false, code: "invalid_arg", stdout: "", stderr: "invalid NUL argument" };
    }
  }
  try {
    const { stdout, stderr } = await execFileAsync(resolved.command, argv, {
      shell: false,
      windowsHide: true,
      timeout: timeoutMs,
      maxBuffer: 4 * 1024 * 1024,
    });
    return { ok: true, stdout: String(stdout ?? ""), stderr: String(stderr ?? "") };
  } catch (err) {
    return {
      ok: false,
      code: err?.killed ? "timeout" : "exit_nonzero",
      stdout: String(err?.stdout ?? ""),
      stderr: String(err?.stderr ?? err?.message ?? ""),
    };
  }
}

function pickStr(obj, keys) {
  if (!obj || typeof obj !== "object") return "";
  for (const k of keys) {
    const v = obj[k];
    if (typeof v === "string" && v.trim()) return v.trim();
  }
  return "";
}

function extractWorkspacePaths(meta) {
  const out = [];
  const add = (val) => {
    if (typeof val === "string" && val.trim()) {
      const t = val.trim();
      if (!out.includes(t)) out.push(t);
    } else if (val && typeof val === "object") {
      const p = pickStr(val, ["path", "rootPath", "uri", "dir", "directory", "cwd"]);
      if (p && !out.includes(p)) out.push(p);
    }
  };
  for (const key of ["workspacePaths", "workspace_paths", "workspaces", "roots"]) {
    if (Array.isArray(meta[key])) {
      for (const item of meta[key]) add(item);
    }
  }
  for (const key of ["workspacePath", "workspace_path", "cwd", "projectPath", "project_path"]) {
    add(meta[key]);
  }
  if (meta.project && typeof meta.project === "object") {
    for (const key of ["workspacePaths", "workspace_paths", "workspaces"]) {
      if (Array.isArray(meta.project[key])) {
        for (const item of meta.project[key]) add(item);
      }
    }
    add(meta.project.path);
    add(meta.project.cwd);
  }
  return out;
}

function isValidNativeId(id) {
  if (typeof id !== "string") return false;
  if (!id || id.length > 256) return false;
  if (id.startsWith("-")) return false;
  if (/[\s\x00-\x1f\x7f]/.test(id)) return false;
  return true;
}

async function verifyConversationMetadata(resolved, job) {
  if (!isValidNativeId(job.native_session_id)) {
    return {
      ok: false,
      code: "antigravity_session_missing",
      error: "目标原生根会话 ID 无效或缺失，任务尚未启动",
    };
  }
  const run = await runAgentApi(
    resolved,
    ["get-conversation-metadata", job.native_session_id],
    AGENTAPI_META_TIMEOUT_MS
  );
  if (!run.ok) {
    const combined = `${run.stderr}\n${run.stdout}`.toLowerCase();
    if (
      combined.includes("not found") ||
      combined.includes("does not exist") ||
      combined.includes("unknown conversation") ||
      combined.includes("no such") ||
      combined.includes("404")
    ) {
      return {
        ok: false,
        code: "antigravity_session_not_found",
        error: "在 Antigravity 桌面 App 中未找到目标原生根会话，任务尚未启动",
      };
    }
    return {
      ok: false,
      code: "antigravity_metadata_unverified",
      error: "无法通过 agentapi 核实目标会话元数据，任务尚未启动",
    };
  }
  let meta;
  try {
    meta = JSON.parse(run.stdout.trim());
  } catch {
    return {
      ok: false,
      code: "antigravity_metadata_unverified",
      error: "agentapi 返回的会话元数据不是有效 JSON，任务尚未启动",
    };
  }
  if (!meta || typeof meta !== "object" || Array.isArray(meta)) {
    return {
      ok: false,
      code: "antigravity_metadata_unverified",
      error: "agentapi 返回的会话元数据格式无效，任务尚未启动",
    };
  }

  const runtimeHints = [
    pickStr(meta, ["runtime", "client", "source", "app"]),
    pickStr(meta, ["dataDir", "data_dir", "transcriptPath", "transcript_path"]),
  ]
    .join(" ")
    .toLowerCase()
    .replace(/\\/g, "/");
  if (
    runtimeHints.includes("antigravity-cli") ||
    runtimeHints.split(/\s+/).includes("cli") ||
    runtimeHints.includes("agy-cli")
  ) {
    return {
      ok: false,
      code: "antigravity_cli_session_rejected",
      error: "目标会话属于 agy CLI 数据目录而非 Antigravity 桌面 App，任务尚未启动",
    };
  }

  const metaId = pickStr(meta, ["conversationId", "conversation_id", "id", "cascadeId", "cascade_id"]);
  const metaRootId = pickStr(meta, ["rootConversationId", "root_conversation_id"]);
  const metaProjectId =
    pickStr(meta, ["projectId", "project_id"]) ||
    pickStr(meta.project, ["id", "projectId", "project_id"]);
  const metaWorkspaces = extractWorkspacePaths(meta);

  if (metaId && metaId !== job.native_session_id) {
    return {
      ok: false,
      code: "antigravity_metadata_unverified",
      error: "会话元数据返回的 conversationId 与目标会话不一致，任务尚未启动",
    };
  }
  if (metaRootId && metaRootId !== job.native_session_id) {
    return {
      ok: false,
      code: "antigravity_metadata_unverified",
      error: "目标会话为子会话而非根会话，拒绝直接写入，任务尚未启动",
    };
  }
  if (!metaId && !metaRootId && !metaProjectId && metaWorkspaces.length === 0) {
    return {
      ok: false,
      code: "antigravity_metadata_unverified",
      error: "会话元数据缺少可核验的会话或项目字段，任务尚未启动",
    };
  }

  const expectedProj = typeof job.expected_native_project_id === "string" ? job.expected_native_project_id.trim() : "";
  const ambiguous = Boolean(job.ambiguous_work_dir);
  const authProjIds = Array.isArray(job.authorized_project_ids) ? job.authorized_project_ids : [];

  if (expectedProj) {
    if (metaProjectId) {
      if (metaProjectId !== expectedProj) {
        return {
          ok: false,
          code: "antigravity_project_conflict",
          error: `目标会话所属项目（${metaProjectId}）与任务绑定项目（${expectedProj}）冲突，任务尚未启动`,
        };
      }
    } else if (ambiguous) {
      return {
        ok: false,
        code: "antigravity_metadata_unverified",
        error: "目标目录关联多个项目且会话元数据未提供 projectId，无法安全核对项目归属，任务尚未启动",
      };
    }
  } else if (ambiguous) {
    if (!metaProjectId) {
      return {
        ok: false,
        code: "antigravity_metadata_unverified",
        error: "目标目录关联多个项目且缺少可信 projectId，请先确认目标项目，任务尚未启动",
      };
    }
    if (authProjIds.length > 0 && !authProjIds.includes(metaProjectId)) {
      return {
        ok: false,
        code: "antigravity_project_conflict",
        error: `目标会话所属项目（${metaProjectId}）不在已授权项目清单中，任务尚未启动`,
      };
    }
  }

  const expectedWorkDir = typeof job.expected_work_dir === "string" ? job.expected_work_dir.trim() : "";
  if (expectedWorkDir && metaWorkspaces.length > 0) {
    const anyMatch = metaWorkspaces.some((ws) => pathsCompatible(ws, expectedWorkDir));
    if (!anyMatch) {
      return {
        ok: false,
        code: "antigravity_project_conflict",
        error: "目标会话的工作目录与任务绑定目录不匹配，任务尚未启动",
      };
    }
  }

  return {
    ok: true,
    verified_project_id: metaProjectId || null,
    verified_workspace_paths: metaWorkspaces,
  };
}

async function executeJob(job, resolved) {
  if (processedOps.has(job.operation_id)) {
    return processedOps.get(job.operation_id);
  }

  const base = {
    job_id: job.job_id,
    task_id: job.task_id,
    operation_id: job.operation_id,
    native_session_id: job.native_session_id || "",
  };

  if (job.kind !== "append") {
    const res = {
      ...base,
      status: "not_started",
      reason_code: "antigravity_create_unsupported",
      error:
        "Antigravity 桌面端当前不支持通过 Sidecar 在指定已有项目下新建会话（new-conversation 无目标项目参数），任务尚未启动。请先在 Antigravity 桌面端对应项目手动打开会话再引用接续。",
    };
    rememberOp(job.operation_id, res);
    return res;
  }

  if (!resolved.ok) {
    const res = {
      ...base,
      status: "not_started",
      reason_code: resolved.code,
      error: resolved.error,
    };
    rememberOp(job.operation_id, res);
    return res;
  }

  const verified = await verifyConversationMetadata(resolved, job);
  if (!verified.ok) {
    const res = {
      ...base,
      status: "not_started",
      reason_code: verified.code,
      error: verified.error,
    };
    rememberOp(job.operation_id, res);
    return res;
  }

  if (typeof job.instruction !== "string" || job.instruction.trim().length === 0 || job.instruction.includes("\0")) {
    const res = {
      ...base,
      status: "not_started",
      reason_code: "invalid_instruction",
      error: "指令内容为空或包含非法 NUL 字符，任务尚未启动",
    };
    rememberOp(job.operation_id, res);
    return res;
  }

  const attachments = Array.isArray(job.attachments) ? job.attachments : [];
  const attachmentPaths = [];
  let content = job.instruction;
  if (attachments.length > 0) {
    const lines = [];
    for (const att of attachments) {
      const localPath = typeof att?.local_path === "string" ? att.local_path : "";
      if (!localPath || localPath.includes("\0")) {
        const res = {
          ...base,
          status: "not_started",
          reason_code: "attachment_delivery_failed",
          error: "附件本地路径无效，任务尚未启动",
        };
        rememberOp(job.operation_id, res);
        return res;
      }
      try {
        const st = statSync(localPath);
        if (!st.isFile() || st.size === 0) {
          throw new Error("not a non-empty file");
        }
      } catch {
        const res = {
          ...base,
          status: "not_started",
          reason_code: "attachment_delivery_failed",
          error: `附件文件不可读取：${att.file_name || att.attachment_id}，任务尚未启动`,
        };
        rememberOp(job.operation_id, res);
        return res;
      }
      attachmentPaths.push(localPath);
      const label = att.file_name || att.attachment_id || path.basename(localPath);
      const mime = att.mime || "application/octet-stream";
      lines.push(`- ${label} (${mime}): ${localPath}`);
    }
    content = `${job.instruction}\n\n[Chat Attachments]\n${lines.join("\n")}`;
  }

  // Place `--` before positional arguments so content starting with `-` is never parsed as a CLI flag.
  const sent = await runAgentApi(
    resolved,
    ["send-message", "--as-user", "--", job.native_session_id, content],
    AGENTAPI_SEND_TIMEOUT_MS
  );
  if (!sent.ok) {
    const res = {
      ...base,
      status: "failed",
      reason_code: sent.code === "timeout" ? "antigravity_send_timeout" : "antigravity_send_failed",
      error: "向 Antigravity 桌面会话投递指令失败",
      verified_project_id: verified.verified_project_id,
      verified_workspace_paths: verified.verified_workspace_paths,
    };
    rememberOp(job.operation_id, res);
    return res;
  }

  const res = {
    ...base,
    status: "dispatched",
    reason_code: null,
    error: null,
    verified_project_id: verified.verified_project_id,
    verified_workspace_paths: verified.verified_workspace_paths,
    delivered_instruction: content,
    attachment_paths: attachmentPaths,
  };
  rememberOp(job.operation_id, res);
  return res;
}

async function bridgePost(cfg, endpoint, body, timeoutMs) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    const resp = await fetch(`http://127.0.0.1:${cfg.port}${endpoint}`, {
      method: "POST",
      redirect: "error",
      headers: {
        Authorization: `Bearer ${cfg.secret}`,
        "Content-Type": "application/json",
      },
      body: JSON.stringify(body),
      signal: controller.signal,
    });
    const text = await resp.text();
    let json = null;
    try {
      json = text ? JSON.parse(text) : null;
    } catch {
      json = null;
    }
    return { ok: resp.ok, status: resp.status, json };
  } finally {
    clearTimeout(timer);
  }
}

async function reportResultWithRetry(cfg, result) {
  let currentCfg = cfg;
  for (let attempt = 0; attempt < 5 && !stopping; attempt++) {
    try {
      const resp = await bridgePost(currentCfg, "/sidecar/result", result, 5_000);
      if (resp.ok || resp.status === 404 || resp.status === 409) {
        return;
      }
      if (resp.status === 401) {
        const refreshed = readBridgeConfig();
        if (refreshed) currentCfg = refreshed;
      }
    } catch {
      const refreshed = readBridgeConfig();
      if (refreshed) currentCfg = refreshed;
    }
    await new Promise((r) => setTimeout(r, 250 * (attempt + 1)));
  }
}

async function main() {
  const onStop = () => {
    stopping = true;
  };
  process.on("SIGTERM", onStop);
  process.on("SIGINT", onStop);

  let backoffMs = 200;
  let lastHeartbeat = 0;

  while (!stopping) {
    const cfg = readBridgeConfig();
    if (!cfg) {
      await new Promise((r) => setTimeout(r, backoffMs));
      backoffMs = Math.min(backoffMs * 2, 2_000);
      continue;
    }

    const resolved = resolveAgentApi();
    const now = Date.now();
    try {
      if (now - lastHeartbeat >= 5_000) {
        const hb = await bridgePost(
          cfg,
          "/sidecar/heartbeat",
          {
            sidecar_id: SIDECAR_ID,
            sidecar_version: SIDECAR_VERSION,
            pid: process.pid,
            agentapi_available: resolved.ok,
            agentapi_mode: resolved.ok ? resolved.mode : null,
            agentapi_error: resolved.ok ? null : resolved.code,
            supports_continue: resolved.ok,
            supports_create_in_existing_project: false,
          },
          5_000
        );
        if (!hb.ok) {
          throw new Error(`heartbeat status ${hb.status}`);
        }
        lastHeartbeat = Date.now();
      }

      const polled = await bridgePost(
        cfg,
        "/sidecar/poll",
        {
          sidecar_id: SIDECAR_ID,
          sidecar_version: SIDECAR_VERSION,
          agentapi_available: resolved.ok,
          agentapi_mode: resolved.ok ? resolved.mode : null,
          agentapi_error: resolved.ok ? null : resolved.code,
        },
        POLL_TIMEOUT_MS + 5_000
      );
      if (!polled.ok) {
        throw new Error(`poll status ${polled.status}`);
      }
      backoffMs = 200;
      lastHeartbeat = Date.now();

      const job = polled.json?.job;
      if (job && typeof job === "object" && typeof job.operation_id === "string") {
        // Re-verify agentapi wrapper/binary immediately before dispatch to eliminate TOCTOU across long-poll wait.
        const freshResolved = resolveAgentApi();
        const result = await executeJob(job, freshResolved);
        await reportResultWithRetry(cfg, result);
      }
    } catch {
      if (stopping) break;
      await new Promise((r) => setTimeout(r, backoffMs));
      backoffMs = Math.min(backoffMs * 2, 2_000);
    }
  }
}

main().catch(() => {
  process.exit(1);
});
