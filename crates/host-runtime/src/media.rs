//! Private staged media storage, permission hardening, outbound path validation,
//! and multimodal prompt block builders for the host runtime.

use crate::acp_client::{restrict_dir_owner, restrict_file_owner, AttachmentPayload};
use crate::store::{HostStore, StagedAttachment};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

/// Maximum image file size to inline as base64 in ACP/Pi multimodal turns (5 MiB).
/// Larger images fall back to `resource_link` entries.
pub const MAX_INLINE_IMAGE_BYTES: u64 = 5 * 1024 * 1024;

/// Maximum staged file size accepted from remote downloads, local staging, or outbound uploads (50 MiB).
pub const MAX_STAGED_FILE_BYTES: u64 = 50 * 1024 * 1024;

/// Maximum number of file references forwarded to a subagent turn.
pub const MAX_SUBAGENT_FILES: usize = 32;

/// Maximum number of inlined attachments forwarded to a subagent turn.
pub const MAX_SUBAGENT_ATTACHMENTS: usize = 8;

/// Maximum combined raw byte budget across all inlined attachments forwarded to a subagent turn (16 MiB).
pub const MAX_SUBAGENT_TOTAL_ATTACHMENT_BYTES: u64 = 16 * 1024 * 1024;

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
    stage_bytes_preserving(data_dir, file_name, bytes, &HashSet::new())
}

fn build_protected_norm(protected: &HashSet<PathBuf>) -> HashSet<PathBuf> {
    let mut protected_norm: HashSet<PathBuf> = HashSet::with_capacity(protected.len() * 2);
    for p in protected {
        protected_norm.insert(p.clone());
        if let Ok(canon) = std::fs::canonicalize(p) {
            protected_norm.insert(canon);
        }
    }
    protected_norm
}

fn is_path_protected(path: &Path, protected_norm: &HashSet<PathBuf>) -> bool {
    if protected_norm.is_empty() {
        return false;
    }
    if protected_norm.contains(path) {
        return true;
    }
    std::fs::canonicalize(path)
        .map(|c| protected_norm.contains(&c))
        .unwrap_or(false)
}

/// Ensure there is room for at least 1 new file in `staged_media` without exceeding
/// `MAX_STAGED_FILES` (counting hard-protected, soft-protected prefetched, and unprotected files).
/// Evicts expired unprotected files first, then oldest unprotected files, and only evicts
/// soft-protected prefetched files as a last resort when hard-protected + soft-protected fill the
/// cap (preventing priority inversion / deadlock when an earlier seq needs a slot held by a later
/// prefetched seq). Rejects the write if hard-protected files alone fill the cap.
fn ensure_staging_capacity(
    data_dir: &Path,
    ttl: Duration,
    protected: &HashSet<PathBuf>,
    soft_protected: &HashSet<PathBuf>,
) -> Result<(), String> {
    let mut keep_on_ttl = protected.clone();
    keep_on_ttl.extend(soft_protected.iter().cloned());
    cleanup_expired_staged_files_preserving(data_dir, ttl, &keep_on_ttl);
    let dir = data_dir.join("staged_media");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Ok(());
    };
    let protected_norm = build_protected_norm(protected);
    let soft_norm = build_protected_norm(soft_protected);
    let mut protected_count = 0usize;
    let mut soft_files: Vec<(SystemTime, PathBuf)> = Vec::new();
    let mut unprotected: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if is_path_protected(&path, &protected_norm) {
            protected_count += 1;
        } else {
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            if is_path_protected(&path, &soft_norm) {
                soft_files.push((mtime, path));
            } else {
                unprotected.push((mtime, path));
            }
        }
    }
    let total = protected_count + soft_files.len() + unprotected.len();
    if total < MAX_STAGED_FILES {
        return Ok(());
    }
    if protected_count >= MAX_STAGED_FILES {
        return Err(format!(
            "暂存目录已达上限（{} 个待上传附件），请等待同步完成或取消部分待发附件后重试",
            MAX_STAGED_FILES
        ));
    }
    let need_free = total - (MAX_STAGED_FILES - 1);
    unprotected.sort_by_key(|(t, _)| *t);
    soft_files.sort_by_key(|(t, _)| *t);
    let mut freed = 0usize;
    for (_, path) in unprotected.into_iter().chain(soft_files.into_iter()) {
        if freed >= need_free {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            freed += 1;
        }
    }
    if total.saturating_sub(freed) >= MAX_STAGED_FILES {
        return Err(format!(
            "暂存目录已达上限（{} 个文件），请稍后重试",
            MAX_STAGED_FILES
        ));
    }
    Ok(())
}

/// Write bytes into `<data_dir>/staged_media/` with `0600` permissions while preserving
/// any unuploaded staged files listed in `protected` during cleanup.
pub fn stage_bytes_preserving(
    data_dir: &Path,
    file_name: &str,
    bytes: &[u8],
    protected: &HashSet<PathBuf>,
) -> Result<PathBuf, String> {
    stage_bytes_preserving_with_soft(data_dir, file_name, bytes, protected, &HashSet::new())
}

/// Write bytes into `<data_dir>/staged_media/` with `0600` permissions while preserving
/// `protected` (never evicted) and `soft_protected` (prefetched inbox attachments: never evicted
/// by TTL or while unprotected files exist, only evicted as a last resort to prevent deadlock).
pub fn stage_bytes_preserving_with_soft(
    data_dir: &Path,
    file_name: &str,
    bytes: &[u8],
    protected: &HashSet<PathBuf>,
    soft_protected: &HashSet<PathBuf>,
) -> Result<PathBuf, String> {
    if bytes.len() as u64 > MAX_STAGED_FILE_BYTES {
        return Err(format!(
            "附件超过大小上限（{} MB）",
            MAX_STAGED_FILE_BYTES / (1024 * 1024)
        ));
    }
    let dir = staged_media_dir(data_dir);
    ensure_staging_capacity(
        data_dir,
        Duration::from_secs(STAGED_FILE_TTL_SECS),
        protected,
        soft_protected,
    )?;
    let safe = sanitize_file_name(file_name);
    let dest = dir.join(format!("{}_{safe}", Uuid::new_v4().simple()));
    std::fs::write(&dest, bytes).map_err(|e| format!("写入暂存附件失败: {e}"))?;
    restrict_file_owner(&dest);
    let mut keep = protected.clone();
    keep.extend(soft_protected.iter().cloned());
    keep.insert(dest.clone());
    cleanup_expired_staged_files_preserving(
        data_dir,
        Duration::from_secs(STAGED_FILE_TTL_SECS),
        &keep,
    );
    Ok(dest)
}

/// Copy an existing local file into `<data_dir>/staged_media/` with `0600` permissions.
pub fn stage_file_copy(
    data_dir: &Path,
    source: &Path,
    file_name: &str,
) -> Result<(PathBuf, u64), String> {
    stage_file_copy_preserving(data_dir, source, file_name, &HashSet::new())
}

/// Copy an existing local file into `<data_dir>/staged_media/` with `0600` permissions while
/// preserving any unuploaded staged files listed in `protected` during cleanup.
pub fn stage_file_copy_preserving(
    data_dir: &Path,
    source: &Path,
    file_name: &str,
    protected: &HashSet<PathBuf>,
) -> Result<(PathBuf, u64), String> {
    stage_file_copy_preserving_with_soft(data_dir, source, file_name, protected, &HashSet::new())
}

/// Copy an existing local file into `<data_dir>/staged_media/` with `0600` permissions while
/// preserving `protected` and `soft_protected` staged files during cleanup.
pub fn stage_file_copy_preserving_with_soft(
    data_dir: &Path,
    source: &Path,
    file_name: &str,
    protected: &HashSet<PathBuf>,
    soft_protected: &HashSet<PathBuf>,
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
    ensure_staging_capacity(
        data_dir,
        Duration::from_secs(STAGED_FILE_TTL_SECS),
        protected,
        soft_protected,
    )?;
    let safe = sanitize_file_name(file_name);
    let dest = dir.join(format!("{}_{safe}", Uuid::new_v4().simple()));
    std::fs::copy(source, &dest).map_err(|e| format!("复制暂存文件失败: {e}"))?;
    restrict_file_owner(&dest);
    let mut keep = protected.clone();
    keep.extend(soft_protected.iter().cloned());
    keep.insert(dest.clone());
    cleanup_expired_staged_files_preserving(
        data_dir,
        Duration::from_secs(STAGED_FILE_TTL_SECS),
        &keep,
    );
    Ok((dest, meta.len()))
}

/// Remove staged files older than `ttl` and enforce a maximum file count cap.
pub fn cleanup_expired_staged_files(data_dir: &Path, ttl: Duration) -> usize {
    cleanup_expired_staged_files_preserving(data_dir, ttl, &HashSet::new())
}

/// Remove staged files older than `ttl` and enforce a maximum file count cap,
/// while never deleting any file present in `protected` (e.g. unuploaded pending attachments).
pub fn cleanup_expired_staged_files_preserving(
    data_dir: &Path,
    ttl: Duration,
    protected: &HashSet<PathBuf>,
) -> usize {
    let dir = data_dir.join("staged_media");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let protected_norm = build_protected_norm(protected);
    let now = SystemTime::now();
    let mut removed = 0usize;
    let mut protected_count = 0usize;
    let mut survivors: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if is_path_protected(&path, &protected_norm) {
            protected_count += 1;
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
    let allowed_unprotected = MAX_STAGED_FILES.saturating_sub(protected_count);
    if survivors.len() > allowed_unprotected {
        survivors.sort_by_key(|(t, _)| *t);
        let excess = survivors.len() - allowed_unprotected;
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

/// Build an `AttachmentPayload` from a `StagedAttachment` (reading from `local_path`),
/// checking both the per-file cap and the caller's remaining byte budget BEFORE reading the file.
/// Returns the encoded payload alongside the raw byte count read.
pub fn load_attachment_payload_with_budget(
    att: &StagedAttachment,
    max_bytes: u64,
) -> Option<(AttachmentPayload, u64)> {
    let local = att.local_path.as_deref()?;
    let path = Path::new(local);
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let resolved_mime = if att.mime.is_empty() {
        guess_mime_from_path(path)
    } else {
        att.mime.clone()
    };
    let per_file_cap = if resolved_mime.starts_with("image/") {
        MAX_INLINE_IMAGE_BYTES
    } else {
        MAX_STAGED_FILE_BYTES
    };
    let allowed = per_file_cap.min(max_bytes);
    if meta.len() > allowed {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::with_capacity(meta.len().min(allowed) as usize);
    file.take(allowed.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > allowed {
        return None;
    }
    let raw_len = bytes.len() as u64;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Some((
        AttachmentPayload {
            file_name: if att.file_name.is_empty() {
                path.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("attachment")
                    .to_string()
            } else {
                att.file_name.clone()
            },
            mime: resolved_mime,
            data_base64: Some(b64),
        },
        raw_len,
    ))
}

/// Build an `AttachmentPayload` from a `StagedAttachment` (reading from `local_path`).
/// Respects `MAX_INLINE_IMAGE_BYTES` for images and `MAX_STAGED_FILE_BYTES` for other files.
pub fn load_attachment_payload(att: &StagedAttachment) -> Option<AttachmentPayload> {
    load_attachment_payload_with_budget(att, MAX_STAGED_FILE_BYTES).map(|(p, _)| p)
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
        #[cfg(windows)]
        let p = Path::new(r"C:\tmp\dir\report#draft?v=1 100%.pdf");
        #[cfg(not(windows))]
        let p = Path::new("/tmp/dir/report#draft?v=1 100%.pdf");
        let uri = file_uri(p);
        #[cfg(windows)]
        assert!(uri.starts_with("file:///C:/tmp/dir/"), "uri={uri}");
        #[cfg(not(windows))]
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

    #[test]
    fn cleanup_preserves_protected_unuploaded_files_until_released() {
        use crate::store::{PendingReply, ProcessedMessage};

        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::open(dir.path()).unwrap();

        // 1. Outbound pending reply attachment without attachment_id
        let pending_reply_file = stage_bytes(dir.path(), "pending_reply.png", b"reply-bytes").unwrap();
        store
            .insert_pending_reply(&PendingReply {
                id: "pr-keep".into(),
                conversation_id: "conv-1".into(),
                brain_run_id: None,
                source_client_msg_id: "cm-src".into(),
                reply_to_server_msg_id: None,
                server_msg_id: None,
                reply_client_msg_id: "sup-keep".into(),
                content: "".into(),
                subagent_refs: Value::Null,
                attachment_path: Some(pending_reply_file.to_string_lossy().into_owned()),
                attachment_name: Some("pending_reply.png".into()),
                attachment_mime: Some("image/png".into()),
                attachment_id: None,
                status: "ready".into(),
                error_text: None,
                attempts: 0,
                created_at: "2026-01-01T00:00:00Z".into(),
                updated_at: "2026-01-01T00:00:00Z".into(),
            })
            .unwrap();

        // 2. Offline desktop user attachment pinned by client_msg_id
        let offline_user_file = stage_bytes(dir.path(), "offline_user.png", b"user-bytes").unwrap();
        store
            .record_processed_message(&ProcessedMessage {
                dedupe_key: "client:cm-offline".into(),
                conversation_id: "conv-1".into(),
                client_msg_id: Some("cm-offline".into()),
                server_msg_id: None,
                server_seq: None,
                created_at: "2026-01-01T00:00:00Z".into(),
            })
            .unwrap();
        store
            .pin_staged_media(&offline_user_file.to_string_lossy(), "cm-offline")
            .unwrap();

        // 3. Regular unprotected staged file
        let unprotected_file = stage_bytes(dir.path(), "old.txt", b"temp").unwrap();

        // Even with ttl=0, protected files must survive while unprotected file is removed
        let protected = store.list_protected_staged_paths();
        let removed =
            cleanup_expired_staged_files_preserving(dir.path(), Duration::from_secs(0), &protected);
        assert_eq!(removed, 1);
        assert!(pending_reply_file.exists(), "unuploaded pending reply file must be preserved");
        assert!(offline_user_file.exists(), "pinned offline user file must be preserved");
        assert!(!unprotected_file.exists(), "unprotected expired file should be removed");

        // Once pending reply finishes uploading (attachment_id set) and offline user message is confirmed,
        // both files are no longer protected and can be cleaned up
        store
            .set_pending_reply_attachment_id("pr-keep", "srv-att-1")
            .unwrap();
        store
            .bind_processed_server_id("cm-offline", "srv-msg-1", 42)
            .unwrap();
        let protected_after = store.list_protected_staged_paths();
        assert!(protected_after.is_empty());
        let removed_after = cleanup_expired_staged_files_preserving(
            dir.path(),
            Duration::from_secs(0),
            &protected_after,
        );
        assert_eq!(removed_after, 2);
        assert!(!pending_reply_file.exists());
        assert!(!offline_user_file.exists());
    }

    #[test]
    fn staging_enforces_capacity_cap_including_protected_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut protected = HashSet::new();
        let mut staged_paths = Vec::new();
        for i in 0..MAX_STAGED_FILES {
            let p = stage_bytes_preserving(
                dir.path(),
                &format!("keep_{i}.bin"),
                b"data",
                &protected,
            )
            .unwrap();
            protected.insert(p.clone());
            staged_paths.push(p);
        }

        // All MAX_STAGED_FILES slots are occupied by protected files: new writes must fail
        let err = stage_bytes_preserving(dir.path(), "overflow.bin", b"more", &protected)
            .unwrap_err();
        assert!(
            err.contains("上限") || err.contains("200"),
            "unexpected capacity error: {err}"
        );

        let src = dir.path().join("src.bin");
        std::fs::write(&src, b"copy").unwrap();
        let copy_err =
            stage_file_copy_preserving(dir.path(), &src, "overflow_copy.bin", &protected)
                .unwrap_err();
        assert!(
            copy_err.contains("上限") || copy_err.contains("200"),
            "unexpected copy capacity error: {copy_err}"
        );

        // Existing protected files must all remain intact and directory count == MAX_STAGED_FILES
        assert!(staged_paths.iter().all(|p| p.exists()));
        let count = std::fs::read_dir(staged_media_dir(dir.path()))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .count();
        assert_eq!(count, MAX_STAGED_FILES);

        // Once one file is unprotected, staging a new file evicts it and succeeds at cap
        protected.remove(&staged_paths[0]);
        let replacement =
            stage_bytes_preserving(dir.path(), "replacement.bin", b"ok", &protected).unwrap();
        assert!(replacement.exists());
        assert!(!staged_paths[0].exists());
        let count_after = std::fs::read_dir(staged_media_dir(dir.path()))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .count();
        assert_eq!(count_after, MAX_STAGED_FILES);
    }

    #[test]
    fn staging_preserves_soft_protected_over_unprotected_and_evicts_soft_only_as_last_resort() {
        let dir = tempfile::tempdir().unwrap();
        let mut hard = HashSet::new();
        let mut soft = HashSet::new();

        // Fill with 198 hard-protected + 1 soft-protected (older) + 1 unprotected (newer)
        for i in 0..(MAX_STAGED_FILES - 2) {
            let p = stage_bytes_preserving_with_soft(
                dir.path(),
                &format!("hard_{i}.bin"),
                b"h",
                &hard,
                &soft,
            )
            .unwrap();
            hard.insert(p);
        }
        let soft_file = stage_bytes_preserving_with_soft(
            dir.path(),
            "soft_prefetch.bin",
            b"s",
            &hard,
            &soft,
        )
        .unwrap();
        soft.insert(soft_file.clone());
        let unprotected_file = stage_bytes_preserving_with_soft(
            dir.path(),
            "unprotected.bin",
            b"u",
            &hard,
            &soft,
        )
        .unwrap();

        // Staging another file must evict the unprotected file, preserving soft_file even if older
        let next = stage_bytes_preserving_with_soft(
            dir.path(),
            "next.bin",
            b"n",
            &hard,
            &soft,
        )
        .unwrap();
        assert!(next.exists());
        assert!(soft_file.exists(), "soft-protected prefetched file must be preserved while unprotected files exist");
        assert!(!unprotected_file.exists(), "unprotected file must be evicted first");

        // Now mark `next` as hard-protected so 199 hard + 1 soft fill MAX_STAGED_FILES:
        // staging one more file must evict soft_file as a last resort rather than deadlocking
        hard.insert(next);
        let last_resort = stage_bytes_preserving_with_soft(
            dir.path(),
            "urgent_seq10.bin",
            b"10",
            &hard,
            &soft,
        )
        .unwrap();
        assert!(last_resort.exists());
        assert!(!soft_file.exists(), "soft-protected file should be evicted as last resort when 199 hard + 1 soft fill cap");
        assert!(hard.iter().all(|p| p.exists()));
    }
}
