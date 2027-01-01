//! Isolated local project candidate discovery for Personal Agent desktop settings.
//!
//! Candidates are strictly scoped per `(server_url, host_id, account_user_id)`,
//! kept separate from confirmed `manual` projects, NEVER included in remote
//! `pa_capabilities_sync` capabilities, and NEVER elevate execution permissions.

use crate::personal_agent::{
    dedupe_directories, is_valid_harness_id, normalize_dir_display, normalized_dir_key,
    normalized_dir_key_with_home, PersonalAgentLocalSettings,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use url::Url;
use uuid::Uuid;

pub const MAX_DISCOVERED_PROJECTS_PER_SCOPE: usize = 100;
pub const MAX_DISCOVERED_DIRS_PER_PROJECT: usize = 16;
pub const MAX_DISCOVERED_PATH_CHARS: usize = 512;
const MAX_NATIVE_PROJECT_ID_CHARS: usize = 256;
const MAX_PROJECT_NAME_CHARS: usize = 120;

const BLOCKED_DIR_COMPONENTS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".kube",
    ".git",
    ".github",
    ".gemini",
    ".codex",
    ".claude",
    ".dsh",
    ".pi",
    ".docker",
    ".chat-pa-tmp",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredProjectInput {
    pub harness: String,
    pub native_project_id: Option<String>,
    pub directories: Vec<String>,
    pub name_hint: Option<String>,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredDiscoveredProject {
    pub candidate_key: String,
    pub id: String,
    pub name: String,
    pub directories: Vec<String>,
    pub harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_project_id: Option<String>,
    pub source: String,
    pub last_seen_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredProjectView {
    pub id: String,
    pub name: String,
    pub directories: Vec<String>,
    pub harness: String,
    pub harnesses: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_project_id: Option<String>,
    pub source: String,
    pub last_seen_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_project_id: Option<String>,
}

pub fn canonical_harness_id(raw: &str) -> Option<&'static str> {
    let low = raw.trim().to_ascii_lowercase();
    if low.is_empty() {
        return None;
    }
    let first = low.split(['-', '_', ' ']).next().unwrap_or("");
    match first {
        "codex" => Some("codex"),
        "claude" => Some("claude"),
        "antigravity" => Some("antigravity"),
        "pi" => Some("pi"),
        "deepseek" | "dsh" => Some("deepseek"),
        _ if low.starts_with("claude") => Some("claude"),
        _ if low.starts_with("antigravity") => Some("antigravity"),
        _ if low.starts_with("deepseek") => Some("deepseek"),
        _ if low.contains("-pi-") => Some("pi"),
        _ => None,
    }
}

fn is_windows_drive_abs(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

fn has_suspicious_colon_prefix(s: &str) -> bool {
    let prefix = s.split(['/', '\\']).next().unwrap_or("");
    if !prefix.contains(':') {
        return false;
    }
    !is_windows_drive_abs(s)
}

fn has_parent_traversal(raw: &str) -> bool {
    raw.split(['/', '\\']).any(|seg| seg == "..")
}

fn expand_tilde_with_home(raw: &str, home_dir: Option<&Path>) -> Option<PathBuf> {
    if raw == "~" {
        return None;
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        if rest.is_empty() || has_parent_traversal(rest) {
            return None;
        }
        let home = home_dir.map(Path::to_path_buf).or_else(::dirs::home_dir)?;
        return Some(home.join(rest));
    }
    Some(crate::pa_attachments::resolve_harness_work_dir(raw))
}

fn is_system_or_restricted_dir(canon: &Path) -> bool {
    if canon.parent().is_none() {
        return true;
    }
    if crate::dirs::is_sensitive_path(canon) {
        return true;
    }
    if canon.components().any(|c| {
        matches!(c, Component::Normal(name) if {
            let low = name.to_string_lossy().to_ascii_lowercase();
            BLOCKED_DIR_COMPONENTS.contains(&low.as_str())
        })
    }) {
        return true;
    }
    let clean = crate::dirs::clean_path_str(canon)
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase();
    if is_windows_drive_abs(&clean) || (clean.len() == 2 && clean.as_bytes()[1] == b':') {
        let tail = clean.get(3..).unwrap_or("");
        if tail.is_empty() || tail == "users" {
            return true;
        }
        for prefix in [
            "windows",
            "program files",
            "program files (x86)",
            "programdata",
            "$recycle.bin",
            "system volume information",
        ] {
            if tail == prefix || tail.starts_with(&format!("{prefix}/")) {
                return true;
            }
        }
        if let Some(rest) = tail.strip_prefix("users/") {
            if let Some((_, after_user)) = rest.split_once('/') {
                if after_user == "appdata"
                    || after_user == "appdata/local"
                    || after_user == "appdata/roaming"
                    || after_user.starts_with("appdata/roaming/")
                {
                    return true;
                }
            }
        }
        return false;
    }

    if matches!(
        clean.as_str(),
        "" | "/" | "/root" | "/var" | "/home" | "/users" | "/tmp" | "/private/tmp"
    ) {
        return true;
    }
    for prefix in [
        "/etc",
        "/proc",
        "/sys",
        "/dev",
        "/boot",
        "/sbin",
        "/bin",
        "/usr",
        "/lib",
        "/lib64",
        "/var/run",
        "/var/log",
        "/var/lib",
        "/private/etc",
        "/private/var/run",
        "/private/var/log",
        "/system",
    ] {
        if clean == prefix || clean.starts_with(&format!("{prefix}/")) {
            return true;
        }
    }
    false
}

/// Validates and canonicalizes a single untrusted local directory path from Hook metadata.
/// Never scans disks, rejects network/UNC/URL/relative/nonexistent/sensitive/system/blocked paths.
pub fn sanitize_discovered_local_dir(
    raw: &str,
    home_dir: Option<&Path>,
    blocked_dirs: &[PathBuf],
) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_DISCOVERED_PATH_CHARS
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    if trimmed.starts_with("\\\\") || trimmed.starts_with("//") {
        return None;
    }

    let candidate_str = if trimmed.contains("://") {
        let url = Url::parse(trimmed).ok()?;
        if !url.scheme().eq_ignore_ascii_case("file") {
            return None;
        }
        if !url.host_str().is_none_or(str::is_empty) {
            return None;
        }
        let fp = url.to_file_path().ok()?;
        let s = fp.to_string_lossy().into_owned();
        if s.starts_with("\\\\") || s.starts_with("//") {
            return None;
        }
        s
    } else {
        if has_suspicious_colon_prefix(trimmed) {
            return None;
        }
        trimmed.to_owned()
    };

    if has_parent_traversal(&candidate_str) {
        return None;
    }

    let resolved = expand_tilde_with_home(&candidate_str, home_dir)?;
    if !resolved.is_absolute() {
        return None;
    }
    #[cfg(windows)]
    {
        let s = resolved.to_string_lossy();
        if !is_windows_drive_abs(&s) {
            return None;
        }
    }

    let canon = resolved.canonicalize().ok()?;
    if !canon.is_dir() {
        return None;
    }
    let canon_raw = canon.to_string_lossy();
    let canon_low = canon_raw.to_ascii_lowercase();
    if canon_low.starts_with(r"\\?\unc\")
        || canon_low.starts_with(r"\\.\")
        || (canon_raw.starts_with(r"\\") && !canon_raw.starts_with(r"\\?\"))
    {
        return None;
    }
    if is_system_or_restricted_dir(&canon) {
        return None;
    }

    if let Some(h) = home_dir.and_then(|p| p.canonicalize().ok()) {
        if canon == h {
            return None;
        }
    }
    if let Some(os_home) = ::dirs::home_dir().and_then(|p| p.canonicalize().ok()) {
        if canon == os_home {
            return None;
        }
    }
    if let Ok(os_temp) = std::env::temp_dir().canonicalize() {
        if canon == os_temp {
            return None;
        }
    }
    for blocked in blocked_dirs {
        if let Ok(blocked_canon) = blocked.canonicalize() {
            if canon.starts_with(&blocked_canon) {
                return None;
            }
        }
    }

    let clean = crate::dirs::clean_path_str(&canon);
    normalize_dir_display(&clean)
}

fn sanitize_name_hint(raw: Option<&str>) -> Option<String> {
    let text = raw?.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("hook") || text.chars().any(char::is_control) {
        return None;
    }
    Some(text.chars().take(MAX_PROJECT_NAME_CHARS).collect())
}

fn sanitize_native_project_id(raw: Option<&str>) -> Option<String> {
    let text = raw?.trim();
    if text.is_empty()
        || text.chars().any(char::is_control)
        || text.chars().count() > MAX_NATIVE_PROJECT_ID_CHARS
    {
        return None;
    }
    Some(text.to_owned())
}

fn dir_basename(path: &str) -> Option<String> {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    trimmed
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .map(|s| s.chars().take(MAX_PROJECT_NAME_CHARS).collect())
}

pub fn build_discovered_candidates(
    input: &DiscoveredProjectInput,
    home_dir: Option<&Path>,
    blocked_dirs: &[PathBuf],
) -> Vec<StoredDiscoveredProject> {
    let Some(harness) = canonical_harness_id(&input.harness) else {
        return Vec::new();
    };
    let valid_dirs: Vec<String> = dedupe_directories(
        &input
            .directories
            .iter()
            .filter_map(|raw| sanitize_discovered_local_dir(raw, home_dir, blocked_dirs))
            .collect::<Vec<_>>(),
    )
    .into_iter()
    .take(MAX_DISCOVERED_DIRS_PER_PROJECT)
    .collect();
    if valid_dirs.is_empty() {
        return Vec::new();
    }

    let source = if input.source.trim() == "discovered" {
        "discovered".to_string()
    } else {
        "hook".to_string()
    };
    let now = Utc::now().to_rfc3339();
    let name_hint = sanitize_name_hint(input.name_hint.as_deref());
    let native_project_id = sanitize_native_project_id(input.native_project_id.as_deref());

    if let Some(npid) = native_project_id {
        let name = name_hint
            .or_else(|| valid_dirs.first().and_then(|d| dir_basename(d)))
            .unwrap_or_else(|| npid.clone());
        return vec![StoredDiscoveredProject {
            candidate_key: format!("native:{harness}:{npid}"),
            id: Uuid::new_v4().to_string(),
            name,
            directories: valid_dirs,
            harness: harness.to_string(),
            native_harness: Some(harness.to_string()),
            native_project_id: Some(npid),
            source,
            last_seen_at: now,
        }];
    }

    let single_hint = if valid_dirs.len() == 1 {
        name_hint
    } else {
        None
    };
    valid_dirs
        .into_iter()
        .map(|dir| {
            let dir_key = normalized_dir_key(&dir);
            let name = single_hint
                .clone()
                .or_else(|| dir_basename(&dir))
                .unwrap_or_else(|| "Project".to_string());
            StoredDiscoveredProject {
                candidate_key: format!("dir:{harness}:{dir_key}"),
                id: Uuid::new_v4().to_string(),
                name,
                directories: vec![dir],
                harness: harness.to_string(),
                native_harness: None,
                native_project_id: None,
                source: source.clone(),
                last_seen_at: now.clone(),
            }
        })
        .collect()
}

pub fn merge_stored_candidate(
    existing: &StoredDiscoveredProject,
    incoming: &StoredDiscoveredProject,
) -> StoredDiscoveredProject {
    let mut dirs = existing.directories.clone();
    dirs.extend(incoming.directories.iter().cloned());
    let directories: Vec<String> = dedupe_directories(&dirs)
        .into_iter()
        .take(MAX_DISCOVERED_DIRS_PER_PROJECT)
        .collect();
    let name = if !incoming.name.trim().is_empty() {
        incoming.name.clone()
    } else {
        existing.name.clone()
    };
    let last_seen_at = if incoming.last_seen_at >= existing.last_seen_at {
        incoming.last_seen_at.clone()
    } else {
        existing.last_seen_at.clone()
    };
    StoredDiscoveredProject {
        candidate_key: existing.candidate_key.clone(),
        id: existing.id.clone(),
        name,
        directories,
        harness: existing.harness.clone(),
        native_harness: existing
            .native_harness
            .clone()
            .or_else(|| incoming.native_harness.clone()),
        native_project_id: existing
            .native_project_id
            .clone()
            .or_else(|| incoming.native_project_id.clone()),
        source: existing.source.clone(),
        last_seen_at,
    }
}

pub struct ReconciledCandidates {
    pub views: Vec<DiscoveredProjectView>,
    pub removed_keys: Vec<String>,
    pub updated_rows: Vec<StoredDiscoveredProject>,
}

/// Computes the desktop-only candidate view from stored candidates:
/// - Filters strictly to harnesses currently enabled in `settings.harnesses`.
/// - Re-validates directories on disk (collecting dead/unsafe rows for optional pruning).
/// - Deduplicates directory-only candidates across enabled harnesses while keeping
///   distinct `(native_harness, native_project_id)` entries separate even on shared dirs.
/// - Matches against confirmed `manual` projects in `settings.projects` without ever
///   auto-promoting or mutating `manual` projects.
pub fn reconcile_discovered_projects(
    stored: Vec<StoredDiscoveredProject>,
    settings: &PersonalAgentLocalSettings,
    home_dir: Option<&Path>,
    blocked_dirs: &[PathBuf],
) -> ReconciledCandidates {
    let enabled_harnesses: HashSet<&str> = settings
        .harnesses
        .iter()
        .filter(|h| h.enabled && is_valid_harness_id(&h.id))
        .map(|h| h.id.as_str())
        .collect();
    if enabled_harnesses.is_empty() {
        return ReconciledCandidates {
            views: Vec::new(),
            removed_keys: Vec::new(),
            updated_rows: Vec::new(),
        };
    }

    let mut manual_by_native: HashMap<(String, String), (&str, HashSet<String>)> = HashMap::new();
    let mut manual_all_dirs: HashSet<String> = HashSet::new();
    for p in settings.projects.iter().filter(|p| p.source == "manual") {
        let dir_keys: HashSet<String> = p
            .directories
            .iter()
            .map(|d| normalized_dir_key_with_home(d, home_dir))
            .collect();
        manual_all_dirs.extend(dir_keys.iter().cloned());
        if let Some(ref npid) = p.native_project_id {
            let nh = p.native_harness.clone().unwrap_or_default();
            let entry = manual_by_native
                .entry((nh, npid.clone()))
                .or_insert_with(|| (p.id.as_str(), HashSet::new()));
            entry.1.extend(dir_keys);
        }
    }

    let mut removed_keys = Vec::new();
    let mut updated_rows = Vec::new();
    let mut native_views: Vec<DiscoveredProjectView> = Vec::new();
    let mut dir_only_map: HashMap<String, DiscoveredProjectView> = HashMap::new();

    for row in stored {
        let Some(harness) = canonical_harness_id(&row.harness) else {
            removed_keys.push(row.candidate_key);
            continue;
        };
        if !enabled_harnesses.contains(harness) {
            continue;
        }
        let valid_dirs: Vec<String> = dedupe_directories(
            &row.directories
                .iter()
                .filter_map(|d| sanitize_discovered_local_dir(d, home_dir, blocked_dirs))
                .collect::<Vec<_>>(),
        )
        .into_iter()
        .take(MAX_DISCOVERED_DIRS_PER_PROJECT)
        .collect();
        if valid_dirs.is_empty() {
            removed_keys.push(row.candidate_key);
            continue;
        }
        if valid_dirs != row.directories {
            let mut next = row.clone();
            next.directories = valid_dirs.clone();
            updated_rows.push(next);
        }

        let source = if row.source == "discovered" {
            "discovered".to_string()
        } else {
            "hook".to_string()
        };

        if let Some(ref npid) = row.native_project_id {
            let nh = row
                .native_harness
                .as_deref()
                .and_then(canonical_harness_id)
                .unwrap_or(harness);
            let manual_match = manual_by_native
                .get(&(nh.to_string(), npid.clone()))
                .or_else(|| manual_by_native.get(&(String::new(), npid.clone())));
            let (matched_project_id, pending_dirs) =
                if let Some((mid, existing_dirs)) = manual_match {
                    let unconfirmed: Vec<String> = valid_dirs
                        .into_iter()
                        .filter(|d| {
                            let dkey = normalized_dir_key_with_home(d, home_dir);
                            !existing_dirs.contains(&dkey)
                        })
                        .collect();
                    (Some((*mid).to_string()), unconfirmed)
                } else {
                    (None, valid_dirs)
                };
            if pending_dirs.is_empty() {
                continue;
            }
            let name = if !row.name.trim().is_empty() {
                row.name
            } else {
                pending_dirs
                    .first()
                    .and_then(|d| dir_basename(d))
                    .unwrap_or_else(|| npid.clone())
            };
            native_views.push(DiscoveredProjectView {
                id: row.id,
                name,
                directories: pending_dirs,
                harness: harness.to_string(),
                harnesses: vec![harness.to_string()],
                native_harness: Some(nh.to_string()),
                native_project_id: Some(npid.clone()),
                source,
                last_seen_at: row.last_seen_at,
                matched_project_id,
            });
        } else {
            for dir in valid_dirs {
                let dkey = normalized_dir_key_with_home(&dir, home_dir);
                if manual_all_dirs.contains(&dkey) {
                    continue;
                }
                let name = if !row.name.trim().is_empty() {
                    row.name.clone()
                } else {
                    dir_basename(&dir).unwrap_or_else(|| "Project".to_string())
                };
                dir_only_map
                    .entry(dkey)
                    .and_modify(|existing| {
                        if !existing.harnesses.iter().any(|h| h == harness) {
                            existing.harnesses.push(harness.to_string());
                        }
                        if row.last_seen_at > existing.last_seen_at {
                            existing.last_seen_at = row.last_seen_at.clone();
                            existing.harness = harness.to_string();
                            existing.name = name.clone();
                        }
                    })
                    .or_insert_with(|| DiscoveredProjectView {
                        id: row.id.clone(),
                        name,
                        directories: vec![dir],
                        harness: harness.to_string(),
                        harnesses: vec![harness.to_string()],
                        native_harness: None,
                        native_project_id: None,
                        source: source.clone(),
                        last_seen_at: row.last_seen_at.clone(),
                        matched_project_id: None,
                    });
            }
        }
    }

    let mut views = native_views;
    views.extend(dir_only_map.into_values());
    for v in &mut views {
        v.harnesses.sort();
    }
    views.sort_by(|a, b| {
        b.last_seen_at
            .cmp(&a.last_seen_at)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });
    views.truncate(MAX_DISCOVERED_PROJECTS_PER_SCOPE);

    ReconciledCandidates {
        views,
        removed_keys,
        updated_rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::personal_agent::{
        HarnessTogglePatch, PersonalAgentLocalSettingsPatch, PersonalAgentProject,
    };

    #[test]
    fn sanitize_rejects_network_sensitive_system_relative_and_blocked_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let fake_home = tmp.path().join("home");
        let blocked = tmp.path().join("chat-data");
        let valid_proj = fake_home.join("projects").join("demo");
        let ssh_dir = fake_home.join(".ssh");
        let git_dir = valid_proj.join(".git");
        let codex_dir = fake_home.join(".codex");
        let file_path = valid_proj.join("README.md");
        for d in [&valid_proj, &ssh_dir, &git_dir, &codex_dir, &blocked] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(&file_path, "hi").unwrap();

        let blocked_list = vec![blocked.clone()];
        assert!(sanitize_discovered_local_dir(
            &valid_proj.to_string_lossy(),
            Some(&fake_home),
            &blocked_list
        )
        .is_some());
        assert!(
            sanitize_discovered_local_dir("~/projects/demo", Some(&fake_home), &blocked_list)
                .is_some()
        );

        let file_uri = Url::from_directory_path(&valid_proj).unwrap().to_string();
        assert!(
            sanitize_discovered_local_dir(&file_uri, Some(&fake_home), &blocked_list).is_some()
        );

        for bad in [
            "",
            "   ",
            "~",
            ".",
            "..",
            "relative/path",
            "~/../outside",
            "\\\\server\\share\\proj",
            "//server/share/proj",
            "https://example.com/repo",
            "ssh://git@example.com/repo",
            "file://fileserver/share/repo",
            "user@host:/srv/repo",
            "C:\\",
            "/",
            &fake_home.to_string_lossy(),
            &ssh_dir.to_string_lossy(),
            &git_dir.to_string_lossy(),
            &codex_dir.to_string_lossy(),
            &blocked.to_string_lossy(),
            &file_path.to_string_lossy(),
            &fake_home.join("does-not-exist").to_string_lossy(),
            "C:\\repo\nbad",
        ] {
            assert!(
                sanitize_discovered_local_dir(bad, Some(&fake_home), &blocked_list).is_none(),
                "must reject path: {bad}"
            );
        }
    }

    #[test]
    fn reconcile_keeps_distinct_native_ids_and_surfaces_unconfirmed_dirs_without_mutating_manual() {
        let tmp = tempfile::tempdir().unwrap();
        let fake_home = tmp.path().join("home");
        let dir_a = fake_home.join("work").join("chat");
        let dir_b = fake_home.join("work").join("chat-extra");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let mut settings = PersonalAgentLocalSettings::default();
        settings
            .apply_patch(PersonalAgentLocalSettingsPatch {
                harnesses: Some(vec![
                    HarnessTogglePatch {
                        id: "antigravity".into(),
                        enabled: Some(true),
                        ..Default::default()
                    },
                    HarnessTogglePatch {
                        id: "codex".into(),
                        enabled: Some(true),
                        ..Default::default()
                    },
                ]),
                projects: Some(vec![PersonalAgentProject {
                    id: "manual-ag-1".into(),
                    name: "My Hand Named Project".into(),
                    aliases: vec!["my-chat".into()],
                    directories: vec![dir_a.to_string_lossy().into_owned()],
                    native_harness: Some("antigravity".into()),
                    native_project_id: Some("ag-1".into()),
                    preferred_harness: Some("antigravity".into()),
                    source: "manual".into(),
                }]),
                ..Default::default()
            })
            .unwrap();

        let mut stored = Vec::new();
        // Same native project ag-1 reports dir_a (already confirmed) + dir_b (NEW unconfirmed dir!)
        stored.extend(build_discovered_candidates(
            &DiscoveredProjectInput {
                harness: "Antigravity".into(),
                native_project_id: Some("ag-1".into()),
                directories: vec![
                    dir_a.to_string_lossy().into_owned(),
                    dir_b.to_string_lossy().into_owned(),
                ],
                name_hint: Some("AutoName".into()),
                source: "hook".into(),
            },
            Some(&fake_home),
            &[],
        ));
        // Distinct native project ag-2 sharing the EXACT same dir_a!
        stored.extend(build_discovered_candidates(
            &DiscoveredProjectInput {
                harness: "Antigravity".into(),
                native_project_id: Some("ag-2".into()),
                directories: vec![dir_a.to_string_lossy().into_owned()],
                name_hint: Some("Second AG Project".into()),
                source: "hook".into(),
            },
            Some(&fake_home),
            &[],
        ));
        // Codex directory-only on dir_a (already authorized by manual-ag-1) and dir_b (not authorized)
        stored.extend(build_discovered_candidates(
            &DiscoveredProjectInput {
                harness: "Codex".into(),
                native_project_id: None,
                directories: vec![
                    dir_a.to_string_lossy().into_owned(),
                    dir_b.to_string_lossy().into_owned(),
                ],
                name_hint: None,
                source: "hook".into(),
            },
            Some(&fake_home),
            &[],
        ));

        let res = reconcile_discovered_projects(stored, &settings, Some(&fake_home), &[]);
        // Expect 3 views:
        // 1) ag-1 with ONLY unconfirmed dir_b and matched_project_id = Some("manual-ag-1")
        // 2) ag-2 with dir_a and matched_project_id = None (distinct native project on same dir!)
        // 3) codex dir-only for dir_b (dir_a is already covered by manual-ag-1)
        assert_eq!(res.views.len(), 3, "{:?}", res.views);
        let ag1 = res
            .views
            .iter()
            .find(|v| v.native_project_id.as_deref() == Some("ag-1"))
            .unwrap();
        assert_eq!(ag1.matched_project_id.as_deref(), Some("manual-ag-1"));
        assert_eq!(ag1.directories.len(), 1);
        assert_eq!(
            normalized_dir_key(&ag1.directories[0]),
            normalized_dir_key(&dir_b.to_string_lossy())
        );

        let ag2 = res
            .views
            .iter()
            .find(|v| v.native_project_id.as_deref() == Some("ag-2"))
            .unwrap();
        assert_eq!(ag2.matched_project_id, None);
        assert_eq!(ag2.directories.len(), 1);

        let codex_b = res
            .views
            .iter()
            .find(|v| v.native_project_id.is_none())
            .unwrap();
        assert_eq!(codex_b.harness, "codex");
        assert_eq!(
            normalized_dir_key(&codex_b.directories[0]),
            normalized_dir_key(&dir_b.to_string_lossy())
        );
    }

    #[test]
    fn store_discovery_enforces_scope_isolation_capacity_restart_prune_and_atomic_guards() {
        use crate::personal_agent::PersonalAgentScope;
        use crate::store::HostStore;

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("host-data");
        let fake_home = tmp.path().join("home");
        let scope_a = PersonalAgentScope::new("http://127.0.0.1:8080", "host-a", "user-a").unwrap();
        let scope_b = PersonalAgentScope::new("http://127.0.0.1:8080", "host-a", "user-b").unwrap();

        let proj_keep = fake_home.join("work").join("keep");
        let proj_delete = fake_home.join("work").join("will-delete");
        std::fs::create_dir_all(&proj_keep).unwrap();
        std::fs::create_dir_all(&proj_delete).unwrap();

        {
            let store = HostStore::open(&data_dir).unwrap();
            let enable_codex = PersonalAgentLocalSettingsPatch {
                harnesses: Some(vec![HarnessTogglePatch {
                    id: "codex".into(),
                    enabled: Some(true),
                    ..Default::default()
                }]),
                ..Default::default()
            };
            store
                .update_personal_agent_settings(&scope_a, enable_codex.clone())
                .unwrap();

            // 1. Guard closure false -> refuses write atomically
            let cands = build_discovered_candidates(
                &DiscoveredProjectInput {
                    harness: "codex".into(),
                    native_project_id: None,
                    directories: vec![proj_keep.to_string_lossy().into_owned()],
                    name_hint: None,
                    source: "hook".into(),
                },
                Some(&fake_home),
                &[],
            );
            assert!(!store
                .upsert_discovered_projects_if(&scope_a, "codex", &cands, || false)
                .unwrap());
            assert!(store.list_discovered_projects(&scope_a).unwrap().is_empty());

            // 2. Disabled harness in scope_b -> refuses write inside transaction
            assert!(!store
                .upsert_discovered_projects_if(&scope_b, "codex", &cands, || true)
                .unwrap());
            assert!(store.list_discovered_projects(&scope_b).unwrap().is_empty());

            // 3. Capacity cap (100): insert 105 distinct candidates -> capped at 100
            let mut bulk = Vec::new();
            for i in 0..105 {
                let d = fake_home.join("bulk").join(format!("p-{i:03}"));
                std::fs::create_dir_all(&d).unwrap();
                let mut item = build_discovered_candidates(
                    &DiscoveredProjectInput {
                        harness: "codex".into(),
                        native_project_id: None,
                        directories: vec![d.to_string_lossy().into_owned()],
                        name_hint: None,
                        source: "hook".into(),
                    },
                    Some(&fake_home),
                    &[],
                )
                .pop()
                .unwrap();
                item.last_seen_at = format!("2027-01-01T00:00:{:02}.{:03}Z", i / 2, (i % 2) * 500);
                bulk.push(item);
            }
            assert!(store
                .upsert_discovered_projects_if(&scope_a, "codex", &bulk, || true)
                .unwrap());
            assert_eq!(
                store.list_discovered_projects(&scope_a).unwrap().len(),
                MAX_DISCOVERED_PROJECTS_PER_SCOPE
            );

            // Clear bulk and store keep + will-delete for restart & prune check
            store.clear_discovered_projects(&scope_a).unwrap();
            let two = build_discovered_candidates(
                &DiscoveredProjectInput {
                    harness: "codex".into(),
                    native_project_id: None,
                    directories: vec![
                        proj_keep.to_string_lossy().into_owned(),
                        proj_delete.to_string_lossy().into_owned(),
                    ],
                    name_hint: None,
                    source: "hook".into(),
                },
                Some(&fake_home),
                &[],
            );
            assert!(store
                .upsert_discovered_projects_if(&scope_a, "codex", &two, || true)
                .unwrap());
            assert!(store.list_discovered_projects(&scope_b).unwrap().is_empty());
        }

        // 4. Simulate process restart (reopen SQLite) + delete one dir + reconcile & prune
        std::fs::remove_dir_all(&proj_delete).unwrap();
        let store2 = HostStore::open(&data_dir).unwrap();
        let settings_a = store2.personal_agent_settings(&scope_a).unwrap();
        let stored = store2.list_discovered_projects(&scope_a).unwrap();
        assert_eq!(stored.len(), 2);
        let rec = reconcile_discovered_projects(stored, &settings_a, Some(&fake_home), &[]);
        assert_eq!(rec.views.len(), 1);
        assert_eq!(rec.removed_keys.len(), 1);
        store2
            .prune_discovered_projects(&scope_a, &rec.removed_keys, &rec.updated_rows)
            .unwrap();
        assert_eq!(store2.list_discovered_projects(&scope_a).unwrap().len(), 1);
    }

    #[cfg(windows)]
    fn windows_short_path(path: &Path) -> Option<String> {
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

        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let needed = unsafe { GetShortPathNameW(wide.as_ptr(), std::ptr::null_mut(), 0) };
        if needed == 0 {
            return None;
        }
        let mut buf = vec![0u16; needed as usize];
        let len = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), needed) };
        if len == 0 || len >= needed {
            return None;
        }
        Some(
            OsString::from_wide(&buf[..len as usize])
                .to_string_lossy()
                .into_owned(),
        )
    }

    #[test]
    fn reconcile_matches_equivalent_manual_paths_and_preserves_unavailable_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let fake_home = tmp.path().join("long_runneradmin_home_for_83");
        let dir_a = fake_home.join("work_directory_long").join("chat");
        let dir_b = fake_home.join("work_directory_long").join("chat-extra");
        let missing_dir = fake_home
            .join("work_directory_long")
            .join("offline-missing");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        #[cfg(windows)]
        let manual_dir_a = windows_short_path(&dir_a)
            .unwrap_or_else(|| dir_a.to_string_lossy().replace('\\', "/").to_uppercase());
        #[cfg(not(windows))]
        let manual_dir_a = format!("{}/", dir_a.to_string_lossy());

        let mut settings = PersonalAgentLocalSettings::default();
        settings
            .apply_patch(PersonalAgentLocalSettingsPatch {
                harnesses: Some(vec![
                    HarnessTogglePatch {
                        id: "antigravity".into(),
                        enabled: Some(true),
                        ..Default::default()
                    },
                    HarnessTogglePatch {
                        id: "codex".into(),
                        enabled: Some(true),
                        ..Default::default()
                    },
                ]),
                projects: Some(vec![PersonalAgentProject {
                    id: "manual-ag-1".into(),
                    name: "Manual Short Path".into(),
                    aliases: vec![],
                    directories: vec![
                        manual_dir_a.clone(),
                        missing_dir.to_string_lossy().into_owned(),
                    ],
                    native_harness: Some("antigravity".into()),
                    native_project_id: Some("ag-1".into()),
                    preferred_harness: Some("antigravity".into()),
                    source: "manual".into(),
                }]),
                ..Default::default()
            })
            .unwrap();

        let mut stored = Vec::new();
        stored.extend(build_discovered_candidates(
            &DiscoveredProjectInput {
                harness: "antigravity".into(),
                native_project_id: Some("ag-1".into()),
                directories: vec![
                    dir_a.to_string_lossy().into_owned(),
                    dir_b.to_string_lossy().into_owned(),
                ],
                name_hint: Some("AutoName".into()),
                source: "hook".into(),
            },
            Some(&fake_home),
            &[],
        ));
        stored.extend(build_discovered_candidates(
            &DiscoveredProjectInput {
                harness: "antigravity".into(),
                native_project_id: Some("ag-2".into()),
                directories: vec![dir_a.to_string_lossy().into_owned()],
                name_hint: Some("Second AG".into()),
                source: "hook".into(),
            },
            Some(&fake_home),
            &[],
        ));
        stored.extend(build_discovered_candidates(
            &DiscoveredProjectInput {
                harness: "codex".into(),
                native_project_id: None,
                directories: vec![
                    dir_a.to_string_lossy().into_owned(),
                    dir_b.to_string_lossy().into_owned(),
                ],
                name_hint: None,
                source: "hook".into(),
            },
            Some(&fake_home),
            &[],
        ));

        let res = reconcile_discovered_projects(stored, &settings, Some(&fake_home), &[]);
        assert_eq!(res.views.len(), 3, "{:?}", res.views);
        let ag1 = res
            .views
            .iter()
            .find(|v| v.native_project_id.as_deref() == Some("ag-1"))
            .unwrap();
        assert_eq!(ag1.matched_project_id.as_deref(), Some("manual-ag-1"));
        assert_eq!(ag1.directories.len(), 1);
        assert_eq!(
            normalized_dir_key(&ag1.directories[0]),
            normalized_dir_key(&dir_b.to_string_lossy())
        );

        let codex_b = res
            .views
            .iter()
            .find(|v| v.native_project_id.is_none())
            .unwrap();
        assert_eq!(codex_b.directories.len(), 1);
        assert_eq!(
            normalized_dir_key(&codex_b.directories[0]),
            normalized_dir_key(&dir_b.to_string_lossy())
        );
        // Unavailable manual directory stays intact in manual project settings.
        assert_eq!(settings.projects[0].directories.len(), 2);
    }
}
