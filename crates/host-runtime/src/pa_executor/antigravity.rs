//! Antigravity Desktop App Harness executor backed by the controlled Sidecar bridge.
//!
//! Guarantees:
//! - Never silently falls back to `agy` CLI and never creates sessions in the dedicated Sidecar project.
//! - Rejects `create` before execution (`not_started: true`, `antigravity_create_unsupported`).
//! - Verifies Sidecar installation, connection, `agentapi` availability, authorized directory/project,
//!   and stages any attachments into an authorized directory before dispatching verbatim text.
//! - Treats Sidecar `dispatched` as `running` (waiting for Hook), NEVER as `completed`.

use super::{build_outbox_event, now_rfc3339, PaOperationRow, PaOutboxEvent};
use crate::antigravity::bridge::SidecarDispatchError;
use crate::antigravity::{SidecarAttachmentSpec, SidecarJob};
use crate::daemon::HostRuntime;
use crate::pa_attachments;
use crate::pa_executor::format::{
    enforce_compact_json_budget, truncate_chars, MAX_PA_CONTENT_CHARS, MAX_PA_PAYLOAD_BYTES,
};
use crate::personal_agent::{
    is_within_roots, normalized_dir_key, PersonalAgentLocalSettings, PersonalAgentScope,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use tokio::sync::watch;

async fn wait_cancel_signal(cancel_rx: &mut watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    loop {
        if cancel_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
        if *cancel_rx.borrow() {
            return;
        }
    }
}

const CREATE_UNSUPPORTED_MSG: &str = "Antigravity 桌面 App 当前不支持通过 Sidecar 在指定已有项目下新建会话（agentapi new-conversation 无目标项目参数），任务尚未启动。请先在 Antigravity 桌面端对应项目中新建会话，收到汇报后引用该消息即可接续。";

fn dir_matches_project(work_dir_key: &str, project_dirs: &[String]) -> bool {
    project_dirs.iter().any(|d| {
        let pk = normalized_dir_key(d);
        if work_dir_key == pk {
            return true;
        }
        if pk.ends_with('/') {
            work_dir_key.starts_with(&pk)
        } else {
            work_dir_key
                .strip_prefix(&pk)
                .is_some_and(|rest| rest.starts_with('/'))
        }
    })
}

fn collect_project_context(
    settings: &PersonalAgentLocalSettings,
    work_dir: Option<&str>,
    expected_native_project_id: Option<&str>,
) -> Result<(bool, Vec<String>), (String, String)> {
    let Some(raw_wd) = work_dir.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((false, Vec::new()));
    };

    let auth_roots = settings.authorized_roots();
    if auth_roots.is_empty() {
        return Err((
            "no_authorized_directories".into(),
            "尚未配置已授权目录，任务尚未启动".into(),
        ));
    }

    let resolved = pa_attachments::resolve_harness_work_dir(raw_wd);
    let canon = resolved.canonicalize().map_err(|_| {
        (
            "path_outside_authorized_dirs".into(),
            "目标工作目录不存在或无法访问，任务尚未启动".into(),
        )
    })?;
    if !canon.is_dir()
        || crate::dirs::is_sensitive_path(&canon)
        || !is_within_roots(&canon, &auth_roots)
    {
        return Err((
            "path_outside_authorized_dirs".into(),
            "目标工作目录不在本机已授权目录范围内，任务尚未启动".into(),
        ));
    }

    let wd_key = normalized_dir_key(&crate::dirs::clean_path_str(&canon));
    let matching_projects: Vec<_> = settings
        .projects
        .iter()
        .filter(|p| {
            p.source == "manual"
                && (p.native_harness.is_none()
                    || p.native_harness.as_deref() == Some("antigravity"))
                && dir_matches_project(&wd_key, &p.directories)
        })
        .collect();

    if let Some(exp_pid) = expected_native_project_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(known) = settings.projects.iter().find(|p| {
            p.source == "manual"
                && p.native_project_id.as_deref() == Some(exp_pid)
                && (p.native_harness.is_none()
                    || p.native_harness.as_deref() == Some("antigravity"))
        }) {
            if !known.directories.is_empty() && !dir_matches_project(&wd_key, &known.directories) {
                return Err((
                    "antigravity_project_conflict".into(),
                    format!(
                        "目标项目（{exp_pid}）在本机绑定的目录与任务工作目录冲突，任务尚未启动"
                    ),
                ));
            }
        }
    }

    let mut seen = HashSet::new();
    let mut authorized_project_ids = Vec::new();
    for p in &matching_projects {
        if let Some(ref npid) = p.native_project_id {
            if seen.insert(npid.clone()) {
                authorized_project_ids.push(npid.clone());
            }
        }
    }
    let ambiguous_work_dir = matching_projects.len() > 1 || authorized_project_ids.len() > 1;
    Ok((ambiguous_work_dir, authorized_project_ids))
}

impl HostRuntime {
    fn finish_antigravity_failure(
        &self,
        scope: &PersonalAgentScope,
        op: &PaOperationRow,
        not_started: bool,
        reason_code: &str,
        summary: &str,
        extra: Value,
    ) {
        pa_attachments::cleanup_operation_attachments(&self.store, &op.operation_id);
        let mut map = match extra {
            Value::Object(m) => m,
            _ => serde_json::Map::new(),
        };
        map.insert("not_started".into(), json!(not_started));
        map.insert("reason_code".into(), json!(reason_code));
        map.insert("error_code".into(), json!(reason_code));
        map.insert("error".into(), json!(summary));
        map.insert("executor".into(), json!("antigravity"));
        let payload = enforce_compact_json_budget(Value::Object(map), MAX_PA_PAYLOAD_BYTES);
        let result_str = serde_json::to_string(&payload).ok();
        let ev = build_outbox_event(scope, op, "failed", summary, summary, payload);
        let _ = self.store.pa_finish_operation_with_event(
            scope,
            &op.operation_id,
            "failed",
            Some(summary),
            result_str.as_deref(),
            Some(reason_code),
            Some(summary),
            &ev,
        );
    }

    fn finish_antigravity_canceled_before_handoff(
        &self,
        scope: &PersonalAgentScope,
        op: &PaOperationRow,
        summary: &str,
    ) {
        pa_attachments::cleanup_operation_attachments(&self.store, &op.operation_id);
        let payload = enforce_compact_json_budget(
            json!({
                "executor": "antigravity",
                "stopped": true,
                "canceled_before_start": true,
            }),
            MAX_PA_PAYLOAD_BYTES,
        );
        let result_str = serde_json::to_string(&payload).ok();
        let ev = build_outbox_event(scope, op, "canceled", summary, "", payload);
        let _ = self.store.pa_finish_operation_with_event(
            scope,
            &op.operation_id,
            "canceled",
            Some(summary),
            result_str.as_deref(),
            None,
            None,
            &ev,
        );
    }

    pub(super) async fn execute_antigravity_operation(
        &self,
        scope: &PersonalAgentScope,
        op: &PaOperationRow,
        req_val: &Value,
        settings: &PersonalAgentLocalSettings,
        mut cancel_rx: watch::Receiver<bool>,
    ) {
        let work_dir = req_val
            .get("work_dir")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let project_id = req_val
            .get("project_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let expected_native_project_id = req_val
            .get("native_project_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        // 1. Official Antigravity Sidecar new-conversation has no target project parameter.
        if op.kind != "append" {
            self.finish_antigravity_failure(
                scope,
                op,
                true,
                "antigravity_create_unsupported",
                CREATE_UNSUPPORTED_MSG,
                json!({
                    "project_id": project_id,
                    "native_project_id": expected_native_project_id,
                    "work_dir": work_dir,
                    "advice": "请先在 Antigravity 桌面端对应项目中新建会话，收到汇报后引用该消息即可接续",
                }),
            );
            return;
        }

        // 2. Continuation requires a credible bound native root conversation ID.
        let Some(native_session_id) = op
            .native_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            self.finish_antigravity_failure(
                scope,
                op,
                true,
                "antigravity_session_missing",
                "该 Antigravity 任务尚未绑定原生桌面根会话 ID，无法安全接续，任务尚未启动。请先在 Antigravity 桌面端对应项目发起会话并引用其汇报消息。",
                json!({ "work_dir": work_dir }),
            );
            return;
        };

        // 3. Preserve verbatim instruction (including leading/trailing whitespace & indentation).
        let instruction = req_val
            .get("instruction")
            .and_then(Value::as_str)
            .unwrap_or("");
        if instruction.trim().is_empty() || instruction.contains('\0') {
            self.finish_antigravity_failure(
                scope,
                op,
                true,
                "invalid_instruction",
                "接续指令为空或包含非法字符，任务尚未启动",
                json!({ "native_session_id": native_session_id }),
            );
            return;
        }

        // 4. Verify local authorized directory and project mapping before touching Sidecar.
        let (ambiguous_work_dir, authorized_project_ids) =
            match collect_project_context(settings, work_dir, expected_native_project_id) {
                Ok(ctx) => ctx,
                Err((code, msg)) => {
                    self.finish_antigravity_failure(
                        scope,
                        op,
                        true,
                        &code,
                        &msg,
                        json!({
                            "native_session_id": native_session_id,
                            "native_project_id": expected_native_project_id,
                            "work_dir": work_dir,
                        }),
                    );
                    return;
                }
            };

        // 5. Inspect controlled Sidecar installation, connection, and agentapi health.
        let status = match self.antigravity_sidecar_status(None, Some(true)) {
            Ok(st) => st,
            Err(err) => {
                self.finish_antigravity_failure(
                    scope,
                    op,
                    true,
                    "antigravity_sidecar_not_installed",
                    &format!("无法检查 Antigravity Sidecar 状态（{err}），任务尚未启动"),
                    json!({ "native_session_id": native_session_id }),
                );
                return;
            }
        };
        if status.install_status != "installed" {
            let msg = match status.install_status.as_str() {
                "outdated" => "Chat Antigravity Sidecar 需要更新后方可使用，请先在桌面端 Hook/Sidecar 管理中更新，任务尚未启动".to_string(),
                "error" => format!("{}，任务尚未启动", status.note),
                _ => "尚未安装 Chat Antigravity Sidecar，请先在桌面端 Hook/Sidecar 管理中安装并在 Antigravity Automations 页面启用，任务尚未启动".to_string(),
            };
            self.finish_antigravity_failure(
                scope,
                op,
                true,
                "antigravity_sidecar_not_installed",
                &msg,
                json!({
                    "native_session_id": native_session_id,
                    "install_status": status.install_status,
                }),
            );
            return;
        }
        if !status.connected {
            self.finish_antigravity_failure(
                scope,
                op,
                true,
                "antigravity_sidecar_not_enabled",
                "Chat Antigravity Sidecar 尚未在 Antigravity 桌面 App 的 Automations 页面启用或未连接，任务尚未启动",
                json!({
                    "native_session_id": native_session_id,
                    "install_status": status.install_status,
                }),
            );
            return;
        }
        if !status.agentapi_available {
            let code = status
                .agentapi_error
                .as_deref()
                .unwrap_or("agentapi_unavailable");
            let msg = if code == "agentapi_wrapper_untrusted" {
                "Antigravity agentapi.bat 包装校验未通过，已拒绝经 cmd.exe 执行，任务尚未启动"
            } else {
                "Antigravity Sidecar 环境中未检测到可用的 agentapi，任务尚未启动"
            };
            self.finish_antigravity_failure(
                scope,
                op,
                true,
                code,
                msg,
                json!({ "native_session_id": native_session_id }),
            );
            return;
        }

        // 6. Stage authorized original attachments into an authorized readable path (cleanup on failure).
        let attachment_ids: Vec<String> = req_val
            .get("attachment_ids")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let staged_attachments: Vec<SidecarAttachmentSpec> = if attachment_ids.is_empty() {
            Vec::new()
        } else {
            let Some(host_token) = self
                .current_auth()
                .and_then(|a| a.host_token)
                .filter(|t| !t.trim().is_empty())
            else {
                self.finish_antigravity_failure(
                    scope,
                    op,
                    true,
                    "attachment_forbidden",
                    "宿主机缺少有效配对凭据，无法下载受限原图/附件，任务尚未启动",
                    json!({ "native_session_id": native_session_id }),
                );
                return;
            };
            let stage_res = tokio::select! {
                res = pa_attachments::stage_operation_attachments(
                    &self.store,
                    &scope.server_url,
                    &host_token,
                    &op.task_id,
                    &op.operation_id,
                    &attachment_ids,
                    work_dir,
                    settings,
                    &self.data_dir,
                ) => res,
                _ = wait_cancel_signal(&mut cancel_rx) => {
                    self.finish_antigravity_canceled_before_handoff(
                        scope,
                        op,
                        "操作在准备附件阶段已被取消",
                    );
                    return;
                }
            };
            match stage_res {
                Ok(batch) => batch
                    .files
                    .into_iter()
                    .map(|f| SidecarAttachmentSpec {
                        attachment_id: f.attachment_id,
                        file_name: f.file_name,
                        mime: f.mime,
                        size: f.size,
                        local_path: f.local_path,
                    })
                    .collect(),
                Err((code, msg)) => {
                    self.finish_antigravity_failure(
                        scope,
                        op,
                        true,
                        &code,
                        &msg,
                        json!({
                            "native_session_id": native_session_id,
                            "work_dir": work_dir,
                        }),
                    );
                    return;
                }
            }
        };

        // 7. Re-check cancel flag and live authorization right before side-effecting dispatch.
        if *cancel_rx.borrow()
            || self
                .store
                .pa_get_operation(scope, &op.operation_id)
                .ok()
                .flatten()
                .is_some_and(|(latest, _)| latest.cancel_requested)
        {
            self.finish_antigravity_canceled_before_handoff(
                scope,
                op,
                "操作在向 Antigravity 投递前已被取消",
            );
            return;
        }
        if let Err((code, msg)) = self.verify_live_execution_auth(scope, op) {
            self.finish_antigravity_failure(
                scope,
                op,
                true,
                &code,
                &msg,
                json!({ "native_session_id": native_session_id }),
            );
            return;
        }

        // 8. Dispatch exactly once via authenticated loopback Sidecar bridge.
        let delivered_attachments: Vec<Value> = staged_attachments
            .iter()
            .map(|a| {
                json!({
                    "attachment_id": a.attachment_id,
                    "file_name": a.file_name,
                    "mime": a.mime,
                    "delivery": "prompt_attachment_block",
                    "local_path": a.local_path,
                })
            })
            .collect();
        let job = SidecarJob {
            job_id: op.operation_id.clone(),
            task_id: op.task_id.clone(),
            operation_id: op.operation_id.clone(),
            kind: "append".to_string(),
            native_session_id: native_session_id.to_string(),
            expected_native_project_id: expected_native_project_id.map(str::to_string),
            expected_work_dir: work_dir.map(str::to_string),
            ambiguous_work_dir,
            authorized_project_ids,
            instruction: instruction.to_string(),
            attachments: staged_attachments,
        };

        let dispatch_fut = self.sidecar_bridge().dispatch_job(job);
        tokio::pin!(dispatch_fut);
        let dispatch_outcome = tokio::select! {
            biased;
            _ = wait_cancel_signal(&mut cancel_rx) => {
                if self.sidecar_bridge().cancel_pending_job(&op.operation_id) {
                    self.finish_antigravity_canceled_before_handoff(
                        scope,
                        op,
                        "操作在向 Antigravity Sidecar 移交前已被取消",
                    );
                    return;
                } else if self.sidecar_bridge().is_handed_off(&op.operation_id) {
                    // Already handed off to Sidecar: never drop `dispatch_fut` or fabricate canceled;
                    // mark cancel_requested and keep awaiting Sidecar's result so receipt is never lost.
                    let _ = self.store.pa_cancel_operation(scope, &op.operation_id, None);
                    dispatch_fut.await
                } else {
                    self.finish_antigravity_canceled_before_handoff(
                        scope,
                        op,
                        "操作在向 Antigravity Sidecar 移交前已被取消",
                    );
                    return;
                }
            }
            res = &mut dispatch_fut => res,
        };

        match dispatch_outcome {
            Ok(res) if res.status == "dispatched" => {
                // Dispatch receipt MUST stay `running` (waiting for desktop Hook), NEVER `completed`.
                // Preserve exact Sidecar-delivered instruction verbatim (including `[Chat Attachments]`
                // block, CRLF and indentation) in `content`, separate from 64 KiB JSON metadata budget.
                let raw_delivered = res
                    .delivered_instruction
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(instruction);
                let delivered_bytes = raw_delivered.len();
                let delivered_sha = hex::encode(Sha256::digest(raw_delivered.as_bytes()));
                let (delivered_content, delivered_truncated) =
                    truncate_chars(raw_delivered, MAX_PA_CONTENT_CHARS);
                let summary = "指令已投递至 Antigravity 桌面会话，等待桌面端执行与 Hook 回报";
                let payload = enforce_compact_json_budget(
                    json!({
                        "dispatched_to_native": true,
                        "waiting_for_hook": true,
                        "executor": "antigravity",
                        "native_session_id": native_session_id,
                        "verified_project_id": res.verified_project_id,
                        "verified_workspace_paths": res.verified_workspace_paths,
                        "attachment_count": res.attachment_paths.len(),
                        "delivered_attachments": delivered_attachments,
                        "delivered_instruction_bytes": delivered_bytes,
                        "delivered_instruction_sha256": delivered_sha,
                        "delivered_instruction_truncated": delivered_truncated,
                    }),
                    MAX_PA_PAYLOAD_BYTES,
                );
                let result_str = serde_json::to_string(&payload).ok();
                let ts = now_rfc3339();
                let ev = PaOutboxEvent {
                    event_id: format!("pa:{}:dispatched", op.operation_id),
                    server_url: scope.server_url.clone(),
                    host_id: scope.host_id.clone(),
                    account_user_id: scope.account_user_id.clone(),
                    task_id: op.task_id.clone(),
                    operation_id: op.operation_id.clone(),
                    kind: "running".to_string(),
                    native_session_id: Some(native_session_id.to_string()),
                    native_turn_id: None,
                    summary: summary.to_string(),
                    content: delivered_content,
                    artifacts_json: "[]".to_string(),
                    payload_json: payload.to_string(),
                    occurred_at: ts.clone(),
                    acked_at: None,
                    attempts: 0,
                    last_sent_at: None,
                    created_at: ts,
                };
                let _ = self.store.pa_mark_operation_dispatched(
                    scope,
                    &op.operation_id,
                    Some(summary),
                    result_str.as_deref(),
                    &ev,
                );
            }
            Ok(res) => {
                let not_started = res.status == "not_started";
                let code = res.reason_code.unwrap_or_else(|| {
                    if not_started {
                        "antigravity_not_started".to_string()
                    } else {
                        "antigravity_send_failed".to_string()
                    }
                });
                let msg = res
                    .error
                    .unwrap_or_else(|| "向 Antigravity 桌面会话投递指令失败".to_string());
                self.finish_antigravity_failure(
                    scope,
                    op,
                    not_started,
                    &code,
                    &msg,
                    json!({
                        "native_session_id": native_session_id,
                        "verified_project_id": res.verified_project_id,
                    }),
                );
            }
            Err(SidecarDispatchError::Canceled) => {
                self.finish_antigravity_canceled_before_handoff(
                    scope,
                    op,
                    "操作在向 Antigravity Sidecar 移交前已被取消",
                );
            }
            Err(SidecarDispatchError::NotConnected | SidecarDispatchError::BridgeStopped) => {
                let canceled = *cancel_rx.borrow()
                    || self
                        .store
                        .pa_get_operation(scope, &op.operation_id)
                        .ok()
                        .flatten()
                        .is_some_and(|(latest, _)| latest.cancel_requested);
                if canceled {
                    self.finish_antigravity_canceled_before_handoff(
                        scope,
                        op,
                        "操作在向 Antigravity Sidecar 移交前已被取消",
                    );
                } else {
                    self.finish_antigravity_failure(
                        scope,
                        op,
                        true,
                        "antigravity_sidecar_not_enabled",
                        "Antigravity Sidecar 已断开或未启用，任务尚未启动",
                        json!({ "native_session_id": native_session_id }),
                    );
                }
            }
            Err(SidecarDispatchError::AgentApiUnavailable { code, message }) => {
                self.finish_antigravity_failure(
                    scope,
                    op,
                    true,
                    &code,
                    &message,
                    json!({ "native_session_id": native_session_id }),
                );
            }
            Err(SidecarDispatchError::TimeoutAfterHandedOff) => {
                // Job was already handed to Sidecar: never blindly re-send; mark uncertain + waiting.
                let summary = "指令已移交 Antigravity Sidecar 但回执超时，为防止重复发送已停止重试，请在桌面端核对后告知是否继续";
                let payload = enforce_compact_json_budget(
                    json!({
                        "uncertain": true,
                        "reconcile_required": true,
                        "reconcile_reason": "antigravity_dispatch_timeout_uncertain",
                        "executor": "antigravity",
                        "native_session_id": native_session_id,
                    }),
                    MAX_PA_PAYLOAD_BYTES,
                );
                let result_str = serde_json::to_string(&payload).ok();
                let ts = now_rfc3339();
                let ev = PaOutboxEvent {
                    event_id: format!("pa:{}:uncertain", op.operation_id),
                    server_url: scope.server_url.clone(),
                    host_id: scope.host_id.clone(),
                    account_user_id: scope.account_user_id.clone(),
                    task_id: op.task_id.clone(),
                    operation_id: op.operation_id.clone(),
                    kind: "waiting".to_string(),
                    native_session_id: Some(native_session_id.to_string()),
                    native_turn_id: None,
                    summary: summary.to_string(),
                    content: summary.to_string(),
                    artifacts_json: "[]".to_string(),
                    payload_json: payload.to_string(),
                    occurred_at: ts.clone(),
                    acked_at: None,
                    attempts: 0,
                    last_sent_at: None,
                    created_at: ts,
                };
                let _ = self.store.pa_finish_operation_with_event(
                    scope,
                    &op.operation_id,
                    "uncertain",
                    Some(summary),
                    result_str.as_deref(),
                    Some("antigravity_dispatch_timeout_uncertain"),
                    Some(summary),
                    &ev,
                );
            }
            Err(SidecarDispatchError::AlreadyDispatched) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::personal_agent::PersonalAgentProject;
    use tempfile::tempdir;

    #[test]
    fn collect_project_context_fails_closed_on_empty_roots_nonexistent_and_non_dir() {
        let dir = tempdir().unwrap();
        let valid_dir = dir.path().join("workspace");
        let file_path = dir.path().join("not-a-dir.txt");
        let missing_dir = valid_dir.join("does-not-exist");
        let outside_dir = dir.path().join("outside");
        let sensitive_dir = valid_dir.join(".ssh");
        std::fs::create_dir_all(&valid_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::create_dir_all(&sensitive_dir).unwrap();
        std::fs::write(&file_path, "hello").unwrap();

        // 1. Empty authorized_roots must fail closed even when work_dir exists.
        let empty_settings = PersonalAgentLocalSettings::default();
        let err_empty = collect_project_context(
            &empty_settings,
            Some(&valid_dir.to_string_lossy()),
            None,
        )
        .unwrap_err();
        assert_eq!(err_empty.0, "no_authorized_directories");

        // Configure valid_dir as authorized root + manual project.
        let mut settings = PersonalAgentLocalSettings::default();
        settings.allowed_roots = vec![valid_dir.to_string_lossy().into_owned()];
        settings.projects = vec![PersonalAgentProject {
            id: "p1".into(),
            name: "Proj 1".into(),
            aliases: vec![],
            directories: vec![valid_dir.to_string_lossy().into_owned()],
            native_harness: Some("antigravity".into()),
            native_project_id: Some("ag-proj-1".into()),
            preferred_harness: None,
            source: "manual".into(),
        }];

        // 2. Non-existent work_dir inside authorized root must fail closed (no lexical bypass).
        let err_missing = collect_project_context(
            &settings,
            Some(&missing_dir.to_string_lossy()),
            None,
        )
        .unwrap_err();
        assert_eq!(err_missing.0, "path_outside_authorized_dirs");

        // 3. Regular file work_dir inside authorized root must fail closed.
        let inside_file = valid_dir.join("file.txt");
        std::fs::write(&inside_file, "x").unwrap();
        let err_file = collect_project_context(
            &settings,
            Some(&inside_file.to_string_lossy()),
            None,
        )
        .unwrap_err();
        assert_eq!(err_file.0, "path_outside_authorized_dirs");
        let err_outer_file = collect_project_context(
            &settings,
            Some(&file_path.to_string_lossy()),
            None,
        )
        .unwrap_err();
        assert_eq!(err_outer_file.0, "path_outside_authorized_dirs");

        // 4. Sensitive directory (.ssh) and outside directory must fail closed.
        let err_sens = collect_project_context(
            &settings,
            Some(&sensitive_dir.to_string_lossy()),
            None,
        )
        .unwrap_err();
        assert_eq!(err_sens.0, "path_outside_authorized_dirs");
        let err_outside = collect_project_context(
            &settings,
            Some(&outside_dir.to_string_lossy()),
            None,
        )
        .unwrap_err();
        assert_eq!(err_outside.0, "path_outside_authorized_dirs");

        // 5. Valid canonical directory succeeds and returns bound native project ID.
        let (ambiguous, proj_ids) = collect_project_context(
            &settings,
            Some(&valid_dir.to_string_lossy()),
            Some("ag-proj-1"),
        )
        .unwrap();
        assert!(!ambiguous);
        assert_eq!(proj_ids, vec!["ag-proj-1".to_string()]);

        // 6. Conflicting expected_native_project_id fails closed.
        settings.projects.push(PersonalAgentProject {
            id: "p2".into(),
            name: "Proj 2".into(),
            aliases: vec![],
            directories: vec![outside_dir.to_string_lossy().into_owned()],
            native_harness: Some("antigravity".into()),
            native_project_id: Some("ag-proj-2".into()),
            preferred_harness: None,
            source: "manual".into(),
        });
        let err_conflict = collect_project_context(
            &settings,
            Some(&valid_dir.to_string_lossy()),
            Some("ag-proj-2"),
        )
        .unwrap_err();
        assert_eq!(err_conflict.0, "antigravity_project_conflict");
    }

    #[tokio::test]
    async fn cancel_pending_job_without_cancel_requested_or_signal_settles_as_canceled() {
        use crate::antigravity::SIDECAR_ID;
        use crate::auth::HostAuthStore;
        use crate::daemon::HostRuntimeOptions;
        use crate::http_client_for_url;
        use crate::pa_executor::compute_pa_request_hash;
        use crate::personal_agent::HarnessTogglePatch;
        use crate::personal_agent::PersonalAgentLocalSettingsPatch;
        use std::time::Duration;
        use uuid::Uuid;

        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("host-data");
        let sandbox = dir.path().join("sandbox");
        let home_dir = dir.path().join("home");
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::create_dir_all(home_dir.join(".gemini").join("antigravity")).unwrap();

        let rt = HostRuntime::with_data_dir(
            data_dir,
            HostRuntimeOptions {
                home_dir_override: Some(home_dir.clone()),
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        let server_url = "http://127.0.0.1:3000";
        let auth = HostAuthStore {
            server_url: server_url.into(),
            host_id: Some("host-ag-cancel".into()),
            host_token: Some("chost_ag".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("AgHost".into()),
            account_user_id: Some("owner-1".into()),
        };
        rt.set_auth(auth.clone());
        rt.store
            .sync_grants_for_host(
                "host-ag-cancel",
                1,
                3600,
                &[crate::store::GrantEntry {
                    user_id: "owner-1".into(),
                    role: "owner".into(),
                }],
            )
            .unwrap();

        let scope = PersonalAgentScope::new(server_url, "host-ag-cancel", "owner-1").unwrap();
        let settings = rt
            .update_personal_agent_settings(
                &scope,
                PersonalAgentLocalSettingsPatch {
                    local_tools_enabled: Some(true),
                    approval_mode: Some("allow_all".into()),
                    allowed_roots: Some(vec![sandbox.to_string_lossy().into_owned()]),
                    harnesses: Some(vec![HarnessTogglePatch {
                        id: "antigravity".into(),
                        enabled: Some(true),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
            )
            .unwrap();

        let ag_port = rt.sidecar_bridge().ensure_started().await.unwrap();
        rt.install_antigravity_sidecar(Some(&home_dir), Some(true))
            .await
            .unwrap();
        let bridge_desc: Value = serde_json::from_str(
            &std::fs::read_to_string(rt.sidecar_bridge().config_path()).unwrap(),
        )
        .unwrap();
        let ag_secret = bridge_desc["secret"].as_str().unwrap().to_string();
        let ag_client = http_client_for_url(&format!("http://127.0.0.1:{ag_port}"));
        let hb_res = ag_client
            .post(format!("http://127.0.0.1:{ag_port}/sidecar/heartbeat"))
            .bearer_auth(&ag_secret)
            .json(&json!({
                "sidecar_id": SIDECAR_ID,
                "sidecar_version": "1",
                "agentapi_available": true,
                "agentapi_mode": "direct"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(hb_res.status().as_u16(), 200);

        let task_id = Uuid::new_v4().to_string();
        let op_id = Uuid::new_v4().to_string();
        let req_val = json!({
            "task_id": task_id,
            "kind": "append",
            "task_kind": "harness",
            "executor": "antigravity",
            "work_dir": sandbox.to_string_lossy(),
            "native_session_id": "conv-ag-1",
            "instruction": "continue task",
            "params": {},
            "attachment_ids": []
        });
        rt.store
            .pa_submit_operation(
                &scope,
                &op_id,
                &task_id,
                "append",
                "harness",
                "antigravity",
                &compute_pa_request_hash(&req_val),
                &req_val.to_string(),
                Some("conv-ag-1"),
                None,
                None,
                true,
            )
            .unwrap();
        let op = rt.store.pa_claim_for_execution(&scope, &op_id).unwrap().unwrap();

        // Keep `cancel_requested == 0` in DB and never fire `cancel_tx`: only call `cancel_pending_job`.
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let rt_exec = rt.clone();
        let scope_exec = scope.clone();
        let op_exec = op.clone();
        let req_exec = req_val.clone();
        let settings_exec = settings.clone();
        let exec_handle = tokio::spawn(async move {
            rt_exec
                .execute_antigravity_operation(&scope_exec, &op_exec, &req_exec, &settings_exec, cancel_rx)
                .await;
        });

        // Wait until `dispatch_job` has queued the job and `cancel_pending_job` removes it pre-handoff
        tokio::time::timeout(Duration::from_secs(3), async {
            while !rt.sidecar_bridge().cancel_pending_job(&op_id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cancel_pending_job should remove queued job");

        exec_handle.await.unwrap();

        let (row, ev) = rt.store.pa_get_operation(&scope, &op_id).unwrap().unwrap();
        assert_eq!(row.status, "canceled");
        let ev = ev.expect("expected canceled outbox event");
        assert_eq!(ev.kind, "canceled");
        let payload: Value = serde_json::from_str(&ev.payload_json).unwrap();
        assert_eq!(payload["canceled_before_start"], true);
        assert_eq!(payload["stopped"], true);

        rt.shutdown_all().await;
    }

    #[tokio::test]
    async fn m26_cancel_after_sidecar_poll_awaits_dispatch_and_records_receipt() {
        use crate::antigravity::SIDECAR_ID;
        use crate::auth::HostAuthStore;
        use crate::daemon::HostRuntimeOptions;
        use crate::http_client_for_url;
        use crate::pa_executor::compute_pa_request_hash;
        use crate::personal_agent::HarnessTogglePatch;
        use crate::personal_agent::PersonalAgentLocalSettingsPatch;
        use std::time::Duration;
        use uuid::Uuid;

        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("host-data");
        let sandbox = dir.path().join("sandbox");
        let home_dir = dir.path().join("home");
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::create_dir_all(home_dir.join(".gemini").join("antigravity")).unwrap();

        let rt = HostRuntime::with_data_dir(
            data_dir,
            HostRuntimeOptions {
                home_dir_override: Some(home_dir.clone()),
                ..HostRuntimeOptions::default()
            },
        )
        .unwrap();
        let server_url = "http://127.0.0.1:3000";
        let auth = HostAuthStore {
            server_url: server_url.into(),
            host_id: Some("host-ag-handoff".into()),
            host_token: Some("chost_ag_h".into()),
            access_token: String::new(),
            refresh_token: None,
            host_name: Some("AgHandoffHost".into()),
            account_user_id: Some("owner-1".into()),
        };
        rt.set_auth(auth);
        rt.store
            .sync_grants_for_host(
                "host-ag-handoff",
                1,
                3600,
                &[crate::store::GrantEntry {
                    user_id: "owner-1".into(),
                    role: "owner".into(),
                }],
            )
            .unwrap();

        let scope = PersonalAgentScope::new(server_url, "host-ag-handoff", "owner-1").unwrap();
        let settings = rt
            .update_personal_agent_settings(
                &scope,
                PersonalAgentLocalSettingsPatch {
                    local_tools_enabled: Some(true),
                    approval_mode: Some("allow_all".into()),
                    allowed_roots: Some(vec![sandbox.to_string_lossy().into_owned()]),
                    harnesses: Some(vec![HarnessTogglePatch {
                        id: "antigravity".into(),
                        enabled: Some(true),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
            )
            .unwrap();

        let ag_port = rt.sidecar_bridge().ensure_started().await.unwrap();
        rt.install_antigravity_sidecar(Some(&home_dir), Some(true))
            .await
            .unwrap();
        let bridge_desc: Value = serde_json::from_str(
            &std::fs::read_to_string(rt.sidecar_bridge().config_path()).unwrap(),
        )
        .unwrap();
        let ag_secret = bridge_desc["secret"].as_str().unwrap().to_string();
        let ag_client = http_client_for_url(&format!("http://127.0.0.1:{ag_port}"));
        let hb_res = ag_client
            .post(format!("http://127.0.0.1:{ag_port}/sidecar/heartbeat"))
            .bearer_auth(&ag_secret)
            .json(&json!({
                "sidecar_id": SIDECAR_ID,
                "sidecar_version": "1",
                "agentapi_available": true,
                "agentapi_mode": "direct"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(hb_res.status().as_u16(), 200);

        let task_id = Uuid::new_v4().to_string();
        let op_id = Uuid::new_v4().to_string();
        let req_val = json!({
            "task_id": task_id,
            "kind": "append",
            "task_kind": "harness",
            "executor": "antigravity",
            "work_dir": sandbox.to_string_lossy(),
            "native_session_id": "conv-ag-handoff",
            "instruction": "continue handed off task",
            "params": {},
            "attachment_ids": []
        });
        rt.store
            .pa_submit_operation(
                &scope,
                &op_id,
                &task_id,
                "append",
                "harness",
                "antigravity",
                &compute_pa_request_hash(&req_val),
                &req_val.to_string(),
                Some("conv-ag-handoff"),
                None,
                None,
                true,
            )
            .unwrap();
        let op = rt.store.pa_claim_for_execution(&scope, &op_id).unwrap().unwrap();

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let rt_exec = rt.clone();
        let scope_exec = scope.clone();
        let op_exec = op.clone();
        let req_exec = req_val.clone();
        let settings_exec = settings.clone();
        let mut exec_handle = tokio::spawn(async move {
            rt_exec
                .execute_antigravity_operation(&scope_exec, &op_exec, &req_exec, &settings_exec, cancel_rx)
                .await;
        });

        // Sidecar polls the job -> handed_to_sidecar becomes true while dispatch_job awaits /sidecar/result.
        let poll_resp: Value = ag_client
            .post(format!("http://127.0.0.1:{ag_port}/sidecar/poll"))
            .bearer_auth(&ag_secret)
            .json(&json!({ "sidecar_id": SIDECAR_ID, "agentapi_available": true }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(poll_resp["job"]["operation_id"], op_id);
        assert!(rt.sidecar_bridge().is_handed_off(&op_id));

        // Cancel fires AFTER poll while dispatch_job is awaiting /sidecar/result.
        let _ = cancel_tx.send(true);
        tokio::select! {
            _ = &mut exec_handle => panic!("execute_antigravity_operation must NOT drop dispatch_fut after handoff"),
            _ = tokio::time::sleep(Duration::from_millis(60)) => {}
        }

        // Now Sidecar posts /sidecar/result with `dispatched` -> must be recorded truthfully!
        let res_resp = ag_client
            .post(format!("http://127.0.0.1:{ag_port}/sidecar/result"))
            .bearer_auth(&ag_secret)
            .json(&json!({
                "job_id": op_id,
                "task_id": task_id,
                "operation_id": op_id,
                "native_session_id": "conv-ag-handoff",
                "status": "dispatched",
                "delivered_instruction": "continue handed off task",
                "attachment_paths": []
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res_resp.status().as_u16(), 200);

        exec_handle.await.unwrap();

        let (row, ev) = rt.store.pa_get_operation(&scope, &op_id).unwrap().unwrap();
        assert_eq!(row.status, "running");
        assert!(row.cancel_requested);
        let result_val: Value = serde_json::from_str(row.result_json.as_deref().unwrap()).unwrap();
        assert_eq!(result_val["dispatched_to_native"], true);

        let ev = ev.expect("expected dispatched outbox receipt");
        assert_eq!(ev.event_id, format!("pa:{op_id}:dispatched"));
        assert_eq!(ev.kind, "running");
        let ev_payload: Value = serde_json::from_str(&ev.payload_json).unwrap();
        assert_eq!(ev_payload["dispatched_to_native"], true);

        rt.shutdown_all().await;
    }
}
