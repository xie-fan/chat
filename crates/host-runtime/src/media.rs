//! Private staged media storage, permission hardening, and outbound attachment validation
//! for the built-in host agent runtime.

use crate::store::StagedAttachment;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

/// Maximum staged file size accepted for local staging or outbound uploads (50 MiB).
pub const MAX_STAGED_FILE_BYTES: u64 = 50 * 1024 * 1024;

/// Maximum age for staged files before cleanup (24 hours).
pub const STAGED_FILE_TTL_SECS: u64 = 24 * 60 * 60;

/// Maximum number of staged files kept in the staging directory.
const MAX_STAGED_FILES: usize = 200;

/// Maximum UTF-8 byte length for a sanitized attachment filename so
/// `{32-byte-uuid}_{safe}` stays safely under Linux's 255-byte `NAME_MAX`.
const MAX_SANITIZED_FILE_NAME_BYTES: usize = 180;

pub fn restrict_dir_owner(_path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(_path, std::fs::Permissions::from_mode(0o700));
    }
}

pub fn restrict_file_owner(_path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(_path, std::fs::Permissions::from_mode(0o600));
    }
}

pub fn staged_media_dir(data_dir: &Path) -> PathBuf {
    let dir = data_dir.join("staged_media");
    let _ = std::fs::create_dir_all(&dir);
    restrict_dir_owner(&dir);
    dir
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub fn sanitize_file_name(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment");
    let replaced = base.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|', '\0'], "_");
    let trimmed = replaced.trim_matches('.');
    if trimmed.is_empty() {
        return "attachment".to_string();
    }
    let capped = if trimmed.len() <= MAX_SANITIZED_FILE_NAME_BYTES {
        trimmed.to_string()
    } else if let Some(dot) = trimmed.rfind('.') {
        let stem = &trimmed[..dot];
        let ext = &trimmed[dot..];
        if !stem.is_empty() && ext.len() > 1 && ext.len() <= 33 {
            let max_stem = MAX_SANITIZED_FILE_NAME_BYTES.saturating_sub(ext.len());
            let truncated_stem = truncate_utf8_bytes(stem, max_stem).trim_end_matches('.');
            if truncated_stem.is_empty() {
                truncate_utf8_bytes(trimmed, MAX_SANITIZED_FILE_NAME_BYTES).to_string()
            } else {
                format!("{truncated_stem}{ext}")
            }
        } else {
            truncate_utf8_bytes(trimmed, MAX_SANITIZED_FILE_NAME_BYTES).to_string()
        }
    } else {
        truncate_utf8_bytes(trimmed, MAX_SANITIZED_FILE_NAME_BYTES).to_string()
    };
    let final_trimmed = capped.trim_matches('.');
    if final_trimmed.is_empty() {
        "attachment".to_string()
    } else {
        final_trimmed.to_string()
    }
}

pub fn guess_mime_from_path(path: &Path) -> String {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "txt" | "log" => "text/plain; charset=utf-8",
        "md" | "markdown" => "text/markdown; charset=utf-8",
        "json" => "application/json",
        "csv" => "text/csv",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "opus" => "audio/ogg",
        "mp4" => "video/mp4",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
    .to_string()
}

pub fn stage_bytes(
    data_dir: &Path,
    file_name: &str,
    mime: Option<&str>,
    bytes: &[u8],
) -> Result<StagedAttachment, String> {
    if bytes.is_empty() {
        return Err("附件内容为空".into());
    }
    if bytes.len() as u64 > MAX_STAGED_FILE_BYTES {
        return Err(format!(
            "附件超过大小上限（最大 {} MiB）",
            MAX_STAGED_FILE_BYTES / (1024 * 1024)
        ));
    }
    let dir = staged_media_dir(data_dir);
    let safe_name = sanitize_file_name(file_name);
    let dest = dir.join(format!("{}_{}", Uuid::new_v4().simple(), safe_name));
    std::fs::write(&dest, bytes).map_err(|e| format!("写入暂存附件失败：{e}"))?;
    restrict_file_owner(&dest);
    let resolved_mime = mime
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| guess_mime_from_path(&dest));
    cleanup_staged_media_dir(data_dir);
    Ok(StagedAttachment {
        id: None,
        file_name: safe_name,
        mime: resolved_mime,
        size: bytes.len() as u64,
        local_path: dest.to_string_lossy().into_owned(),
    })
}

pub fn read_staged_file(data_dir: &Path, local_path: &str) -> Result<Vec<u8>, String> {
    let dir = staged_media_dir(data_dir)
        .canonicalize()
        .map_err(|e| format!("无法访问暂存目录：{e}"))?;
    let target = Path::new(local_path)
        .canonicalize()
        .map_err(|e| format!("暂存附件不存在：{e}"))?;
    if !target.starts_with(&dir) {
        return Err("拒绝读取暂存目录之外的文件".into());
    }
    let meta = std::fs::metadata(&target).map_err(|e| format!("读取附件元信息失败：{e}"))?;
    if !meta.is_file() || meta.len() > MAX_STAGED_FILE_BYTES {
        return Err("附件类型或大小不合法".into());
    }
    std::fs::read(&target).map_err(|e| format!("读取暂存附件失败：{e}"))
}

pub fn validate_outbound_file_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("文件路径不能为空".into());
    }
    let expanded = crate::dirs::expand_tilde(trimmed);
    if crate::dirs::is_sensitive_path(&expanded)
        || crate::tools::is_blocked_credential_filename(&expanded)
    {
        return Err("拒绝上传敏感路径文件".into());
    }
    let canon = expanded
        .canonicalize()
        .map_err(|e| format!("文件不存在或无法访问：{e}"))?;
    if crate::dirs::is_sensitive_path(&canon)
        || crate::tools::is_blocked_credential_filename(&canon)
    {
        return Err("拒绝上传敏感路径文件".into());
    }
    let meta = std::fs::metadata(&canon).map_err(|e| format!("读取文件信息失败：{e}"))?;
    if !meta.is_file() {
        return Err("目标路径不是普通文件".into());
    }
    if meta.len() > MAX_STAGED_FILE_BYTES {
        return Err(format!(
            "文件超过大小上限（最大 {} MiB）",
            MAX_STAGED_FILE_BYTES / (1024 * 1024)
        ));
    }
    Ok(canon)
}

pub fn cleanup_staged_media_dir(data_dir: &Path) {
    let dir = data_dir.join("staged_media");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return;
    };
    let now = SystemTime::now();
    let ttl = Duration::from_secs(STAGED_FILE_TTL_SECS);
    let mut entries: Vec<(PathBuf, SystemTime)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if now.duration_since(mtime).unwrap_or_default() > ttl {
            let _ = std::fs::remove_file(&path);
        } else {
            entries.push((path, mtime));
        }
    }
    if entries.len() > MAX_STAGED_FILES {
        entries.sort_by_key(|(_, mtime)| *mtime);
        let overflow = entries.len() - MAX_STAGED_FILES;
        for (path, _) in entries.into_iter().take(overflow) {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn validate_outbound_file_path_blocks_credential_filenames_and_sensitive_dirs() {
        let dir = tempdir().unwrap();
        for fname in [
            "host-auth.json",
            "local-mcp.json",
            "antigravity-sidecar-bridge.json",
            "install-id",
            "host-runtime.db",
            "host-runtime.lock",
        ] {
            let f = dir.path().join(fname);
            std::fs::write(&f, "secret").unwrap();
            let err = validate_outbound_file_path(&f.to_string_lossy()).unwrap_err();
            assert!(
                err.contains("敏感"),
                "expected credential filename {fname} to be rejected, got: {err}"
            );
        }

        let ssh_dir = dir.path().join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        let key_file = ssh_dir.join("id_rsa");
        std::fs::write(&key_file, "private").unwrap();
        assert!(validate_outbound_file_path(&key_file.to_string_lossy()).is_err());

        let normal = dir.path().join("report.txt");
        std::fs::write(&normal, "ok").unwrap();
        assert_eq!(
            validate_outbound_file_path(&normal.to_string_lossy()).unwrap(),
            normal.canonicalize().unwrap()
        );
    }
}
