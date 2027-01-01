//! 个人 Agent 新任务 Harness 入口选择策略：
//! 严格按优先级：
//!   1. 主人本次明确指定（不可用时拒绝并说明原因，绝不静默切换）
//!   2. 已唯一定位的项目偏好（project.preferred_harness）
//!   3. 本机默认（host snapshot.default_harness）
//!   4. 该主人的全局默认（personal_agents.default_harness）
//!   5. 自动结合可用能力（附件能力、实测可用性、确定性次序）
//! 续聊操作（append）不经过本模块，始终严格锁定原任务会话。

use super::tasks::{SnapshotProject, SnapshotRow, HARNESS_EXECUTORS};
use crate::error::{AppError, AppResult};
use axum::http::StatusCode;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HarnessCapabilityInfo {
    pub id: String,
    pub enabled: bool,
    pub available: Option<bool>,
    pub supports_create: bool,
    pub capabilities: Vec<String>,
    pub unavailable_code: Option<String>,
    pub unavailable_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SelectedHarness {
    pub executor: String,
    pub source: &'static str,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AttachmentHints {
    pub has_any: bool,
    pub has_image: bool,
}

pub(crate) fn parse_harness_capabilities(harnesses_json: &Value) -> Vec<HarnessCapabilityInfo> {
    let Some(arr) = harnesses_json.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for h in arr {
        let Some(id) = h
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| HARNESS_EXECUTORS.contains(s))
        else {
            continue;
        };
        let enabled = h.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        let available = h.get("available").and_then(Value::as_bool);
        let capabilities: Vec<String> = h
            .get("capabilities")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let supports_create = h
            .get("supports_create")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| {
                id != "antigravity" && !capabilities.iter().any(|c| c == "continue_only")
            });
        let unavailable_code = h
            .get("unavailable_code")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let unavailable_reason = h
            .get("unavailable_reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        out.push(HarnessCapabilityInfo {
            id: id.to_string(),
            enabled,
            available,
            supports_create,
            capabilities,
            unavailable_code,
            unavailable_reason,
        });
    }
    out
}

fn is_candidate_for_auto_create(
    info: &HarnessCapabilityInfo,
    project_native_harness: Option<&str>,
) -> bool {
    if !info.enabled || !info.supports_create || info.available == Some(false) {
        return false;
    }
    if let Some(nh) = project_native_harness {
        if nh != info.id {
            return false;
        }
    }
    true
}

fn has_image_capability(info: &HarnessCapabilityInfo) -> bool {
    if !info.capabilities.is_empty() {
        return info.capabilities.iter().any(|c| c == "image_attachments");
    }
    matches!(info.id.as_str(), "pi" | "codex")
}

fn has_file_capability(info: &HarnessCapabilityInfo) -> bool {
    if !info.capabilities.is_empty() {
        return info
            .capabilities
            .iter()
            .any(|c| c == "file_attachments" || c == "image_attachments");
    }
    matches!(info.id.as_str(), "pi" | "deepseek" | "claude" | "codex")
}

fn default_tie_rank(id: &str) -> u8 {
    match id {
        "codex" => 4,
        "claude" => 3,
        "pi" => 2,
        "deepseek" => 1,
        _ => 0,
    }
}

fn unavailable_detail(info: &HarnessCapabilityInfo) -> String {
    if let Some(ref reason) = info.unavailable_reason {
        return reason.clone();
    }
    match info.unavailable_code.as_deref() {
        Some("cli_not_installed") => format!("本机未安装 {} CLI", info.id),
        Some("missing_native_login") => format!("{} 缺少本机原生登录", info.id),
        Some("cli_wrapper_untrusted") => format!("{} 启动包装校验未通过", info.id),
        Some(code) => format!("不可用（{code}）"),
        None if !info.supports_create => "该入口不支持在已有项目下新建会话".to_string(),
        None => "当前不可用".to_string(),
    }
}

/// 按既定 5 级顺序为新建 Harness 任务选择执行入口。
pub(crate) fn select_harness_for_new_task(
    explicit_executor: Option<&str>,
    project: Option<&SnapshotProject>,
    snapshot: &SnapshotRow,
    owner_global_default: &str,
    att_hints: AttachmentHints,
) -> AppResult<SelectedHarness> {
    let harnesses = parse_harness_capabilities(&snapshot.harnesses_json);
    let find_info = |id: &str| harnesses.iter().find(|h| h.id == id);
    let project_native = project.and_then(|p| p.native_harness.as_deref());

    // 1. 主人本次明确指定：不可用时绝不静默切换，必须明确说明原因。
    let explicit = explicit_executor
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "auto");
    if let Some(ex) = explicit {
        if !HARNESS_EXECUTORS.contains(&ex) {
            return Err(AppError::bad_request(format!(
                "unsupported harness executor: {ex}"
            )));
        }
        if let Some(nh) = project_native {
            if nh != ex {
                let pname = project.map(|p| p.name.as_str()).unwrap_or("");
                return Err(AppError::coded(
                    StatusCode::BAD_REQUEST,
                    "harness_project_mismatch",
                    format!("项目 {pname} 属于原生入口 {nh}，不能与 {ex} 混用"),
                ));
            }
        }
        let Some(info) = find_info(ex).filter(|h| h.enabled) else {
            return Err(AppError::coded(
                StatusCode::FORBIDDEN,
                "harness_disabled",
                format!("目标宿主未接入或未开启 Harness：{ex}"),
            ));
        };
        // Antigravity 显式新建交由宿主执行器返回统一的 not_started / antigravity_create_unsupported 事件，
        // 其余 CLI 入口在快照已知不可用（如未安装/包装未过审）时立即明确报错。
        if ex != "antigravity" && info.available == Some(false) {
            let detail = unavailable_detail(info);
            return Err(AppError::coded(
                StatusCode::CONFLICT,
                "harness_unavailable",
                format!("指定的 Harness（{ex}）当前不可用：{detail}"),
            ));
        }
        return Ok(SelectedHarness {
            executor: ex.to_string(),
            source: "explicit",
        });
    }

    // 2. 已唯一定位的项目偏好（preferred_harness）
    if let Some(pref) = project
        .and_then(|p| p.preferred_harness.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "auto" && HARNESS_EXECUTORS.contains(s))
    {
        if let Some(info) = find_info(pref) {
            if is_candidate_for_auto_create(info, project_native) {
                return Ok(SelectedHarness {
                    executor: info.id.clone(),
                    source: "project_preferred",
                });
            }
        }
    }

    // 3. 本机默认（host snapshot.default_harness）
    let host_def = snapshot.default_harness.trim();
    if !host_def.is_empty() && host_def != "auto" && HARNESS_EXECUTORS.contains(&host_def) {
        if let Some(info) = find_info(host_def) {
            if is_candidate_for_auto_create(info, project_native) {
                return Ok(SelectedHarness {
                    executor: info.id.clone(),
                    source: "host_default",
                });
            }
        }
    }

    // 4. 该主人的全局默认（personal_agents.default_harness）
    let global_def = owner_global_default.trim();
    if !global_def.is_empty() && global_def != "auto" && HARNESS_EXECUTORS.contains(&global_def) {
        if let Some(info) = find_info(global_def) {
            if is_candidate_for_auto_create(info, project_native) {
                return Ok(SelectedHarness {
                    executor: info.id.clone(),
                    source: "owner_global_default",
                });
            }
        }
    }

    // 5. 自动结合可用能力（附件能力 + 实测可用性 + 确定性优先级）
    let mut candidates: Vec<&HarnessCapabilityInfo> = harnesses
        .iter()
        .filter(|h| is_candidate_for_auto_create(h, project_native))
        .collect();
    candidates.sort_by_key(|info| {
        let cap_score: u8 = if att_hints.has_image {
            u8::from(has_image_capability(info)) * 2 + u8::from(has_file_capability(info))
        } else if att_hints.has_any {
            u8::from(has_file_capability(info)) * 2
        } else {
            0
        };
        let verified_score: u8 = u8::from(info.available == Some(true));
        std::cmp::Reverse((cap_score, verified_score, default_tie_rank(&info.id)))
    });
    if let Some(best) = candidates.first() {
        return Ok(SelectedHarness {
            executor: best.id.clone(),
            source: "auto",
        });
    }

    // 无可用候选：给出清晰的中文诊断原因。
    let enabled_list: Vec<&HarnessCapabilityInfo> =
        harnesses.iter().filter(|h| h.enabled).collect();
    let reason = if enabled_list.is_empty() {
        "目标宿主尚未开启任何 Harness 入口".to_string()
    } else if project_native == Some("antigravity") {
        "目标项目绑定于 Antigravity 桌面 App，当前不支持在已有项目下直接新建会话，请先在桌面端打开会话并引用其汇报".to_string()
    } else {
        let notes: Vec<String> = enabled_list
            .iter()
            .map(|h| format!("{}（{}）", h.id, unavailable_detail(h)))
            .collect();
        format!("目标宿主暂无可用于新建会话的 Harness：{}", notes.join("；"))
    };
    Err(AppError::coded(
        StatusCode::CONFLICT,
        "no_available_harness",
        reason,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_snapshot(host_default: &str, harnesses: Value) -> SnapshotRow {
        SnapshotRow {
            local_tools_enabled: false,
            approval_mode: "auto_read".into(),
            default_harness: host_default.into(),
            harnesses_json: harnesses,
            projects_json: json!([]),
            capabilities_json: json!({}),
        }
    }

    fn make_project(pref: Option<&str>, native: Option<&str>) -> SnapshotProject {
        SnapshotProject {
            id: "p1".into(),
            name: "Chat".into(),
            directories: vec!["/srv/chat".into()],
            native_harness: native.map(str::to_string),
            native_project_id: None,
            preferred_harness: pref.map(str::to_string),
        }
    }

    #[test]
    fn enforces_five_level_priority_and_explicit_unavailable_errors() {
        let snap = make_snapshot(
            "claude",
            json!([
                { "id": "antigravity", "enabled": true, "capabilities": ["continue_only", "continue_session"] },
                { "id": "codex", "enabled": true, "available": true, "capabilities": ["create_session", "image_attachments"] },
                { "id": "pi", "enabled": true, "available": true, "capabilities": ["create_session", "image_attachments", "file_attachments"] },
                { "id": "deepseek", "enabled": true, "available": false, "unavailable_code": "cli_not_installed", "unavailable_reason": "未检测到 dsh" },
                { "id": "claude", "enabled": true, "available": true, "capabilities": ["create_session", "file_attachments"] }
            ]),
        );
        let proj = make_project(Some("pi"), None);

        // 1. Explicit beats project preference / host default / global default.
        let r1 = select_harness_for_new_task(
            Some("codex"),
            Some(&proj),
            &snap,
            "deepseek",
            AttachmentHints::default(),
        )
        .unwrap();
        assert_eq!(r1.executor, "codex");
        assert_eq!(r1.source, "explicit");

        // Explicit unavailable CLI returns clear reason instead of falling back!
        let err_unavail = select_harness_for_new_task(
            Some("deepseek"),
            Some(&proj),
            &snap,
            "codex",
            AttachmentHints::default(),
        )
        .unwrap_err();
        let err_text = format!("{err_unavail:?}");
        assert!(
            err_text.contains("harness_unavailable") && err_text.contains("未检测到 dsh"),
            "{err_text}"
        );

        // 2. Project preferred beats host default & owner global default.
        let r2 = select_harness_for_new_task(
            None,
            Some(&proj),
            &snap,
            "codex",
            AttachmentHints::default(),
        )
        .unwrap();
        assert_eq!(r2.executor, "pi");
        assert_eq!(r2.source, "project_preferred");

        // 3. Host default beats owner global default when project has no usable preference.
        let proj_no_pref = make_project(Some("deepseek"), None); // deepseek unavailable -> falls through
        let r3 = select_harness_for_new_task(
            Some("auto"),
            Some(&proj_no_pref),
            &snap,
            "codex",
            AttachmentHints::default(),
        )
        .unwrap();
        assert_eq!(r3.executor, "claude");
        assert_eq!(r3.source, "host_default");

        // 4. Owner global default applies when project and host default are auto/unavailable.
        let snap_auto_host = make_snapshot("auto", snap.harnesses_json.clone());
        let r4 = select_harness_for_new_task(
            None,
            None,
            &snap_auto_host,
            "pi",
            AttachmentHints::default(),
        )
        .unwrap();
        assert_eq!(r4.executor, "pi");
        assert_eq!(r4.source, "owner_global_default");

        // 5. Auto-select considers image capability when all defaults are auto, and never picks antigravity.
        let snap_img = make_snapshot(
            "auto",
            json!([
                { "id": "antigravity", "enabled": true, "capabilities": ["continue_only"] },
                { "id": "claude", "enabled": true, "available": true, "capabilities": ["create_session", "file_attachments"] },
                { "id": "pi", "enabled": true, "available": true, "capabilities": ["create_session", "image_attachments", "file_attachments"] }
            ]),
        );
        let r5 = select_harness_for_new_task(
            None,
            None,
            &snap_img,
            "auto",
            AttachmentHints {
                has_any: true,
                has_image: true,
            },
        )
        .unwrap();
        assert_eq!(r5.executor, "pi");
        assert_eq!(r5.source, "auto");

        // Only antigravity enabled -> auto-select rejects clearly instead of creating in sidecar project.
        let snap_ag_only = make_snapshot(
            "antigravity",
            json!([
                { "id": "antigravity", "enabled": true, "capabilities": ["continue_only"] }
            ]),
        );
        let err_ag = select_harness_for_new_task(
            None,
            None,
            &snap_ag_only,
            "antigravity",
            AttachmentHints::default(),
        )
        .unwrap_err();
        assert!(format!("{err_ag:?}").contains("no_available_harness"));
    }
}
