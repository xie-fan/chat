//! Secure local CLI binary resolution, Windows npm `.cmd` wrapper verification,
//! and bounded `--version` capability probing for Personal Agent CLI adapters
//! (`codex`, `pi`, `deepseek` -> `dsh`, `claude`).
//!
//! Security guarantees:
//! - Never resolves binaries from user request parameters, CWD, `work_dir`, or any authorized directory.
//! - On Windows, never invokes `.cmd` / `.bat` wrappers via `cmd.exe`; resolves native `.exe` or
//!   verifies npm shims to invoke `node.exe` directly with the canonical JS entrypoint.
//! - Probes `--version` with scrubbed env, `ProcessJobGuard`, bounded output, short timeout,
//!   in-flight deduplication, and strict stdout-only version parsing (never uploads stderr).

use crate::job_object::ProcessJobGuard;
use crate::pa_executor::now_rfc3339;
use crate::personal_agent::normalized_dir_key;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::io::AsyncReadExt;

pub const CLI_HARNESS_IDS: &[&str] = &["codex", "pi", "deepseek", "claude"];

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const PROBE_CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_VERSION_READ_BYTES: usize = 2048;

pub(crate) const CLI_SCRUBBED_ENV_KEYS: &[&str] = &[
    "DATABASE_URL",
    "JWT_SECRET",
    "AGENT_MASTER_KEY",
    "AGENT_SERVICE_TOKEN",
    "AGENT_INTERNAL_BIND",
    "CHAT_HOST_DATA_DIR",
    "CHAT_HOST_TOKEN",
    "CHAT_ACCESS_TOKEN",
    "CHAT_REFRESH_TOKEN",
    "CHAT_SUPERVISOR_API_KEY",
    "CHAT_SUPERVISOR_API_BASE_URL",
    "CHAT_SUPERVISOR_API_MODEL",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "CHAT_PA_MANAGED_EXEC",
    "CHAT_PA_MANAGED_EXECUTOR",
    "CHAT_PA_MANAGED_TASK_ID",
    "CHAT_PA_MANAGED_OP_ID",
];

pub(crate) fn is_cli_harness(executor: &str) -> bool {
    CLI_HARNESS_IDS.contains(&executor)
}

fn cli_slot_index(executor: &str) -> Option<usize> {
    CLI_HARNESS_IDS.iter().position(|&id| id == executor)
}

pub(crate) fn cli_binary_name(executor: &str) -> Option<&'static str> {
    match executor {
        "codex" => Some("codex"),
        "pi" => Some("pi"),
        "deepseek" => Some("dsh"),
        "claude" => Some("claude"),
        _ => None,
    }
}

pub(crate) fn cli_capabilities(executor: &str) -> Vec<String> {
    match executor {
        "codex" => vec![
            "create_session".into(),
            "continue_session".into(),
            "image_attachments".into(),
            "cancel_process_tree".into(),
        ],
        "pi" => vec![
            "create_session".into(),
            "continue_session".into(),
            "image_attachments".into(),
            "file_attachments".into(),
            "cancel_process_tree".into(),
        ],
        "deepseek" => vec![
            "create_session".into(),
            "continue_session".into(),
            "file_attachments".into(),
            "cancel_process_tree".into(),
        ],
        "claude" => vec![
            "create_session".into(),
            "continue_session".into(),
            "file_attachments".into(),
            "cancel_process_tree".into(),
        ],
        _ => Vec::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedCliProgram {
    pub program: PathBuf,
    pub prefix_args: Vec<String>,
    pub mode: &'static str,
    pub canonical_target: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResolveCliError {
    NotInstalled(String),
    #[cfg(any(windows, test))]
    WrapperUntrusted(String),
}

impl ResolveCliError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::NotInstalled(_) => "cli_not_installed",
            #[cfg(any(windows, test))]
            Self::WrapperUntrusted(_) => "cli_wrapper_untrusted",
        }
    }

    pub(crate) fn message(&self) -> &str {
        match self {
            Self::NotInstalled(m) => m,
            #[cfg(any(windows, test))]
            Self::WrapperUntrusted(m) => m,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliProbeSnapshot {
    pub installed: bool,
    pub available: bool,
    pub version: Option<String>,
    pub mode: Option<String>,
    pub unavailable_code: Option<String>,
    pub unavailable_reason: Option<String>,
    pub verified_at: Option<String>,
}

#[derive(Debug, Clone)]
struct CachedProbeEntry {
    target_fingerprint: String,
    checked_at: Instant,
    snapshot: CliProbeSnapshot,
}

#[derive(Debug)]
pub(crate) struct CliProbeCache {
    entries: Mutex<(u64, HashMap<String, CachedProbeEntry>)>,
    probe_locks: [tokio::sync::Mutex<()>; CLI_HARNESS_IDS.len()],
    probe_timeout: Duration,
}

impl Default for CliProbeCache {
    fn default() -> Self {
        Self::new(PROBE_TIMEOUT)
    }
}

impl CliProbeCache {
    fn new(probe_timeout: Duration) -> Self {
        Self {
            entries: Mutex::new((0, HashMap::new())),
            probe_locks: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
            probe_timeout,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_probe_timeout(timeout: Duration) -> Self {
        Self::new(timeout)
    }

    #[cfg(test)]
    pub(crate) fn expire_for_test(&self, executor: &str) {
        let mut guard = self.entries.lock().unwrap();
        if let Some(entry) = guard.1.get_mut(executor) {
            entry.checked_at = Instant::now() - PROBE_CACHE_TTL - Duration::from_secs(1);
        }
    }

    pub(crate) fn get_any(&self, executor: &str) -> Option<CliProbeSnapshot> {
        self.entries
            .lock()
            .unwrap()
            .1
            .get(executor)
            .map(|e| e.snapshot.clone())
    }

    pub(crate) fn clear(&self) {
        let mut guard = self.entries.lock().unwrap();
        guard.0 = guard.0.wrapping_add(1);
        guard.1.clear();
    }

    fn probe_lock(&self, executor: &str) -> Option<&tokio::sync::Mutex<()>> {
        cli_slot_index(executor).map(|idx| &self.probe_locks[idx])
    }

    fn get_fresh(&self, executor: &str, fingerprint: &str) -> Option<CliProbeSnapshot> {
        let guard = self.entries.lock().unwrap();
        let entry = guard.1.get(executor)?;
        (entry.target_fingerprint == fingerprint && entry.checked_at.elapsed() < PROBE_CACHE_TTL)
            .then(|| entry.snapshot.clone())
    }

    fn snapshot_for_probe(
        &self,
        executor: &str,
        fingerprint: &str,
    ) -> (u64, Option<CliProbeSnapshot>) {
        let guard = self.entries.lock().unwrap();
        let prev = guard
            .1
            .get(executor)
            .filter(|e| e.target_fingerprint == fingerprint)
            .map(|e| e.snapshot.clone());
        (guard.0, prev)
    }

    fn put_if_gen(
        &self,
        gen: u64,
        executor: &str,
        fingerprint: String,
        snapshot: CliProbeSnapshot,
    ) {
        let mut guard = self.entries.lock().unwrap();
        if guard.0 == gen {
            guard.1.insert(
                executor.to_string(),
                CachedProbeEntry {
                    target_fingerprint: fingerprint,
                    checked_at: Instant::now(),
                    snapshot,
                },
            );
        }
    }
}

fn canonicalize_forbidden_dirs(raw: &[PathBuf]) -> Vec<String> {
    let mut out = Vec::new();
    for dir in raw {
        let resolved = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        let key = normalized_dir_key(&crate::dirs::clean_path_str(&resolved));
        if !key.is_empty() && !out.contains(&key) {
            out.push(key);
        }
    }
    out
}

fn is_path_in_forbidden_dirs(path: &Path, forbidden_keys: &[String]) -> bool {
    if forbidden_keys.is_empty() {
        return false;
    }
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let key = normalized_dir_key(&crate::dirs::clean_path_str(&resolved));
    forbidden_keys.iter().any(|root| {
        if key == *root {
            return true;
        }
        if root.ends_with('/') {
            key.starts_with(root)
        } else {
            key.strip_prefix(root)
                .is_some_and(|rest| rest.starts_with('/'))
        }
    })
}

fn os_path_dirs() -> Vec<PathBuf> {
    let Some(raw) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    std::env::split_paths(&raw)
        .filter(|p| !p.as_os_str().is_empty() && p.is_absolute())
        .collect()
}

fn is_safe_executable_file(path: &Path, forbidden_keys: &[String]) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        if mode & 0o111 == 0 || mode & 0o002 != 0 {
            return false;
        }
    }
    if is_path_in_forbidden_dirs(path, forbidden_keys) {
        return false;
    }
    true
}

#[cfg(any(windows, test))]
mod win_shim {
    use super::{
        is_path_in_forbidden_dirs, is_safe_executable_file, os_path_dirs, ResolveCliError,
        ResolvedCliProgram,
    };
    use std::ffi::OsStr;
    use std::fs;
    use std::path::{Path, PathBuf};

    const MAX_CMD_WRAPPER_BYTES: u64 = 16 * 1024;

    fn known_npm_entry_relpath(executor: &str) -> Option<&'static str> {
        match executor {
            "pi" => Some("node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js"),
            "deepseek" => Some("node_modules/@deepseek-ai/dsh/lib/bin.js"),
            "codex" => Some("node_modules/@openai/codex/bin/codex.js"),
            "claude" => Some("node_modules/@anthropic-ai/claude-code/cli.js"),
            _ => None,
        }
    }

    fn resolve_node_executable(shim_dir: &Path, forbidden_keys: &[String]) -> Option<PathBuf> {
        let local_name = if cfg!(windows) { "node.exe" } else { "node" };
        let local_node = shim_dir.join(local_name);
        if is_safe_executable_file(&local_node, forbidden_keys) {
            return local_node.canonicalize().ok();
        }
        for dir in os_path_dirs() {
            if is_path_in_forbidden_dirs(&dir, forbidden_keys) {
                continue;
            }
            let cand = dir.join(local_name);
            if is_safe_executable_file(&cand, forbidden_keys) {
                if let Ok(canon) = cand.canonicalize() {
                    if !is_path_in_forbidden_dirs(&canon, forbidden_keys) {
                        return Some(canon);
                    }
                }
            }
        }
        None
    }

    fn has_unsafe_shell_chars(s: &str) -> bool {
        s.chars()
            .any(|c| matches!(c, '&' | '|' | '<' | '>' | '^' | '%' | '\0' | '\r' | '\n'))
    }

    fn strip_dp0_prefix(raw: &str) -> Option<&str> {
        let lower = raw.to_ascii_lowercase();
        for pat in ["%dp0%", "%~dp0"] {
            if lower.starts_with(pat) {
                let rest = &raw[pat.len()..];
                return Some(rest.trim_start_matches(['\\', '/']));
            }
        }
        None
    }

    /// Resolves a quoted Windows `.cmd` path token against `shim_dir`, interpreting both
    /// `\` and `/` as Windows path separators so `.cmd` shim parsing works consistently
    /// on Windows production hosts and Unix tests alike.
    fn resolve_cmd_path_token(raw: &str, shim_dir: &Path) -> Option<PathBuf> {
        if let Some(rest) = strip_dp0_prefix(raw) {
            if rest.is_empty() || has_unsafe_shell_chars(rest) {
                return None;
            }
            let mut out = shim_dir.to_path_buf();
            for seg in rest.split(['\\', '/']).filter(|s| !s.is_empty()) {
                out.push(seg);
            }
            return Some(out);
        }
        if has_unsafe_shell_chars(raw) {
            return None;
        }
        let normalized = if cfg!(windows) {
            raw.to_string()
        } else {
            raw.replace('\\', "/")
        };
        let cand = PathBuf::from(&normalized);
        cand.is_absolute().then_some(cand)
    }

    fn extract_quoted_spans(line: &str) -> Vec<(usize, usize, String)> {
        let mut spans = Vec::new();
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'"' {
                let start = i;
                i += 1;
                let inner_start = i;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += 1;
                }
                if i < bytes.len() {
                    let inner = &line[inner_start..i];
                    i += 1;
                    if !inner.is_empty() {
                        spans.push((start, i, inner.to_string()));
                    }
                }
            } else {
                i += 1;
            }
        }
        spans
    }

    fn split_cmd_tokens(segment: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut in_quotes = false;
        for c in segment.chars() {
            if c == '"' {
                in_quotes = !in_quotes;
                cur.push(c);
            } else if c.is_whitespace() && !in_quotes {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            } else {
                cur.push(c);
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
        out
    }

    fn is_node_runner_token(tok: &str) -> bool {
        let s = tok.trim().trim_start_matches('@').trim_matches('"');
        let low = s.to_ascii_lowercase();
        low == "%_prog%"
            || low == "node"
            || low == "node.exe"
            || low.ends_with("\\node.exe")
            || low.ends_with("/node.exe")
            || low.ends_with("\\node")
            || low.ends_with("/node")
    }

    /// Strict allowlist of benign Node runtime switches accepted from npm/pnpm `.cmd` shims.
    /// Rejects arbitrary `--xxx` flags (e.g. `--eval`, `--require`, `--import`, `--inspect`).
    fn is_allowed_node_flag(tok: &str) -> bool {
        if matches!(
            tok,
            "--no-warnings"
                | "--no-deprecation"
                | "--enable-source-maps"
                | "--preserve-symlinks"
                | "--preserve-symlinks-main"
        ) {
            return true;
        }
        if let Some(val) = tok.strip_prefix("--max-old-space-size=") {
            return !val.is_empty() && val.len() <= 6 && val.bytes().all(|b| b.is_ascii_digit());
        }
        if let Some(val) = tok.strip_prefix("--disable-warning=") {
            return !val.is_empty()
                && val.len() <= 32
                && val
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
        }
        false
    }

    fn is_js_entry_ext(path: &Path) -> bool {
        path.extension()
            .and_then(OsStr::to_str)
            .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "js" | "mjs" | "cjs"))
    }

    fn is_exe_ext(path: &Path) -> bool {
        path.extension()
            .and_then(OsStr::to_str)
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
    }

    /// Parses a Windows npm/pnpm `.cmd` (or `.bat`) shim strictly into a direct executable or
    /// `node.exe <canonical_js_entry>` invocation without ever launching `cmd.exe`.
    pub(crate) fn parse_windows_cmd_shim(
        cmd_path: &Path,
        shim_dir: &Path,
        executor: &str,
        forbidden_keys: &[String],
    ) -> Result<ResolvedCliProgram, ResolveCliError> {
        let meta = fs::metadata(cmd_path).map_err(|_| {
            ResolveCliError::WrapperUntrusted(format!(
                "无法读取 {} 启动包装文件",
                cmd_path.display()
            ))
        })?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_CMD_WRAPPER_BYTES {
            return Err(ResolveCliError::WrapperUntrusted(format!(
                "{} 启动包装大小异常，已拒绝经 cmd.exe 执行",
                cmd_path.display()
            )));
        }
        let raw = fs::read_to_string(cmd_path).map_err(|_| {
            ResolveCliError::WrapperUntrusted(format!(
                "{} 不是有效 UTF-8 包装脚本",
                cmd_path.display()
            ))
        })?;
        let text = raw.strip_prefix('\u{feff}').unwrap_or(&raw);

        let mut js_candidate: Option<(PathBuf, Vec<String>)> = None;
        let mut exe_candidate: Option<PathBuf> = None;

        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || !trimmed.contains("%*") {
                continue;
            }
            for (span_start, span_end, tok) in extract_quoted_spans(trimmed) {
                let Some(cand) = resolve_cmd_path_token(&tok, shim_dir) else {
                    continue;
                };
                if is_js_entry_ext(&cand) && cand.is_file() {
                    if trimmed[span_end..].trim() != "%*" {
                        return Err(ResolveCliError::WrapperUntrusted(format!(
                            "{} 包装脚本携带未受信任的尾部参数，已拒绝执行",
                            cmd_path.display()
                        )));
                    }
                    let before = &trimmed[..span_start];
                    let node_seg = before
                        .rsplit_once(['&', '|'])
                        .map(|(_, tail)| tail)
                        .unwrap_or(before)
                        .trim();
                    let tokens = split_cmd_tokens(node_seg);
                    if tokens.is_empty() || !is_node_runner_token(&tokens[0]) {
                        return Err(ResolveCliError::WrapperUntrusted(format!(
                            "{} 包装脚本未使用受信任的 Node 启动器，已拒绝执行",
                            cmd_path.display()
                        )));
                    }
                    let mut node_flags = Vec::new();
                    for flag in &tokens[1..] {
                        if !is_allowed_node_flag(flag) {
                            return Err(ResolveCliError::WrapperUntrusted(format!(
                                "{} 包装脚本包含未允许的 Node 开关，已拒绝执行",
                                cmd_path.display()
                            )));
                        }
                        if !node_flags.iter().any(|f| f == flag) {
                            node_flags.push(flag.clone());
                        }
                    }
                    js_candidate = Some((cand, node_flags));
                    break;
                }
                if is_exe_ext(&cand) && cand.is_file() {
                    let lower_name = cand
                        .file_name()
                        .and_then(OsStr::to_str)
                        .map(|s| s.to_ascii_lowercase())
                        .unwrap_or_default();
                    if lower_name != "node.exe"
                        && lower_name != "cmd.exe"
                        && trimmed[span_end..].trim() == "%*"
                    {
                        exe_candidate = Some(cand);
                    }
                }
            }
            if js_candidate.is_some() || exe_candidate.is_some() {
                break;
            }
        }

        // Fallback to official npm package entry layout only when no quoted JS entry matched
        // and no disallowed node switches appear on any `%*` invocation line.
        if js_candidate.is_none() && exe_candidate.is_none() && text.contains("node_modules") {
            let has_untrusted_flag = text
                .lines()
                .map(str::trim)
                .filter(|l| l.contains("%*"))
                .flat_map(|l| l.split_whitespace())
                .any(|tok| tok.starts_with('-') && !is_allowed_node_flag(tok));
            if !has_untrusted_flag {
                if let Some(rel) = known_npm_entry_relpath(executor) {
                    let fallback = shim_dir.join(rel);
                    if fallback.is_file() {
                        js_candidate = Some((fallback, Vec::new()));
                    }
                }
            }
        }

        if let Some((js_path, node_flags)) = js_candidate {
            let js_canon = js_path.canonicalize().map_err(|_| {
                ResolveCliError::WrapperUntrusted("无法解析 npm 包装指向的 JS 入口文件".into())
            })?;
            if !js_canon.is_file() || is_path_in_forbidden_dirs(&js_canon, forbidden_keys) {
                return Err(ResolveCliError::WrapperUntrusted(
                    "npm 包装指向的脚本位于未受信任或项目工作目录内，已拒绝执行".into(),
                ));
            }
            let Some(node_exe) = resolve_node_executable(shim_dir, forbidden_keys) else {
                return Err(ResolveCliError::NotInstalled(
                    "检测到 npm 包装脚本但未找到可用的 node 可执行程序".into(),
                ));
            };
            let mut prefix_args = node_flags;
            prefix_args.push(crate::dirs::clean_path_str(&js_canon));
            return Ok(ResolvedCliProgram {
                program: node_exe,
                prefix_args,
                mode: "windows_npm_node_entry",
                canonical_target: js_canon,
            });
        }

        if let Some(exe_path) = exe_candidate {
            let exe_canon = exe_path.canonicalize().map_err(|_| {
                ResolveCliError::WrapperUntrusted("无法解析包装指向的可执行文件".into())
            })?;
            if !exe_canon.is_file() || is_path_in_forbidden_dirs(&exe_canon, forbidden_keys) {
                return Err(ResolveCliError::WrapperUntrusted(
                    "包装指向的可执行文件位于项目工作目录或未受信任目录内，已拒绝执行".into(),
                ));
            }
            return Ok(ResolvedCliProgram {
                program: exe_canon.clone(),
                prefix_args: Vec::new(),
                mode: "windows_cmd_direct_exe",
                canonical_target: exe_canon,
            });
        }

        Err(ResolveCliError::WrapperUntrusted(format!(
            "无法安全解析 {} 包装脚本，已拒绝经 cmd.exe 执行",
            cmd_path.display()
        )))
    }
}

#[cfg(any(windows, test))]
pub(crate) use win_shim::parse_windows_cmd_shim;

/// Resolves a CLI harness executable from standard OS PATH (or isolated test search dirs),
/// strictly forbidding CWD, relative PATH entries, `work_dir`, and all authorized project dirs.
pub(crate) fn resolve_cli_program(
    executor: &str,
    search_dirs_override: Option<&[PathBuf]>,
    forbidden_dirs: &[PathBuf],
) -> Result<ResolvedCliProgram, ResolveCliError> {
    let Some(bin_name) = cli_binary_name(executor) else {
        return Err(ResolveCliError::NotInstalled(format!(
            "未知的 CLI Harness 入口：{executor}"
        )));
    };
    let forbidden_keys = canonicalize_forbidden_dirs(forbidden_dirs);
    let search_dirs: Vec<PathBuf> = match search_dirs_override {
        Some(override_dirs) => override_dirs
            .iter()
            .filter(|d| !d.as_os_str().is_empty() && d.is_absolute())
            .cloned()
            .collect(),
        None => os_path_dirs(),
    };

    #[cfg(windows)]
    let mut first_wrapper_err: Option<ResolveCliError> = None;

    for dir in search_dirs {
        if !dir.is_dir() || is_path_in_forbidden_dirs(&dir, &forbidden_keys) {
            continue;
        }
        #[cfg(windows)]
        {
            let exe_path = dir.join(format!("{bin_name}.exe"));
            if is_safe_executable_file(&exe_path, &forbidden_keys) {
                if let Ok(canon) = exe_path.canonicalize() {
                    if !is_path_in_forbidden_dirs(&canon, &forbidden_keys) {
                        return Ok(ResolvedCliProgram {
                            program: canon.clone(),
                            prefix_args: Vec::new(),
                            mode: "windows_native_exe",
                            canonical_target: canon,
                        });
                    }
                }
            }
            for ext in ["cmd", "bat"] {
                let shim_path = dir.join(format!("{bin_name}.{ext}"));
                if shim_path.is_file() && !is_path_in_forbidden_dirs(&shim_path, &forbidden_keys) {
                    match parse_windows_cmd_shim(&shim_path, &dir, executor, &forbidden_keys) {
                        Ok(resolved) => return Ok(resolved),
                        Err(err @ ResolveCliError::WrapperUntrusted(_)) => {
                            if first_wrapper_err.is_none() {
                                first_wrapper_err = Some(err);
                            }
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
        }
        #[cfg(not(windows))]
        {
            let bin_path = dir.join(bin_name);
            if is_safe_executable_file(&bin_path, &forbidden_keys) {
                if let Ok(canon) = bin_path.canonicalize() {
                    if !is_path_in_forbidden_dirs(&canon, &forbidden_keys) {
                        return Ok(ResolvedCliProgram {
                            program: canon.clone(),
                            prefix_args: Vec::new(),
                            mode: "native_binary",
                            canonical_target: canon,
                        });
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    if let Some(err) = first_wrapper_err {
        return Err(err);
    }
    Err(ResolveCliError::NotInstalled(format!(
        "未在系统 PATH 中检测到 {bin_name} 可执行程序"
    )))
}

fn file_signature(path: &Path) -> (u64, u64, u32) {
    fs::metadata(path)
        .ok()
        .map(|m| {
            let (secs, nanos) = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| (d.as_secs(), d.subsec_nanos()))
                .unwrap_or((0, 0));
            (m.len(), secs, nanos)
        })
        .unwrap_or((0, 0, 0))
}

fn target_fingerprint(resolved: &ResolvedCliProgram) -> String {
    let (prog_len, prog_s, prog_ns) = file_signature(&resolved.program);
    let (tgt_len, tgt_s, tgt_ns) = file_signature(&resolved.canonical_target);
    format!(
        "{}|{}|{}|{}:{}:{}|{}|{}:{}:{}",
        resolved.mode,
        crate::dirs::clean_path_str(&resolved.program),
        resolved.prefix_args.join("\u{001f}"),
        prog_len,
        prog_s,
        prog_ns,
        crate::dirs::clean_path_str(&resolved.canonical_target),
        tgt_len,
        tgt_s,
        tgt_ns,
    )
}

async fn read_bounded(mut stream: Option<impl tokio::io::AsyncRead + Unpin>, cap: usize) -> String {
    let Some(ref mut reader) = stream else {
        return String::new();
    };
    let mut buf = Vec::with_capacity(cap.min(2048));
    let mut chunk = [0u8; 512];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let remaining = cap.saturating_sub(buf.len());
                if remaining > 0 {
                    buf.extend_from_slice(&chunk[..n.min(remaining)]);
                }
                if buf.len() >= cap {
                    break;
                }
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn is_strict_semver_token(tok: &str) -> bool {
    if tok.is_empty() || tok.len() > 32 {
        return false;
    }
    let s = tok
        .strip_prefix('v')
        .or_else(|| tok.strip_prefix('V'))
        .unwrap_or(tok);
    let (core, suffix) = match s.find(['-', '+']) {
        Some(idx) => (&s[..idx], Some(&s[idx + 1..])),
        None => (s, None),
    };
    let mut parts = core.split('.');
    let (Some(major), Some(minor)) = (parts.next(), parts.next()) else {
        return false;
    };
    let valid_num =
        |p: &str| !p.is_empty() && p.len() <= 6 && p.bytes().all(|b| b.is_ascii_digit());
    if !valid_num(major) || !valid_num(minor) {
        return false;
    }
    let mut extra = 0usize;
    for p in parts {
        extra += 1;
        if extra > 1 || !valid_num(p) {
            return false;
        }
    }
    if let Some(suf) = suffix {
        if suf.is_empty()
            || suf.starts_with(['.', '-'])
            || suf.ends_with(['.', '-'])
            || !suf
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'_'))
        {
            return false;
        }
    }
    true
}

fn is_known_version_product(tok: &str) -> bool {
    matches!(
        tok.to_ascii_lowercase().as_str(),
        "codex"
            | "codex-cli"
            | "@openai/codex"
            | "pi"
            | "pi-coding-agent"
            | "@earendil-works/pi-coding-agent"
            | "dsh"
            | "deepseek"
            | "deepseek-harness"
            | "@deepseek-ai/dsh"
            | "claude"
            | "claude-code"
            | "@anthropic-ai/claude-code"
    )
}

/// Extracts only strict version strings (bare semver, known CLI product + semver,
/// or `<semver> (Claude Code)`) from stdout. Drops any line with unfamiliar prefixes,
/// suffixes, or arbitrary adjacent words so local host/profile info can never leak.
pub(crate) fn extract_trusted_version(stdout: &str) -> Option<String> {
    for raw_line in stdout.lines().take(8) {
        let trimmed = raw_line.trim();
        if trimmed.is_empty()
            || trimmed.len() > 64
            || !trimmed.is_ascii()
            || trimmed.chars().any(char::is_control)
        {
            continue;
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        match tokens.as_slice() {
            [ver] if is_strict_semver_token(ver) => return Some((*ver).to_string()),
            [prod, ver] if is_known_version_product(prod) && is_strict_semver_token(ver) => {
                return Some(format!("{prod} {ver}"));
            }
            [ver, p1, p2]
                if is_strict_semver_token(ver)
                    && p1.eq_ignore_ascii_case("(claude")
                    && p2.eq_ignore_ascii_case("code)") =>
            {
                return Some(format!("{ver} (Claude Code)"));
            }
            _ => continue,
        }
    }
    None
}

async fn run_cli_version_probe(
    executor: &str,
    resolved: &ResolvedCliProgram,
    home_dir_override: Option<&Path>,
    probe_timeout: Duration,
    previous_same_fp: Option<&CliProbeSnapshot>,
    seed_env: &[(String, String)],
) -> CliProbeSnapshot {
    let mut cmd = tokio::process::Command::new(&resolved.program);
    cmd.args(&resolved.prefix_args).arg("--version");
    for (k, v) in seed_env {
        cmd.env(k, v);
    }
    for key in CLI_SCRUBBED_ENV_KEYS {
        cmd.env_remove(key);
    }
    if let Some(home) = home_dir_override {
        cmd.env("HOME", home);
        #[cfg(windows)]
        cmd.env("USERPROFILE", home);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }

    match cmd.spawn() {
        Err(_) => CliProbeSnapshot {
            installed: false,
            available: false,
            version: None,
            mode: Some(resolved.mode.to_string()),
            unavailable_code: Some("cli_not_installed".to_string()),
            unavailable_reason: Some(format!("无法启动 {executor} 可执行程序")),
            verified_at: Some(now_rfc3339()),
        },
        Ok(mut child) => {
            let job = ProcessJobGuard::new().ok();
            if let (Some(j), Some(pid)) = (&job, child.id()) {
                let _ = j.assign_pid(pid);
            }
            let out_task = tokio::spawn(read_bounded(child.stdout.take(), MAX_VERSION_READ_BYTES));

            let waited = tokio::time::timeout(probe_timeout, child.wait()).await;
            let ok = match waited {
                Ok(Ok(status)) => status.success(),
                Ok(Err(_)) => false,
                Err(_) => {
                    let _ = child.kill().await;
                    drop(job);
                    out_task.abort();
                    let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
                    // Cold-start timeout: keep binary usable and preserve any previously verified version.
                    let prev = previous_same_fp.filter(|p| p.available && p.version.is_some());
                    return CliProbeSnapshot {
                        installed: true,
                        available: true,
                        version: prev.and_then(|p| p.version.clone()),
                        mode: Some(resolved.mode.to_string()),
                        unavailable_code: None,
                        unavailable_reason: None,
                        verified_at: prev.and_then(|p| p.verified_at.clone()),
                    };
                }
            };
            let stdout = tokio::time::timeout(Duration::from_millis(300), out_task)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();

            if ok {
                CliProbeSnapshot {
                    installed: true,
                    available: true,
                    version: extract_trusted_version(&stdout),
                    mode: Some(resolved.mode.to_string()),
                    unavailable_code: None,
                    unavailable_reason: None,
                    verified_at: Some(now_rfc3339()),
                }
            } else {
                CliProbeSnapshot {
                    installed: true,
                    available: false,
                    version: None,
                    mode: Some(resolved.mode.to_string()),
                    unavailable_code: Some("cli_probe_failed".to_string()),
                    unavailable_reason: Some(format!("{executor} --version 检测返回非零退出码")),
                    verified_at: Some(now_rfc3339()),
                }
            }
        }
    }
}

/// Probes `--version` for an already-resolved CLI binary with per-entry async mutex
/// double-checked caching, path/binary fingerprint invalidation, strict timeout, and cleanup.
pub(crate) async fn probe_cli_status(
    executor: &str,
    cache: &CliProbeCache,
    search_dirs_override: Option<&[PathBuf]>,
    forbidden_dirs: &[PathBuf],
    home_dir_override: Option<&Path>,
) -> CliProbeSnapshot {
    probe_cli_status_inner(
        executor,
        cache,
        search_dirs_override,
        forbidden_dirs,
        home_dir_override,
        &[],
    )
    .await
}

#[cfg(test)]
pub(crate) async fn probe_cli_status_with_seed_env(
    executor: &str,
    cache: &CliProbeCache,
    search_dirs_override: Option<&[PathBuf]>,
    forbidden_dirs: &[PathBuf],
    home_dir_override: Option<&Path>,
    seed_env: &[(String, String)],
) -> CliProbeSnapshot {
    probe_cli_status_inner(
        executor,
        cache,
        search_dirs_override,
        forbidden_dirs,
        home_dir_override,
        seed_env,
    )
    .await
}

async fn probe_cli_status_inner(
    executor: &str,
    cache: &CliProbeCache,
    search_dirs_override: Option<&[PathBuf]>,
    forbidden_dirs: &[PathBuf],
    home_dir_override: Option<&Path>,
    seed_env: &[(String, String)],
) -> CliProbeSnapshot {
    let resolved = match resolve_cli_program(executor, search_dirs_override, forbidden_dirs) {
        Ok(r) => r,
        Err(err) => {
            let missing_fp = format!("missing:{}", err.code());
            if let Some(cached) = cache.get_fresh(executor, &missing_fp) {
                return cached;
            }
            let _lock = match cache.probe_lock(executor) {
                Some(m) => Some(m.lock().await),
                None => None,
            };
            let (gen, _) = cache.snapshot_for_probe(executor, &missing_fp);
            let snap = CliProbeSnapshot {
                installed: false,
                available: false,
                version: None,
                mode: None,
                unavailable_code: Some(err.code().to_string()),
                unavailable_reason: Some(err.message().to_string()),
                verified_at: Some(now_rfc3339()),
            };
            cache.put_if_gen(gen, executor, missing_fp, snap.clone());
            return snap;
        }
    };

    let fp = target_fingerprint(&resolved);
    if let Some(cached) = cache.get_fresh(executor, &fp) {
        return cached;
    }

    let _lock = match cache.probe_lock(executor) {
        Some(m) => Some(m.lock().await),
        None => None,
    };
    if let Some(cached) = cache.get_fresh(executor, &fp) {
        return cached;
    }

    let (gen, previous_same_fp) = cache.snapshot_for_probe(executor, &fp);
    let snap = run_cli_version_probe(
        executor,
        &resolved,
        home_dir_override,
        cache.probe_timeout,
        previous_same_fp.as_ref(),
        seed_env,
    )
    .await;
    cache.put_if_gen(gen, executor, fp, snap.clone());
    snap
}
