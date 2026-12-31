//! 受控 Harness Hook 原生会话关联核心：
//! - 将已配对且具备 owner/operator 授权的宿主机通过受控 Hook 上报的原生根/子会话、项目、工作目录
//!   关联到 `agent_tasks` / `agent_events` 并入队 `device_event` 主动汇报。
//! - 严格隔离 Antigravity 桌面 App (`antigravity`) 与 CLI (`antigravity-cli`)，绝不把 CLI 根会话当作桌面会话。
//! - 外部 Hook/MCP 数据仅作资料与事件，绝不自动提升执行授权、开启未授权 Harness 或新增授权目录。
//! - 同目录多项目、无 `projectId` 且目录歧义时不猜测最近会话，明确保留待澄清信号。

use super::devices;
use super::dispatcher;
use super::input;
use super::task_events::{ingest_host_task_event, HostTaskEventIn};
use super::tasks::{
    harness_enabled_in_snapshot, load_owner_snapshot_in_tx, normalize_host_path_key,
    path_within_any_root, sha256_hex_json, SnapshotRow,
};
use crate::api;
use crate::error::AppResult;
use crate::state::SharedState;
use chrono::Utc;
use serde_json::{json, Value};
use uuid::Uuid;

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
}

#[derive(Debug, Clone)]
pub struct HarnessHookEventIn {
    pub owner_id: Uuid,
    pub host_id: Uuid,
    pub machine_name: String,
    pub kind: String, // done | question | approval
    pub harness_name: String,
    pub project_label: String,
    pub title: String,
    pub content: String,
    pub native: HookNativeMeta,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookIngestOutcome {
    IgnoredUnknownHarness,
    IgnoredCliSession,
    IgnoredNoIdentity,
    IgnoredPersonalAgentInactive,
    IgnoredHarnessDisabled,
    IgnoredUnauthorizedScope,
    ProjectConflict,
    Ingested {
        task_id: Uuid,
        event_id: Uuid,
        operation_id: Option<Uuid>,
        duplicate: bool,
        created_task: bool,
    },
}

fn canonical_harness_executor(raw: &str) -> Option<&'static str> {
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

#[derive(Clone)]
struct AuthSnapshotProject {
    id: String,
    name: String,
    directories: Vec<String>,
    native_project_id: Option<String>,
}

fn authorized_projects_for_executor(
    snapshot: &SnapshotRow,
    executor: &str,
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
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if native_harness.is_some() && native_harness.as_deref() != Some(executor) {
            continue;
        }
        let id = p
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let name = p
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let directories = p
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
            .unwrap_or_default();
        let native_project_id = p
            .get("native_project_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        out.push(AuthSnapshotProject {
            id,
            name,
            directories,
            native_project_id,
        });
    }
    out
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

fn resolve_manual_hook_scope(
    snapshot: &SnapshotRow,
    executor: &str,
    native: &HookNativeMeta,
) -> ManualScopeResolution {
    let projects = authorized_projects_for_executor(snapshot, executor);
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
            let wd = hook_dirs.first().map(|(d, _)| d.clone()).unwrap_or_default();
            return ManualScopeResolution::Ambiguous {
                work_dir: wd,
                candidates,
            };
        }

        // Hook 上报的 projectId 未登记在 projects 中：只有其目录明确落在 allowed_roots 且不与该目录已有其他原生项目冲突时才允许绑定。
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

    // Hook 未携带 projectId：仅能根据已授权的唯一目录映射核对，同目录多项目必须标记歧义供澄清，绝不猜测。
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

fn build_hook_external_event_id(
    executor: &str,
    root_id: &str,
    child_id: Option<&str>,
    req: &HarnessHookEventIn,
    is_failed: bool,
) -> String {
    if let Some(ref eid) = req.native.event_id {
        let digest = sha256_hex_json(&json!({
            "ex": executor,
            "root": root_id,
            "eid": eid,
        }));
        return format!("hook:{executor}:e:{}", &digest[..32]);
    }
    if req.kind == "approval" {
        if let Some(ref aid) = req.native.approval_id {
            let digest = sha256_hex_json(&json!({
                "ex": executor,
                "root": root_id,
                "child": child_id,
                "aid": aid,
            }));
            return format!("hook:{executor}:a:{}", &digest[..32]);
        }
    }
    if let Some(ref tid) = req.native.turn_id {
        let digest = sha256_hex_json(&json!({
            "ex": executor,
            "root": root_id,
            "child": child_id,
            "turn": tid,
            "kind": req.kind,
            "failed": is_failed,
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

pub async fn ingest_harness_hook_event(
    st: &SharedState,
    req: HarnessHookEventIn,
) -> AppResult<HookIngestOutcome> {
    let Some(executor) = canonical_harness_executor(&req.harness_name) else {
        return Ok(HookIngestOutcome::IgnoredUnknownHarness);
    };

    // 全局 ~/.gemini/config/hooks.json 由桌面与 CLI 共用，绝不把 antigravity-cli 根会话当作桌面会话。
    if executor == "antigravity"
        && req.native.source_runtime.as_deref() == Some("antigravity_cli")
    {
        return Ok(HookIngestOutcome::IgnoredCliSession);
    }

    let Some(root_id) = req
        .native
        .root_conversation_id
        .as_deref()
        .or(req.native.conversation_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return Ok(HookIngestOutcome::IgnoredNoIdentity);
    };
    if !is_valid_hook_root_id(executor, &root_id) {
        return Ok(HookIngestOutcome::IgnoredNoIdentity);
    }

    let is_child_session = req.native.root_conversation_id.is_some()
        && req.native.conversation_id.is_some()
        && req.native.root_conversation_id != req.native.conversation_id;
    let child_conversation_id = is_child_session
        .then(|| req.native.conversation_id.clone())
        .flatten();
    let is_failed = req.native.failed == Some(true);
    let event_kind = if matches!(req.kind.as_str(), "approval" | "question") {
        "waiting"
    } else if is_child_session {
        // 子会话完成保留子来源，不提前结束根操作。
        "progress"
    } else if is_failed {
        "failed"
    } else {
        "completed"
    };

    let full_content = req
        .native
        .full_text
        .as_deref()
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
        &root_id,
        child_conversation_id.as_deref(),
        &req,
        is_failed,
    );

    let mut payload_map = serde_json::Map::new();
    payload_map.insert("source".into(), json!("hook"));
    payload_map.insert("executor".into(), json!(executor));
    payload_map.insert("harness_kind".into(), json!(req.kind));
    payload_map.insert("root_conversation_id".into(), json!(root_id));
    if let Some(ref cid) = req.native.conversation_id {
        payload_map.insert("conversation_id".into(), json!(cid));
    }
    payload_map.insert("is_child_session".into(), json!(is_child_session));
    if let Some(ref child_id) = child_conversation_id {
        payload_map.insert("child_conversation_id".into(), json!(child_id));
    }
    if let Some(ref pid) = req.native.project_id {
        payload_map.insert("native_project_id".into(), json!(pid));
    }
    if !req.native.workspace_paths.is_empty() {
        payload_map.insert("workspace_paths".into(), json!(req.native.workspace_paths));
    }
    if let Some(ref cwd) = req.native.cwd {
        payload_map.insert("cwd".into(), json!(cwd));
    }
    if let Some(ref tid) = req.native.turn_id {
        payload_map.insert("turn_id".into(), json!(tid));
    }
    if let Some(ref eid) = req.native.event_id {
        payload_map.insert("hook_event_id".into(), json!(eid));
    }
    if let Some(ref aid) = req.native.approval_id {
        payload_map.insert("approval_id".into(), json!(aid));
    }
    if let Some(ref ts) = req.native.text_status {
        payload_map.insert("text_status".into(), json!(ts));
    }
    if let Some(ref rt) = req.native.source_runtime {
        payload_map.insert("source_runtime".into(), json!(rt));
    }
    if req.kind == "approval" {
        payload_map.insert("approval_required".into(), json!(true));
        if executor == "antigravity" {
            payload_map.insert("approval_callback_supported".into(), json!(false));
            payload_map.insert("native_ui_required".into(), json!(true));
            payload_map.insert(
                "advice".into(),
                json!("Antigravity 桌面 App 当前没有可用的远程审批回传协议，请在 Antigravity 桌面界面直接处理"),
            );
        }
    }

    // 查当前主人是否启用了个人 Agent；未启用直接忽略（不影响旧机器频道通知）。
    let dm_id = match sqlx::query_scalar::<_, Uuid>(
        "SELECT dm_id FROM personal_agents WHERE owner_id = $1",
    )
    .bind(req.owner_id)
    .fetch_optional(&st.pool)
    .await?
    {
        Some(id) => id,
        None => return Ok(HookIngestOutcome::IgnoredPersonalAgentInactive),
    };

    // 事务内以统一锁序定位或创建该原生根会话对应的 TaskID。
    let mut tx = st.pool.begin().await?;
    sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await?;
    let pa_state = sqlx::query_as::<_, (bool, bool, bool)>(
        "SELECT pa.enabled, (ou.disabled_at IS NOT NULL), (au.disabled_at IS NOT NULL)
           FROM personal_agents pa
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
          WHERE pa.owner_id = $1
          FOR UPDATE OF pa",
    )
    .bind(req.owner_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((pa_enabled, owner_disabled, agent_disabled)) = pa_state else {
        tx.rollback().await?;
        return Ok(HookIngestOutcome::IgnoredPersonalAgentInactive);
    };
    if !pa_enabled || owner_disabled || agent_disabled {
        tx.rollback().await?;
        return Ok(HookIngestOutcome::IgnoredPersonalAgentInactive);
    }

    let host_name = match devices::require_paired_host_operator_in_tx(
        &mut tx,
        req.owner_id,
        req.host_id,
    )
    .await
    {
        Ok((_role, name, _gv)) => name,
        Err(_) => {
            tx.rollback().await?;
            return Ok(HookIngestOutcome::IgnoredUnauthorizedScope);
        }
    };
    let snapshot = load_owner_snapshot_in_tx(&mut tx, req.host_id, req.owner_id).await?;

    // 1. 尝试按 (owner_id, host_id, executor, native_session_id) 查找已绑定任务。
    let existing_task = sqlx::query_as::<_, (Uuid, Option<String>, Option<String>)>(
        "SELECT id, project_id, native_project_id
           FROM agent_tasks
          WHERE owner_id = $1
            AND host_id = $2
            AND executor = $3
            AND native_session_id = $4
          FOR UPDATE",
    )
    .bind(req.owner_id)
    .bind(req.host_id)
    .bind(executor)
    .bind(&root_id)
    .fetch_optional(&mut *tx)
    .await?;

    if let Some((task_id, bound_project_id, bound_native_project_id)) = existing_task {
        // 核对原生项目归属，防止同目录双项目或错误项目回报污染已有任务。
        if let (Some(ref bound_npid), Some(ref hook_npid)) =
            (&bound_native_project_id, &req.native.project_id)
        {
            if bound_npid != hook_npid {
                tx.rollback().await?;
                return Ok(HookIngestOutcome::ProjectConflict);
            }
        }
        // 仅在原任务尚无 native_project_id 且 Hook 上报的 projectId 已在宿主授权项目清单中确认时才补全。
        if bound_native_project_id.is_none() {
            if let Some(ref hook_npid) = req.native.project_id {
                let projects = authorized_projects_for_executor(&snapshot, executor);
                if let Some(proj) = projects
                    .iter()
                    .find(|p| p.native_project_id.as_deref() == Some(hook_npid.as_str()))
                {
                    let matches_bound = bound_project_id.is_none()
                        || bound_project_id.as_deref() == Some(proj.id.as_str());
                    if matches_bound {
                        let _ = sqlx::query(
                            "UPDATE agent_tasks
                                SET project_id = COALESCE(project_id, $2),
                                    project_name = COALESCE(project_name, $3),
                                    native_project_id = $4,
                                    updated_at = now()
                              WHERE id = $1",
                        )
                        .bind(task_id)
                        .bind((!proj.id.is_empty()).then_some(proj.id.as_str()))
                        .bind((!proj.name.is_empty()).then_some(proj.name.as_str()))
                        .bind(hook_npid)
                        .execute(&mut *tx)
                        .await;
                    }
                }
            }
        }

        // 查找当前在途且已由宿主接单的工作操作（running 或 waiting）。
        let active_op_id = sqlx::query_scalar::<_, Uuid>(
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
        .bind(req.owner_id)
        .fetch_optional(&mut *tx)
        .await?;

        tx.commit().await?;

        let ingested = ingest_host_task_event(
            st,
            req.host_id,
            HostTaskEventIn {
                task_id,
                operation_id: active_op_id,
                external_event_id,
                kind: event_kind.to_string(),
                native_session_id: Some(root_id),
                native_turn_id: req.native.turn_id,
                summary: summary.clone(),
                content: full_content,
                artifacts: json!([]),
                payload: Value::Object(payload_map),
                occurred_at: Some(Utc::now()),
            },
        )
        .await?;

        // 若该 Hook 将在途操作推进至终态，立即通知宿主收口并清理临时附件。
        if let Some(op_id) = active_op_id {
            if matches!(event_kind, "completed" | "failed" | "canceled") {
                dispatcher::notify_host_operation_settled(
                    st,
                    req.host_id,
                    task_id,
                    op_id,
                    event_kind,
                    Some(&summary),
                );
            }
        }

        return Ok(HookIngestOutcome::Ingested {
            task_id,
            event_id: ingested.event.id,
            operation_id: active_op_id,
            duplicate: ingested.duplicate,
            created_task: false,
        });
    }

    // 2. 首次由桌面端手动发起的原生根会话：绝不绕过本机 Harness 开关或授权目录边界！
    if !harness_enabled_in_snapshot(&snapshot.harnesses_json, executor) {
        tx.rollback().await?;
        return Ok(HookIngestOutcome::IgnoredHarnessDisabled);
    }

    let (project_id, project_name, native_project_id, work_dir) =
        match resolve_manual_hook_scope(&snapshot, executor, &req.native) {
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
                payload_map.insert("project_ambiguous".into(), json!(true));
                payload_map.insert("candidate_projects".into(), Value::Array(candidates));
                payload_map.insert(
                    "advice".into(),
                    json!("该工作目录对应多个已授权项目且 Hook 未提供 projectId，继续前请向主人确认具体项目"),
                );
                (None, None, None, work_dir)
            }
            ManualScopeResolution::ProjectConflict => {
                tx.rollback().await?;
                return Ok(HookIngestOutcome::ProjectConflict);
            }
            ManualScopeResolution::Unauthorized => {
                tx.rollback().await?;
                return Ok(HookIngestOutcome::IgnoredUnauthorizedScope);
            }
        };

    // 先检查事件去重（避免重复创建或重复事件）。
    if let Some((ex_ev_id, ex_task_id)) = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT id, task_id
           FROM agent_events
          WHERE host_id = $1 AND external_event_id = $2",
    )
    .bind(req.host_id)
    .bind(&external_event_id)
    .fetch_optional(&mut *tx)
    .await?
    {
        tx.rollback().await?;
        return Ok(HookIngestOutcome::Ingested {
            task_id: ex_task_id,
            event_id: ex_ev_id,
            operation_id: None,
            duplicate: true,
            created_task: false,
        });
    }

    let task_id = Uuid::new_v4();
    let initial_status = if event_kind == "progress" {
        "running"
    } else {
        event_kind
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
    let effective_host_name = if !host_name.trim().is_empty() {
        host_name
    } else {
        req.machine_name
    };
    let payload_val = Value::Object(payload_map);
    let content_hash = sha256_hex_json(&json!({
        "task_id": task_id,
        "operation_id": Value::Null,
        "kind": event_kind,
        "native_session_id": root_id,
        "native_turn_id": req.native.turn_id,
        "summary": summary,
        "content": full_content,
        "artifacts": [],
        "payload": payload_val,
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
    .bind(req.owner_id)
    .bind(dm_id)
    .bind(req.host_id)
    .bind(&effective_host_name)
    .bind(executor)
    .bind(&project_id)
    .bind(&project_name)
    .bind(&native_project_id)
    .bind(&work_dir)
    .bind(&root_id)
    .bind(&display_title)
    .bind(initial_status)
    .bind(&summary)
    .execute(&mut *tx)
    .await?;

    let event_row_id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO agent_events
             (owner_id, task_id, operation_id, host_id, external_event_id, kind,
              native_session_id, native_turn_id, summary, content, artifacts_json,
              payload_json, content_hash, occurred_at)
         VALUES ($1, $2, NULL, $3, $4, $5, $6, $7, $8, $9, '[]'::jsonb, $10, $11, $12)
         RETURNING id",
    )
    .bind(req.owner_id)
    .bind(task_id)
    .bind(req.host_id)
    .bind(&external_event_id)
    .bind(event_kind)
    .bind(&root_id)
    .bind(&req.native.turn_id)
    .bind(&summary)
    .bind(&full_content)
    .bind(&payload_val)
    .bind(&content_hash)
    .bind(occurred_at)
    .fetch_one(&mut *tx)
    .await?;

    let result_json = json!({
        "event_id": event_row_id,
        "external_event_id": external_event_id,
        "kind": event_kind,
        "summary": summary,
        "payload": payload_val,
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
    .bind(&summary)
    .bind(&result_json)
    .execute(&mut *tx)
    .await?;

    if matches!(event_kind, "completed" | "failed" | "waiting") {
        let seq = input::next_input_seq(&mut tx, req.owner_id).await?;
        let new_input_id = sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO agent_inputs
                 (owner_id, dm_id, seq, source_kind, source_key, message_id, batch_id, status)
             VALUES ($1, $2, $3, 'device_event', $4, NULL, NULL, 'pending')
             RETURNING id",
        )
        .bind(req.owner_id)
        .bind(dm_id)
        .bind(seq)
        .bind(event_row_id.to_string())
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("UPDATE agent_events SET input_id = $2 WHERE id = $1")
            .bind(event_row_id)
            .bind(new_input_id)
            .execute(&mut *tx)
            .await?;
    }

    tx.commit().await?;
    api::notify(st, &[req.owner_id], "personal_agent");

    Ok(HookIngestOutcome::Ingested {
        task_id,
        event_id: event_row_id,
        operation_id: None,
        duplicate: false,
        created_task: true,
    })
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
        // ASCII Windows & Unix paths
        assert_eq!(
            normalize_hook_path("/workspace/project"),
            Some(("/workspace/project".into(), "/workspace/project".into()))
        );
        assert_eq!(
            normalize_hook_path(r"C:\Work\Repo\"),
            Some(("C:/Work/Repo".into(), "c:/work/repo".into()))
        );

        // Multi-byte UTF-8 paths whose byte index 7 falls inside a Chinese character (previously panicked)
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

        // Escaped & uppercase file:// URIs (Windows drive, %3A drive, localhost host, Unix)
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

        // Traversal & relative paths remain rejected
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

        // Authorized Chinese path via raw path and percent-escaped file URI both bind cleanly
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

        // Unauthorized Chinese Windows/Unix paths & escaped file URIs ignore cleanly without panic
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
}
