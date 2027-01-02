//! Independent local settings, grant-cache verification, and project deduplication
//! for Personal Agent (`personal_agent_v1`).
//!
//! Settings are strictly isolated per `(server_url, host_id, account_user_id)`,
//! default to disabled (`local_tools_enabled = false`, all 5 harnesses disabled),
//! and are only writable via local IPC / local CLI on this host (never remote RPC).

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use url::Url;
use uuid::Uuid;

pub const PERSONAL_AGENT_PROTOCOL: &str = "personal_agent_v1";
pub const PERSONAL_AGENT_HARNESS_IDS: &[&str] = &[
    "antigravity",
    "codex",
    "pi",
    "deepseek",
    "claude",
];
pub const PERSONAL_AGENT_LOCAL_TOOLS: &[&str] = &[
    "list_dir",
    "read_file",
    "write_file",
    "run_command",
];
pub const APPROVAL_MODES: &[&str] = &["ask", "auto_read", "allow_all"];

pub fn is_valid_harness_id(id: &str) -> bool {
    PERSONAL_AGENT_HARNESS_IDS.contains(&id)
}

pub fn is_valid_default_harness(val: &str) -> bool {
    val == "auto" || is_valid_harness_id(val)
}

pub fn is_valid_approval_mode(val: &str) -> bool {
    APPROVAL_MODES.contains(&val)
}

pub fn normalize_server_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(mut url) = Url::parse(trimmed) {
        url.set_query(None);
        url.set_fragment(None);
        let path = url.path().trim_end_matches('/').to_string();
        url.set_path(&path);
        return url.to_string().trim_end_matches('/').to_string();
    }
    trimmed.trim_end_matches('/').to_string()
}

pub fn normalize_dir_display(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let expanded = crate::dirs::expand_tilde(trimmed);
    let cleaned = crate::dirs::clean_path_str(&expanded);
    let mut s = cleaned.trim().to_string();
    while s.len() > 1 && (s.ends_with('/') || s.ends_with('\\')) {
        // Keep Windows drive root like `C:\` or `C:/` intact.
        let bytes = s.as_bytes();
        if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            break;
        }
        s.pop();
    }
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn strip_verbatim_drive_prefix(raw: &str) -> std::borrow::Cow<'_, str> {
    crate::dirs::strip_verbatim_prefix(raw)
}

fn expand_tilde_for_key(raw: &str, home_dir: Option<&Path>) -> PathBuf {
    let stripped = strip_verbatim_drive_prefix(raw.trim());
    let trimmed = stripped.as_ref();
    if trimmed == "~" {
        return home_dir
            .map(Path::to_path_buf)
            .or_else(::dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."));
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        if let Some(home) = home_dir.map(Path::to_path_buf).or_else(::dirs::home_dir) {
            return home.join(rest);
        }
    }
    PathBuf::from(trimmed)
}

fn is_local_canonicalizable_path(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let s = path.to_string_lossy();
    if s.is_empty() || s.chars().any(char::is_control) {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        matches!(
            path.components().next(),
            Some(Component::Prefix(p))
                if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        )
    }
    #[cfg(not(windows))]
    {
        !s.starts_with("//")
    }
}

fn lexical_dir_key(raw: &str) -> String {
    let mut s = crate::dirs::strip_verbatim_prefix(raw.trim()).replace('\\', "/");
    if s.starts_with("//") {
        let mut collapsed = String::from("//");
        let mut prev_slash = true;
        for ch in s[2..].chars() {
            if ch == '/' {
                if !prev_slash {
                    collapsed.push('/');
                }
                prev_slash = true;
            } else {
                collapsed.push(ch);
                prev_slash = false;
            }
        }
        s = collapsed;
    } else {
        let mut collapsed = String::with_capacity(s.len());
        let mut prev_slash = false;
        for ch in s.chars() {
            if ch == '/' {
                if !prev_slash {
                    collapsed.push('/');
                }
                prev_slash = true;
            } else {
                collapsed.push(ch);
                prev_slash = false;
            }
        }
        s = collapsed;
    }
    while s.len() > 1 && s.ends_with('/') {
        if s == "//" {
            break;
        }
        let bytes = s.as_bytes();
        if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            break;
        }
        s.pop();
    }
    let is_windows_drive =
        s.len() >= 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':';
    if cfg!(windows) || is_windows_drive || s.starts_with("//") {
        s.to_ascii_lowercase()
    } else {
        s
    }
}

/// Computes a canonical comparison key for local directories:
/// - Resolves existing local absolute paths via `canonicalize()` (unifying Windows 8.3 short paths,
///   casing, separators, and verbatim drive prefixes) while never probing UNC/network/relative paths.
/// - Gracefully falls back to lexical normalization when a directory does not exist or is unavailable.
pub fn normalized_dir_key_with_home(raw: &str, home_dir: Option<&Path>) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let expanded = expand_tilde_for_key(trimmed, home_dir);
    if is_local_canonicalizable_path(&expanded) {
        if let Ok(canon) = expanded.canonicalize() {
            if is_local_canonicalizable_path(&canon) {
                return lexical_dir_key(&crate::dirs::clean_path_str(&canon));
            }
        }
    }
    let cleaned = crate::dirs::clean_path_str(&expanded);
    lexical_dir_key(&cleaned)
}

pub fn normalized_dir_key(raw: &str) -> String {
    normalized_dir_key_with_home(raw, None)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalAccountScope {
    pub server_url: String,
    pub user_id: String,
}

impl LocalAccountScope {
    pub fn new(server_url: &str, user_id: &str) -> Result<Self, String> {
        let server_url = normalize_server_url(server_url);
        let user_id = user_id.trim().to_string();
        if server_url.is_empty() {
            return Err("服务器地址不能为空".into());
        }
        if user_id.is_empty() {
            return Err("账号标识不能为空".into());
        }
        Ok(Self {
            server_url,
            user_id,
        })
    }

    pub fn key(&self) -> String {
        format!("{}|{}", self.server_url, self.user_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonalAgentScope {
    pub server_url: String,
    pub host_id: String,
    pub account_user_id: String,
}

impl PersonalAgentScope {
    pub fn new(server_url: &str, host_id: &str, account_user_id: &str) -> Result<Self, String> {
        let server_url = normalize_server_url(server_url);
        let host_id = host_id.trim().to_string();
        let account_user_id = account_user_id.trim().to_string();
        if server_url.is_empty() {
            return Err("服务器地址不能为空".into());
        }
        if host_id.is_empty() {
            return Err("宿主 ID 不能为空".into());
        }
        if account_user_id.is_empty() {
            return Err("本地账号 ID 不能为空".into());
        }
        Ok(Self {
            server_url,
            host_id,
            account_user_id,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantCacheMeta {
    pub host_id: String,
    pub grants_version: i64,
    pub refreshed_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantCheckResult {
    Authorized { role: String, grants_version: i64 },
    StaleCache { reason: String },
    StaleRequest { cached_version: i64, request_version: i64 },
    Unauthorized { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessAccessConfig {
    pub id: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<String>,
}

fn default_harnesses() -> Vec<HarnessAccessConfig> {
    PERSONAL_AGENT_HARNESS_IDS
        .iter()
        .map(|&id| HarnessAccessConfig {
            id: id.to_string(),
            enabled: false,
            version: None,
            capabilities: Vec::new(),
            verified_at: None,
        })
        .collect()
}

fn default_approval_mode() -> String {
    "auto_read".to_string()
}

fn default_harness_auto() -> String {
    "auto".to_string()
}

fn default_project_source() -> String {
    "manual".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonalAgentProject {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub directories: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_harness: Option<String>,
    #[serde(default = "default_project_source")]
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonalAgentLocalSettings {
    #[serde(default)]
    pub local_tools_enabled: bool,
    #[serde(default)]
    pub local_tools_explicitly_set: bool,
    #[serde(default = "default_approval_mode")]
    pub approval_mode: String,
    #[serde(default)]
    pub allowed_roots: Vec<String>,
    #[serde(default = "default_harness_auto")]
    pub default_harness: String,
    #[serde(default = "default_harnesses")]
    pub harnesses: Vec<HarnessAccessConfig>,
    #[serde(default)]
    pub projects: Vec<PersonalAgentProject>,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub updated_at: String,
}

impl Default for PersonalAgentLocalSettings {
    fn default() -> Self {
        Self {
            local_tools_enabled: false,
            local_tools_explicitly_set: false,
            approval_mode: default_approval_mode(),
            allowed_roots: Vec::new(),
            default_harness: default_harness_auto(),
            harnesses: default_harnesses(),
            projects: Vec::new(),
            revision: 0,
            updated_at: String::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HarnessTogglePatch {
    pub id: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub capabilities: Option<Vec<String>>,
    #[serde(default)]
    pub verified_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersonalAgentLocalSettingsPatch {
    #[serde(default)]
    pub local_tools_enabled: Option<bool>,
    /// Explicit local IPC parameter for the first-time harness onboarding checkbox.
    /// Applies ONLY when `!local_tools_explicitly_set`, no harness was previously enabled,
    /// at least one harness becomes enabled, and `local_tools_enabled` is not explicitly provided.
    #[serde(default)]
    pub enable_local_tools_on_first_harness: Option<bool>,
    #[serde(default)]
    pub approval_mode: Option<String>,
    #[serde(default)]
    pub allowed_roots: Option<Vec<String>>,
    #[serde(default)]
    pub default_harness: Option<String>,
    #[serde(default)]
    pub harnesses: Option<Vec<HarnessTogglePatch>>,
    #[serde(default)]
    pub projects: Option<Vec<PersonalAgentProject>>,
}

impl PersonalAgentLocalSettings {
    pub fn ensure_canonical(&mut self) {
        if !is_valid_approval_mode(&self.approval_mode) {
            self.approval_mode = default_approval_mode();
        }
        if !is_valid_default_harness(&self.default_harness) {
            self.default_harness = default_harness_auto();
        }
        let mut by_id: HashMap<String, HarnessAccessConfig> = self
            .harnesses
            .drain(..)
            .filter(|h| is_valid_harness_id(h.id.trim()))
            .map(|mut h| {
                h.id = h.id.trim().to_string();
                (h.id.clone(), h)
            })
            .collect();
        self.harnesses = PERSONAL_AGENT_HARNESS_IDS
            .iter()
            .map(|&id| {
                by_id.remove(id).unwrap_or_else(|| HarnessAccessConfig {
                    id: id.to_string(),
                    enabled: false,
                    version: None,
                    capabilities: Vec::new(),
                    verified_at: None,
                })
            })
            .collect();
        self.allowed_roots = dedupe_directories(&self.allowed_roots);
        self.projects = dedupe_and_normalize_projects(std::mem::take(&mut self.projects));
    }

    pub fn apply_patch(&mut self, patch: PersonalAgentLocalSettingsPatch) -> Result<(), String> {
        self.ensure_canonical();
        let had_any_harness_enabled = self.harnesses.iter().any(|h| h.enabled);

        if let Some(mode) = patch.approval_mode {
            let m = mode.trim();
            if !is_valid_approval_mode(m) {
                return Err(format!("无效的审批模式：{m}（仅支持 ask / auto_read / allow_all）"));
            }
            self.approval_mode = m.to_string();
        }

        if let Some(def) = patch.default_harness {
            let d = def.trim();
            if !is_valid_default_harness(d) {
                return Err(format!("无效的默认 Harness：{d}"));
            }
            self.default_harness = d.to_string();
        }

        if let Some(roots) = patch.allowed_roots {
            self.allowed_roots = dedupe_directories(&roots);
        }

        if let Some(harness_patches) = patch.harnesses {
            for hp in harness_patches {
                let id = hp.id.trim();
                if !is_valid_harness_id(id) {
                    return Err(format!("未知的 Harness：{id}"));
                }
                if let Some(entry) = self.harnesses.iter_mut().find(|h| h.id == id) {
                    if let Some(enabled) = hp.enabled {
                        entry.enabled = enabled;
                    }
                    if let Some(ver) = hp.version {
                        let t = ver.trim();
                        entry.version = (!t.is_empty()).then(|| t.chars().take(64).collect());
                    }
                    if let Some(caps) = hp.capabilities {
                        let mut clean = Vec::new();
                        for c in caps {
                            let s: String = c.trim().chars().take(64).collect();
                            if !s.is_empty() && !clean.contains(&s) && clean.len() < 32 {
                                clean.push(s);
                            }
                        }
                        entry.capabilities = clean;
                    }
                    if let Some(verified) = hp.verified_at {
                        let t = verified.trim();
                        entry.verified_at = (!t.is_empty()).then(|| t.chars().take(64).collect());
                    }
                }
            }
        }

        if let Some(projects) = patch.projects {
            for p in &projects {
                if let Some(ref pref) = p.preferred_harness {
                    let t = pref.trim();
                    if !t.is_empty() && !is_valid_default_harness(t) {
                        return Err(format!("项目偏好 Harness 无效：{t}"));
                    }
                }
                if let Some(ref nh) = p.native_harness {
                    let t = nh.trim();
                    if !t.is_empty() && !is_valid_harness_id(t) {
                        return Err(format!("项目原生 Harness 无效：{t}"));
                    }
                }
            }
            self.projects = dedupe_and_normalize_projects(projects);
        }

        let now_has_harness_enabled = self.harnesses.iter().any(|h| h.enabled);
        if let Some(explicit) = patch.local_tools_enabled {
            self.local_tools_enabled = explicit;
            self.local_tools_explicitly_set = true;
        } else if let Some(first_choice) = patch.enable_local_tools_on_first_harness {
            if !self.local_tools_explicitly_set
                && !had_any_harness_enabled
                && now_has_harness_enabled
            {
                self.local_tools_enabled = first_choice;
                self.local_tools_explicitly_set = true;
            }
        }

        self.revision = self.revision.saturating_add(1);
        self.updated_at = Utc::now().to_rfc3339();
        Ok(())
    }

    pub fn authorized_roots(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        // 仅本机显式添加和授权的目录（allowed_roots 与 manual 项目目录）可作为直接工具权限来源；
        // 来自 Hook 等未经确认的目录不得自动升级为可执行授权。
        let candidates = self.allowed_roots.iter().chain(
            self.projects
                .iter()
                .filter(|p| p.source == "manual")
                .flat_map(|p| p.directories.iter()),
        );
        for raw in candidates {
            let expanded = crate::dirs::expand_tilde(raw);
            let Ok(canon) = expanded.canonicalize() else {
                continue;
            };
            if !canon.is_dir() || crate::dirs::is_sensitive_path(&canon) {
                continue;
            }
            let key = normalized_dir_key(&crate::dirs::clean_path_str(&canon));
            if seen.insert(key) {
                out.push(canon);
            }
        }
        out
    }

    pub fn check_tool_approval(&self, tool: &str) -> Result<(), (String, String)> {
        match self.approval_mode.as_str() {
            "allow_all" => Ok(()),
            "auto_read" => match tool {
                "list_dir" | "read_file" => Ok(()),
                _ => Err((
                    "approval_required".into(),
                    format!("{tool} 需要主人审批（当前本地审批模式为 auto_read）"),
                )),
            },
            _ => Err((
                "approval_required".into(),
                format!("{tool} 需要主人审批（当前本地审批模式为 ask）"),
            )),
        }
    }

    pub fn capabilities_payload(&self, host_id: &str, account_user_id: &str) -> Value {
        json!({
            "protocol": PERSONAL_AGENT_PROTOCOL,
            "host_id": host_id,
            "account_user_id": account_user_id,
            "local_tools_enabled": self.local_tools_enabled,
            "local_tools_explicitly_set": self.local_tools_explicitly_set,
            "approval_mode": self.approval_mode,
            "allowed_roots": self.allowed_roots,
            "default_harness": self.default_harness,
            "harnesses": self.harnesses,
            "projects": self.projects,
            "capabilities": {
                "protocol": PERSONAL_AGENT_PROTOCOL,
                "direct_tools": PERSONAL_AGENT_LOCAL_TOOLS,
                "authorized_root_count": self.authorized_roots().len(),
            },
            "revision": self.revision,
            "updated_at": self.updated_at,
        })
    }

    pub fn sync_frame(&self, host_id: &str, account_user_id: &str) -> Value {
        json!({
            "type": "pa_capabilities_sync",
            "host_id": host_id,
            "account_user_id": account_user_id,
            "local_tools_enabled": self.local_tools_enabled,
            "approval_mode": self.approval_mode,
            "default_harness": self.default_harness,
            "allowed_roots": self.allowed_roots,
            "harnesses": self.harnesses,
            "projects": self.projects,
            "capabilities": {
                "protocol": PERSONAL_AGENT_PROTOCOL,
                "direct_tools": PERSONAL_AGENT_LOCAL_TOOLS,
                "authorized_root_count": self.authorized_roots().len(),
            },
        })
    }
}

pub fn dedupe_directories(raw_dirs: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in raw_dirs {
        let Some(display) = normalize_dir_display(raw) else {
            continue;
        };
        let key = normalized_dir_key(&display);
        if seen.insert(key) {
            out.push(display);
            if out.len() >= 64 {
                break;
            }
        }
    }
    out
}

fn dedupe_aliases(raw_aliases: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in raw_aliases {
        let trimmed: String = raw.trim().chars().take(80).collect();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_lowercase()) {
            out.push(trimmed);
            if out.len() >= 16 {
                break;
            }
        }
    }
    out
}

fn basename_of(path: &str) -> Option<String> {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    trimmed
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .map(|s| s.chars().take(120).collect())
}

/// Deduplicates projects while preserving many-to-many directory ↔ native_project_id relationships:
/// - Distinct `(native_harness, native_project_id)` entries sharing the same directory STAY separate.
/// - Duplicate `(native_harness, native_project_id)` entries merge their directories and aliases.
/// - Duplicate directory-only entries (`native_project_id = None`) with the same normalized directory
///   set (or same explicit `id`) merge their aliases and metadata.
pub fn dedupe_and_normalize_projects(raw: Vec<PersonalAgentProject>) -> Vec<PersonalAgentProject> {
    let mut out: Vec<PersonalAgentProject> = Vec::new();
    let mut by_native: HashMap<(String, String), usize> = HashMap::new();
    let mut by_dir_set: HashMap<Vec<String>, usize> = HashMap::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();

    for item in raw {
        let directories = dedupe_directories(&item.directories);
        let native_project_id = item
            .native_project_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(256).collect::<String>());
        let native_harness = if native_project_id.is_some() {
            item.native_harness
                .as_deref()
                .map(str::trim)
                .filter(|s| is_valid_harness_id(s))
                .map(str::to_string)
        } else {
            None
        };
        if directories.is_empty() && native_project_id.is_none() {
            continue;
        }
        let aliases = dedupe_aliases(&item.aliases);
        let raw_name: String = item.name.trim().chars().take(120).collect();
        let name = if !raw_name.is_empty() {
            raw_name
        } else {
            directories
                .first()
                .and_then(|d| basename_of(d))
                .or_else(|| native_project_id.clone())
                .unwrap_or_else(|| "Project".to_string())
        };
        let preferred_harness = item
            .preferred_harness
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && is_valid_default_harness(s))
            .map(str::to_string);
        let source = match item.source.trim() {
            "discovered" => "discovered".to_string(),
            "hook" => "hook".to_string(),
            _ => "manual".to_string(),
        };
        let id_clean: String = item.id.trim().chars().take(128).collect();
        let mut dir_keys: Vec<String> = directories.iter().map(|d| normalized_dir_key(d)).collect();
        dir_keys.sort();

        let existing_idx = if let Some(ref npid) = native_project_id {
            let nkey = (native_harness.clone().unwrap_or_default(), npid.clone());
            by_native.get(&nkey).copied().or_else(|| {
                if !id_clean.is_empty() {
                    by_id.get(&id_clean).copied().filter(|&i| {
                        out[i].native_project_id.as_deref() == Some(npid.as_str())
                    })
                } else {
                    None
                }
            })
        } else {
            by_dir_set.get(&dir_keys).copied().or_else(|| {
                if !id_clean.is_empty() {
                    by_id
                        .get(&id_clean)
                        .copied()
                        .filter(|&i| out[i].native_project_id.is_none())
                } else {
                    None
                }
            })
        };

        if let Some(idx) = existing_idx {
            let target = &mut out[idx];
            let target_manual = target.source == "manual";
            let item_manual = source == "manual";
            // 未经确认的 hook/discovered 来源不得向 manual 项目注入可执行目录，
            // 不得覆盖手填名称/别名/偏好，也不得把未确认目录提升为 manual 授权。
            if target_manual && !item_manual {
                // Keep manual project's explicitly authorized directories, name, aliases, and preference unchanged.
            } else if !target_manual && item_manual {
                target.source = "manual".to_string();
                target.directories = directories;
                if !item.name.trim().is_empty() {
                    target.name = name;
                }
                target.aliases = aliases;
                target.preferred_harness = preferred_harness;
            } else {
                if !item.name.trim().is_empty() {
                    target.name = name;
                }
                let mut merged_dirs = target.directories.clone();
                merged_dirs.extend(directories);
                target.directories = dedupe_directories(&merged_dirs);
                let mut merged_aliases = target.aliases.clone();
                merged_aliases.extend(aliases);
                target.aliases = dedupe_aliases(&merged_aliases);
                if preferred_harness.is_some() {
                    target.preferred_harness = preferred_harness;
                }
            }
            if target.native_project_id.is_none() {
                let mut next_keys: Vec<String> = target
                    .directories
                    .iter()
                    .map(|d| normalized_dir_key(d))
                    .collect();
                next_keys.sort();
                by_dir_set.insert(next_keys, idx);
            }
        } else {
            if out.len() >= 200 {
                break;
            }
            let assigned_id = if !id_clean.is_empty() && !by_id.contains_key(&id_clean) {
                id_clean
            } else {
                Uuid::new_v4().to_string()
            };
            let idx = out.len();
            by_id.insert(assigned_id.clone(), idx);
            if let Some(ref npid) = native_project_id {
                by_native.insert((native_harness.clone().unwrap_or_default(), npid.clone()), idx);
            } else {
                by_dir_set.insert(dir_keys, idx);
            }
            out.push(PersonalAgentProject {
                id: assigned_id,
                name,
                aliases,
                directories,
                native_harness,
                native_project_id,
                preferred_harness,
                source,
            });
        }
    }
    out
}

/// Checks whether canonical path `target` is inside any canonical root in `roots`.
pub fn is_within_roots(target: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| target.starts_with(root))
}

/// Validates a path that may not exist yet (for `write_file`) BEFORE creating parent dirs:
/// canonicalizes the nearest existing ancestor (rejecting dangling symlinks or symlink tail
/// components) and resolves remaining relative components lexically (rejecting `..` escapes).
pub(crate) fn resolve_nonexistent_path(target: &Path) -> Result<PathBuf, String> {
    let abs = if target.is_absolute() {
        target.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(target)
    };
    let mut existing = abs.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(_meta) => {
                if !existing.exists() {
                    return Err("拒绝跟随无效或悬空符号链接".into());
                }
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = existing.file_name() else {
                    return Err("目标路径的父目录不存在".into());
                };
                tail.push(name.to_os_string());
                let Some(parent) = existing.parent() else {
                    return Err("目标路径无效".into());
                };
                existing = parent;
            }
            Err(e) => {
                return Err(format!("无法解析目标路径：{e}"));
            }
        }
    }
    let mut resolved = existing
        .canonicalize()
        .map_err(|e| format!("无法解析父目录：{e}"))?;
    for seg in tail.into_iter().rev() {
        let s = seg.to_string_lossy();
        if s == ".." {
            if !resolved.pop() {
                return Err("路径越界".into());
            }
        } else if s != "." {
            resolved.push(seg);
        }
        if let Ok(meta) = std::fs::symlink_metadata(&resolved) {
            if meta.file_type().is_symlink() || !resolved.exists() {
                return Err("拒绝跟随无效或悬空符号链接".into());
            }
        }
    }
    if resolved.exists() {
        resolved = resolved
            .canonicalize()
            .map_err(|e| format!("无法解析目标路径：{e}"))?;
    }
    Ok(resolved)
}

/// Validates a path that may not exist yet (for `write_file`) BEFORE creating parent dirs:
/// canonicalizes the nearest existing ancestor and resolves remaining relative components
/// lexically (rejecting `..` escapes and symlinks) to ensure the destination stays within `roots`.
pub fn resolve_nonexistent_path_within_roots(
    target: &Path,
    roots: &[PathBuf],
) -> Result<PathBuf, String> {
    if roots.is_empty() {
        return Err("尚未配置已授权目录".into());
    }
    let resolved = resolve_nonexistent_path(target)?;
    if !is_within_roots(&resolved, roots) {
        return Err("路径脱离已授权目录范围".into());
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_disabled_and_first_harness_local_tools_remembers_manual_choice() {
        let mut s = PersonalAgentLocalSettings::default();
        assert!(!s.local_tools_enabled);
        assert!(!s.local_tools_explicitly_set);
        assert_eq!(s.default_harness, "auto");
        assert_eq!(s.harnesses.len(), 5);
        assert!(s.harnesses.iter().all(|h| !h.enabled));

        // Enabling a harness without explicit IPC param does NOT auto-enable local tools.
        let mut s_no_param = PersonalAgentLocalSettings::default();
        s_no_param
            .apply_patch(PersonalAgentLocalSettingsPatch {
                harnesses: Some(vec![HarnessTogglePatch {
                    id: "antigravity".into(),
                    enabled: Some(true),
                    ..Default::default()
                }]),
                ..Default::default()
            })
            .unwrap();
        assert!(!s_no_param.local_tools_enabled);
        assert!(s_no_param.harnesses[0].enabled);

        // First-time harness enable with explicit IPC opt-in turns on local_tools once.
        s.apply_patch(PersonalAgentLocalSettingsPatch {
            enable_local_tools_on_first_harness: Some(true),
            harnesses: Some(vec![HarnessTogglePatch {
                id: "antigravity".into(),
                enabled: Some(true),
                ..Default::default()
            }]),
            ..Default::default()
        })
        .unwrap();
        assert!(s.local_tools_enabled);
        assert!(s.local_tools_explicitly_set);

        // User manually turns off local_tools; harness remains enabled.
        s.apply_patch(PersonalAgentLocalSettingsPatch {
            local_tools_enabled: Some(false),
            ..Default::default()
        })
        .unwrap();
        assert!(!s.local_tools_enabled);
        assert!(s.harnesses[0].enabled);

        // Enabling another harness even with enable_local_tools_on_first_harness=true must NOT override manual choice!
        s.apply_patch(PersonalAgentLocalSettingsPatch {
            enable_local_tools_on_first_harness: Some(true),
            harnesses: Some(vec![HarnessTogglePatch {
                id: "codex".into(),
                enabled: Some(true),
                ..Default::default()
            }]),
            ..Default::default()
        })
        .unwrap();
        assert!(!s.local_tools_enabled);
        assert!(s.harnesses.iter().find(|h| h.id == "codex").unwrap().enabled);
    }

    #[test]
    fn project_dedupe_supports_many_to_many_directories_and_merges_duplicates() {
        let projects = dedupe_and_normalize_projects(vec![
            // Two distinct Antigravity native projects sharing the exact same directory!
            PersonalAgentProject {
                id: "p1".into(),
                name: "Chat A".into(),
                aliases: vec!["chat".into(), "Chat".into()],
                directories: vec!["C:\\Repo\\Chat\\".into(), "c:/repo/chat".into()],
                native_harness: Some("antigravity".into()),
                native_project_id: Some("ag-proj-1".into()),
                preferred_harness: Some("antigravity".into()),
                source: "manual".into(),
            },
            PersonalAgentProject {
                id: "p2".into(),
                name: "Chat B".into(),
                aliases: vec!["alt".into()],
                directories: vec!["C:\\Repo\\Chat".into()],
                native_harness: Some("antigravity".into()),
                native_project_id: Some("ag-proj-2".into()),
                preferred_harness: None,
                source: "discovered".into(),
            },
            // Duplicate of ag-proj-1 with an additional directory (multi-root native project)
            PersonalAgentProject {
                id: "p1-dup".into(),
                name: "Chat A Updated".into(),
                aliases: vec!["main".into()],
                directories: vec!["C:\\Repo\\Agent".into()],
                native_harness: Some("antigravity".into()),
                native_project_id: Some("ag-proj-1".into()),
                preferred_harness: None,
                source: "manual".into(),
            },
            // Two duplicate directory-only projects -> must collapse into one
            PersonalAgentProject {
                id: "d1".into(),
                name: "Tools".into(),
                aliases: vec!["t1".into()],
                directories: vec!["/srv/tools/".into()],
                native_harness: None,
                native_project_id: None,
                preferred_harness: None,
                source: "manual".into(),
            },
            PersonalAgentProject {
                id: "d2".into(),
                name: "Tools".into(),
                aliases: vec!["t2".into()],
                directories: vec!["/srv/tools".into()],
                native_harness: None,
                native_project_id: None,
                preferred_harness: Some("codex".into()),
                source: "manual".into(),
            },
        ]);

        assert_eq!(projects.len(), 3, "{projects:?}");
        assert_eq!(projects[0].native_project_id.as_deref(), Some("ag-proj-1"));
        assert_eq!(projects[0].directories.len(), 2);
        assert_eq!(projects[0].aliases, vec!["chat", "main"]);
        assert_eq!(projects[1].native_project_id.as_deref(), Some("ag-proj-2"));
        assert_eq!(projects[1].directories.len(), 1);
        assert_eq!(projects[2].native_project_id, None);
        assert_eq!(projects[2].aliases, vec!["t1", "t2"]);
        assert_eq!(projects[2].preferred_harness.as_deref(), Some("codex"));
    }

    #[test]
    fn authorized_roots_only_trust_explicit_roots_and_sync_frame_reports_allowed_roots() {
        let base = std::env::temp_dir().join(format!("chat_pa_roots_{}", Uuid::new_v4().simple()));
        let explicit_dir = base.join("explicit");
        let manual_dir = base.join("manual");
        let hook_dir = base.join("hook_only");
        let discovered_dir = base.join("discovered_only");
        for d in [&explicit_dir, &manual_dir, &hook_dir, &discovered_dir] {
            std::fs::create_dir_all(d).unwrap();
        }

        let mut s = PersonalAgentLocalSettings::default();
        s.apply_patch(PersonalAgentLocalSettingsPatch {
            allowed_roots: Some(vec![explicit_dir.to_string_lossy().into_owned()]),
            projects: Some(vec![
                PersonalAgentProject {
                    id: "m1".into(),
                    name: "Manual".into(),
                    aliases: vec![],
                    directories: vec![manual_dir.to_string_lossy().into_owned()],
                    native_harness: Some("codex".into()),
                    native_project_id: Some("np-m1".into()),
                    preferred_harness: None,
                    source: "manual".into(),
                },
                // Hook tries to inject an unconfirmed directory into the same native project ID
                PersonalAgentProject {
                    id: "m1-hook".into(),
                    name: "Manual".into(),
                    aliases: vec![],
                    directories: vec![hook_dir.to_string_lossy().into_owned()],
                    native_harness: Some("codex".into()),
                    native_project_id: Some("np-m1".into()),
                    preferred_harness: None,
                    source: "hook".into(),
                },
                PersonalAgentProject {
                    id: "h1".into(),
                    name: "HookOnly".into(),
                    aliases: vec![],
                    directories: vec![hook_dir.to_string_lossy().into_owned()],
                    native_harness: None,
                    native_project_id: None,
                    preferred_harness: None,
                    source: "hook".into(),
                },
                PersonalAgentProject {
                    id: "d1".into(),
                    name: "Discovered".into(),
                    aliases: vec![],
                    directories: vec![discovered_dir.to_string_lossy().into_owned()],
                    native_harness: Some("antigravity".into()),
                    native_project_id: Some("ag-d1".into()),
                    preferred_harness: None,
                    source: "discovered".into(),
                },
            ]),
            ..Default::default()
        })
        .unwrap();

        let roots = s.authorized_roots();
        let canon_explicit = explicit_dir.canonicalize().unwrap();
        let canon_manual = manual_dir.canonicalize().unwrap();
        let canon_hook = hook_dir.canonicalize().unwrap();
        let canon_discovered = discovered_dir.canonicalize().unwrap();
        assert!(roots.contains(&canon_explicit));
        assert!(roots.contains(&canon_manual));
        assert!(!roots.contains(&canon_hook), "hook dir must not become authorized root");
        assert!(
            !roots.contains(&canon_discovered),
            "unconfirmed discovered dir must not become direct tool root"
        );

        let frame = s.sync_frame("host-1", "user-1");
        assert_eq!(
            frame["allowed_roots"].as_array().unwrap().len(),
            1,
            "sync_frame must report explicit allowed_roots: {frame}"
        );
        assert_eq!(frame["capabilities"]["authorized_root_count"], 2);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn manual_project_preserves_metadata_and_blocks_discovered_or_hook_dir_elevation() {
        let base = std::env::temp_dir().join(format!("chat_pa_merge_{}", Uuid::new_v4().simple()));
        let confirmed_dir = base.join("confirmed");
        let unconfirmed_hook_dir = base.join("unconfirmed-hook");
        let unconfirmed_disc_dir = base.join("unconfirmed-disc");
        for d in [&confirmed_dir, &unconfirmed_hook_dir, &unconfirmed_disc_dir] {
            std::fs::create_dir_all(d).unwrap();
        }

        // Case 1: manual first, then discovered + hook with same native_project_id and new dirs/meta
        let mut s1 = PersonalAgentLocalSettings::default();
        s1.apply_patch(PersonalAgentLocalSettingsPatch {
            projects: Some(vec![
                PersonalAgentProject {
                    id: "m-ag1".into(),
                    name: "My Manual Name".into(),
                    aliases: vec!["my-alias".into()],
                    directories: vec![confirmed_dir.to_string_lossy().into_owned()],
                    native_harness: Some("antigravity".into()),
                    native_project_id: Some("ag-1".into()),
                    preferred_harness: Some("antigravity".into()),
                    source: "manual".into(),
                },
                PersonalAgentProject {
                    id: "d-ag1".into(),
                    name: "Discovered Override".into(),
                    aliases: vec!["disc-alias".into()],
                    directories: vec![unconfirmed_disc_dir.to_string_lossy().into_owned()],
                    native_harness: Some("antigravity".into()),
                    native_project_id: Some("ag-1".into()),
                    preferred_harness: Some("codex".into()),
                    source: "discovered".into(),
                },
                PersonalAgentProject {
                    id: "h-ag1".into(),
                    name: "Hook Override".into(),
                    aliases: vec!["hook-alias".into()],
                    directories: vec![unconfirmed_hook_dir.to_string_lossy().into_owned()],
                    native_harness: Some("antigravity".into()),
                    native_project_id: Some("ag-1".into()),
                    preferred_harness: Some("claude".into()),
                    source: "hook".into(),
                },
            ]),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(s1.projects.len(), 1);
        assert_eq!(s1.projects[0].source, "manual");
        assert_eq!(s1.projects[0].name, "My Manual Name");
        assert_eq!(s1.projects[0].aliases, vec!["my-alias"]);
        assert_eq!(s1.projects[0].preferred_harness.as_deref(), Some("antigravity"));
        assert_eq!(s1.projects[0].directories.len(), 1);
        let roots1 = s1.authorized_roots();
        assert!(roots1.contains(&confirmed_dir.canonicalize().unwrap()));
        assert!(!roots1.contains(&unconfirmed_disc_dir.canonicalize().unwrap()));
        assert!(!roots1.contains(&unconfirmed_hook_dir.canonicalize().unwrap()));

        // Case 2: discovered first, then manual with same native_project_id -> promotes ONLY manual dir
        let mut s2 = PersonalAgentLocalSettings::default();
        s2.apply_patch(PersonalAgentLocalSettingsPatch {
            projects: Some(vec![
                PersonalAgentProject {
                    id: "d-first".into(),
                    name: "Auto Name".into(),
                    aliases: vec!["auto".into()],
                    directories: vec![unconfirmed_disc_dir.to_string_lossy().into_owned()],
                    native_harness: Some("antigravity".into()),
                    native_project_id: Some("ag-1".into()),
                    preferred_harness: Some("codex".into()),
                    source: "discovered".into(),
                },
                PersonalAgentProject {
                    id: "m-second".into(),
                    name: "Hand Confirmed".into(),
                    aliases: vec!["hand".into()],
                    directories: vec![confirmed_dir.to_string_lossy().into_owned()],
                    native_harness: Some("antigravity".into()),
                    native_project_id: Some("ag-1".into()),
                    preferred_harness: Some("antigravity".into()),
                    source: "manual".into(),
                },
            ]),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(s2.projects.len(), 1);
        assert_eq!(s2.projects[0].source, "manual");
        assert_eq!(s2.projects[0].name, "Hand Confirmed");
        assert_eq!(s2.projects[0].aliases, vec!["hand"]);
        assert_eq!(s2.projects[0].preferred_harness.as_deref(), Some("antigravity"));
        assert_eq!(s2.projects[0].directories.len(), 1);
        let roots2 = s2.authorized_roots();
        assert!(roots2.contains(&confirmed_dir.canonicalize().unwrap()));
        assert!(!roots2.contains(&unconfirmed_disc_dir.canonicalize().unwrap()));

        // sync_frame must NEVER leak discovered_projects
        let frame = s1.sync_frame("host-1", "user-1");
        assert!(frame.get("discovered_projects").is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dir_equivalence_unifies_existing_aliases_and_keeps_unavailable_dirs_compatible() {
        let base = std::env::temp_dir().join(format!(
            "chat_pa_long_dir_equivalence_{}",
            Uuid::new_v4().simple()
        ));
        let existing = base.join("long_project_folder_name_83").join("WorkDir");
        let missing = base.join("offline_unavailable_dir");
        std::fs::create_dir_all(&existing).unwrap();

        let long_str = existing.to_string_lossy().into_owned();
        let slash_variant = format!("{}/", long_str.replace('\\', "/"));
        let mut variants = vec![long_str.clone(), slash_variant.clone()];

        #[cfg(windows)]
        {
            use std::ffi::OsString;
            use std::os::windows::ffi::{OsStrExt, OsStringExt};

            #[link(name = "kernel32")]
            extern "system" {
                fn GetShortPathNameW(
                    lpsz_short_path: *const u16,
                    lpsz_long_path: *mut u16,
                    cch_buffer: u32,
                ) -> u32;
            }

            let wide: Vec<u16> = existing
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let needed = unsafe { GetShortPathNameW(wide.as_ptr(), std::ptr::null_mut(), 0) };
            if needed > 0 {
                let mut buf = vec![0u16; needed as usize];
                let len = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), needed) };
                if len > 0 && len < needed {
                    let short_str = OsString::from_wide(&buf[..len as usize])
                        .to_string_lossy()
                        .into_owned();
                    assert_eq!(
                        normalized_dir_key(&short_str),
                        normalized_dir_key(&long_str)
                    );
                    variants.push(short_str);
                }
            }
            variants.push(format!(
                "//?/{}",
                long_str.replace('\\', "/").to_uppercase()
            ));
        }

        let missing_a = format!("{}/", missing.to_string_lossy().replace('\\', "/"));
        let missing_b = missing.to_string_lossy().into_owned();

        let mut all_dirs = variants.clone();
        all_dirs.push(missing_a.clone());
        all_dirs.push(missing_b.clone());
        let deduped = dedupe_directories(&all_dirs);
        assert_eq!(
            deduped.len(),
            2,
            "expected 1 existing + 1 unavailable: {deduped:?}"
        );

        // Manual directory-only project with alias (e.g. Windows 8.3 short path) deduplicates
        // against discovered entry with long path without overwriting manual metadata.
        let projects = dedupe_and_normalize_projects(vec![
            PersonalAgentProject {
                id: "manual-dir".into(),
                name: "Manual Name".into(),
                aliases: vec!["hand".into()],
                directories: vec![variants.last().unwrap().clone()],
                native_harness: None,
                native_project_id: None,
                preferred_harness: Some("codex".into()),
                source: "manual".into(),
            },
            PersonalAgentProject {
                id: "disc-dir".into(),
                name: "Discovered Name".into(),
                aliases: vec!["auto".into()],
                directories: vec![long_str],
                native_harness: None,
                native_project_id: None,
                preferred_harness: Some("claude".into()),
                source: "discovered".into(),
            },
        ]);
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].source, "manual");
        assert_eq!(projects[0].name, "Manual Name");
        assert_eq!(projects[0].aliases, vec!["hand"]);

        // Unavailable directory stays preserved in settings, never enters authorized_roots.
        let mut settings = PersonalAgentLocalSettings::default();
        settings
            .apply_patch(PersonalAgentLocalSettingsPatch {
                allowed_roots: Some(vec![variants.last().unwrap().clone(), missing_b]),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(settings.allowed_roots.len(), 2);
        let roots = settings.authorized_roots();
        assert_eq!(roots, vec![existing.canonicalize().unwrap()]);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unc_and_verbatim_display_and_keys_normalize_consistently() {
        assert_eq!(
            normalize_dir_display(r"\\?\UNC\server\share\repo\").as_deref(),
            Some(r"\\server\share\repo")
        );
        assert_eq!(
            normalize_dir_display("//?/UNC/server/share/repo/").as_deref(),
            Some("//server/share/repo")
        );
        assert_eq!(
            normalize_dir_display(r"\\?\C:\repo\").as_deref(),
            Some(r"C:\repo")
        );
        assert_eq!(
            normalize_dir_display("//?/C:/repo/").as_deref(),
            Some("C:/repo")
        );
        assert_eq!(
            normalize_dir_display(r"\\server\share\repo\").as_deref(),
            Some(r"\\server\share\repo")
        );

        let unc_key = normalized_dir_key(r"\\server\share\Repo");
        assert_eq!(unc_key, "//server/share/repo");
        assert_eq!(
            normalized_dir_key(r"\\?\UNC\Server\Share\Repo\"),
            unc_key
        );
        assert_eq!(
            normalized_dir_key("//?/unc/server/share/repo/"),
            unc_key
        );
        assert_eq!(
            normalized_dir_key("//server//share/Repo/"),
            unc_key
        );
        assert_eq!(
            normalized_dir_key(r"\\?\C:\Repo\"),
            normalized_dir_key("//?/C:/repo")
        );

        // Non-ASCII verbatim inputs must not panic on char boundaries.
        for raw in [r"\\?\a中", "//?/a中", r"\\?\😀a", "//?/éé"] {
            assert_eq!(normalize_dir_display(raw).as_deref(), Some(raw));
            assert!(!normalized_dir_key(raw).is_empty());
        }
    }

    #[test]
    fn resolve_nonexistent_path_within_roots_rejects_empty_roots_and_symlinks() {
        let base = std::env::temp_dir().join(format!(
            "chat_pa_resolve_nonexistent_{}",
            Uuid::new_v4().simple()
        ));
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let canon_root = root.canonicalize().unwrap();

        // Empty roots must always fail.
        assert!(resolve_nonexistent_path_within_roots(&root.join("a.txt"), &[]).is_err());

        // Valid nonexistent nested path inside root succeeds.
        let ok = resolve_nonexistent_path_within_roots(
            &root.join("nested").join("file.txt"),
            std::slice::from_ref(&canon_root),
        )
        .unwrap();
        assert!(ok.starts_with(&canon_root));

        // Escape via `..` fails.
        assert!(resolve_nonexistent_path_within_roots(
            &root.join("nested").join("..").join("..").join("outside").join("x.txt"),
            std::slice::from_ref(&canon_root),
        )
        .is_err());

        // Symlink tests (skip gracefully only if Windows lacks symlink privilege).
        let dangling = root.join("dangling_link");
        let outside_missing = outside.join("target.txt");
        let symlink_created = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&outside_missing, &dangling).is_ok()
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_file(&outside_missing, &dangling).is_ok()
            }
        };
        if symlink_created {
            let err = resolve_nonexistent_path_within_roots(
                &dangling,
                std::slice::from_ref(&canon_root),
            )
            .unwrap_err();
            assert!(
                err.contains("符号链接"),
                "expected dangling symlink rejection, got: {err}"
            );

            // Attempt via `nonexistent/../dangling_link` must also be rejected!
            let err_dotdot = resolve_nonexistent_path_within_roots(
                &root.join("nonexistent").join("..").join("dangling_link"),
                std::slice::from_ref(&canon_root),
            )
            .unwrap_err();
            assert!(
                err_dotdot.contains("符号链接"),
                "expected symlink tail rejection, got: {err_dotdot}"
            );

            // Non-dangling symlink pointing outside root must be rejected!
            let real_outside = outside.join("real.txt");
            std::fs::write(&real_outside, "secret").unwrap();
            let escape_link = root.join("escape_link");
            #[cfg(unix)]
            let _ = std::os::unix::fs::symlink(&real_outside, &escape_link);
            #[cfg(windows)]
            let _ = std::os::windows::fs::symlink_file(&real_outside, &escape_link);
            assert!(resolve_nonexistent_path_within_roots(
                &escape_link,
                std::slice::from_ref(&canon_root),
            )
            .is_err());

            // Non-dangling symlink pointing inside root resolves inside root.
            let real_inside = root.join("real_inside.txt");
            std::fs::write(&real_inside, "ok").unwrap();
            let inside_link = root.join("inside_link");
            #[cfg(unix)]
            let _ = std::os::unix::fs::symlink(&real_inside, &inside_link);
            #[cfg(windows)]
            let _ = std::os::windows::fs::symlink_file(&real_inside, &inside_link);
            let resolved_inside = resolve_nonexistent_path_within_roots(
                &inside_link,
                std::slice::from_ref(&canon_root),
            )
            .unwrap();
            assert_eq!(resolved_inside, real_inside.canonicalize().unwrap());
        }

        // On Windows without symlink privilege, also verify NTFS junctions (unprivileged reparse points).
        #[cfg(windows)]
        {
            let junc_target = outside.join("junc_target_dir");
            std::fs::create_dir_all(&junc_target).unwrap();
            let junc_link = root.join("junc_escape");
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &junc_link.to_string_lossy(),
                    &junc_target.to_string_lossy(),
                ])
                .output();
            if status.is_ok_and(|o| o.status.success()) {
                assert!(
                    resolve_nonexistent_path_within_roots(
                        &junc_link.join("nested.txt"),
                        std::slice::from_ref(&canon_root),
                    )
                    .is_err(),
                    "junction pointing outside root must be rejected"
                );
                // Delete target to turn it into a dangling junction.
                std::fs::remove_dir_all(&junc_target).unwrap();
                assert!(
                    resolve_nonexistent_path_within_roots(
                        &junc_link.join("nested.txt"),
                        std::slice::from_ref(&canon_root),
                    )
                    .is_err(),
                    "dangling junction must be rejected"
                );
                let _ = std::fs::remove_dir(&junc_link);
            }
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
