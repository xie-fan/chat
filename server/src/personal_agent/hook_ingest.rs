//! 受控 Harness Hook 原生会话关联与路由核心：
//! - 将已配对且具备 owner/operator 授权的宿主机 Hook 事件关联到 `agent_tasks` / `agent_events` 并入队 `device_event`；
//!   无可信原生 ID 时仅向主私聊发送来源提示（不建任务、不触发主模型）。
//! - 严格隔离 Antigravity 桌面 App (`antigravity`) 与 CLI (`antigravity-cli`)，外部 Hook 绝不自动提权或扩权。
//! - 入口开关、授权目录与项目冲突校验在首条与后续已有任务上完全一致；已有真实在途操作在停用/撤权后仅收尾释放。
//! - 所有个人 Agent 路径在事务内严格校验 `attachment_id` 归属当前 `(owner_id, token_id)` 且未被他处绑定，
//!   转入 `attachments` 时保留原 UUID 以支持同一事件/同一回合幂等重试及多产物合并，无效附件一律报错回滚。

use super::artifacts;
use super::detail;
use super::devices;
use super::dispatcher;
use super::input;
use super::notifications::{
    evaluate_device_notification_policy, DeviceNotifyDecision, DeviceNotifyPolicyInput,
};
use super::task_events::{
    compute_native_dedup_key, ingest_host_task_event_in_tx, merge_duplicate_event_enrichment_in_tx,
    HostTaskEventIn,
};
use super::tasks::{
    harness_enabled_in_snapshot, is_terminal_status, load_owner_snapshot_in_tx,
    normalize_host_path_key, path_within_any_root, sha256_hex_json, EventRow, SnapshotRow,
};
use crate::api;
use crate::domain::{self, PostError, PostMessage, WriteError};
use crate::error::{AppError, AppResult};
use crate::state::SharedState;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

const EVENT_ROW_SELECT: &str =
    "SELECT id, owner_id, task_id, operation_id, host_id, external_event_id,
            kind, native_session_id, native_turn_id, summary, content,
            artifacts_json, payload_json, content_hash, input_id,
            reply_message_id, occurred_at, created_at
       FROM agent_events";
const MAX_NATIVE_TURN_ID_CHARS: usize = 128;

fn validate_hook_native_meta(native: &HookNativeMeta) -> AppResult<()> {
    if native
        .turn_id
        .as_deref()
        .is_some_and(|t| t.chars().count() > MAX_NATIVE_TURN_ID_CHARS)
    {
        return Err(AppError::bad_request(format!(
            "native.turn_id 不能超过 {MAX_NATIVE_TURN_ID_CHARS} 字符"
        )));
    }
    Ok(())
}

fn empty_snapshot_row() -> SnapshotRow {
    SnapshotRow {
        local_tools_enabled: false,
        approval_mode: String::new(),
        default_harness: String::new(),
        harnesses_json: json!([]),
        projects_json: json!([]),
        capabilities_json: json!({}),
    }
}

fn settled_after_revoke_decision() -> DeviceNotifyDecision {
    DeviceNotifyDecision {
        silent: true,
        reason: "settled_after_revoke",
        defer_reminder_on_away: false,
    }
}

fn is_settled_after_revoke_event(ev: &EventRow) -> bool {
    ev.payload_json
        .get("settled_after_revoke")
        .and_then(Value::as_bool)
        == Some(true)
}

#[derive(Debug, Clone, Default)]
pub struct HookNativeMeta {
    pub root_conversation_id: Option<String>,
    pub conversation_id: Option<String>,
    pub project_id: Option<String>,
    pub workspace_paths: Vec<String>,
    pub cwd: Option<String>,
    pub turn_id: Option<String>,
    pub event_id: Option<String>,
    pub approval_id: Option<String>,
    pub full_text: Option<String>,
    pub text_status: Option<String>,
    pub source_runtime: Option<String>,
    pub failed: Option<bool>,
    pub managed_task_id: Option<Uuid>,
    pub managed_op_id: Option<Uuid>,
    pub presented_on_native: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct HarnessNotifyIn {
    pub owner_id: Uuid,
    pub host_id: Uuid,
    pub token_id: Uuid,
    pub machine_name: String,
    pub send_policy: String,
    pub is_present_on_machine: bool,
    pub kind: String, // done | question | approval
    pub force: bool,
    pub harness_name: String,
    pub project_label: String,
    pub title: String,
    pub content: String,
    pub attachment_id: Option<Uuid>,
    pub native: Option<HookNativeMeta>,
}

#[derive(Debug, Clone)]
pub enum HarnessNotifyRouteOutcome {
    /// 未启用个人 Agent、宿主未授权、入口关闭、目录越界、项目冲突或 antigravity-cli：交由旧机器频道按既有策略处理。
    FallbackLegacy,
    /// 已归并到受控个人 Agent 任务（不写入旧 harness_messages，不重复推送旧频道）。
    ControlledTask {
        task_id: Uuid,
        event_id: Uuid,
        operation_id: Option<Uuid>,
        duplicate: bool,
        created_task: bool,
        notify_decision: DeviceNotifyDecision,
    },
    /// 无可信原生会话 ID 的授权通知：仅向个人 Agent 私聊写入来源提示（不建任务、不触发主模型、不写旧频道）。
    SourceOnlyNotice {
        message_id: Uuid,
        duplicate: bool,
        notify_decision: DeviceNotifyDecision,
    },
}

struct ActivePaCtx {
    owner_id: Uuid,
    agent_user_id: Uuid,
    dm_id: Uuid,
    host_id: Uuid,
    token_id: Uuid,
    host_name: String,
    snapshot: SnapshotRow,
    pa_enabled: bool,
    owner_disabled: bool,
    agent_disabled: bool,
}

struct ExistingTaskRow {
    id: Uuid,
    project_id: Option<String>,
    native_project_id: Option<String>,
    work_dir: String,
}

struct PreparedHookEvent {
    executor: &'static str,
    valid_root_id: Option<String>,
    is_child_session: bool,
    event_kind: &'static str,
    summary: String,
    full_content: String,
    external_event_id: String,
    native_dedup_key: Option<String>,
    presented_on_native: bool,
    payload: Value,
    notify_decision: DeviceNotifyDecision,
}

struct TransferredAttachment {
    id: Uuid,
    file_name: String,
    mime: String,
    size: i64,
}

impl TransferredAttachment {
    fn to_artifact_json(&self) -> Value {
        json!({
            "attachment_id": self.id,
            "file_name": self.file_name,
            "mime": self.mime,
            "size": self.size,
            "source": "hook",
        })
    }
}

#[derive(Clone)]
struct AuthSnapshotProject {
    id: String,
    name: String,
    directories: Vec<String>,
    native_project_id: Option<String>,
}

enum ManualScopeResolution {
    Bound {
        project_id: Option<String>,
        project_name: Option<String>,
        native_project_id: Option<String>,
        work_dir: String,
    },
    Ambiguous {
        work_dir: String,
        candidates: Vec<Value>,
    },
    ProjectConflict,
    Unauthorized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExistingScopeCheck {
    Allowed,
    ProjectConflict,
    HarnessDisabled,
    ScopeRevoked,
    UnauthorizedIncoming,
}

// ---------- Harness / Path / Scope Helpers ----------

pub(crate) fn canonical_harness_executor(raw: &str) -> Option<&'static str> {
    let low = raw.trim().to_ascii_lowercase();
    if low.is_empty() {
        return None;
    }
    if low == "antigravity" || low.starts_with("antigravity") {
        Some("antigravity")
    } else if low == "codex" || low.starts_with("codex") {
        Some("codex")
    } else if low == "claude" || low.starts_with("claude") {
        Some("claude")
    } else if low == "pi" || low.starts_with("pi-") || low.contains("-pi-") {
        Some("pi")
    } else if low == "deepseek"
        || low.starts_with("deepseek")
        || low == "dsh"
        || low.starts_with("dsh-")
    {
        Some("deepseek")
    } else {
        None
    }
}

fn is_valid_hook_root_id(executor: &str, raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || s != raw || s.starts_with('-') || s.chars().any(char::is_control) {
        return false;
    }
    match executor {
        "codex" | "pi" | "claude" => s.len() == 36 && Uuid::parse_str(s).is_ok(),
        "deepseek" => s
            .strip_prefix("session-")
            .is_some_and(|rest| rest.len() == 36 && Uuid::parse_str(rest).is_ok()),
        "antigravity" => true,
        _ => false,
    }
}

fn normalize_hook_path(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cleaned = if trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
    {
        let rest = &trimmed[7..];
        let path_part = if rest.starts_with('/') {
            rest
        } else if let Some(idx) = rest.find('/') {
            &rest[idx..]
        } else {
            rest
        };
        let mut p = percent_decode_path(path_part);
        let bytes = p.as_bytes();
        if bytes.len() >= 4
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
            && bytes[3] == b'/'
        {
            p.remove(0);
        }
        p
    } else {
        trimmed.to_string()
    };
    normalize_host_path_key(&cleaned).ok()
}

fn percent_decode_path(raw: &str) -> String {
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

fn authorized_projects_for_executor(
    snapshot: &SnapshotRow,
    executor: Option<&str>,
) -> Vec<AuthSnapshotProject> {
    let Some(arr) = snapshot.projects_json.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for p in arr {
        // 外部 hook 来源的项目资料不得自动提升为执行授权来源。
        if p.get("source").and_then(Value::as_str) == Some("hook") {
            continue;
        }
        let native_harness = p
            .get("native_harness")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(ex) = executor {
            if native_harness.is_some() && native_harness != Some(ex) {
                continue;
            }
        }
        out.push(AuthSnapshotProject {
            id: p
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string(),
            name: p
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string(),
            directories: p
                .get("directories")
                .and_then(Value::as_array)
                .map(|ds| {
                    ds.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            native_project_id: p
                .get("native_project_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        });
    }
    out
}

fn resolve_manual_hook_scope(
    snapshot: &SnapshotRow,
    executor: &str,
    native: &HookNativeMeta,
) -> ManualScopeResolution {
    let projects = authorized_projects_for_executor(snapshot, Some(executor));
    let allowed_roots = devices::extract_allowed_roots(&snapshot.capabilities_json);

    let mut hook_dirs: Vec<(String, String)> = Vec::new();
    for raw in native
        .workspace_paths
        .iter()
        .map(String::as_str)
        .chain(native.cwd.as_deref())
    {
        if let Some((disp, key)) = normalize_hook_path(raw) {
            if !hook_dirs.iter().any(|(_, k)| k == &key) {
                hook_dirs.push((disp, key));
            }
        }
    }

    if let Some(ref hook_pid) = native.project_id {
        let mut by_pid: Vec<&AuthSnapshotProject> = projects
            .iter()
            .filter(|p| p.native_project_id.as_deref() == Some(hook_pid.as_str()))
            .collect();
        if by_pid.len() == 1 {
            let proj = by_pid.pop().unwrap();
            if !hook_dirs.is_empty() && !proj.directories.is_empty() {
                if let Some((disp, _)) = hook_dirs
                    .iter()
                    .find(|(_, k)| path_within_any_root(k, &proj.directories))
                {
                    return ManualScopeResolution::Bound {
                        project_id: (!proj.id.is_empty()).then(|| proj.id.clone()),
                        project_name: (!proj.name.is_empty()).then(|| proj.name.clone()),
                        native_project_id: Some(hook_pid.clone()),
                        work_dir: disp.clone(),
                    };
                }
                return ManualScopeResolution::ProjectConflict;
            }
            let work_dir = hook_dirs
                .first()
                .map(|(d, _)| d.clone())
                .or_else(|| {
                    proj.directories
                        .first()
                        .and_then(|d| normalize_hook_path(d).map(|(disp, _)| disp))
                })
                .unwrap_or_default();
            return ManualScopeResolution::Bound {
                project_id: (!proj.id.is_empty()).then(|| proj.id.clone()),
                project_name: (!proj.name.is_empty()).then(|| proj.name.clone()),
                native_project_id: Some(hook_pid.clone()),
                work_dir,
            };
        }
        if by_pid.len() > 1 {
            let candidates = by_pid
                .iter()
                .map(|p| {
                    json!({
                        "project_id": p.id,
                        "name": p.name,
                        "native_project_id": p.native_project_id,
                    })
                })
                .collect();
            let wd = hook_dirs
                .first()
                .map(|(d, _)| d.clone())
                .unwrap_or_default();
            return ManualScopeResolution::Ambiguous {
                work_dir: wd,
                candidates,
            };
        }

        if let Some((disp, key)) = hook_dirs
            .iter()
            .find(|(_, k)| path_within_any_root(k, &allowed_roots))
        {
            let dir_has_other_native_proj = projects.iter().any(|p| {
                p.native_project_id.is_some()
                    && p.native_project_id.as_deref() != Some(hook_pid.as_str())
                    && path_within_any_root(key, &p.directories)
            });
            if dir_has_other_native_proj {
                return ManualScopeResolution::ProjectConflict;
            }
            return ManualScopeResolution::Bound {
                project_id: None,
                project_name: None,
                native_project_id: Some(hook_pid.clone()),
                work_dir: disp.clone(),
            };
        }
        return ManualScopeResolution::Unauthorized;
    }

    let Some((first_disp, _)) = hook_dirs.first() else {
        return ManualScopeResolution::Unauthorized;
    };
    let matching_projects: Vec<&AuthSnapshotProject> = projects
        .iter()
        .filter(|p| {
            !p.directories.is_empty()
                && hook_dirs
                    .iter()
                    .any(|(_, k)| path_within_any_root(k, &p.directories))
        })
        .collect();

    if matching_projects.len() > 1 {
        let candidates = matching_projects
            .iter()
            .map(|p| {
                json!({
                    "project_id": p.id,
                    "name": p.name,
                    "native_project_id": p.native_project_id,
                })
            })
            .collect();
        return ManualScopeResolution::Ambiguous {
            work_dir: first_disp.clone(),
            candidates,
        };
    }
    if let Some(proj) = matching_projects.first() {
        let matched_wd = hook_dirs
            .iter()
            .find(|(_, k)| path_within_any_root(k, &proj.directories))
            .map(|(d, _)| d.clone())
            .unwrap_or_else(|| first_disp.clone());
        return ManualScopeResolution::Bound {
            project_id: (!proj.id.is_empty()).then(|| proj.id.clone()),
            project_name: (!proj.name.is_empty()).then(|| proj.name.clone()),
            native_project_id: proj.native_project_id.clone(),
            work_dir: matched_wd,
        };
    }
    if let Some((disp, _)) = hook_dirs
        .iter()
        .find(|(_, k)| path_within_any_root(k, &allowed_roots))
    {
        return ManualScopeResolution::Bound {
            project_id: None,
            project_name: None,
            native_project_id: None,
            work_dir: disp.clone(),
        };
    }
    ManualScopeResolution::Unauthorized
}

/// 对已绑定任务的后续 Hook 复核与首条一致的授权边界（项目冲突、入口开关、已绑定目录与本次入参目录）。
fn validate_existing_task_scope(
    snapshot: &SnapshotRow,
    executor: &str,
    task: &ExistingTaskRow,
    native: &HookNativeMeta,
) -> ExistingScopeCheck {
    if let (Some(bound_npid), Some(hook_npid)) = (
        task.native_project_id.as_deref(),
        native.project_id.as_deref(),
    ) {
        if bound_npid != hook_npid {
            return ExistingScopeCheck::ProjectConflict;
        }
    }
    if !harness_enabled_in_snapshot(&snapshot.harnesses_json, executor) {
        return ExistingScopeCheck::HarnessDisabled;
    }

    let projects = authorized_projects_for_executor(snapshot, Some(executor));
    let allowed_roots = devices::extract_allowed_roots(&snapshot.capabilities_json);
    let bound_proj = task
        .native_project_id
        .as_deref()
        .and_then(|npid| {
            projects
                .iter()
                .find(|p| p.native_project_id.as_deref() == Some(npid))
        })
        .or_else(|| {
            task.project_id
                .as_deref()
                .and_then(|pid| projects.iter().find(|p| p.id == pid))
        });

    let key_in_task_auth_dir = |key: &str| -> bool {
        if let Some(proj) = bound_proj {
            if !proj.directories.is_empty() {
                return path_within_any_root(key, &proj.directories);
            }
        }
        path_within_any_root(key, &allowed_roots)
            || projects
                .iter()
                .any(|p| !p.directories.is_empty() && path_within_any_root(key, &p.directories))
    };

    if !task.work_dir.trim().is_empty() {
        let Some((_, bound_key)) = normalize_hook_path(&task.work_dir) else {
            return ExistingScopeCheck::ScopeRevoked;
        };
        if !key_in_task_auth_dir(&bound_key) {
            return ExistingScopeCheck::ScopeRevoked;
        }
    } else if let Some(npid) = task.native_project_id.as_deref() {
        if !projects
            .iter()
            .any(|p| p.native_project_id.as_deref() == Some(npid))
        {
            return ExistingScopeCheck::ScopeRevoked;
        }
    }

    if let Some(raw_cwd) = native.cwd.as_deref() {
        let Some((_, cwd_key)) = normalize_hook_path(raw_cwd) else {
            return ExistingScopeCheck::UnauthorizedIncoming;
        };
        if !key_in_task_auth_dir(&cwd_key) {
            return ExistingScopeCheck::UnauthorizedIncoming;
        }
    }
    if !native.workspace_paths.is_empty() {
        let any_ok = native
            .workspace_paths
            .iter()
            .filter_map(|p| normalize_hook_path(p))
            .any(|(_, k)| key_in_task_auth_dir(&k));
        if !any_ok {
            return ExistingScopeCheck::UnauthorizedIncoming;
        }
    }

    if task.native_project_id.is_none() {
        if let Some(hook_pid) = native.project_id.as_deref() {
            if let Some(proj) = projects
                .iter()
                .find(|p| p.native_project_id.as_deref() == Some(hook_pid))
            {
                if let Some(bpid) = task.project_id.as_deref() {
                    if !proj.id.is_empty() && proj.id != bpid {
                        return ExistingScopeCheck::ProjectConflict;
                    }
                }
                if let Some((_, cwd_key)) = native.cwd.as_deref().and_then(normalize_hook_path) {
                    if !proj.directories.is_empty()
                        && !path_within_any_root(&cwd_key, &proj.directories)
                    {
                        return ExistingScopeCheck::ProjectConflict;
                    }
                }
            }
        }
    }
    ExistingScopeCheck::Allowed
}

fn incoming_paths_within_any_scope(
    snapshot: &SnapshotRow,
    executor: Option<&str>,
    native: &HookNativeMeta,
) -> bool {
    if native.cwd.is_none() && native.workspace_paths.is_empty() {
        return true;
    }
    let projects = authorized_projects_for_executor(snapshot, executor);
    let allowed_roots = devices::extract_allowed_roots(&snapshot.capabilities_json);
    let authorized = |key: &str| {
        path_within_any_root(key, &allowed_roots)
            || projects
                .iter()
                .any(|p| !p.directories.is_empty() && path_within_any_root(key, &p.directories))
    };
    if let Some(raw_cwd) = native.cwd.as_deref() {
        let Some((_, key)) = normalize_hook_path(raw_cwd) else {
            return false;
        };
        if !authorized(&key) {
            return false;
        }
    }
    if !native.workspace_paths.is_empty() {
        let any_ok = native
            .workspace_paths
            .iter()
            .filter_map(|p| normalize_hook_path(p))
            .any(|(_, k)| authorized(&k));
        if !any_ok {
            return false;
        }
    }
    true
}

// ---------- Event Preparation Helpers ----------

fn build_hook_external_event_id(
    executor: &str,
    root_key: &str,
    child_id: Option<&str>,
    kind: &str,
    native: &HookNativeMeta,
    is_failed: bool,
) -> String {
    if let Some(ref eid) = native.event_id {
        let digest = sha256_hex_json(&json!({ "ex": executor, "root": root_key, "eid": eid }));
        return format!("hook:{executor}:e:{}", &digest[..32]);
    }
    if kind == "approval" {
        if let Some(ref aid) = native.approval_id {
            let digest = sha256_hex_json(&json!({
                "ex": executor, "root": root_key, "child": child_id, "aid": aid,
            }));
            return format!("hook:{executor}:a:{}", &digest[..32]);
        }
    }
    if let Some(ref tid) = native.turn_id {
        let digest = sha256_hex_json(&json!({
            "ex": executor, "root": root_key, "child": child_id,
            "turn": tid, "kind": kind, "failed": is_failed,
        }));
        return format!("hook:{executor}:t:{}", &digest[..32]);
    }
    format!("hook:{executor}:u:{}", Uuid::new_v4().simple())
}

fn make_summary(title: &str, text: &str, fallback: &str) -> String {
    let t = title.trim();
    let body_line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let combined = if !t.is_empty() && !body_line.is_empty() && t != body_line {
        format!("{t}：{body_line}")
    } else if !body_line.is_empty() {
        body_line.to_string()
    } else if !t.is_empty() {
        t.to_string()
    } else {
        fallback.to_string()
    };
    combined.chars().take(400).collect()
}

#[allow(clippy::too_many_arguments)]
fn build_hook_payload(
    executor: &str,
    harness_kind: &str,
    root_key: &str,
    is_child_session: bool,
    child_conversation_id: Option<&str>,
    native: &HookNativeMeta,
    presented_on_native: bool,
    force: bool,
) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("source".into(), json!("hook"));
    map.insert("executor".into(), json!(executor));
    map.insert("harness_kind".into(), json!(harness_kind));
    map.insert("root_conversation_id".into(), json!(root_key));
    map.insert("presented_on_native".into(), json!(presented_on_native));
    map.insert("is_child_session".into(), json!(is_child_session));
    if force {
        map.insert("force".into(), json!(true));
    }
    if let Some(ref cid) = native.conversation_id {
        map.insert("conversation_id".into(), json!(cid));
    }
    if let Some(child_id) = child_conversation_id {
        map.insert("child_conversation_id".into(), json!(child_id));
    }
    if let Some(ref pid) = native.project_id {
        map.insert("native_project_id".into(), json!(pid));
    }
    if !native.workspace_paths.is_empty() {
        map.insert("workspace_paths".into(), json!(native.workspace_paths));
    }
    if let Some(ref cwd) = native.cwd {
        map.insert("cwd".into(), json!(cwd));
    }
    if let Some(ref tid) = native.turn_id {
        map.insert("turn_id".into(), json!(tid));
    }
    if let Some(ref eid) = native.event_id {
        map.insert("hook_event_id".into(), json!(eid));
    }
    if let Some(ref aid) = native.approval_id {
        map.insert("approval_id".into(), json!(aid));
    }
    if let Some(ref ts) = native.text_status {
        map.insert("text_status".into(), json!(ts));
    }
    if let Some(ref rt) = native.source_runtime {
        map.insert("source_runtime".into(), json!(rt));
    }
    if harness_kind == "approval" {
        map.insert("approval_required".into(), json!(true));
        if executor == "antigravity" {
            map.insert("approval_callback_supported".into(), json!(false));
            map.insert("native_ui_required".into(), json!(true));
            map.insert(
                "advice".into(),
                json!("Antigravity 桌面 App 当前没有可用的远程审批回传协议，请在 Antigravity 桌面界面直接处理"),
            );
        }
    }
    Value::Object(map)
}

fn prepare_hook_event(
    executor: &'static str,
    root_key: String,
    valid_root_id: Option<String>,
    req: &HarnessNotifyIn,
    native: &HookNativeMeta,
) -> PreparedHookEvent {
    let is_child_session = native.root_conversation_id.is_some()
        && native.conversation_id.is_some()
        && native.root_conversation_id != native.conversation_id;
    let child_id = is_child_session
        .then(|| native.conversation_id.clone())
        .flatten();
    let is_failed = native.failed == Some(true);
    let event_kind = if matches!(req.kind.as_str(), "approval" | "question") {
        "waiting"
    } else if is_child_session {
        "progress"
    } else if is_failed {
        "failed"
    } else {
        "completed"
    };
    // 保留有效原文（含前后空格与 CRLF），仅在生成 summary 时 trim。
    let full_content = native
        .full_text
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&req.content)
        .to_string();
    let fallback_summary = match event_kind {
        "waiting" => format!("{} 等待在桌面端确认或审批", req.harness_name),
        "failed" => format!("{} 执行出错", req.harness_name),
        "progress" => format!("{} 子会话进展回报", req.harness_name),
        _ => format!("{} 已完成本轮执行", req.harness_name),
    };
    let summary = make_summary(&req.title, &full_content, &fallback_summary);
    let external_event_id = build_hook_external_event_id(
        executor,
        &root_key,
        child_id.as_deref(),
        &req.kind,
        native,
        is_failed,
    );
    let native_dedup_key = compute_native_dedup_key(
        event_kind,
        native.turn_id.as_deref(),
        child_id.as_deref(),
        native.approval_id.as_deref(),
    );
    let presented_on_native = native.presented_on_native.unwrap_or(true);
    let payload = build_hook_payload(
        executor,
        &req.kind,
        &root_key,
        is_child_session,
        child_id.as_deref(),
        native,
        presented_on_native,
        req.force,
    );
    let notify_decision = evaluate_device_notification_policy(DeviceNotifyPolicyInput {
        send_policy: Some(&req.send_policy),
        is_present_on_target: req.is_present_on_machine,
        is_approval: req.kind == "approval",
        is_still_pending_approval: req.kind == "approval",
        presented_on_native,
        force: req.force,
    });
    PreparedHookEvent {
        executor,
        valid_root_id,
        is_child_session,
        event_kind,
        summary,
        full_content,
        external_event_id,
        native_dedup_key,
        presented_on_native,
        payload,
        notify_decision,
    }
}

// ---------- Strict Attachment Validation & Transfer Helpers ----------

async fn attachment_already_in_event_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    existing: &EventRow,
    aid: Uuid,
    dm_id: Uuid,
    owner_id: Uuid,
    agent_user_id: Uuid,
) -> AppResult<bool> {
    let linked_artifact = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1
               FROM agent_artifacts aa
               JOIN attachments a ON a.id = aa.attachment_id
              WHERE aa.owner_id = $1
                AND aa.event_id = $2
                AND aa.attachment_id = $3
                AND a.recalled_at IS NULL
         )",
    )
    .bind(owner_id)
    .bind(existing.id)
    .bind(aid)
    .fetch_one(&mut **tx)
    .await?;
    if linked_artifact {
        return Ok(true);
    }

    let aid_str = aid.to_string();
    let referenced = existing.artifacts_json.as_array().is_some_and(|arr| {
        arr.iter()
            .any(|item| item.get("attachment_id").and_then(Value::as_str) == Some(aid_str.as_str()))
    });
    if !referenced {
        return Ok(false);
    }
    let owned_in_chat = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1 FROM attachments
              WHERE id = $1
                AND conv_id = $2
                AND uploader_id IN ($3, $4)
                AND recalled_at IS NULL
         )",
    )
    .bind(aid)
    .bind(dm_id)
    .bind(owner_id)
    .bind(agent_user_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(owned_in_chat)
}

async fn ensure_unreferenced_machine_attachment_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    ctx: &ActivePaCtx,
    aid: Uuid,
) -> AppResult<()> {
    let ok = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1
               FROM harness_attachments a
               JOIN harness_sessions s ON s.id = a.session_id
              WHERE a.id = $1 AND a.user_id = $2
                AND s.user_id = $2 AND s.token_id = $3 AND s.is_machine_channel
                AND NOT EXISTS (SELECT 1 FROM harness_messages m WHERE m.attachment_id = a.id)
         )",
    )
    .bind(aid)
    .bind(ctx.owner_id)
    .bind(ctx.token_id)
    .fetch_one(&mut **tx)
    .await?;
    if ok {
        Ok(())
    } else {
        Err(
            classify_missing_attachment_err_in_tx(tx, ctx.owner_id, ctx.token_id, ctx.dm_id, aid)
                .await?,
        )
    }
}

async fn classify_missing_attachment_err_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    token_id: Uuid,
    dm_id: Uuid,
    aid: Uuid,
) -> AppResult<AppError> {
    let already_bound = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM attachments WHERE id = $1 AND conv_id = $2)
             OR EXISTS(
                 SELECT 1
                   FROM harness_attachments a
                   JOIN harness_sessions s ON s.id = a.session_id
                  WHERE a.id = $1 AND a.user_id = $3
                    AND s.user_id = $3 AND s.token_id = $4 AND s.is_machine_channel
                    AND EXISTS (SELECT 1 FROM harness_messages m WHERE m.attachment_id = a.id)
             )",
    )
    .bind(aid)
    .bind(dm_id)
    .bind(owner_id)
    .bind(token_id)
    .fetch_one(&mut **tx)
    .await?;
    if already_bound {
        Ok(AppError::conflict("附件已绑定到其他事件或消息"))
    } else {
        Ok(AppError::bad_request("附件不存在或不属于本机"))
    }
}

/// 严格校验并原子转移本机刚上传的未引用附件到 `attachments`，保留原 UUID 以支持网络重试幂等识别；
/// 任何跨机器、越权、不存在或已被别处绑定的附件均返回 400/409 并回滚事务，绝不静默丢弃或误删他人/他机文件。
async fn transfer_harness_attachment_strict_in_tx(
    st: &SharedState,
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    token_id: Uuid,
    aid: Uuid,
    dm_id: Uuid,
    uploader_id: Uuid,
) -> AppResult<TransferredAttachment> {
    let removed = sqlx::query_as::<_, (Uuid, String, String, i64, String)>(
        "DELETE FROM harness_attachments a USING harness_sessions s
          WHERE a.id = $1 AND a.user_id = $2 AND s.id = a.session_id
            AND s.user_id = $2 AND s.token_id = $3 AND s.is_machine_channel
            AND NOT EXISTS (SELECT 1 FROM harness_messages m WHERE m.attachment_id = a.id)
         RETURNING a.session_id, a.file_name, a.mime, a.size, a.storage_path",
    )
    .bind(aid)
    .bind(owner_id)
    .bind(token_id)
    .fetch_optional(&mut **tx)
    .await?;

    let Some((session_id, file_name, mime, size, storage_path)) = removed else {
        return Err(
            classify_missing_attachment_err_in_tx(tx, owner_id, token_id, dm_id, aid).await?,
        );
    };

    sqlx::query(
        "DELETE FROM harness_sessions s
          WHERE s.id = $1 AND s.last_seq = 0
            AND NOT EXISTS (SELECT 1 FROM harness_attachments WHERE session_id = s.id)",
    )
    .bind(session_id)
    .execute(&mut **tx)
    .await?;

    // 图片尺寸与缩略图检测（复用 Chat 原图处理逻辑；解码失败仅降级为无缩略图，不阻塞原件留存）。
    let meta = if mime.trim().to_ascii_lowercase().starts_with("image/") {
        let disk_path = api::stored_file_path(&st.cfg.files_dir, &storage_path);
        let mime2 = mime.clone();
        tokio::task::spawn_blocking(move || {
            let buf = std::fs::read(disk_path).ok()?;
            crate::media::inspect_image(&mime2, &buf)
        })
        .await
        .ok()
        .flatten()
    } else {
        None
    };
    let (width, height) = meta
        .as_ref()
        .map(|m| (Some(m.width), Some(m.height)))
        .unwrap_or((None, None));
    let mut thumb_path = None;
    if let Some(jpg) = meta.as_ref().and_then(|m| m.thumb_jpeg.as_ref()) {
        let tp = format!("{storage_path}.thumb.jpg");
        if tokio::fs::write(api::stored_file_path(&st.cfg.files_dir, &tp), jpg)
            .await
            .is_ok()
        {
            thumb_path = Some(tp);
        }
    }

    sqlx::query(
        "INSERT INTO attachments
             (id, conv_id, uploader_id, file_name, mime, size, storage_path, width, height, thumb_path)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(aid)
    .bind(dm_id)
    .bind(uploader_id)
    .bind(&file_name)
    .bind(&mime)
    .bind(size)
    .bind(&storage_path)
    .bind(width)
    .bind(height)
    .bind(&thumb_path)
    .execute(&mut **tx)
    .await?;

    Ok(TransferredAttachment {
        id: aid,
        file_name,
        mime,
        size,
    })
}

async fn event_summary_already_settled_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    existing: &EventRow,
) -> AppResult<bool> {
    if existing.reply_message_id.is_some() {
        return Ok(true);
    }
    let Some(iid) = existing.input_id else {
        return Ok(true);
    };
    let status = sqlx::query_scalar::<_, String>("SELECT status FROM agent_inputs WHERE id = $1")
        .bind(iid)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(!matches!(status.as_deref(), Some("pending" | "claimed")))
}

async fn resolve_artifact_reply_target_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    existing: &EventRow,
) -> AppResult<Option<Uuid>> {
    if let Some(rm) = existing.reply_message_id {
        return Ok(Some(rm));
    }
    if let Some(oid) = existing.operation_id {
        if let Some(rm) = sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT reply_message_id FROM agent_operations WHERE id = $1 AND owner_id = $2",
        )
        .bind(oid)
        .bind(owner_id)
        .fetch_optional(&mut **tx)
        .await?
        .flatten()
        {
            return Ok(Some(rm));
        }
    }
    let task_rm = sqlx::query_scalar::<_, Option<Uuid>>(
        "SELECT reply_message_id FROM agent_tasks WHERE id = $1 AND owner_id = $2",
    )
    .bind(existing.task_id)
    .bind(owner_id)
    .fetch_optional(&mut **tx)
    .await?
    .flatten();
    Ok(task_rm)
}

async fn transfer_optional_task_artifact_in_tx(
    st: &SharedState,
    tx: &mut Transaction<'_, Postgres>,
    ctx: &ActivePaCtx,
    task_id: Uuid,
    operation_id: Option<Uuid>,
    event_id: Option<Uuid>,
    attachment_id: Option<Uuid>,
) -> AppResult<(Value, Option<TransferredAttachment>)> {
    let Some(aid) = attachment_id else {
        return Ok((json!([]), None));
    };
    let att = transfer_harness_attachment_strict_in_tx(
        st,
        tx,
        ctx.owner_id,
        ctx.token_id,
        aid,
        ctx.dm_id,
        ctx.agent_user_id,
    )
    .await?;
    artifacts::insert_agent_artifact_in_tx(
        tx,
        ctx.owner_id,
        ctx.dm_id,
        task_id,
        operation_id,
        event_id,
        att.id,
        None,
        "hook",
        None,
        None,
    )
    .await?;
    let val = json!([att.to_artifact_json()]);
    Ok((val, Some(att)))
}

// ---------- DB Query & Dedup/Merge Helpers ----------

async fn find_event_by_external_id_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    host_id: Uuid,
    external_event_id: &str,
) -> AppResult<Option<EventRow>> {
    let sql =
        format!("{EVENT_ROW_SELECT} WHERE host_id = $1 AND external_event_id = $2 FOR UPDATE");
    Ok(sqlx::query_as::<_, EventRow>(&sql)
        .bind(host_id)
        .bind(external_event_id)
        .fetch_optional(&mut **tx)
        .await?)
}

async fn find_event_by_dedup_key_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    task_id: Uuid,
    dedup_key: &str,
) -> AppResult<Option<EventRow>> {
    let sql = format!("{EVENT_ROW_SELECT} WHERE task_id = $1 AND native_dedup_key = $2 FOR UPDATE");
    Ok(sqlx::query_as::<_, EventRow>(&sql)
        .bind(task_id)
        .bind(dedup_key)
        .fetch_optional(&mut **tx)
        .await?)
}

async fn find_terminal_event_for_op_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    task_id: Uuid,
    op_id: Uuid,
) -> AppResult<Option<EventRow>> {
    let sql = format!(
        "{EVENT_ROW_SELECT}
          WHERE task_id = $1 AND operation_id = $2
            AND kind IN ('completed', 'failed', 'canceled')
          ORDER BY created_at DESC
          LIMIT 1
          FOR UPDATE"
    );
    Ok(sqlx::query_as::<_, EventRow>(&sql)
        .bind(task_id)
        .bind(op_id)
        .fetch_optional(&mut **tx)
        .await?)
}

async fn find_latest_event_for_op_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    task_id: Uuid,
    op_id: Uuid,
) -> AppResult<Option<EventRow>> {
    let sql = format!(
        "{EVENT_ROW_SELECT}
          WHERE task_id = $1 AND operation_id = $2
          ORDER BY created_at DESC
          LIMIT 1
          FOR UPDATE"
    );
    Ok(sqlx::query_as::<_, EventRow>(&sql)
        .bind(task_id)
        .bind(op_id)
        .fetch_optional(&mut **tx)
        .await?)
}

async fn select_active_work_op_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    task_id: Uuid,
    owner_id: Uuid,
) -> AppResult<Option<Uuid>> {
    Ok(sqlx::query_scalar::<_, Uuid>(
        "SELECT id
           FROM agent_operations
          WHERE task_id = $1
            AND owner_id = $2
            AND kind IN ('create', 'append')
            AND status IN ('running', 'waiting')
            AND receipt_at IS NOT NULL
          ORDER BY seq ASC
          LIMIT 1",
    )
    .bind(task_id)
    .bind(owner_id)
    .fetch_optional(&mut **tx)
    .await?)
}

/// 统一处理既有事件的重放或同回合产物/原文合并：
/// - `allow_new_artifact = false`（同 `external_event_id` 重放）：仅放行无附件或已在当前事件内的同一 `attachment_id`，
///   其他附件严格按归属/冲突报 400/409 并回滚，绝不删除任何合法附件。
/// - `allow_new_artifact = true`（不同 `event_id` 命中同 `native_dedup_key` 或已终态受控 op）：
///   已在当前事件内的 `attachment_id` 幂等成功，新的有效本机附件严格转入并写入 `agent_artifacts`；
///   若该事件摘要已送达（迟到产物），直接在当前事务内以 `agent_user_id` 静默分条送达（不二次唤醒主模型、不二次提醒）。
async fn merge_or_replay_event_in_tx(
    st: &SharedState,
    tx: &mut Transaction<'_, Postgres>,
    existing: EventRow,
    ctx: &ActivePaCtx,
    ev: &PreparedHookEvent,
    attachment_id: Option<Uuid>,
    allow_new_artifact: bool,
) -> AppResult<(EventRow, Vec<domain::Posted>)> {
    let mut newly_added_artifact = false;
    let incoming_artifacts = match attachment_id {
        None => json!([]),
        Some(aid) => {
            if attachment_already_in_event_in_tx(
                tx,
                &existing,
                aid,
                ctx.dm_id,
                ctx.owner_id,
                ctx.agent_user_id,
            )
            .await?
            {
                json!([])
            } else if allow_new_artifact {
                let att = transfer_harness_attachment_strict_in_tx(
                    st,
                    tx,
                    ctx.owner_id,
                    ctx.token_id,
                    aid,
                    ctx.dm_id,
                    ctx.agent_user_id,
                )
                .await?;
                artifacts::insert_agent_artifact_in_tx(
                    tx,
                    ctx.owner_id,
                    ctx.dm_id,
                    existing.task_id,
                    existing.operation_id,
                    Some(existing.id),
                    att.id,
                    None,
                    "hook",
                    None,
                    None,
                )
                .await?;
                newly_added_artifact = true;
                json!([att.to_artifact_json()])
            } else if is_settled_after_revoke_event(&existing) {
                ensure_unreferenced_machine_attachment_in_tx(tx, ctx, aid).await?;
                json!([])
            } else {
                ensure_unreferenced_machine_attachment_in_tx(tx, ctx, aid).await?;
                return Err(AppError::conflict("同一事件标识重复提交但附件不一致"));
            }
        }
    };

    if !allow_new_artifact {
        return Ok((existing, Vec::new()));
    }

    let merged = merge_duplicate_event_enrichment_in_tx(
        tx,
        existing,
        ev.event_kind,
        &ev.full_content,
        &incoming_artifacts,
        &ev.payload,
    )
    .await?;

    let mut late_posteds = Vec::new();
    if newly_added_artifact && event_summary_already_settled_in_tx(tx, &merged).await? {
        let reply_to = resolve_artifact_reply_target_in_tx(tx, ctx.owner_id, &merged).await?;
        late_posteds = artifacts::deliver_pending_event_artifacts_in_tx(
            tx,
            ctx.owner_id,
            ctx.dm_id,
            ctx.agent_user_id,
            merged.id,
            reply_to,
        )
        .await?;
    } else if newly_added_artifact {
        artifacts::sync_event_artifacts_json_in_tx(tx, ctx.owner_id, merged.id).await?;
    }

    Ok((merged, late_posteds))
}

fn controlled_task_duplicate(
    task_id: Uuid,
    ev: &PreparedHookEvent,
    event_id: Uuid,
    operation_id: Option<Uuid>,
) -> HarnessNotifyRouteOutcome {
    HarnessNotifyRouteOutcome::ControlledTask {
        task_id,
        event_id,
        operation_id,
        duplicate: true,
        created_task: false,
        notify_decision: ev.notify_decision,
    }
}

/// 在选中 `active_op_id` 之前，按 `(host_id, external_event_id)` 与 `(task_id, native_dedup_key)`
/// 统一完成事件重放与同回合多产物合并，确保旧轮/重放永不误关下一轮。
async fn try_replay_or_merge_existing_event_in_tx(
    st: &SharedState,
    tx: &mut Transaction<'_, Postgres>,
    ctx: &ActivePaCtx,
    task_id: Uuid,
    ev: &PreparedHookEvent,
    attachment_id: Option<Uuid>,
    allow_dedup_enrichment: bool,
) -> AppResult<Option<(EventRow, Vec<domain::Posted>)>> {
    if let Some(existing) =
        find_event_by_external_id_in_tx(tx, ctx.host_id, &ev.external_event_id).await?
    {
        if existing.owner_id != ctx.owner_id
            || existing.task_id != task_id
            || existing.kind != ev.event_kind
        {
            return Err(AppError::conflict(
                "该宿主事件标识已存在但任务/操作或内容不一致",
            ));
        }
        let res =
            merge_or_replay_event_in_tx(st, tx, existing, ctx, ev, attachment_id, false).await?;
        return Ok(Some(res));
    }
    if let Some(ref dkey) = ev.native_dedup_key {
        if let Some(existing) = find_event_by_dedup_key_in_tx(tx, task_id, dkey).await? {
            let res = merge_or_replay_event_in_tx(
                st,
                tx,
                existing,
                ctx,
                ev,
                attachment_id,
                allow_dedup_enrichment,
            )
            .await?;
            return Ok(Some(res));
        }
    }
    Ok(None)
}

async fn find_existing_task_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    ctx: &ActivePaCtx,
    exec: &str,
    valid_root_id: Option<&str>,
    native: &HookNativeMeta,
) -> AppResult<Option<(ExistingTaskRow, bool)>> {
    if let Some(rid) = valid_root_id {
        let row = sqlx::query_as::<_, (Uuid, Option<String>, Option<String>, String)>(
            "SELECT id, project_id, native_project_id, work_dir
               FROM agent_tasks
              WHERE owner_id = $1
                AND host_id = $2
                AND executor = $3
                AND native_session_id = $4
              FOR UPDATE",
        )
        .bind(ctx.owner_id)
        .bind(ctx.host_id)
        .bind(exec)
        .bind(rid)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some((id, project_id, native_project_id, work_dir)) = row {
            return Ok(Some((
                ExistingTaskRow {
                    id,
                    project_id,
                    native_project_id,
                    work_dir,
                },
                false,
            )));
        }
    }

    if let (Some(mtid), Some(moid)) = (native.managed_task_id, native.managed_op_id) {
        let row = sqlx::query_as::<_, (Uuid, Option<String>, Option<String>, String)>(
            "SELECT t.id, t.project_id, t.native_project_id, t.work_dir
               FROM agent_tasks t
               JOIN agent_operations o ON o.task_id = t.id AND o.owner_id = t.owner_id
              WHERE t.id = $1
                AND t.owner_id = $2
                AND t.host_id = $3
                AND t.executor = $4
                AND t.native_session_id IS NULL
                AND o.id = $5
                AND o.kind = 'create'
                AND o.status IN ('running', 'waiting')
                AND o.receipt_at IS NOT NULL
              FOR UPDATE OF t",
        )
        .bind(mtid)
        .bind(ctx.owner_id)
        .bind(ctx.host_id)
        .bind(exec)
        .bind(moid)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some((id, project_id, native_project_id, work_dir)) = row {
            return Ok(Some((
                ExistingTaskRow {
                    id,
                    project_id,
                    native_project_id,
                    work_dir,
                },
                true,
            )));
        }
    }

    Ok(None)
}

async fn backfill_task_native_project_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    snapshot: &SnapshotRow,
    exec: &str,
    task: &ExistingTaskRow,
    native: &HookNativeMeta,
) -> AppResult<()> {
    if task.native_project_id.is_some() {
        return Ok(());
    }
    let Some(ref hook_npid) = native.project_id else {
        return Ok(());
    };
    let projects = authorized_projects_for_executor(snapshot, Some(exec));
    if let Some(proj) = projects
        .iter()
        .find(|p| p.native_project_id.as_deref() == Some(hook_npid.as_str()))
    {
        let matches_bound =
            task.project_id.is_none() || task.project_id.as_deref() == Some(proj.id.as_str());
        if matches_bound {
            sqlx::query(
                "UPDATE agent_tasks
                    SET project_id = COALESCE(project_id, $2),
                        project_name = COALESCE(project_name, $3),
                        native_project_id = $4,
                        updated_at = now()
                  WHERE id = $1",
            )
            .bind(task.id)
            .bind((!proj.id.is_empty()).then_some(proj.id.as_str()))
            .bind((!proj.name.is_empty()).then_some(proj.name.as_str()))
            .bind(hook_npid)
            .execute(&mut **tx)
            .await?;
        }
    }
    Ok(())
}

async fn find_existing_task_for_revoked_with_host_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    host_id: Uuid,
    exec: &str,
    valid_root_id: Option<&str>,
    native: &HookNativeMeta,
) -> AppResult<Option<ExistingTaskRow>> {
    if let Some(rid) = valid_root_id {
        let row = sqlx::query_as::<_, (Uuid, Option<String>, Option<String>, String)>(
            "SELECT id, project_id, native_project_id, work_dir
               FROM agent_tasks
              WHERE owner_id = $1
                AND host_id = $2
                AND executor = $3
                AND native_session_id = $4
              FOR UPDATE",
        )
        .bind(owner_id)
        .bind(host_id)
        .bind(exec)
        .bind(rid)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some((id, project_id, native_project_id, work_dir)) = row {
            return Ok(Some(ExistingTaskRow {
                id,
                project_id,
                native_project_id,
                work_dir,
            }));
        }
    }

    if let Some(mtid) = native.managed_task_id {
        let row = sqlx::query_as::<_, (Uuid, Option<String>, Option<String>, String)>(
            "SELECT id, project_id, native_project_id, work_dir
               FROM agent_tasks
              WHERE id = $1
                AND owner_id = $2
                AND host_id = $3
                AND executor = $4
                AND ($5::text IS NULL OR native_session_id IS NULL OR native_session_id = $5)
              FOR UPDATE",
        )
        .bind(mtid)
        .bind(owner_id)
        .bind(host_id)
        .bind(exec)
        .bind(valid_root_id)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some((id, project_id, native_project_id, work_dir)) = row {
            return Ok(Some(ExistingTaskRow {
                id,
                project_id,
                native_project_id,
                work_dir,
            }));
        }
    }

    Ok(None)
}

async fn task_has_active_work_op_or_event_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    host_id: Uuid,
    task_id: Uuid,
    external_event_id: &str,
    native_dedup_key: Option<&str>,
) -> AppResult<bool> {
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (
             SELECT 1 FROM agent_operations o
              WHERE o.task_id = $1
                AND o.owner_id = $2
                AND o.kind IN ('create', 'append')
                AND o.status IN ('running', 'waiting')
                AND o.receipt_at IS NOT NULL
         ) OR EXISTS (
             SELECT 1 FROM agent_events e
              WHERE e.host_id = $3
                AND e.task_id = $1
                AND e.external_event_id = $4
         ) OR ($5::text IS NOT NULL AND EXISTS (
             SELECT 1 FROM agent_events e
              WHERE e.task_id = $1
                AND e.native_dedup_key = $5
         ))",
    )
    .bind(task_id)
    .bind(owner_id)
    .bind(host_id)
    .bind(external_event_id)
    .bind(native_dedup_key)
    .fetch_one(&mut **tx)
    .await?)
}

// ---------- Per-Route Handlers ----------

#[allow(clippy::too_many_arguments)]
async fn handle_revoked_existing_task_notify(
    st: &SharedState,
    mut tx: Transaction<'_, Postgres>,
    ctx: &ActivePaCtx,
    task: &ExistingTaskRow,
    ev: &PreparedHookEvent,
    attachment_id: Option<Uuid>,
    native_turn_id: Option<String>,
    managed_op_id: Option<Uuid>,
) -> AppResult<HarnessNotifyRouteOutcome> {
    // 停用/撤权前已登记或已撤权收尾的同一事件重放：严格校验附件并保持幂等，不重复写入旧频道。
    if let Some((kept, _)) = try_replay_or_merge_existing_event_in_tx(
        st,
        &mut tx,
        ctx,
        task.id,
        ev,
        attachment_id,
        false,
    )
    .await?
    {
        tx.commit().await?;
        let decision = if is_settled_after_revoke_event(&kept) {
            settled_after_revoke_decision()
        } else {
            ev.notify_decision
        };
        return Ok(HarnessNotifyRouteOutcome::ControlledTask {
            task_id: task.id,
            event_id: kept.id,
            operation_id: kept.operation_id,
            duplicate: true,
            created_task: false,
            notify_decision: decision,
        });
    }

    let is_closing = !ev.is_child_session && matches!(ev.event_kind, "completed" | "failed" | "canceled");
    let settle_op_id = if let Some(mid) = managed_op_id {
        let op_row = sqlx::query_as::<_, (String, Option<DateTime<Utc>>)>(
            "SELECT status, receipt_at
               FROM agent_operations
              WHERE id = $1 AND task_id = $2 AND owner_id = $3
                AND kind IN ('create', 'append')
              FOR UPDATE",
        )
        .bind(mid)
        .bind(task.id)
        .bind(ctx.owner_id)
        .fetch_optional(&mut *tx)
        .await?;
        match op_row {
            None => {
                return Err(AppError::conflict("managed_op_id 不属于目标任务或不存在"));
            }
            Some((status, _)) if is_terminal_status(&status) => {
                let existing_ev = if is_closing {
                    find_terminal_event_for_op_in_tx(&mut tx, task.id, mid).await?
                } else {
                    find_latest_event_for_op_in_tx(&mut tx, task.id, mid).await?
                };
                let (ev_id, decision) = if let Some(ex) = existing_ev {
                    if let Some(aid) = attachment_id {
                        if !attachment_already_in_event_in_tx(
                            &mut tx,
                            &ex,
                            aid,
                            ctx.dm_id,
                            ctx.owner_id,
                            ctx.agent_user_id,
                        )
                        .await?
                        {
                            ensure_unreferenced_machine_attachment_in_tx(&mut tx, ctx, aid).await?;
                            if !is_settled_after_revoke_event(&ex) {
                                return Err(AppError::conflict("同一事件标识重复提交但附件不一致"));
                            }
                        }
                    }
                    let d = if is_settled_after_revoke_event(&ex) {
                        settled_after_revoke_decision()
                    } else {
                        ev.notify_decision
                    };
                    (ex.id, d)
                } else {
                    if let Some(aid) = attachment_id {
                        ensure_unreferenced_machine_attachment_in_tx(&mut tx, ctx, aid).await?;
                    }
                    (Uuid::nil(), ev.notify_decision)
                };
                tx.commit().await?;
                return Ok(HarnessNotifyRouteOutcome::ControlledTask {
                    task_id: task.id,
                    event_id: ev_id,
                    operation_id: Some(mid),
                    duplicate: true,
                    created_task: false,
                    notify_decision: decision,
                });
            }
            Some((status, receipt_at))
                if is_closing
                    && matches!(status.as_str(), "running" | "waiting")
                    && receipt_at.is_some() =>
            {
                Some(mid)
            }
            Some(_) => None,
        }
    } else if is_closing {
        select_active_work_op_in_tx(&mut tx, task.id, ctx.owner_id).await?
    } else {
        None
    };

    // 已有真实在途的已接单操作：只做收尾释放并通知宿主清理，不把停用/撤权后的外部内容送给主模型，
    // 且返回 ControlledTask(settled_after_revoke) 阻止 post-revocation 文本/附件泄漏到旧 harness_messages。
    if let Some(op_id) = settle_op_id {
        if let Some(aid) = attachment_id {
            ensure_unreferenced_machine_attachment_in_tx(&mut tx, ctx, aid).await?;
        }
        let settle_req = HostTaskEventIn {
            task_id: task.id,
            operation_id: Some(op_id),
            external_event_id: ev.external_event_id.clone(),
            kind: ev.event_kind.to_string(),
            native_session_id: ev.valid_root_id.clone(),
            native_turn_id,
            summary: "在途操作已在停用或撤权后收尾释放".to_string(),
            content: String::new(),
            artifacts: json!([]),
            payload: json!({
                "source": "hook",
                "executor": ev.executor,
                "settled_after_revoke": true,
            }),
            occurred_at: Some(Utc::now()),
        };
        let (ingested, _) = ingest_host_task_event_in_tx(
            st,
            &mut tx,
            ctx.owner_id,
            ctx.dm_id,
            ctx.host_id,
            ctx.pa_enabled,
            ctx.owner_disabled,
            ctx.agent_disabled,
            settle_req,
            false,
        )
        .await?;
        tx.commit().await?;
        if !ingested.duplicate {
            if !detail::emit_task_updated(st, ctx.owner_id, ctx.dm_id, task.id, Some(op_id))
                .await
            {
                api::notify(st, &[ctx.owner_id], "personal_agent");
            }
            dispatcher::notify_host_operation_settled(
                st,
                ctx.host_id,
                task.id,
                op_id,
                ev.event_kind,
                None,
            );
        }
        return Ok(HarnessNotifyRouteOutcome::ControlledTask {
            task_id: task.id,
            event_id: ingested.event.id,
            operation_id: ingested.event.operation_id,
            duplicate: ingested.duplicate,
            created_task: false,
            notify_decision: settled_after_revoke_decision(),
        });
    }

    tx.rollback().await?;
    Ok(HarnessNotifyRouteOutcome::FallbackLegacy)
}

#[allow(clippy::too_many_arguments)]
async fn handle_existing_task_notify(
    st: &SharedState,
    mut tx: Transaction<'_, Postgres>,
    ctx: &ActivePaCtx,
    req: &HarnessNotifyIn,
    native: &HookNativeMeta,
    exec: &'static str,
    task: ExistingTaskRow,
    valid_root_id: Option<String>,
    matched_by_managed_create: bool,
) -> AppResult<HarnessNotifyRouteOutcome> {
    let root_key = valid_root_id
        .clone()
        .unwrap_or_else(|| format!("task:{}", task.id));
    let ev = prepare_hook_event(exec, root_key, valid_root_id, req, native);

    match validate_existing_task_scope(&ctx.snapshot, exec, &task, native) {
        ExistingScopeCheck::ProjectConflict | ExistingScopeCheck::UnauthorizedIncoming => {
            tx.rollback().await?;
            return Ok(HarnessNotifyRouteOutcome::FallbackLegacy);
        }
        ExistingScopeCheck::HarnessDisabled | ExistingScopeCheck::ScopeRevoked => {
            return handle_revoked_existing_task_notify(
                st,
                tx,
                ctx,
                &task,
                &ev,
                req.attachment_id,
                native.turn_id.clone(),
                native.managed_op_id,
            )
            .await;
        }
        ExistingScopeCheck::Allowed => {}
    }

    backfill_task_native_project_in_tx(&mut tx, &ctx.snapshot, exec, &task, native).await?;

    // 先做事件级与原生回合/审批阶段幂等，必须在选择 active_op_id 之前完成，杜绝误关下一轮。
    if let Some((merged, late_posteds)) = try_replay_or_merge_existing_event_in_tx(
        st,
        &mut tx,
        ctx,
        task.id,
        &ev,
        req.attachment_id,
        true,
    )
    .await?
    {
        tx.commit().await?;
        for p in &late_posteds {
            crate::ws::broadcast_posted(st, ctx.dm_id, p).await;
        }
        if !late_posteds.is_empty() {
            if !detail::emit_task_updated(st, ctx.owner_id, ctx.dm_id, task.id, merged.operation_id)
                .await
            {
                api::notify(st, &[ctx.owner_id], "personal_agent");
            }
        }
        return Ok(controlled_task_duplicate(
            task.id,
            &ev,
            merged.id,
            merged.operation_id,
        ));
    }

    // 仅对非重复事件选择归属操作；显式指定 managed_op_id 时严禁降级为 None（触发 is_desktop_hook_turn）或串选其他活跃操作。
    let active_op_id = if matched_by_managed_create {
        native.managed_op_id
    } else if let Some(mid) = native.managed_op_id {
        let op_row = sqlx::query_as::<_, (String, Option<DateTime<Utc>>)>(
            "SELECT status, receipt_at
               FROM agent_operations
              WHERE id = $1 AND task_id = $2 AND owner_id = $3
                AND kind IN ('create', 'append')
              FOR UPDATE",
        )
        .bind(mid)
        .bind(task.id)
        .bind(ctx.owner_id)
        .fetch_optional(&mut *tx)
        .await?;
        match op_row {
            None => {
                return Err(AppError::conflict("managed_op_id 不属于目标任务或不存在"));
            }
            Some((status, _)) if is_terminal_status(&status) => {
                if matches!(ev.event_kind, "completed" | "failed" | "canceled") {
                    let existing_ev = find_terminal_event_for_op_in_tx(&mut tx, task.id, mid).await?;
                    let (ev_id, late_posteds) = if let Some(ex) = existing_ev {
                        let (merged, posteds) = merge_or_replay_event_in_tx(
                            st,
                            &mut tx,
                            ex,
                            ctx,
                            &ev,
                            req.attachment_id,
                            true,
                        )
                        .await?;
                        (merged.id, posteds)
                    } else {
                        if let Some(aid) = req.attachment_id {
                            ensure_unreferenced_machine_attachment_in_tx(&mut tx, ctx, aid).await?;
                            return Err(AppError::conflict("目标操作已终结且无对应事件可附加产物"));
                        }
                        (Uuid::nil(), Vec::new())
                    };
                    tx.commit().await?;
                    for p in &late_posteds {
                        crate::ws::broadcast_posted(st, ctx.dm_id, p).await;
                    }
                    if !late_posteds.is_empty() {
                        if !detail::emit_task_updated(st, ctx.owner_id, ctx.dm_id, task.id, Some(mid))
                            .await
                        {
                            api::notify(st, &[ctx.owner_id], "personal_agent");
                        }
                    }
                    return Ok(controlled_task_duplicate(task.id, &ev, ev_id, Some(mid)));
                } else {
                    let existing_ev = find_latest_event_for_op_in_tx(&mut tx, task.id, mid).await?;
                    let ev_id = if let Some(ex) = existing_ev {
                        if let Some(aid) = req.attachment_id {
                            if !attachment_already_in_event_in_tx(
                                &mut tx,
                                &ex,
                                aid,
                                ctx.dm_id,
                                ctx.owner_id,
                                ctx.agent_user_id,
                            )
                            .await?
                            {
                                ensure_unreferenced_machine_attachment_in_tx(&mut tx, ctx, aid).await?;
                            }
                        }
                        ex.id
                    } else {
                        if let Some(aid) = req.attachment_id {
                            ensure_unreferenced_machine_attachment_in_tx(&mut tx, ctx, aid).await?;
                        }
                        Uuid::nil()
                    };
                    tx.commit().await?;
                    return Ok(controlled_task_duplicate(task.id, &ev, ev_id, Some(mid)));
                }
            }
            Some(_) => Some(mid),
        }
    } else if ev.is_child_session {
        None
    } else {
        select_active_work_op_in_tx(&mut tx, task.id, ctx.owner_id).await?
    };

    let (artifacts, _) = transfer_optional_task_artifact_in_tx(
        st,
        &mut tx,
        ctx,
        task.id,
        active_op_id,
        None,
        req.attachment_id,
    )
    .await?;
    let (ingested, should_wake) = ingest_host_task_event_in_tx(
        st,
        &mut tx,
        ctx.owner_id,
        ctx.dm_id,
        ctx.host_id,
        ctx.pa_enabled,
        ctx.owner_disabled,
        ctx.agent_disabled,
        HostTaskEventIn {
            task_id: task.id,
            operation_id: active_op_id,
            external_event_id: ev.external_event_id,
            kind: ev.event_kind.to_string(),
            native_session_id: ev.valid_root_id,
            native_turn_id: native.turn_id.clone(),
            summary: ev.summary.clone(),
            content: ev.full_content,
            artifacts,
            payload: ev.payload,
            occurred_at: Some(Utc::now()),
        },
        true,
    )
    .await?;

    // 不触发主模型汇报的事件（例如 progress）：立即把本次产物静默发成标准聊天附件消息，防止孤立。
    let immediate_art_posteds = if !ingested.duplicate && ingested.enqueued_input_id.is_none() {
        let reply_to = ingested.task.reply_message_id;
        artifacts::deliver_pending_event_artifacts_in_tx(
            &mut tx,
            ctx.owner_id,
            ctx.dm_id,
            ctx.agent_user_id,
            ingested.event.id,
            reply_to,
        )
        .await?
    } else {
        Vec::new()
    };

    tx.commit().await?;
    for p in &immediate_art_posteds {
        crate::ws::broadcast_posted(st, ctx.dm_id, p).await;
    }
    if !ingested.duplicate {
        let emitted = if matches!(
            ingested.event.kind.as_str(),
            "completed" | "failed" | "canceled" | "waiting"
        ) || !immediate_art_posteds.is_empty()
        {
            detail::emit_task_updated(st, ctx.owner_id, ctx.dm_id, task.id, active_op_id).await
        } else {
            false
        };
        if !emitted {
            api::notify(st, &[ctx.owner_id], "personal_agent");
        }
    }
    if should_wake {
        st.pa_dispatch_wake.notify_one();
    }
    if let Some(op_id) = active_op_id {
        if !ingested.duplicate && matches!(ev.event_kind, "completed" | "failed" | "canceled") {
            dispatcher::notify_host_operation_settled(
                st,
                ctx.host_id,
                task.id,
                op_id,
                ev.event_kind,
                Some(&ev.summary),
            );
        }
    }

    Ok(HarnessNotifyRouteOutcome::ControlledTask {
        task_id: task.id,
        event_id: ingested.event.id,
        operation_id: ingested.event.operation_id,
        duplicate: ingested.duplicate,
        created_task: false,
        notify_decision: ev.notify_decision,
    })
}

#[allow(clippy::too_many_arguments)]
async fn handle_new_manual_task_notify(
    st: &SharedState,
    mut tx: Transaction<'_, Postgres>,
    ctx: &ActivePaCtx,
    req: &HarnessNotifyIn,
    native: &HookNativeMeta,
    exec: &'static str,
    root_id: String,
) -> AppResult<HarnessNotifyRouteOutcome> {
    let mut ev = prepare_hook_event(exec, root_id.clone(), Some(root_id.clone()), req, native);

    let (project_id, project_name, native_project_id, work_dir) = match resolve_manual_hook_scope(
        &ctx.snapshot,
        exec,
        native,
    ) {
        ManualScopeResolution::Bound {
            project_id,
            project_name,
            native_project_id,
            work_dir,
        } => (project_id, project_name, native_project_id, work_dir),
        ManualScopeResolution::Ambiguous {
            work_dir,
            candidates,
        } => {
            if let Some(obj) = ev.payload.as_object_mut() {
                obj.insert("project_ambiguous".into(), json!(true));
                obj.insert("candidate_projects".into(), Value::Array(candidates));
                obj.insert(
                        "advice".into(),
                        json!("该工作目录对应多个已授权项目且 Hook 未提供 projectId，继续前请向主人确认具体项目"),
                    );
            }
            (None, None, None, work_dir)
        }
        ManualScopeResolution::ProjectConflict | ManualScopeResolution::Unauthorized => {
            tx.rollback().await?;
            return Ok(HarnessNotifyRouteOutcome::FallbackLegacy);
        }
    };

    if let Some(existing) =
        find_event_by_external_id_in_tx(&mut tx, ctx.host_id, &ev.external_event_id).await?
    {
        if existing.owner_id != ctx.owner_id || existing.kind != ev.event_kind {
            return Err(AppError::conflict(
                "该宿主事件标识已存在但任务/操作或内容不一致",
            ));
        }
        let (kept, _) =
            merge_or_replay_event_in_tx(st, &mut tx, existing, ctx, &ev, req.attachment_id, false)
                .await?;
        tx.commit().await?;
        return Ok(controlled_task_duplicate(
            kept.task_id,
            &ev,
            kept.id,
            kept.operation_id,
        ));
    }

    let transferred_att = match req.attachment_id {
        Some(aid) => Some(
            transfer_harness_attachment_strict_in_tx(
                st,
                &mut tx,
                ctx.owner_id,
                ctx.token_id,
                aid,
                ctx.dm_id,
                ctx.agent_user_id,
            )
            .await?,
        ),
        None => None,
    };
    let artifacts = match &transferred_att {
        Some(att) => json!([att.to_artifact_json()]),
        None => json!([]),
    };

    let task_id = Uuid::new_v4();
    let initial_status = if ev.event_kind == "progress" {
        "running"
    } else {
        ev.event_kind
    };
    let display_title = if !req.title.trim().is_empty() {
        req.title.trim().chars().take(200).collect::<String>()
    } else if !req.project_label.trim().is_empty() {
        format!("{} · {}", req.harness_name, req.project_label.trim())
            .chars()
            .take(200)
            .collect()
    } else {
        format!("{} 桌面会话", req.harness_name)
    };
    let effective_host_name = if !ctx.host_name.trim().is_empty() {
        ctx.host_name.as_str()
    } else {
        req.machine_name.as_str()
    };
    let content_hash = sha256_hex_json(&json!({
        "task_id": task_id,
        "operation_id": Value::Null,
        "kind": ev.event_kind,
        "native_session_id": root_id,
        "native_turn_id": native.turn_id,
        "summary": ev.summary,
        "content": ev.full_content,
        "artifacts": artifacts,
        "payload": ev.payload,
    }));
    let occurred_at = Utc::now();

    sqlx::query(
        "INSERT INTO agent_tasks
             (id, owner_id, dm_id, host_id, host_name, task_kind, executor,
              project_id, project_name, native_project_id, work_dir, native_session_id,
              title, status, cancel_requested, approval_policy, result_summary)
         VALUES ($1, $2, $3, $4, $5, 'harness', $6, $7, $8, $9, $10, $11, $12, $13, false, 'owner', $14)",
    )
    .bind(task_id)
    .bind(ctx.owner_id)
    .bind(ctx.dm_id)
    .bind(ctx.host_id)
    .bind(effective_host_name)
    .bind(exec)
    .bind(&project_id)
    .bind(&project_name)
    .bind(&native_project_id)
    .bind(&work_dir)
    .bind(&root_id)
    .bind(&display_title)
    .bind(initial_status)
    .bind(&ev.summary)
    .execute(&mut *tx)
    .await?;

    validate_hook_native_meta(native)?;
    let event_row_id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO agent_events
             (owner_id, task_id, operation_id, host_id, external_event_id, kind,
              native_session_id, native_turn_id, summary, content, artifacts_json,
              payload_json, content_hash, occurred_at, native_dedup_key, native_presented)
         VALUES ($1, $2, NULL, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
         RETURNING id",
    )
    .bind(ctx.owner_id)
    .bind(task_id)
    .bind(ctx.host_id)
    .bind(&ev.external_event_id)
    .bind(ev.event_kind)
    .bind(&root_id)
    .bind(&native.turn_id)
    .bind(&ev.summary)
    .bind(&ev.full_content)
    .bind(&artifacts)
    .bind(&ev.payload)
    .bind(&content_hash)
    .bind(occurred_at)
    .bind(&ev.native_dedup_key)
    .bind(ev.presented_on_native)
    .fetch_one(&mut *tx)
    .await?;

    let result_json = json!({
        "event_id": event_row_id,
        "external_event_id": ev.external_event_id,
        "kind": ev.event_kind,
        "summary": ev.summary,
        "payload": ev.payload,
    });
    sqlx::query(
        "UPDATE agent_tasks
            SET last_event_id = $2,
                result_summary = $3,
                result_json = $4,
                updated_at = now()
          WHERE id = $1",
    )
    .bind(task_id)
    .bind(event_row_id)
    .bind(&ev.summary)
    .bind(&result_json)
    .execute(&mut *tx)
    .await?;

    let enqueued_input = if matches!(ev.event_kind, "completed" | "failed" | "waiting") {
        let seq = input::next_input_seq(&mut tx, ctx.owner_id).await?;
        let new_input_id = sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO agent_inputs
                 (owner_id, dm_id, seq, source_kind, source_key, message_id, batch_id, status)
             VALUES ($1, $2, $3, 'device_event', $4, NULL, NULL, 'pending')
             RETURNING id",
        )
        .bind(ctx.owner_id)
        .bind(ctx.dm_id)
        .bind(seq)
        .bind(event_row_id.to_string())
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("UPDATE agent_events SET input_id = $2 WHERE id = $1")
            .bind(event_row_id)
            .bind(new_input_id)
            .execute(&mut *tx)
            .await?;
        Some(new_input_id)
    } else {
        None
    };

    let mut immediate_art_posteds = Vec::new();
    if let Some(ref att) = transferred_att {
        artifacts::insert_agent_artifact_in_tx(
            &mut tx,
            ctx.owner_id,
            ctx.dm_id,
            task_id,
            None,
            Some(event_row_id),
            att.id,
            None,
            "hook",
            None,
            None,
        )
        .await?;
        if enqueued_input.is_none() {
            immediate_art_posteds = artifacts::deliver_pending_event_artifacts_in_tx(
                &mut tx,
                ctx.owner_id,
                ctx.dm_id,
                ctx.agent_user_id,
                event_row_id,
                None,
            )
            .await?;
        } else {
            artifacts::sync_event_artifacts_json_in_tx(&mut tx, ctx.owner_id, event_row_id).await?;
        }
    }

    tx.commit().await?;
    for p in &immediate_art_posteds {
        crate::ws::broadcast_posted(st, ctx.dm_id, p).await;
    }
    api::notify(st, &[ctx.owner_id], "personal_agent");

    Ok(HarnessNotifyRouteOutcome::ControlledTask {
        task_id,
        event_id: event_row_id,
        operation_id: None,
        duplicate: false,
        created_task: true,
        notify_decision: ev.notify_decision,
    })
}

fn map_post_err(err: WriteError) -> AppError {
    match err {
        WriteError::IdempotentHit => AppError::conflict("duplicate notice"),
        WriteError::Fail(PostError::Deny { code, message }) => match code {
            "forbidden" | "not_friends" => AppError::forbidden(message),
            "not_found" => AppError::not_found(message),
            "conflict" => AppError::conflict(message),
            _ => AppError::bad_request(message),
        },
        WriteError::Fail(PostError::Db(e)) => e.into(),
    }
}

fn format_unlocatable_notice(
    machine_name: &str,
    harness_name: &str,
    project_label: &str,
    title: &str,
    content: &str,
) -> String {
    let parts: Vec<&str> = [machine_name, harness_name, project_label, title]
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let header = if parts.is_empty() {
        "[设备通知（仅提示，未绑定可接续会话）]".to_string()
    } else {
        format!("[来自 {}（仅提示，未绑定可接续会话）]", parts.join(" · "))
    };
    let full = if content.trim().is_empty() {
        header
    } else {
        format!("{header}\n{content}")
    };
    full.chars().take(4000).collect()
}

async fn handle_source_only_notice_notify(
    st: &SharedState,
    mut tx: Transaction<'_, Postgres>,
    ctx: &ActivePaCtx,
    req: &HarnessNotifyIn,
    native: &HookNativeMeta,
    executor: Option<&str>,
) -> AppResult<HarnessNotifyRouteOutcome> {
    if !incoming_paths_within_any_scope(&ctx.snapshot, executor, native) {
        tx.rollback().await?;
        return Ok(HarnessNotifyRouteOutcome::FallbackLegacy);
    }

    let notice_decision = evaluate_device_notification_policy(DeviceNotifyPolicyInput {
        send_policy: Some(&req.send_policy),
        is_present_on_target: req.is_present_on_machine,
        is_approval: req.kind == "approval",
        is_still_pending_approval: req.kind == "approval",
        presented_on_native: false,
        force: req.force,
    });
    let client_msg_id = native.event_id.as_deref().map(|eid| {
        let digest = sha256_hex_json(&json!({ "host": ctx.host_id, "eid": eid }));
        format!("pa_notice:{}", &digest[..32])
    });

    if let Some(ref ckey) = client_msg_id {
        if let Some((existing_msg_id, existing_att_id)) = sqlx::query_as::<_, (Uuid, Option<Uuid>)>(
            "SELECT id, attachment_id FROM messages
              WHERE conversation_id = $1 AND sender_id = $2 AND client_msg_id = $3",
        )
        .bind(ctx.dm_id)
        .bind(ctx.agent_user_id)
        .bind(ckey)
        .fetch_optional(&mut *tx)
        .await?
        {
            if let Some(aid) = req.attachment_id {
                let same_att = existing_att_id == Some(aid)
                    && sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS(
                             SELECT 1 FROM attachments
                              WHERE id = $1 AND conv_id = $2 AND recalled_at IS NULL
                         )",
                    )
                    .bind(aid)
                    .bind(ctx.dm_id)
                    .fetch_one(&mut *tx)
                    .await?;
                if !same_att {
                    ensure_unreferenced_machine_attachment_in_tx(&mut tx, ctx, aid).await?;
                    return Err(AppError::conflict("同一通知事件重复提交但附件不一致"));
                }
            }
            tx.commit().await?;
            return Ok(HarnessNotifyRouteOutcome::SourceOnlyNotice {
                message_id: existing_msg_id,
                duplicate: true,
                notify_decision: notice_decision,
            });
        }
    }

    let transferred_att = match req.attachment_id {
        Some(aid) => Some(
            transfer_harness_attachment_strict_in_tx(
                st,
                &mut tx,
                ctx.owner_id,
                ctx.token_id,
                aid,
                ctx.dm_id,
                ctx.agent_user_id,
            )
            .await?,
        ),
        None => None,
    };

    let display_machine = if !ctx.host_name.trim().is_empty() {
        ctx.host_name.as_str()
    } else {
        req.machine_name.as_str()
    };
    let notice_body = format_unlocatable_notice(
        display_machine,
        &req.harness_name,
        &req.project_label,
        &req.title,
        &req.content,
    );
    let posted = domain::write_message(
        &mut tx,
        &PostMessage {
            client_msg_id: client_msg_id.as_deref(),
            attachment_id: transferred_att.as_ref().map(|a| a.id),
            notify_silent: notice_decision.silent,
            ..PostMessage::text(ctx.dm_id, ctx.agent_user_id, &notice_body)
        },
        client_msg_id.as_deref(),
    )
    .await
    .map_err(map_post_err)?;

    tx.commit().await?;
    crate::ws::broadcast_posted(st, ctx.dm_id, &posted).await;

    Ok(HarnessNotifyRouteOutcome::SourceOnlyNotice {
        message_id: posted.message.id,
        duplicate: !posted.inserted,
        notify_decision: notice_decision,
    })
}

// ---------- Public Entry Points ----------

/// 供 `POST /v1/harness/client/preflight` 判断该已配对宿主的请求是否应走个人 Agent 路径（先登记后决定是否提醒）。
pub async fn check_harness_preflight_route(
    st: &SharedState,
    owner_id: Uuid,
    host_id: Uuid,
    harness_name: Option<&str>,
) -> AppResult<bool> {
    let pa_active = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1
               FROM personal_agents pa
               JOIN users ou ON ou.id = pa.owner_id AND ou.disabled_at IS NULL
               JOIN users au ON au.id = pa.agent_user_id AND au.disabled_at IS NULL
              WHERE pa.owner_id = $1 AND pa.enabled = true
         )",
    )
    .bind(owner_id)
    .fetch_one(&st.pool)
    .await?;
    if !pa_active {
        return Ok(false);
    }
    let mut tx = st.pool.begin().await?;
    if devices::require_paired_host_operator_in_tx(&mut tx, owner_id, host_id)
        .await
        .is_err()
    {
        tx.rollback().await?;
        return Ok(false);
    }
    if let Some(exec) = harness_name.and_then(canonical_harness_executor) {
        let snap = load_owner_snapshot_in_tx(&mut tx, host_id, owner_id).await?;
        let enabled = harness_enabled_in_snapshot(&snap.harnesses_json, exec);
        tx.rollback().await?;
        return Ok(enabled);
    }
    tx.rollback().await?;
    Ok(true)
}

/// `/v1/harness/client/notify` 的统一个人 Agent 路由入口：
/// 单事务统一锁序下校验授权、开关、范围与附件归属，完成事件去重/合并/落库后再判定静默。
pub async fn ingest_harness_notify(
    st: &SharedState,
    req: HarnessNotifyIn,
) -> AppResult<HarnessNotifyRouteOutcome> {
    let native = req.native.clone().unwrap_or_default();
    validate_hook_native_meta(&native)?;

    let Some(dm_id) =
        sqlx::query_scalar::<_, Uuid>("SELECT dm_id FROM personal_agents WHERE owner_id = $1")
            .bind(req.owner_id)
            .fetch_optional(&st.pool)
            .await?
    else {
        return Ok(HarnessNotifyRouteOutcome::FallbackLegacy);
    };

    let executor = canonical_harness_executor(&req.harness_name);
    if executor == Some("antigravity")
        && native.source_runtime.as_deref() == Some("antigravity_cli")
    {
        return Ok(HarnessNotifyRouteOutcome::FallbackLegacy);
    }

    let raw_root_id = native
        .root_conversation_id
        .as_deref()
        .or(native.conversation_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let valid_root_id = match (executor, raw_root_id) {
        (Some(exec), Some(rid)) if is_valid_hook_root_id(exec, rid) => Some(rid.to_string()),
        _ => None,
    };

    let mut tx = st.pool.begin().await?;
    // 统一锁序：conversations(dm_id) -> personal_agents(owner_id) -> agent_tasks -> agent_operations / agent_events
    sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await?;

    let pa_state = sqlx::query_as::<_, (Uuid, bool, bool, bool)>(
        "SELECT pa.agent_user_id, pa.enabled,
                (ou.disabled_at IS NOT NULL), (au.disabled_at IS NOT NULL)
           FROM personal_agents pa
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
          WHERE pa.owner_id = $1
          FOR UPDATE OF pa",
    )
    .bind(req.owner_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((agent_user_id, pa_enabled, owner_disabled, agent_disabled)) = pa_state else {
        tx.rollback().await?;
        return Ok(HarnessNotifyRouteOutcome::FallbackLegacy);
    };

    let paired_host =
        devices::require_paired_host_operator_in_tx(&mut tx, req.owner_id, req.host_id).await;
    if !pa_enabled || owner_disabled || agent_disabled || paired_host.is_err() {
        if let Some(exec) = executor {
            if let Some(task) = find_existing_task_for_revoked_with_host_in_tx(
                &mut tx,
                req.owner_id,
                req.host_id,
                exec,
                valid_root_id.as_deref(),
                &native,
            )
            .await?
            {
                let root_key = valid_root_id
                    .clone()
                    .unwrap_or_else(|| format!("task:{}", task.id));
                let ev = prepare_hook_event(exec, root_key, valid_root_id, &req, &native);
                let ctx = ActivePaCtx {
                    owner_id: req.owner_id,
                    agent_user_id,
                    dm_id,
                    host_id: req.host_id,
                    token_id: req.token_id,
                    host_name: String::new(),
                    snapshot: empty_snapshot_row(),
                    pa_enabled,
                    owner_disabled,
                    agent_disabled,
                };
                return handle_revoked_existing_task_notify(
                    st,
                    tx,
                    &ctx,
                    &task,
                    &ev,
                    req.attachment_id,
                    native.turn_id.clone(),
                    native.managed_op_id,
                )
                .await;
            }
        }
        tx.rollback().await?;
        return Ok(HarnessNotifyRouteOutcome::FallbackLegacy);
    }
    let (_role, host_name, _gv) = paired_host.unwrap();
    let snapshot = load_owner_snapshot_in_tx(&mut tx, req.host_id, req.owner_id).await?;
    let ctx = ActivePaCtx {
        owner_id: req.owner_id,
        agent_user_id,
        dm_id,
        host_id: req.host_id,
        token_id: req.token_id,
        host_name,
        snapshot,
        pa_enabled,
        owner_disabled,
        agent_disabled,
    };

    if let Some(exec) = executor {
        if let Some((task, matched_managed_create)) =
            find_existing_task_in_tx(&mut tx, &ctx, exec, valid_root_id.as_deref(), &native).await?
        {
            return handle_existing_task_notify(
                st,
                tx,
                &ctx,
                &req,
                &native,
                exec,
                task,
                valid_root_id,
                matched_managed_create,
            )
            .await;
        }
        if !harness_enabled_in_snapshot(&ctx.snapshot.harnesses_json, exec) {
            tx.rollback().await?;
            return Ok(HarnessNotifyRouteOutcome::FallbackLegacy);
        }
        if let Some(root_id) = valid_root_id {
            return handle_new_manual_task_notify(st, tx, &ctx, &req, &native, exec, root_id).await;
        }
    }

    handle_source_only_notice_notify(st, tx, &ctx, &req, &native, executor).await
}

/// 当 `harness_tokens.host_id` 已清空、宿主授权/令牌已被撤销或 `acp_hosts` 已删除时，
/// `/v1/harness/client/notify` 的 `state.host_id` 为 `None`；此入口不依赖 `acp_hosts`/`acp_host_grants`/`acp_host_tokens`，
/// 直接按 `(owner_id, executor, native_session_id)` 或 `(owner_id, managed_task_id)` 匹配存在在途操作或已记录重放事件的 PA 任务，
/// 以完成停用/撤权后收尾释放与幂等去重，绝不泄漏到旧 `harness_messages`。
pub(crate) async fn try_settle_revoked_pa_hook_without_host_binding(
    st: &SharedState,
    req: HarnessNotifyIn,
) -> AppResult<HarnessNotifyRouteOutcome> {
    let native = req.native.clone().unwrap_or_default();
    validate_hook_native_meta(&native)?;

    let Some(exec) = canonical_harness_executor(&req.harness_name) else {
        return Ok(HarnessNotifyRouteOutcome::FallbackLegacy);
    };
    if exec == "antigravity" && native.source_runtime.as_deref() == Some("antigravity_cli") {
        return Ok(HarnessNotifyRouteOutcome::FallbackLegacy);
    }

    let raw_root_id = native
        .root_conversation_id
        .as_deref()
        .or(native.conversation_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let valid_root_id = raw_root_id
        .filter(|rid| is_valid_hook_root_id(exec, rid))
        .map(str::to_string);
    if valid_root_id.is_none() && native.managed_task_id.is_none() {
        return Ok(HarnessNotifyRouteOutcome::FallbackLegacy);
    }

    let Some(dm_id) =
        sqlx::query_scalar::<_, Uuid>("SELECT dm_id FROM personal_agents WHERE owner_id = $1")
            .bind(req.owner_id)
            .fetch_optional(&st.pool)
            .await?
    else {
        return Ok(HarnessNotifyRouteOutcome::FallbackLegacy);
    };

    let mut tx = st.pool.begin().await?;
    sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await?;

    let pa_state = sqlx::query_as::<_, (Uuid, bool, bool, bool)>(
        "SELECT pa.agent_user_id, pa.enabled,
                (ou.disabled_at IS NOT NULL), (au.disabled_at IS NOT NULL)
           FROM personal_agents pa
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
          WHERE pa.owner_id = $1
          FOR UPDATE OF pa",
    )
    .bind(req.owner_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((agent_user_id, pa_enabled, owner_disabled, agent_disabled)) = pa_state else {
        tx.rollback().await?;
        return Ok(HarnessNotifyRouteOutcome::FallbackLegacy);
    };

    let mut matched: Option<(ExistingTaskRow, Uuid, PreparedHookEvent)> = None;

    if let Some(ref rid) = valid_root_id {
        let candidate_ev = prepare_hook_event(exec, rid.clone(), Some(rid.clone()), &req, &native);
        let row = sqlx::query_as::<_, (Uuid, Uuid, Option<String>, Option<String>, String)>(
            "SELECT t.id, t.host_id, t.project_id, t.native_project_id, t.work_dir
               FROM agent_tasks t
              WHERE t.owner_id = $1
                AND t.executor = $2
                AND t.native_session_id = $3
                AND (
                    EXISTS (
                        SELECT 1 FROM agent_operations o
                         WHERE o.task_id = t.id
                           AND o.owner_id = t.owner_id
                           AND o.kind IN ('create', 'append')
                           AND o.status IN ('running', 'waiting')
                           AND o.receipt_at IS NOT NULL
                    )
                    OR EXISTS (
                        SELECT 1 FROM agent_events e
                         WHERE e.host_id = t.host_id
                           AND e.task_id = t.id
                           AND e.external_event_id = $4
                    )
                    OR ($5::text IS NOT NULL AND EXISTS (
                        SELECT 1 FROM agent_events e
                         WHERE e.task_id = t.id
                           AND e.native_dedup_key = $5
                    ))
                )
              ORDER BY t.updated_at DESC
              LIMIT 1
              FOR UPDATE OF t",
        )
        .bind(req.owner_id)
        .bind(exec)
        .bind(rid)
        .bind(&candidate_ev.external_event_id)
        .bind(&candidate_ev.native_dedup_key)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((id, task_host_id, project_id, native_project_id, work_dir)) = row {
            matched = Some((
                ExistingTaskRow {
                    id,
                    project_id,
                    native_project_id,
                    work_dir,
                },
                task_host_id,
                candidate_ev,
            ));
        }
    }

    if matched.is_none() {
        if let Some(mtid) = native.managed_task_id {
            let row = sqlx::query_as::<_, (Uuid, Uuid, Option<String>, Option<String>, String)>(
                "SELECT t.id, t.host_id, t.project_id, t.native_project_id, t.work_dir
                   FROM agent_tasks t
                  WHERE t.id = $1
                    AND t.owner_id = $2
                    AND t.executor = $3
                    AND ($4::text IS NULL OR t.native_session_id IS NULL OR t.native_session_id = $4)
                  FOR UPDATE OF t",
            )
            .bind(mtid)
            .bind(req.owner_id)
            .bind(exec)
            .bind(&valid_root_id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((id, task_host_id, project_id, native_project_id, work_dir)) = row {
                let root_key = valid_root_id
                    .clone()
                    .unwrap_or_else(|| format!("task:{id}"));
                let candidate_ev =
                    prepare_hook_event(exec, root_key, valid_root_id.clone(), &req, &native);
                let eligible = task_has_active_work_op_or_event_in_tx(
                    &mut tx,
                    req.owner_id,
                    task_host_id,
                    id,
                    &candidate_ev.external_event_id,
                    candidate_ev.native_dedup_key.as_deref(),
                )
                .await?;
                if eligible {
                    matched = Some((
                        ExistingTaskRow {
                            id,
                            project_id,
                            native_project_id,
                            work_dir,
                        },
                        task_host_id,
                        candidate_ev,
                    ));
                }
            }
        }
    }

    let Some((task, task_host_id, ev)) = matched else {
        tx.rollback().await?;
        return Ok(HarnessNotifyRouteOutcome::FallbackLegacy);
    };

    let ctx = ActivePaCtx {
        owner_id: req.owner_id,
        agent_user_id,
        dm_id,
        host_id: task_host_id,
        token_id: req.token_id,
        host_name: String::new(),
        snapshot: empty_snapshot_row(),
        pa_enabled,
        owner_disabled,
        agent_disabled,
    };
    handle_revoked_existing_task_notify(
        st,
        tx,
        &ctx,
        &task,
        &ev,
        req.attachment_id,
        native.turn_id.clone(),
        native.managed_op_id,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_with_roots(roots: &[&str]) -> SnapshotRow {
        SnapshotRow {
            local_tools_enabled: false,
            approval_mode: "auto_read".into(),
            default_harness: "auto".into(),
            harnesses_json: json!([{ "id": "codex", "enabled": true }]),
            projects_json: json!([]),
            capabilities_json: json!({ "allowed_roots": roots }),
        }
    }

    #[test]
    fn normalize_hook_path_handles_ascii_chinese_and_escaped_file_uris() {
        assert_eq!(
            normalize_hook_path("/workspace/project"),
            Some(("/workspace/project".into(), "/workspace/project".into()))
        );
        assert_eq!(
            normalize_hook_path(r"C:\Work\Repo\"),
            Some(("C:/Work/Repo".into(), "c:/work/repo".into()))
        );
        assert_eq!(
            normalize_hook_path("C:/项目/界面"),
            Some(("C:/项目/界面".into(), "c:/项目/界面".into()))
        );
        assert_eq!(
            normalize_hook_path(r"C:\项目\界面"),
            Some(("C:/项目/界面".into(), "c:/项目/界面".into()))
        );
        assert_eq!(
            normalize_hook_path("/home/设计/项目"),
            Some(("/home/设计/项目".into(), "/home/设计/项目".into()))
        );
        assert_eq!(
            normalize_hook_path("file:///C:/%E9%A1%B9%E7%9B%AE/%E7%95%8C%E9%9D%A2"),
            Some(("C:/项目/界面".into(), "c:/项目/界面".into()))
        );
        assert_eq!(
            normalize_hook_path("FILE:///C%3A/%E9%A1%B9%E7%9B%AE/%E7%95%8C%E9%9D%A2"),
            Some(("C:/项目/界面".into(), "c:/项目/界面".into()))
        );
        assert_eq!(
            normalize_hook_path("file:///home/%E8%AE%BE%E8%AE%A1/%E9%A1%B9%E7%9B%AE"),
            Some(("/home/设计/项目".into(), "/home/设计/项目".into()))
        );
        assert_eq!(
            normalize_hook_path("file://localhost/home/%E8%AE%BE%E8%AE%A1/%E9%A1%B9%E7%9B%AE"),
            Some(("/home/设计/项目".into(), "/home/设计/项目".into()))
        );
        assert_eq!(
            normalize_hook_path("file:///C:/项目/界面"),
            Some(("C:/项目/界面".into(), "c:/项目/界面".into()))
        );
        assert_eq!(normalize_hook_path("C:/项目/../越界"), None);
        assert_eq!(
            normalize_hook_path("file:///home/%E8%AE%BE%E8%AE%A1/../../etc/passwd"),
            None
        );
        assert_eq!(normalize_hook_path("项目/界面"), None);
    }

    #[test]
    fn resolve_manual_hook_scope_preserves_auth_for_chinese_paths_and_uris() {
        let snap = snapshot_with_roots(&["/workspace/project", "C:/授权/仓库"]);
        for raw in [
            "C:/授权/仓库/子目录",
            "file:///C:/%E6%8E%88%E6%9D%83/%E4%BB%93%E5%BA%93/%E5%AD%90%E7%9B%AE%E5%BD%95",
        ] {
            let native = HookNativeMeta {
                cwd: Some(raw.into()),
                ..Default::default()
            };
            match resolve_manual_hook_scope(&snap, "codex", &native) {
                ManualScopeResolution::Bound { work_dir, .. } => {
                    assert_eq!(work_dir, "C:/授权/仓库/子目录");
                }
                _ => panic!("expected Bound for {raw}"),
            }
        }
        for raw in [
            "C:/项目/界面",
            "/home/设计/项目",
            "file:///C:/%E9%A1%B9%E7%9B%AE/%E7%95%8C%E9%9D%A2",
            "file:///home/%E8%AE%BE%E8%AE%A1/%E9%A1%B9%E7%9B%AE",
        ] {
            let native = HookNativeMeta {
                cwd: Some(raw.into()),
                ..Default::default()
            };
            assert!(
                matches!(
                    resolve_manual_hook_scope(&snap, "codex", &native),
                    ManualScopeResolution::Unauthorized
                ),
                "expected Unauthorized for {raw}"
            );
        }
    }

    #[test]
    fn validate_existing_task_scope_enforces_toggle_and_bounds_consistently() {
        let mut snap = snapshot_with_roots(&["/workspace/project"]);
        snap.harnesses_json = json!([{ "id": "antigravity", "enabled": true }]);
        snap.projects_json = json!([{
            "id": "proj-chat",
            "name": "Chat",
            "native_harness": "antigravity",
            "native_project_id": "ag-proj-chat",
            "directories": ["/workspace/project"]
        }]);
        let task = ExistingTaskRow {
            id: Uuid::new_v4(),
            project_id: Some("proj-chat".into()),
            native_project_id: Some("ag-proj-chat".into()),
            work_dir: "/workspace/project".into(),
        };

        assert_eq!(
            validate_existing_task_scope(
                &snap,
                "antigravity",
                &task,
                &HookNativeMeta {
                    project_id: Some("ag-proj-chat".into()),
                    ..Default::default()
                },
            ),
            ExistingScopeCheck::Allowed
        );
        assert_eq!(
            validate_existing_task_scope(
                &snap,
                "antigravity",
                &task,
                &HookNativeMeta {
                    project_id: Some("ag-proj-chat".into()),
                    cwd: Some("/outside/secret".into()),
                    workspace_paths: vec!["/outside/secret".into()],
                    ..Default::default()
                },
            ),
            ExistingScopeCheck::UnauthorizedIncoming
        );
        snap.harnesses_json = json!([{ "id": "antigravity", "enabled": false }]);
        assert_eq!(
            validate_existing_task_scope(
                &snap,
                "antigravity",
                &task,
                &HookNativeMeta {
                    project_id: Some("ag-proj-chat".into()),
                    cwd: Some("/workspace/project".into()),
                    ..Default::default()
                },
            ),
            ExistingScopeCheck::HarnessDisabled
        );
    }
}
