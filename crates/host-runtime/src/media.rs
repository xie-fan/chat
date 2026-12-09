//! Private staged media storage, permission hardening, outbound path validation,
//! and multimodal prompt block builders for the host runtime.

use crate::acp_client::{restrict_dir_owner, restrict_file_owner, AttachmentPayload};
use crate::store::{HostStore, StagedAttachment};
use base64::Engine;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

/// Maximum image file size to inline as base64 in ACP/Pi multimodal turns (5 MiB).
/// Larger images fall back to `resource_link` entries.
pub const MAX_INLINE_IMAGE_BYTES: u64 = 5 * 1024 * 1024;

/// Maximum staged file size accepted from remote downloads, local staging, or outbound uploads (50 MiB).
pub const MAX_STAGED_FILE_BYTES: u64 = 50 * 1024 * 1024;

/// Maximum age for staged files before cleanup (24 hours).
pub const STAGED_FILE_TTL_SECS: u64 = 24 * 60 * 60;

/// Maximum number of staged files kept in the staging directory.
const MAX_STAGED_FILES: usize = 200;

pub fn staged_media_dir(data_dir: &Path) -> PathBuf {
    let dir = data_dir.join("staged_media");
    let _ = std::fs::create_dir_all(&dir);
    restrict_dir_owner(&dir);
    dir
}

/// Maximum UTF-8 byte length for a sanitized attachment filename so
/// `{32-byte-uuid}_{safe}` always stays comfortably under Linux's 255-byte `NAME_MAX`.
const MAX_SANITIZED_FILE_NAME_BYTES: usize = 180;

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
        let ext = &trimmed[dot..]; // includes leading '.'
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
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "txt" | "log" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "json" => "application/json",
        "yaml" | "yml" => "text/yaml",
        "patch" | "diff" => "text/x-diff",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "tar" => "application/x-tar",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "m4a" => "audio/mp4",
        "webm" => "audio/webm",
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    }
    .to_string()
}

pub fn file_uri(p: &Path) -> String {
    if let Ok(u) = url::Url::from_file_path(p) {
        return u.into();
    }
    let mut s = p.to_string_lossy().replace('\\', "/");
    if !s.starts_with('/') {
        s = format!("/{s}");
    }
    let bytes = s.as_bytes();
    let mut out = String::with_capacity("file://".len() + bytes.len());
    out.push_str("file://");
    for (idx, &b) in bytes.iter().enumerate() {
        let is_drive_colon =
            b == b':' && idx == 2 && bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic();
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') || is_drive_colon {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

/// Write bytes into `<data_dir>/staged_media/` with owner-only `0600` permissions.
pub fn stage_bytes(
    data_dir: &Path,
    file_name: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    if bytes.len() as u64 > MAX_STAGED_FILE_BYTES {
        return Err(format!(
            "附件超过大小上限（{} MB）",
            MAX_STAGED_FILE_BYTES / (1024 * 1024)
        ));
    }
    let dir = staged_media_dir(data_dir);
    let safe = sanitize_file_name(file_name);
    let dest = dir.join(format!("{}_{safe}", Uuid::new_v4().simple()));
    std::fs::write(&dest, bytes).map_err(|e| format!("写入暂存附件失败: {e}"))?;
    restrict_file_owner(&dest);
    cleanup_expired_staged_files(data_dir, Duration::from_secs(STAGED_FILE_TTL_SECS));
    Ok(dest)
}

/// Copy an existing local file into `<data_dir>/staged_media/` with `0600` permissions.
pub fn stage_file_copy(
    data_dir: &Path,
    source: &Path,
    file_name: &str,
) -> Result<(PathBuf, u64), String> {
    let meta = std::fs::metadata(source).map_err(|e| format!("无法读取文件: {e}"))?;
    if !meta.is_file() {
        return Err("路径不是普通文件".into());
    }
    if meta.len() > MAX_STAGED_FILE_BYTES {
        return Err(format!(
            "文件超过上传大小上限（{} MB）",
            MAX_STAGED_FILE_BYTES / (1024 * 1024)
        ));
    }
    let dir = staged_media_dir(data_dir);
    let safe = sanitize_file_name(file_name);
    let dest = dir.join(format!("{}_{safe}", Uuid::new_v4().simple()));
    std::fs::copy(source, &dest).map_err(|e| format!("复制暂存文件失败: {e}"))?;
    restrict_file_owner(&dest);
    cleanup_expired_staged_files(data_dir, Duration::from_secs(STAGED_FILE_TTL_SECS));
    Ok((dest, meta.len()))
}

/// Remove staged files older than `ttl` and enforce a maximum file count cap.
pub fn cleanup_expired_staged_files(data_dir: &Path, ttl: Duration) -> usize {
    let dir = data_dir.join("staged_media");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut removed = 0usize;
    let mut survivors: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let expired = now.duration_since(mtime).unwrap_or_default() > ttl;
        if expired {
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        } else {
            survivors.push((mtime, path));
        }
    }
    if survivors.len() > MAX_STAGED_FILES {
        survivors.sort_by_key(|(t, _)| *t);
        let excess = survivors.len() - MAX_STAGED_FILES;
        for (_, path) in survivors.into_iter().take(excess) {
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Verify that `candidate` stays strictly inside `<data_dir>/staged_media/` after canonicalization.
pub fn resolve_staged_file(data_dir: &Path, candidate: &str) -> Result<PathBuf, String> {
    let dir = staged_media_dir(data_dir);
    let canon_dir = std::fs::canonicalize(&dir).map_err(|e| format!("暂存目录不可用: {e}"))?;
    let canon_file =
        std::fs::canonicalize(Path::new(candidate)).map_err(|e| format!("暂存文件不存在: {e}"))?;
    if !canon_file.starts_with(&canon_dir) || !canon_file.is_file() {
        return Err("文件路径不在暂存目录内".into());
    }
    Ok(canon_file)
}

/// Validate that an outbound `post_message` `file_path` is a regular file inside an approved
/// project workspace, scan root, subagent run directory/worktree, or the private staged media dir.
pub fn validate_outbound_file_path(store: &HostStore, raw_path: &str) -> Result<PathBuf, String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err("file_path 不能为空".into());
    }
    let canon_file =
        std::fs::canonicalize(Path::new(trimmed)).map_err(|e| format!("文件不存在或不可读: {e}"))?;
    if !canon_file.is_file() {
        return Err("file_path 必须是普通文件".into());
    }
    let meta = std::fs::metadata(&canon_file).map_err(|e| format!("无法读取文件元数据: {e}"))?;
    if meta.len() > MAX_STAGED_FILE_BYTES {
        return Err(format!(
            "文件超过大小上限（{} MB）",
            MAX_STAGED_FILE_BYTES / (1024 * 1024)
        ));
    }

    let mut approved_roots: Vec<PathBuf> = Vec::new();
    approved_roots.push(staged_media_dir(&store.data_dir));
    if let Ok(projects) = store.list_projects() {
        for p in projects {
            if !p.path.trim().is_empty() {
                approved_roots.push(PathBuf::from(p.path));
            }
        }
    }
    if let Ok(roots) = store.list_scan_roots() {
        for r in roots {
            if !r.path.trim().is_empty() {
                approved_roots.push(PathBuf::from(r.path));
            }
        }
    }
    if let Ok(runs) = store.list_subagent_runs(None, 200) {
        for r in runs {
            if !r.cwd.trim().is_empty() {
                approved_roots.push(PathBuf::from(r.cwd));
            }
            if let Some(wt) = r.worktree_path {
                if !wt.trim().is_empty() {
                    approved_roots.push(PathBuf::from(wt));
                }
            }
        }
    }

    for root in approved_roots {
        if let Ok(canon_root) = std::fs::canonicalize(&root) {
            if canon_file.starts_with(&canon_root) {
                return Ok(canon_file);
            }
        }
    }
    Err("file_path 不在已授权项目工作区或子代理输出目录内".into())
}

/// Build an `AttachmentPayload` from a `StagedAttachment` (reading from `local_path`).
/// Respects `MAX_INLINE_IMAGE_BYTES` for images and `MAX_STAGED_FILE_BYTES` for other files.
pub fn load_attachment_payload(att: &StagedAttachment) -> Option<AttachmentPayload> {
    let local = att.local_path.as_deref()?;
    let path = Path::new(local);
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let cap = if att.mime.starts_with("image/") {
        MAX_INLINE_IMAGE_BYTES
    } else {
        MAX_STAGED_FILE_BYTES
    };
    if meta.len() > cap {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Some(AttachmentPayload {
        file_name: if att.file_name.is_empty() {
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("attachment")
                .to_string()
        } else {
            att.file_name.clone()
        },
        mime: if att.mime.is_empty() {
            guess_mime_from_path(path)
        } else {
            att.mime.clone()
        },
        data_base64: Some(b64),
    })
}

/// Build ACP `session/prompt` content blocks for a warm/cold supervisor turn.
/// Images within `MAX_INLINE_IMAGE_BYTES` are encoded as native `image` blocks when `image_ok` is true;
/// all other staged files (or oversized images, or when `image_ok` is false) become `resource_link` blocks.
pub fn build_staged_prompt_blocks(
    text: &str,
    attachments: &[StagedAttachment],
    image_ok: bool,
) -> Vec<Value> {
    let mut blocks = Vec::new();
    for att in attachments {
        let Some(local) = att.local_path.as_deref() else {
            continue;
        };
        let path = Path::new(local);
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mime = if att.mime.is_empty() {
            guess_mime_from_path(path)
        } else {
            att.mime.clone()
        };
        if image_ok && mime.starts_with("image/") && meta.len() <= MAX_INLINE_IMAGE_BYTES {
            if let Ok(bytes) = std::fs::read(path) {
                let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                blocks.push(json!({
                    "type": "image",
                    "mimeType": mime,
                    "data": b64,
                }));
                continue;
            }
        }
        blocks.push(json!({
            "type": "resource_link",
            "uri": file_uri(path),
            "name": if att.file_name.is_empty() {
                path.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("attachment")
                    .to_string()
            } else {
                att.file_name.clone()
            },
            "mimeType": mime,
        }));
    }
    if !text.is_empty() || blocks.is_empty() {
        blocks.push(json!({
            "type": "text",
            "text": text,
        }));
    }
    blocks
}

/// Build a simple `multipart/form-data` payload for `POST /v1/host-runtime/files` without extra crates.
pub fn build_multipart_upload(
    conversation_id: &str,
    client_upload_id: &str,
    file_name: &str,
    mime: &str,
    file_bytes: &[u8],
) -> (String, Vec<u8>) {
    let boundary = format!("----chat-host-upload-{}", Uuid::new_v4().simple());
    let safe_name = sanitize_file_name(file_name);
    let safe_mime = mime.replace(['\r', '\n'], "");
    let mut body = Vec::with_capacity(file_bytes.len() + 512);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"conversation_id\"\r\n\r\n{conversation_id}\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"client_upload_id\"\r\n\r\n{client_upload_id}\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\nContent-Type: {safe_mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(file_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

/// Deterministic UUID derived from a string key (for idempotent `client_upload_id`).
pub fn deterministic_upload_uuid(seed: &str) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(format!("host-reply-upload:{seed}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes).to_string()
}

/// Format a concise human-readable attachment label for conversation history lines.
pub fn format_attachment_label(file_name: &str, mime: &str, duration_ms: Option<i32>) -> String {
    if let Some(ms) = duration_ms {
        let secs = (ms.max(0) as f64 / 1000.0).round() as i64;
        return format!("[语音: {secs}s]");
    }
    if mime.starts_with("image/") {
        if file_name.trim().is_empty() {
            "[图片]".into()
        } else {
            format!("[图片: {file_name}]")
        }
    } else if mime.starts_with("audio/") {
        if file_name.trim().is_empty() {
            "[音频]".into()
        } else {
            format!("[音频: {file_name}]")
        }
    } else if file_name.trim().is_empty() {
        "[文件]".into()
    } else {
        format!("[文件: {file_name}]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Project;

    #[test]
    fn stage_bytes_enforces_0600_and_cleanup_removes_expired() {
        let dir = tempfile::tempdir().unwrap();
        let path = stage_bytes(dir.path(), "../secret/shot.png", b"png-bytes").unwrap();
        assert!(path.starts_with(dir.path().join("staged_media")));
        assert!(path.file_name().unwrap().to_string_lossy().ends_with("_shot.png"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let dir_mode = std::fs::metadata(dir.path().join("staged_media"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }
        let removed = cleanup_expired_staged_files(dir.path(), Duration::from_secs(0));
        assert_eq!(removed, 1);
        assert!(!path.exists());
    }

    #[test]
    fn build_staged_prompt_blocks_handles_images_oversize_and_non_images() {
        let dir = tempfile::tempdir().unwrap();
        let img = stage_bytes(dir.path(), "ui.png", b"\x89PNG\r\n\x1a\n").unwrap();
        let csv = stage_bytes(dir.path(), "data.csv", b"a,b\n1,2\n").unwrap();
        let atts = vec![
            StagedAttachment {
                attachment_id: Some("a1".into()),
                file_name: "ui.png".into(),
                mime: "image/png".into(),
                size: 8,
                width: Some(100),
                height: Some(80),
                duration_ms: None,
                local_path: Some(img.to_string_lossy().into_owned()),
            },
            StagedAttachment {
                attachment_id: Some("a2".into()),
                file_name: "data.csv".into(),
                mime: "text/csv".into(),
                size: 8,
                width: None,
                height: None,
                duration_ms: None,
                local_path: Some(csv.to_string_lossy().into_owned()),
            },
        ];

        let blocks = build_staged_prompt_blocks("analyze", &atts, true);
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0]["type"], "image");
        assert_eq!(blocks[0]["mimeType"], "image/png");
        assert_eq!(blocks[1]["type"], "resource_link");
        assert_eq!(blocks[1]["name"], "data.csv");
        assert_eq!(blocks[2]["type"], "text");
        assert_eq!(blocks[2]["text"], "analyze");

        // When image_ok is false, images fall back to resource_link
        let blocks_no_img = build_staged_prompt_blocks("analyze", &atts, false);
        assert_eq!(blocks_no_img[0]["type"], "resource_link");
        assert_eq!(blocks_no_img[0]["mimeType"], "image/png");
    }

    #[test]
    fn validate_outbound_file_path_allows_project_and_rejects_outside() {
        let data_dir = tempfile::tempdir().unwrap();
        let proj_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let store = HostStore::open(data_dir.path()).unwrap();
        store
            .upsert_project(&Project {
                id: "p1".into(),
                name: "demo".into(),
                path: proj_dir.path().to_string_lossy().into_owned(),
                ..Default::default()
            })
            .unwrap();

        let ok_file = proj_dir.path().join("fix.patch");
        std::fs::write(&ok_file, b"diff --git").unwrap();
        let bad_file = outside_dir.path().join("etc_passwd");
        std::fs::write(&bad_file, b"secret").unwrap();

        assert!(validate_outbound_file_path(&store, &ok_file.to_string_lossy()).is_ok());
        assert!(validate_outbound_file_path(&store, &bad_file.to_string_lossy()).is_err());
    }

    #[test]
    fn file_uri_percent_encodes_special_characters() {
        let p = Path::new("/tmp/dir/report#draft?v=1 100%.pdf");
        let uri = file_uri(p);
        assert!(uri.starts_with("file:///tmp/dir/"), "uri={uri}");
        assert!(uri.contains("%23"), "must escape #: {uri}");
        assert!(uri.contains("%3F"), "must escape ?: {uri}");
        assert!(uri.contains("%20"), "must escape space: {uri}");
        assert!(uri.contains("%25"), "must escape %: {uri}");
        let parsed = url::Url::parse(&uri).expect("valid file URI");
        assert_eq!(parsed.to_file_path().unwrap(), p);
    }

    #[test]
    fn sanitize_file_name_caps_utf8_bytes_for_long_cjk_names() {
        let long_cjk = format!("{}.pdf", "汉".repeat(75));
        assert!(long_cjk.len() > 220);
        let safe = sanitize_file_name(&long_cjk);
        assert!(
            safe.len() <= MAX_SANITIZED_FILE_NAME_BYTES,
            "safe.len()={} > {}",
            safe.len(),
            MAX_SANITIZED_FILE_NAME_BYTES
        );
        assert!(safe.ends_with(".pdf"), "should preserve extension: {safe}");

        // Staging on disk with 33-byte UUID prefix must stay <= 255 bytes and succeed
        let dir = tempfile::tempdir().unwrap();
        let staged = stage_bytes(dir.path(), &long_cjk, b"%PDF-1.4").unwrap();
        assert!(staged.exists());
        let fname = staged.file_name().unwrap().to_string_lossy();
        assert!(fname.len() <= 255, "staged filename too long: {} bytes", fname.len());
    }
}
