//! Shared restricted attachment staging and terminal-state cleanup for Harness adapters
//! (Antigravity Desktop in T10a and CLI adapters in T10b).
//!
//! Security & integrity guarantees:
//! - Downloads ONLY from the authenticated host-op restricted endpoint using `host_token`
//!   (no redirects, no proxy on loopback).
//! - Verifies exact `X-Attachment-Size` and `X-Attachment-Sha256` before exposing any path.
//! - Stages files strictly inside an authorized, non-sensitive, non-host-data directory
//!   (`<authorized_dir>/.chat-pa-tmp/<operation_id>/`).
//! - Rolls back immediately on any failure and cleans up on terminal operation settlement.

use crate::http_client_for_url;
use crate::personal_agent::{is_within_roots, normalize_server_url, PersonalAgentLocalSettings};
use crate::store::HostStore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub const STAGING_ROOT_DIR_NAME: &str = ".chat-pa-tmp";
const MAX_STAGED_ATTACHMENT_BYTES: u64 = 50 * 1024 * 1024;
const MAX_STAGED_TOTAL_BYTES: u64 = 100 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StagedOpAttachment {
    pub attachment_id: String,
    pub file_name: String,
    pub mime: String,
    pub size: u64,
    pub sha256: String,
    pub local_path: String,
}

#[derive(Debug, Clone)]
pub struct StagedAttachmentsBatch {
    pub staging_dir: PathBuf,
    pub files: Vec<StagedOpAttachment>,
}

/// Resolves a Harness work_dir string into a host-native path (handling `~` and Windows WSL `/mnt/<drive>/...`).
pub fn resolve_harness_work_dir(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    #[cfg(windows)]
    {
        if let Some(rest) = trimmed.strip_prefix("/mnt/") {
            let bytes = rest.as_bytes();
            if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b'/' {
                let drive = (bytes[0] as char).to_ascii_uppercase();
                let tail = rest[2..].replace('/', "\\");
                let candidate = PathBuf::from(format!("{drive}:\\{tail}"));
                if candidate.exists() {
                    return candidate;
                }
            } else if bytes.len() == 1 && bytes[0].is_ascii_alphabetic() {
                let drive = (bytes[0] as char).to_ascii_uppercase();
                let candidate = PathBuf::from(format!("{drive}:\\"));
                if candidate.exists() {
                    return candidate;
                }
            }
        }
    }
    crate::dirs::expand_tilde(trimmed)
}

fn resolve_staging_parent(
    work_dir: Option<&str>,
    settings: &PersonalAgentLocalSettings,
    blocked_dir: &Path,
) -> Result<PathBuf, (String, String)> {
    let auth_roots = settings.authorized_roots();
    if auth_roots.is_empty() {
        return Err((
            "attachment_dir_unauthorized".into(),
            "尚未配置已授权目录，无法将附件安全投递到目标入口可读取路径，任务尚未启动".into(),
        ));
    }
    let blocked_canon = blocked_dir
        .canonicalize()
        .unwrap_or_else(|_| blocked_dir.to_path_buf());

    if let Some(raw_wd) = work_dir.map(str::trim).filter(|s| !s.is_empty()) {
        let candidate = resolve_harness_work_dir(raw_wd);
        let canon = candidate.canonicalize().map_err(|_| {
            (
                "attachment_dir_unauthorized".into(),
                "目标工作目录不存在或无法访问，无法安全投递附件，任务尚未启动".into(),
            )
        })?;
        if !canon.is_dir()
            || crate::dirs::is_sensitive_path(&canon)
            || canon.starts_with(&blocked_canon)
            || !is_within_roots(&canon, &auth_roots)
        {
            return Err((
                "attachment_dir_unauthorized".into(),
                "目标工作目录不在本机已授权目录范围内，无法安全投递附件，任务尚未启动".into(),
            ));
        }
        return Ok(canon);
    }

    for root in auth_roots {
        if root.is_dir()
            && !crate::dirs::is_sensitive_path(&root)
            && !root.starts_with(&blocked_canon)
        {
            return Ok(root);
        }
    }
    Err((
        "attachment_dir_unauthorized".into(),
        "未找到可用的已授权目录用于投递附件，任务尚未启动".into(),
    ))
}

fn sanitize_staged_filename(raw: &str, idx: usize, mime: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '.' || c == '_');
    if !trimmed.is_empty() {
        return format!("{idx:02}_{trimmed}");
    }
    let ext = match mime.split(';').next().unwrap_or("").trim() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        _ => "bin",
    };
    format!("{idx:02}_attachment.{ext}")
}

fn decode_pct_name(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex_str, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn remove_staging_dir_if_safe(staging_dir: &Path) {
    let Some(parent) = staging_dir.parent() else {
        return;
    };
    let parent_is_marker = parent
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n == STAGING_ROOT_DIR_NAME);
    if !parent_is_marker {
        return;
    }
    let _ = fs::remove_dir_all(staging_dir);
    // Remove `.chat-pa-tmp` only if completely empty.
    let _ = fs::remove_dir(parent);
}

#[allow(clippy::too_many_arguments)]
pub async fn stage_operation_attachments(
    store: &HostStore,
    server_url: &str,
    host_token: &str,
    task_id: &str,
    operation_id: &str,
    attachment_ids: &[String],
    work_dir: Option<&str>,
    settings: &PersonalAgentLocalSettings,
    blocked_dir: &Path,
) -> Result<StagedAttachmentsBatch, (String, String)> {
    if attachment_ids.is_empty() {
        return Ok(StagedAttachmentsBatch {
            staging_dir: PathBuf::new(),
            files: Vec::new(),
        });
    }

    let op_uuid = Uuid::parse_str(operation_id.trim()).map_err(|_| {
        (
            "attachment_delivery_failed".into(),
            "无效的 operation_id，无法安全投递附件，任务尚未启动".into(),
        )
    })?;
    let task_uuid = Uuid::parse_str(task_id.trim()).map_err(|_| {
        (
            "attachment_delivery_failed".into(),
            "无效的 task_id，无法安全投递附件，任务尚未启动".into(),
        )
    })?;

    let parent_dir = resolve_staging_parent(work_dir, settings, blocked_dir)?;
    let tmp_root = parent_dir.join(STAGING_ROOT_DIR_NAME);
    let staging_dir = tmp_root.join(op_uuid.simple().to_string());
    fs::create_dir_all(&staging_dir).map_err(|e| {
        (
            "attachment_delivery_failed".into(),
            format!("无法创建受控附件临时目录：{e}，任务尚未启动"),
        )
    })?;
    crate::media::restrict_dir_owner(&tmp_root);
    crate::media::restrict_dir_owner(&staging_dir);

    let staging_dir_str = crate::dirs::clean_path_str(&staging_dir);
    let _ = store.pa_record_staged_dir(operation_id, &staging_dir_str);

    let base = normalize_server_url(server_url);
    let client = http_client_for_url(&base);
    let mut files = Vec::with_capacity(attachment_ids.len());
    let mut total_bytes = 0u64;

    let download_result: Result<(), (String, String)> = async {
        for (idx, raw_att_id) in attachment_ids.iter().enumerate() {
            let att_uuid = Uuid::parse_str(raw_att_id.trim()).map_err(|_| {
                (
                    "attachment_unavailable".into(),
                    "附件 ID 无效，任务尚未启动".into(),
                )
            })?;
            let url = format!(
                "{base}/v1/personal-agent/host-ops/{task_uuid}/{op_uuid}/attachments/{att_uuid}"
            );
            let resp = client
                .get(&url)
                .bearer_auth(host_token)
                .send()
                .await
                .map_err(|e| {
                    (
                        "attachment_delivery_failed".into(),
                        format!("下载原图/附件网络失败：{e}，任务尚未启动"),
                    )
                })?;

            let status = resp.status();
            if status.as_u16() == 401 || status.as_u16() == 403 {
                return Err((
                    "attachment_forbidden".into(),
                    "无权下载目标原图/附件或附件授权已失效，任务尚未启动".into(),
                ));
            }
            if status.as_u16() == 404 || status.as_u16() == 410 {
                return Err((
                    "attachment_unavailable".into(),
                    "目标原图/附件不存在、已撤回或超出操作范围，任务尚未启动".into(),
                ));
            }
            if !status.is_success() {
                return Err((
                    "attachment_delivery_failed".into(),
                    format!("下载原图/附件失败（HTTP {status}），任务尚未启动"),
                ));
            }

            let expected_sha = resp
                .headers()
                .get("x-attachment-sha256")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or_else(|| {
                    (
                        "attachment_integrity_mismatch".into(),
                        "服务端未返回有效的附件 SHA-256 校验头，任务尚未启动".into(),
                    )
                })?;

            let expected_size = resp
                .headers()
                .get("x-attachment-size")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .filter(|&n| n > 0 && n <= MAX_STAGED_ATTACHMENT_BYTES)
                .ok_or_else(|| {
                    (
                        "attachment_integrity_mismatch".into(),
                        "服务端返回的附件大小无效或超过单文件上限，任务尚未启动".into(),
                    )
                })?;

            let mime = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "application/octet-stream".to_string());

            let raw_name = resp
                .headers()
                .get("x-attachment-name")
                .and_then(|v| v.to_str().ok())
                .map(decode_pct_name)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| att_uuid.to_string());

            let bytes = resp.bytes().await.map_err(|e| {
                (
                    "attachment_delivery_failed".into(),
                    format!("读取原图/附件响应体失败：{e}，任务尚未启动"),
                )
            })?;

            let actual_size = bytes.len() as u64;
            if actual_size == 0
                || actual_size != expected_size
                || actual_size > MAX_STAGED_ATTACHMENT_BYTES
            {
                return Err((
                    "attachment_integrity_mismatch".into(),
                    "原图/附件字节长度与服务端校验不一致，任务尚未启动".into(),
                ));
            }
            total_bytes = total_bytes.saturating_add(actual_size);
            if total_bytes > MAX_STAGED_TOTAL_BYTES {
                return Err((
                    "attachment_delivery_failed".into(),
                    "单次操作附件总大小超过 100 MiB 限制，任务尚未启动".into(),
                ));
            }

            let actual_sha = hex::encode(Sha256::digest(&bytes));
            if actual_sha != expected_sha {
                return Err((
                    "attachment_integrity_mismatch".into(),
                    "原图/附件 SHA-256 完整性校验未通过，任务尚未启动".into(),
                ));
            }

            let safe_name = sanitize_staged_filename(&raw_name, idx + 1, &mime);
            let dest = staging_dir.join(&safe_name);
            let mut f = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&dest)
                .map_err(|e| {
                    (
                        "attachment_delivery_failed".into(),
                        format!("写入临时附件文件失败：{e}，任务尚未启动"),
                    )
                })?;
            crate::media::restrict_file_owner(&dest);
            f.write_all(&bytes).map_err(|e| {
                (
                    "attachment_delivery_failed".into(),
                    format!("保存临时附件内容失败：{e}，任务尚未启动"),
                )
            })?;
            let _ = f.sync_all();

            let canon_file = dest.canonicalize().unwrap_or(dest);
            files.push(StagedOpAttachment {
                attachment_id: att_uuid.to_string(),
                file_name: raw_name,
                mime,
                size: actual_size,
                sha256: actual_sha,
                local_path: crate::dirs::clean_path_str(&canon_file),
            });
        }
        Ok(())
    }
    .await;

    if let Err(err) = download_result {
        cleanup_operation_attachments(store, operation_id);
        return Err(err);
    }

    Ok(StagedAttachmentsBatch { staging_dir, files })
}

pub fn cleanup_operation_attachments(store: &HostStore, operation_id: &str) {
    if let Ok(Some(dir_str)) = store.pa_take_staged_dir(operation_id) {
        remove_staging_dir_if_safe(Path::new(&dir_str));
    }
}

pub fn cleanup_terminal_staged_attachments(store: &HostStore) {
    if let Ok(ops) = store.pa_list_terminal_staged_ops() {
        for op_id in ops {
            cleanup_operation_attachments(store, &op_id);
        }
    }
}

pub fn sniff_artifact_mime(path: &Path, bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png";
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return "image/jpeg";
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp";
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return "image/gif";
    }
    if bytes.starts_with(b"%PDF-") {
        return "application/pdf";
    }
    if bytes.starts_with(b"PK\x03\x04") {
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("apk"))
        {
            return "application/vnd.android.package-archive";
        }
        return "application/zip";
    }
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("pdf") => "application/pdf",
        Some("md" | "markdown") => "text/markdown",
        Some("txt" | "log") => "text/plain",
        Some("json") => "application/json",
        Some("csv") => "text/csv",
        Some("html" | "htm") => "text/html",
        Some("zip") => "application/zip",
        Some("gz" | "tgz") => "application/gzip",
        Some("tar") => "application/x-tar",
        Some("apk") => "application/vnd.android.package-archive",
        Some("exe" | "msi") => "application/octet-stream",
        Some("deb") => "application/vnd.debian.binary-package",
        Some("dmg") => "application/x-apple-diskimage",
        _ => "application/octet-stream",
    }
}

pub struct UploadTaskArtifactParams<'a> {
    pub server_url: &'a str,
    pub host_token: &'a str,
    pub task_id: &'a str,
    pub operation_id: Option<&'a str>,
    pub event_id: Option<&'a str>,
    pub client_upload_id: &'a str,
    pub source: &'a str,
    pub deliver_message: bool,
    pub caption: Option<&'a str>,
    pub canonical_file_path: &'a Path,
}

/// Uploads a verified local artifact file directly to the restricted host-op endpoint
/// without copying to temporary files on disk.
pub async fn upload_task_artifact(
    params: UploadTaskArtifactParams<'_>,
) -> Result<serde_json::Value, (String, String)> {
    let task_uuid = Uuid::parse_str(params.task_id.trim())
        .map_err(|_| ("invalid_params".into(), "无效的 task_id".into()))?;
    let meta = fs::metadata(params.canonical_file_path).map_err(|e| {
        (
            "artifact_not_found".into(),
            format!("无法读取目标产物文件：{e}"),
        )
    })?;
    if !meta.is_file() {
        return Err(("artifact_not_file".into(), "目标路径不是普通文件".into()));
    }
    if meta.len() == 0 {
        return Err(("artifact_empty".into(), "目标产物文件为空，无法上传".into()));
    }
    if meta.len() > MAX_STAGED_ATTACHMENT_BYTES {
        return Err((
            "artifact_too_large".into(),
            format!(
                "目标产物文件大小超过单文件上限（{} MiB）",
                MAX_STAGED_ATTACHMENT_BYTES / (1024 * 1024)
            ),
        ));
    }

    let path_owned = params.canonical_file_path.to_path_buf();
    let (bytes, sha256) =
        tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, String), std::io::Error> {
            let data = fs::read(&path_owned)?;
            let sha = hex::encode(Sha256::digest(&data));
            Ok((data, sha))
        })
        .await
        .map_err(|e| {
            (
                "artifact_upload_failed".into(),
                format!("读取产物线程异常：{e}"),
            )
        })?
        .map_err(|e| {
            (
                "artifact_not_found".into(),
                format!("读取产物文件失败：{e}"),
            )
        })?;

    if bytes.is_empty() || bytes.len() as u64 > MAX_STAGED_ATTACHMENT_BYTES {
        return Err((
            "artifact_too_large".into(),
            "目标产物文件为空或超出大小上限".into(),
        ));
    }

    let mime = sniff_artifact_mime(params.canonical_file_path, &bytes);
    let file_name = params
        .canonical_file_path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("artifact")
        .to_string();
    let source_path = crate::dirs::clean_path_str(params.canonical_file_path);

    let file_part = reqwest::multipart::Part::bytes(bytes)
        .file_name(file_name)
        .mime_str(mime)
        .map_err(|e| {
            (
                "artifact_upload_failed".into(),
                format!("构造附件 MIME 失败：{e}"),
            )
        })?;

    let mut form = reqwest::multipart::Form::new()
        .part("file", file_part)
        .text("client_upload_id", params.client_upload_id.to_string())
        .text("source", params.source.to_string())
        .text("source_path", source_path)
        .text("sha256", sha256)
        .text(
            "deliver_message",
            if params.deliver_message {
                "true"
            } else {
                "false"
            }
            .to_string(),
        );

    if let Some(op_id) = params.operation_id.map(str::trim).filter(|s| !s.is_empty()) {
        form = form.text("operation_id", op_id.to_string());
    }
    if let Some(ev_id) = params.event_id.map(str::trim).filter(|s| !s.is_empty()) {
        form = form.text("event_id", ev_id.to_string());
    }
    if let Some(cap) = params.caption.map(str::trim).filter(|s| !s.is_empty()) {
        form = form.text("caption", cap.to_string());
    }

    let base = normalize_server_url(params.server_url);
    let client = http_client_for_url(&base);
    let url = format!("{base}/v1/personal-agent/host-ops/{task_uuid}/artifacts");
    let resp = client
        .post(&url)
        .bearer_auth(params.host_token)
        .multipart(form)
        .send()
        .await
        .map_err(|e| {
            (
                "artifact_upload_failed".into(),
                format!("上传产物到服务端失败：{e}"),
            )
        })?;

    let status = resp.status();
    let body_text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let parsed = serde_json::from_str::<serde_json::Value>(&body_text).ok();
        let code = parsed
            .as_ref()
            .and_then(|v| v.get("code"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(match status.as_u16() {
                413 => "quota_or_size_exceeded",
                403 => "artifact_forbidden",
                404 => "task_not_found",
                409 => "artifact_conflict",
                _ => "artifact_upload_failed",
            });
        let msg = parsed
            .as_ref()
            .and_then(|v| v.get("error").or_else(|| v.get("message")))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("上传产物失败（HTTP {status}）"));
        return Err((code.to_string(), msg));
    }

    serde_json::from_str::<serde_json::Value>(&body_text).map_err(|e| {
        (
            "artifact_upload_failed".into(),
            format!("服务端返回无效 JSON：{e}"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::personal_agent::PersonalAgentLocalSettingsPatch;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_att_server(
        body: Vec<u8>,
        sha_override: Option<String>,
        status: &'static str,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let body = body.clone();
                let sha = sha_override
                    .clone()
                    .unwrap_or_else(|| hex::encode(Sha256::digest(&body)));
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = s.read(&mut buf).await;
                    let hdr = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: image/png\r\nContent-Length: {}\r\nX-Attachment-Sha256: {sha}\r\nX-Attachment-Size: {}\r\nX-Attachment-Name: shot.png\r\nConnection: close\r\n\r\n",
                        body.len(),
                        body.len()
                    );
                    let _ = s.write_all(hdr.as_bytes()).await;
                    let _ = s.write_all(&body).await;
                });
            }
        });
        (base, handle)
    }

    #[tokio::test]
    async fn stages_verifies_cleans_up_and_rejects_corrupt_or_unauthorized() {
        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("host-data");
        let auth_dir = dir.path().join("repo");
        let unauth_dir = dir.path().join("outside");
        fs::create_dir_all(&auth_dir).unwrap();
        fs::create_dir_all(&unauth_dir).unwrap();
        let store = HostStore::open(&data_dir).unwrap();

        let mut settings = PersonalAgentLocalSettings::default();
        settings
            .apply_patch(PersonalAgentLocalSettingsPatch {
                allowed_roots: Some(vec![auth_dir.to_string_lossy().into_owned()]),
                ..Default::default()
            })
            .unwrap();

        let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-body".to_vec();
        let (base_ok, h_ok) = spawn_att_server(png_bytes.clone(), None, "200 OK").await;

        let task_id = Uuid::new_v4().to_string();
        let op_id = Uuid::new_v4().to_string();
        let att_id = Uuid::new_v4().to_string();

        // Unauthorized dir rejected with zero files created.
        let err_dir = stage_operation_attachments(
            &store,
            &base_ok,
            "chost_tok",
            &task_id,
            &op_id,
            std::slice::from_ref(&att_id),
            Some(&unauth_dir.to_string_lossy()),
            &settings,
            &data_dir,
        )
        .await
        .unwrap_err();
        assert_eq!(err_dir.0, "attachment_dir_unauthorized");
        assert!(!unauth_dir.join(STAGING_ROOT_DIR_NAME).exists());

        // Valid download stages file inside authorized dir and matches SHA-256.
        let batch = stage_operation_attachments(
            &store,
            &base_ok,
            "chost_tok",
            &task_id,
            &op_id,
            std::slice::from_ref(&att_id),
            Some(&auth_dir.to_string_lossy()),
            &settings,
            &data_dir,
        )
        .await
        .unwrap();
        assert_eq!(batch.files.len(), 1);
        assert_eq!(fs::read(&batch.files[0].local_path).unwrap(), png_bytes);
        assert!(Path::new(&batch.files[0].local_path)
            .canonicalize()
            .unwrap()
            .starts_with(auth_dir.canonicalize().unwrap()));

        // Terminal cleanup deletes staged files and empty `.chat-pa-tmp`.
        cleanup_operation_attachments(&store, &op_id);
        assert!(!batch.staging_dir.exists());
        assert!(!auth_dir.join(STAGING_ROOT_DIR_NAME).exists());

        // Corrupt checksum fails and cleans up temp dir immediately.
        let (base_bad, h_bad) = spawn_att_server(png_bytes, Some("0".repeat(64)), "200 OK").await;
        let op2 = Uuid::new_v4().to_string();
        let err_sha = stage_operation_attachments(
            &store,
            &base_bad,
            "chost_tok",
            &task_id,
            &op2,
            std::slice::from_ref(&att_id),
            Some(&auth_dir.to_string_lossy()),
            &settings,
            &data_dir,
        )
        .await
        .unwrap_err();
        assert_eq!(err_sha.0, "attachment_integrity_mismatch");
        assert!(!auth_dir.join(STAGING_ROOT_DIR_NAME).exists());

        h_ok.abort();
        h_bad.abort();
    }
}
