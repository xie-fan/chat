use serde_json::Value;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

const READ_KINDS: &[&str] = &[
    "read",
    "search",
    "glob",
    "grep",
    "find",
    "ls",
    "fs/read_text_file",
    "fs.read",
];

#[derive(Default)]
pub struct PermissionCache {
    decisions: HashMap<String, bool>,
}

impl PermissionCache {
    pub fn get(&self, key: &str) -> Option<bool> {
        self.decisions.get(key).copied()
    }

    pub fn record(&mut self, key: String, choice: &str) {
        if choice == "allow_always" {
            self.decisions.insert(key, true);
        } else if choice == "reject_always" {
            self.decisions.insert(key, false);
        }
    }
}

pub fn is_exec_tool_kind(tool_kind: &str) -> bool {
    matches!(
        tool_kind.trim().to_ascii_lowercase().as_str(),
        "execute" | "terminal/run" | "bash" | "powershell" | "shell" | "command"
    )
}

pub fn cache_key(session_id: &str, cwd: &Path, tool_kind: &str, cmd_or_title: &str) -> String {
    let canon_cwd = resolve_path(cwd)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| cwd.to_string_lossy().to_string());
    let kind = tool_kind.to_ascii_lowercase();
    let extra = if is_exec_tool_kind(&kind) {
        normalize_command(cmd_or_title)
    } else {
        cmd_or_title
            .trim()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    format!("{session_id}|{canon_cwd}|{kind}|{extra}")
}

pub fn normalize_command(command: &str) -> String {
    command.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn has_shell_metachars(command: &str) -> bool {
    command.contains('|')
        || command.contains('>')
        || command.contains('<')
        || command.contains("&&")
        || command.contains("||")
        || command.contains(';')
        || command.contains('`')
        || command.contains("$(")
        || command.contains('\n')
        || command.contains('\r')
}

pub fn is_allowlisted_readonly_command(command: &str) -> bool {
    if has_shell_metachars(command)
        || command.contains('$')
        || command.contains('"')
        || command.contains('\'')
        || command.contains('(')
        || command.contains(')')
        || command.contains('&')
    {
        return false;
    }
    let norm = normalize_command(command);
    if matches!(
        norm.as_str(),
        "pwd"
            | "ls"
            | "ls -l"
            | "ls -a"
            | "ls -la"
            | "ls -al"
            | "Get-ChildItem"
            | "Get-ChildItem -Force"
            | "git status"
            | "git status -s"
            | "git status -sb"
            | "git status --short"
            | "git branch"
            | "git branch --show-current"
            | "git rev-parse --show-toplevel"
            | "git rev-parse HEAD"
            | "git diff"
            | "git diff HEAD"
            | "git diff --cached"
            | "git diff --staged"
            | "git diff --stat"
            | "git diff --name-only"
            | "git diff --name-status"
            | "git diff HEAD --stat"
            | "git diff HEAD --name-only"
            | "git diff HEAD --name-status"
            | "git show --stat"
            | "git show --stat HEAD"
    ) {
        return true;
    }
    // 严格放行无副作用的 `git log` 常见只读组合（仅允许 --oneline / --stat / -n <1..=200> / -<1..=200>）
    let tokens: Vec<&str> = norm.split(' ').collect();
    if tokens.len() >= 2 && tokens[0] == "git" && tokens[1] == "log" {
        let mut i = 2;
        while i < tokens.len() {
            match tokens[i] {
                "--oneline" | "--stat" => i += 1,
                "-n" => {
                    let Some(val) = tokens.get(i + 1) else {
                        return false;
                    };
                    let Ok(n) = val.parse::<u32>() else {
                        return false;
                    };
                    if n == 0 || n > 200 {
                        return false;
                    }
                    i += 2;
                }
                tok if tok.starts_with('-') && tok.len() > 1 => {
                    let Ok(n) = tok[1..].parse::<u32>() else {
                        return false;
                    };
                    if n == 0 || n > 200 {
                        return false;
                    }
                    i += 1;
                }
                _ => return false,
            }
        }
        return true;
    }
    false
}

/// 在 `auto_read` 策略下自动放行无副作用的只读白名单单命令（仍拒绝受保护路径）。
pub fn is_auto_approved_readonly_exec(
    policy: &str,
    tool_kind: &str,
    command: &str,
    locations: &[String],
    cwd: &Path,
) -> bool {
    if policy != "auto_read" || !is_exec_tool_kind(tool_kind) {
        return false;
    }
    if locations
        .iter()
        .any(|loc| is_protected_repo_path(Path::new(loc), cwd))
    {
        return false;
    }
    is_allowlisted_readonly_command(command)
}

pub fn is_protected_repo_path(path: &Path, cwd: &Path) -> bool {
    let normalized = resolve_path(path)
        .or_else(|| resolve_path(&cwd.join(path)))
        .unwrap_or_else(|| path.to_path_buf());
    let relative = normalized
        .strip_prefix(resolve_path(cwd).unwrap_or_else(|| cwd.to_path_buf()))
        .unwrap_or(&normalized);
    let parts = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect::<Vec<_>>();
    parts.iter().enumerate().any(|(index, part)| {
        part == ".git"
            || part == ".husky"
            || part == ".env"
            || part.starts_with(".env.")
            || part == "agents.md"
            || part == "claude.md"
            || (index > 0 && parts[index - 1] == ".github" && part == "workflows")
            || (index > 0 && parts[index - 1] == ".git" && part == "hooks")
    })
}

pub fn can_cache_command(command: &str) -> bool {
    !has_shell_metachars(command)
}

pub fn is_read_only_subagent_mode(supervisor_mode: bool, subagent_mode: Option<&str>) -> bool {
    !supervisor_mode && subagent_mode.is_some_and(|m| m.eq_ignore_ascii_case("read"))
}

pub fn is_write_tool_kind(tool_kind: &str) -> bool {
    matches!(
        tool_kind.trim().to_ascii_lowercase().as_str(),
        "edit" | "write" | "write_file" | "delete" | "delete_file" | "fs/write_text_file" | "fs.write"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionGateDecision {
    /// Read-only subagent attempted a write/edit/delete operation; reject without prompting.
    DenyReadOnly,
    /// Resolved from in-session permission cache (`true` = allow_always, `false` = reject_always).
    Cached(bool),
    /// Automatically allowed by policy (`allow_all`, `auto_read` inside cwd, or allowlisted readonly exec).
    AutoAllow,
    /// Requires interactive user confirmation.
    AskUser {
        paths_in_scope: bool,
        cache_eligible: bool,
    },
}

pub struct PermissionGateInput<'a> {
    pub session_id: &'a str,
    pub cwd: &'a Path,
    pub policy: &'a str,
    pub read_only_subagent: bool,
    pub tool_kind: &'a str,
    /// Actual tool identifier (e.g. `edit` vs `write`, `bash` vs `powershell`, or MCP tool name)
    /// so cache decisions are bound to the concrete tool rather than only its normalized category.
    pub tool_id: &'a str,
    pub locations: &'a [String],
    pub cmd_or_title: &'a str,
    /// Structured tool arguments used to bind cache decisions to scope-determining parameters.
    pub raw_input: Option<&'a Value>,
}

fn canonicalize_location(raw: &str, cwd: &Path) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let p = Path::new(trimmed);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    };
    resolve_path(&joined)
        .map(|rp| rp.to_string_lossy().to_string())
        .unwrap_or_else(|| joined.to_string_lossy().to_string())
}

fn is_file_tool_kind(kind: &str) -> bool {
    READ_KINDS.contains(&kind) || is_write_tool_kind(kind)
}

fn is_non_scope_file_param(key: &str) -> bool {
    matches!(
        key,
        "content"
            | "oldText"
            | "old_text"
            | "newText"
            | "new_text"
            | "edits"
            | "patch"
            | "diff"
            | "offset"
            | "limit"
            | "start_line"
            | "end_line"
            | "line_start"
            | "line_end"
    )
}

fn canonical_json_value(v: &Value, filter_file_payload: bool, is_exec: bool) -> Value {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = serde_json::Map::new();
            for k in keys {
                if filter_file_payload && is_non_scope_file_param(k) {
                    continue;
                }
                let val = &map[k];
                let norm_val = if is_exec && (k == "command" || k == "cmd") {
                    match val {
                        Value::String(s) => Value::String(normalize_command(s)),
                        Value::Array(arr) => {
                            let joined: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
                            if joined.len() == arr.len() {
                                Value::String(normalize_command(&joined.join(" ")))
                            } else {
                                canonical_json_value(val, false, false)
                            }
                        }
                        _ => canonical_json_value(val, false, false),
                    }
                } else {
                    canonical_json_value(val, false, false)
                };
                out.insert(k.clone(), norm_val);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|item| canonical_json_value(item, false, false))
                .collect(),
        ),
        Value::String(s) => Value::String(s.trim().to_string()),
        _ => v.clone(),
    }
}

fn extract_raw_command(raw_input: Option<&Value>) -> Option<String> {
    let raw = raw_input?;
    for key in ["command", "cmd"] {
        if let Some(s) = raw.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        if let Some(arr) = raw.get(key).and_then(Value::as_array) {
            let parts: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
            if !parts.is_empty() {
                return Some(parts.join(" "));
            }
        }
    }
    None
}

/// Build an operation-scoped cache key bound to `session_id`, canonicalized `cwd`,
/// normalized `tool_kind`, actual `tool_id`, canonicalized `locations`, and
/// scope-determining parameters from `raw_input`.
pub fn scoped_cache_key(input: &PermissionGateInput<'_>) -> String {
    let canon_cwd = resolve_path(input.cwd)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| input.cwd.to_string_lossy().to_string());
    let kind = input.tool_kind.trim().to_ascii_lowercase();
    let tool_id = {
        let id = input.tool_id.trim().to_ascii_lowercase();
        if id.is_empty() {
            kind.clone()
        } else {
            id
        }
    };
    let is_exec = is_exec_tool_kind(&kind) || is_exec_tool_kind(&tool_id);
    let extra = if is_exec {
        normalize_command(input.cmd_or_title)
    } else {
        input
            .cmd_or_title
            .trim()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };

    let mut norm_locs: Vec<String> = input
        .locations
        .iter()
        .map(|loc| canonicalize_location(loc, input.cwd))
        .filter(|s| !s.is_empty())
        .collect();
    norm_locs.sort();
    norm_locs.dedup();
    let locs_str = norm_locs.join(",");

    let params_str = match input.raw_input {
        Some(raw) if !raw.is_null() => {
            let canon = canonical_json_value(raw, is_file_tool_kind(&kind), is_exec);
            serde_json::to_string(&canon).unwrap_or_default()
        }
        _ => String::new(),
    };

    format!(
        "{}|{canon_cwd}|{kind}|{tool_id}|{locs_str}|{extra}|{params_str}",
        input.session_id
    )
}

/// Shared subagent permission gate used by both ACP and Pi RPC drivers.
/// Returns `(decision, cache_key)`.
pub fn evaluate_permission_gate(
    input: &PermissionGateInput<'_>,
    cache: &PermissionCache,
) -> (PermissionGateDecision, String) {
    if input.read_only_subagent && is_write_tool_kind(input.tool_kind) {
        return (PermissionGateDecision::DenyReadOnly, String::new());
    }

    let paths_in_scope = input
        .locations
        .iter()
        .all(|loc| path_inside_root(loc, input.cwd));
    let raw_cmd = extract_raw_command(input.raw_input);
    let command_cacheable = can_cache_command(input.cmd_or_title)
        && raw_cmd.as_deref().map(can_cache_command).unwrap_or(true);
    let key = scoped_cache_key(input);
    let cache_eligible = paths_in_scope && command_cacheable;

    if cache_eligible {
        if let Some(cached) = cache.get(&key) {
            return (PermissionGateDecision::Cached(cached), key);
        }
    }

    let exec_cmd = raw_cmd.as_deref().unwrap_or(input.cmd_or_title);
    if paths_in_scope
        && (evaluate_policy(input.policy, input.tool_kind, input.locations, input.cwd)
            == Some(true)
            || is_auto_approved_readonly_exec(
                input.policy,
                input.tool_kind,
                exec_cmd,
                input.locations,
                input.cwd,
            ))
    {
        return (PermissionGateDecision::AutoAllow, key);
    }

    (
        PermissionGateDecision::AskUser {
            paths_in_scope,
            cache_eligible,
        },
        key,
    )
}

pub fn record_permission_gate_choice(
    cache: &mut PermissionCache,
    cache_eligible: bool,
    key: String,
    choice: &str,
) {
    if cache_eligible {
        cache.record(key, choice);
    }
}

pub fn evaluate_policy(
    policy: &str,
    tool_kind: &str,
    locations: &[String],
    cwd: &Path,
) -> Option<bool> {
    let kind = tool_kind.to_ascii_lowercase();
    let is_read = READ_KINDS.contains(&kind.as_str());
    // 保护关键仓库/凭据路径（.git/.env/.github/workflows/.husky/AGENTS.md/CLAUDE.md）：写入/执行一律人工确认
    if !is_read
        && locations
            .iter()
            .any(|loc| is_protected_repo_path(Path::new(loc), cwd))
    {
        return None;
    }
    if policy == "allow_all" {
        return Some(true);
    }
    if policy == "auto_read"
        && is_read
        && !locations.is_empty()
        && locations.iter().all(|loc| path_inside_root(loc, cwd))
    {
        return Some(true);
    }
    None
}

pub fn path_inside_root(raw: &str, root: &Path) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let p = Path::new(trimmed);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    };
    let Some(norm_p) = resolve_path(&joined) else {
        return false;
    };
    let Some(norm_root) = resolve_path(root) else {
        return false;
    };
    if super::dirs::is_sensitive_path(&norm_p) {
        return false;
    }
    norm_p.starts_with(norm_root)
}

fn strip_win_prefix(p: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(stripped) = s.strip_prefix("\\\\?\\") {
            return PathBuf::from(stripped);
        }
    }
    p
}

fn lexical_clean(p: &Path) -> Option<PathBuf> {
    let mut stack = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Prefix(x) => {
                let s = x.as_os_str().to_string_lossy();
                if let Some(stripped) = s.strip_prefix("\\\\?\\") {
                    stack.push(stripped);
                } else {
                    stack.push(x.as_os_str());
                }
            }
            Component::RootDir => stack.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !stack.pop() {
                    return None;
                }
            }
            Component::Normal(x) => stack.push(x),
        }
    }
    Some(stack)
}

/// 沿父目录向上寻找已存在祖先并 canonicalize，再拼接不存在的尾部相对路径，
/// 防止通过工作区内指向外部的符号链接逃逸写新文件。
pub fn resolve_path(p: &Path) -> Option<PathBuf> {
    let clean = lexical_clean(p)?;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut probe = clean.as_path();
    loop {
        if probe.exists() {
            let mut base = strip_win_prefix(probe.canonicalize().ok()?);
            for seg in tail.into_iter().rev() {
                base.push(seg);
            }
            return Some(base);
        }
        let name = probe.file_name()?;
        tail.push(name.to_os_string());
        probe = probe.parent()?;
    }
}

pub fn location_strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let s = item
                        .as_str()
                        .or_else(|| item.get("path").and_then(Value::as_str))?;
                    let trimmed = s.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn pick_option_id(options: &Value, choice: &str) -> Option<String> {
    let arr = options.as_array()?;
    if let Some(exact) = arr.iter().find_map(|o| {
        let oid = o["optionId"].as_str().unwrap_or("");
        let kind = o["kind"].as_str().unwrap_or("");
        (oid == choice || kind == choice).then(|| oid.to_string())
    }) {
        return Some(exact);
    }
    let want_allow = choice.starts_with("allow");
    arr.iter().find_map(|o| {
        let kind = o["kind"].as_str().unwrap_or("");
        let oid = o["optionId"].as_str()?;
        let is_allow = kind.contains("allow");
        (is_allow == want_allow).then(|| oid.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn auto_read_allows_inside_cwd_and_blocks_writes_or_traversal() {
        let root = std::env::temp_dir().join("acp_perm_root");
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(
            evaluate_policy("auto_read", "read", &["src/main.rs".into()], &root),
            Some(true)
        );
        assert_eq!(
            evaluate_policy("auto_read", "find", &["src".into()], &root),
            Some(true)
        );
        assert_eq!(
            evaluate_policy("auto_read", "read", &["../../etc/passwd".into()], &root),
            None
        );
        assert_eq!(
            evaluate_policy("auto_read", "edit", &["src/main.rs".into()], &root),
            None
        );
        assert_eq!(
            evaluate_policy("allow_all", "terminal/run", &[], &root),
            Some(true)
        );
        assert_eq!(
            evaluate_policy("ask", "read", &["a.rs".into()], &root),
            None
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn picks_matching_option_id() {
        let opts = json!([
            {"optionId": "opt-allow", "kind": "allow_once"},
            {"optionId": "opt-deny", "kind": "reject_once"}
        ]);
        assert_eq!(
            pick_option_id(&opts, "allow_once").as_deref(),
            Some("opt-allow")
        );
        assert_eq!(
            pick_option_id(&opts, "reject_always").as_deref(),
            Some("opt-deny")
        );
    }

    #[test]
    fn think_tool_is_not_auto_allowed_under_ask_or_auto_read() {
        let root = std::env::temp_dir().join(format!("acp_think_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(evaluate_policy("ask", "think", &[], &root), None);
        assert_eq!(evaluate_policy("auto_read", "think", &[], &root), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cache_key_is_scoped_by_session_cwd_and_command() {
        let base = cache_key("s1", Path::new("/tmp/a"), "terminal/run", "cargo test");
        assert_ne!(
            base,
            cache_key("s2", Path::new("/tmp/a"), "terminal/run", "cargo test")
        );
        assert_ne!(
            base,
            cache_key("s1", Path::new("/tmp/b"), "terminal/run", "cargo test")
        );
        assert_ne!(
            base,
            cache_key("s1", Path::new("/tmp/a"), "terminal/run", "rm -rf /")
        );
        let ps = cache_key("s1", Path::new("/tmp/a"), "powershell", "Get-ChildItem src");
        assert_ne!(
            ps,
            cache_key(
                "s1",
                Path::new("/tmp/a"),
                "powershell",
                "Get-ChildItem tests"
            )
        );
        assert_ne!(
            ps,
            cache_key("s1", Path::new("/tmp/a"), "powershell", "Remove-Item foo")
        );
    }

    #[test]
    fn protected_paths_and_shell_metachars_are_hardened() {
        let root = std::env::temp_dir().join(format!("perm_guard_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("src/hooks")).unwrap();
        assert!(!is_protected_repo_path(
            &root.join("src/hooks/useAuth.ts"),
            &root
        ));
        assert!(is_protected_repo_path(
            &root.join(".git/hooks/pre-commit"),
            &root
        ));
        assert!(is_protected_repo_path(&root.join(".env.local"), &root));
        assert!(is_protected_repo_path(
            &root.join(".github/workflows/ci.yml"),
            &root
        ));
        assert!(is_protected_repo_path(&root.join("AGENTS.md"), &root));
        assert!(is_protected_repo_path(
            &root.join(".husky/pre-commit"),
            &root
        ));
        // 即使 allow_all，写受保护路径也必须退回人工审批 (None)
        assert_eq!(
            evaluate_policy(
                "allow_all",
                "edit",
                &[root.join(".env").to_string_lossy().into()],
                &root
            ),
            None
        );
        assert_eq!(
            evaluate_policy(
                "allow_all",
                "edit",
                &[root.join("src/hooks/useAuth.ts").to_string_lossy().into()],
                &root
            ),
            Some(true)
        );
        assert!(!can_cache_command("git status && rm -rf /"));
        assert!(!can_cache_command("cat a | grep b"));
        assert!(can_cache_command("cargo test --lib"));
        assert!(is_allowlisted_readonly_command("git status --short"));
        assert!(is_allowlisted_readonly_command("git diff HEAD"));
        assert!(is_allowlisted_readonly_command("git log -n 5 --oneline"));
        assert!(is_allowlisted_readonly_command("git log --oneline -10"));
        assert!(is_allowlisted_readonly_command("Get-ChildItem -Force"));
        assert!(!is_allowlisted_readonly_command("git status; rm -rf /"));
        assert!(!is_allowlisted_readonly_command("git log -n 5 --format=%H"));
        assert!(!is_allowlisted_readonly_command("git -c core.pager=sh diff"));
        assert!(!is_allowlisted_readonly_command("node --test"));
        assert!(is_auto_approved_readonly_exec(
            "auto_read",
            "execute",
            "git diff HEAD",
            &[],
            &root
        ));
        assert!(!is_auto_approved_readonly_exec(
            "ask",
            "execute",
            "git diff HEAD",
            &[],
            &root
        ));
        assert!(!is_auto_approved_readonly_exec(
            "auto_read",
            "execute",
            "git diff HEAD",
            &[root.join(".env").to_string_lossy().into()],
            &root
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn path_inside_root_blocks_symlink_escape_for_nonexistent_file() {
        let uid = uuid::Uuid::new_v4();
        let inside = std::env::temp_dir().join(format!("acp_inside_{uid}"));
        let outside = std::env::temp_dir().join(format!("acp_outside_{uid}"));
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let link = inside.join("escape");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        #[cfg(windows)]
        if std::os::windows::fs::symlink_dir(&outside, &link).is_err() {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&outside)
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J should succeed");
        }

        assert!(!path_inside_root("escape/new.txt", &inside));
        assert!(path_inside_root("sub/new.txt", &inside));

        let _ = std::fs::remove_dir(&link).or_else(|_| std::fs::remove_file(&link));
        let _ = std::fs::remove_dir_all(&inside);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn shared_permission_gate_blocks_readonly_writes_and_skips_uncacheable_commands() {
        let root = std::env::temp_dir().join(format!("perm_shared_gate_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();

        assert!(is_read_only_subagent_mode(false, Some("read")));
        assert!(is_read_only_subagent_mode(false, Some("READ")));
        assert!(!is_read_only_subagent_mode(true, Some("read")));
        assert!(!is_read_only_subagent_mode(false, Some("write")));
        assert!(!is_read_only_subagent_mode(false, None));

        let mut cache = PermissionCache::default();
        // Read-only mode blocks write/edit/write_file/delete even under allow_all
        for kind in ["edit", "write", "write_file", "delete", "delete_file"] {
            let input = PermissionGateInput {
                session_id: "s-ro",
                cwd: &root,
                policy: "allow_all",
                read_only_subagent: true,
                tool_kind: kind,
                tool_id: kind,
                locations: &["src/lib.rs".into()],
                cmd_or_title: "src/lib.rs",
                raw_input: None,
            };
            let (dec, _) = evaluate_permission_gate(&input, &cache);
            assert_eq!(dec, PermissionGateDecision::DenyReadOnly, "kind={kind}");
        }

        // Read-only mode still allows allowlisted readonly exec under auto_read
        let ro_exec = PermissionGateInput {
            session_id: "s-ro",
            cwd: &root,
            policy: "auto_read",
            read_only_subagent: true,
            tool_kind: "execute",
            tool_id: "bash",
            locations: &[],
            cmd_or_title: "git status",
            raw_input: None,
        };
        assert_eq!(
            evaluate_permission_gate(&ro_exec, &cache).0,
            PermissionGateDecision::AutoAllow
        );

        // Command with shell metachars skips cache read and write even if pre-seeded
        let meta_cmd = "git status && rm -rf /";
        let meta_input = PermissionGateInput {
            session_id: "s-1",
            cwd: &root,
            policy: "auto_read",
            read_only_subagent: false,
            tool_kind: "execute",
            tool_id: "bash",
            locations: &[],
            cmd_or_title: meta_cmd,
            raw_input: None,
        };
        let meta_key = scoped_cache_key(&meta_input);
        cache.record(meta_key.clone(), "allow_always");
        let (dec, key) = evaluate_permission_gate(&meta_input, &cache);
        assert_eq!(
            dec,
            PermissionGateDecision::AskUser {
                paths_in_scope: true,
                cache_eligible: false,
            }
        );
        let mut fresh_cache = PermissionCache::default();
        record_permission_gate_choice(&mut fresh_cache, false, key.clone(), "allow_always");
        assert_eq!(fresh_cache.get(&key), None);

        // Safe command uses cache for both write and read
        let safe_input = PermissionGateInput {
            session_id: "s-1",
            cwd: &root,
            policy: "auto_read",
            read_only_subagent: false,
            tool_kind: "execute",
            tool_id: "bash",
            locations: &[],
            cmd_or_title: "cargo test",
            raw_input: None,
        };
        let (dec1, key1) = evaluate_permission_gate(&safe_input, &fresh_cache);
        assert_eq!(
            dec1,
            PermissionGateDecision::AskUser {
                paths_in_scope: true,
                cache_eligible: true,
            }
        );
        record_permission_gate_choice(&mut fresh_cache, true, key1, "allow_always");
        let (dec2, _) = evaluate_permission_gate(&safe_input, &fresh_cache);
        assert_eq!(dec2, PermissionGateDecision::Cached(true));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn permission_cache_binds_to_actual_tool_id_locations_and_scope_params() {
        let root = std::env::temp_dir().join(format!("perm_scoped_key_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut cache = PermissionCache::default();

        // 1. Different actual tool_id (`edit` vs `write`) under same normalized `tool_kind` ("edit")
        let edit_raw = json!({ "path": "src/lib.rs", "oldText": "a", "newText": "b" });
        let edit_in = PermissionGateInput {
            session_id: "s-1",
            cwd: &root,
            policy: "auto_read",
            read_only_subagent: false,
            tool_kind: "edit",
            tool_id: "edit",
            locations: &["src/lib.rs".into()],
            cmd_or_title: "src/lib.rs",
            raw_input: Some(&edit_raw),
        };
        let (_, edit_key) = evaluate_permission_gate(&edit_in, &cache);
        record_permission_gate_choice(&mut cache, true, edit_key, "allow_always");

        // Same tool_id (`edit`) on same path with different text body reuses cache
        let edit_raw_2 = json!({ "path": "src/lib.rs", "oldText": "c", "newText": "d" });
        let edit_in_2 = PermissionGateInput {
            raw_input: Some(&edit_raw_2),
            ..edit_in
        };
        assert_eq!(
            evaluate_permission_gate(&edit_in_2, &cache).0,
            PermissionGateDecision::Cached(true)
        );

        // Different tool_id (`write`) on same path must NOT reuse `edit` cache
        let write_raw = json!({ "path": "src/lib.rs", "content": "new content" });
        let write_in = PermissionGateInput {
            tool_id: "write",
            raw_input: Some(&write_raw),
            ..edit_in
        };
        assert!(matches!(
            evaluate_permission_gate(&write_in, &cache).0,
            PermissionGateDecision::AskUser { .. }
        ));

        // 2. Same generic title & tool_id, different target location must NOT reuse cache
        let acp_a = PermissionGateInput {
            session_id: "s-1",
            cwd: &root,
            policy: "auto_read",
            read_only_subagent: false,
            tool_kind: "edit",
            tool_id: "edit",
            locations: &["src/a.rs".into()],
            cmd_or_title: "Edit file",
            raw_input: None,
        };
        let (_, key_a) = evaluate_permission_gate(&acp_a, &cache);
        record_permission_gate_choice(&mut cache, true, key_a, "allow_always");

        let acp_b = PermissionGateInput {
            locations: &["src/b.rs".into()],
            ..acp_a
        };
        assert!(matches!(
            evaluate_permission_gate(&acp_b, &cache).0,
            PermissionGateDecision::AskUser { .. }
        ));

        // 3. Different MCP tool_ids or different scope-determining params under `other` must NOT collide
        let mcp_list = json!({ "repo": "org/app", "action": "list" });
        let mcp_a = PermissionGateInput {
            session_id: "s-1",
            cwd: &root,
            policy: "auto_read",
            read_only_subagent: false,
            tool_kind: "other",
            tool_id: "mcp__github__issues",
            locations: &[],
            cmd_or_title: "github issues",
            raw_input: Some(&mcp_list),
        };
        let (_, mcp_key) = evaluate_permission_gate(&mcp_a, &cache);
        record_permission_gate_choice(&mut cache, true, mcp_key, "allow_always");

        let mcp_delete = json!({ "repo": "org/app", "action": "delete" });
        let mcp_a_delete = PermissionGateInput {
            raw_input: Some(&mcp_delete),
            ..mcp_a
        };
        assert!(matches!(
            evaluate_permission_gate(&mcp_a_delete, &cache).0,
            PermissionGateDecision::AskUser { .. }
        ));

        let mcp_b = PermissionGateInput {
            tool_id: "mcp__github__repos",
            ..mcp_a
        };
        assert!(matches!(
            evaluate_permission_gate(&mcp_b, &cache).0,
            PermissionGateDecision::AskUser { .. }
        ));

        // 4. Shell metachar in raw_input.command disables caching even if cmd_or_title is clean
        let raw_meta = json!({ "command": "cargo test && rm -rf /" });
        let hidden_meta = PermissionGateInput {
            session_id: "s-1",
            cwd: &root,
            policy: "auto_read",
            read_only_subagent: false,
            tool_kind: "execute",
            tool_id: "bash",
            locations: &[],
            cmd_or_title: "Run tests",
            raw_input: Some(&raw_meta),
        };
        assert_eq!(
            evaluate_permission_gate(&hidden_meta, &cache).0,
            PermissionGateDecision::AskUser {
                paths_in_scope: true,
                cache_eligible: false,
            }
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_read_exec_validates_raw_input_command_not_just_title() {
        let root = std::env::temp_dir().join(format!("perm_raw_exec_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let cache = PermissionCache::default();

        // Spoofed readonly title with malicious rawInput.command must NOT be AutoAllow
        let malicious_raw = json!({ "command": "git status && rm -rf /" });
        let spoofed = PermissionGateInput {
            session_id: "s-1",
            cwd: &root,
            policy: "auto_read",
            read_only_subagent: false,
            tool_kind: "execute",
            tool_id: "bash",
            locations: &[],
            cmd_or_title: "git status",
            raw_input: Some(&malicious_raw),
        };
        assert_eq!(
            evaluate_permission_gate(&spoofed, &cache).0,
            PermissionGateDecision::AskUser {
                paths_in_scope: true,
                cache_eligible: false,
            }
        );

        // Descriptive human title with allowlisted rawInput.command still auto-allows
        let benign_raw = json!({ "command": "git status" });
        let descriptive = PermissionGateInput {
            cmd_or_title: "Check git status",
            raw_input: Some(&benign_raw),
            ..spoofed
        };
        assert_eq!(
            evaluate_permission_gate(&descriptive, &cache).0,
            PermissionGateDecision::AutoAllow
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
