//! 个人 Agent（M1）：受管 Agent 身份、私聊、输入队列、服务端模型配置与内网工作接口。

mod artifacts;
mod crypto;
mod detail;
mod devices;
mod dispatcher;
mod harness_select;
mod hook_ingest;
mod host_attachments;
mod input;
mod internal;
mod models;
mod notifications;
mod routes;
mod task_events;
mod tasks;
mod visibility;
mod worker;

use crate::error::{AppError, AppResult};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

pub use artifacts::TaskArtifactView;
pub use crypto::{MasterKey, PersonalAgentRuntime};
pub use detail::{
    emit_task_updates_for_recalled_message, hydrate_message_statuses, MessageDetailActionsView,
    MessageDetailApprovalView, MessageDetailEventView, MessageDetailOperationView,
    MessageDetailTargetView, MessageTaskDetailView, PersonalAgentMessageStatusUpdate,
    PersonalAgentMessageStatusView,
};
pub(crate) use devices::apply_host_capabilities_sync;
pub use devices::{
    bind_host_harness, execute_local_tool, get_allowed_host_for_owner,
    list_allowed_hosts_for_owner, query_host_capabilities, unbind_host_harness,
    verify_legacy_host_claim, BindHostHarnessReq, HostHarnessBindingView, LegacyHostClaimView,
    PersonalAgentHostView, VerifyLegacyHostReq, PERSONAL_AGENT_PROTOCOL,
};
pub use dispatcher::{handle_host_task_event_frame, spawn_task_dispatcher};
pub(crate) use dispatcher::{
    mark_other_conn_dispatching_uncertain, on_host_connected, on_host_disconnected,
};
pub use hook_ingest::{
    check_harness_preflight_route, ingest_harness_notify, HarnessNotifyIn,
    HarnessNotifyRouteOutcome, HookNativeMeta,
};
pub(crate) use hook_ingest::try_settle_revoked_pa_hook_without_host_binding;
pub(crate) use input::{register_message_in_tx, validate_batch_for_message};
pub use internal::{build_internal_router, spawn_internal_listener, LEASE_TOKEN_HEADER};
pub use models::{
    admin_router, resolve_owner_models, ModelCapabilities, ModelResolveError, ResolvedModelConfig,
    ResolvedOwnerModels,
};
pub(crate) use notifications::resolve_machine_reminders_in_tx;
pub use notifications::{
    dispatch_deferred_approval_reminders, evaluate_device_notification_policy,
    DeviceNotifyDecision, DeviceNotifyPolicyInput,
};
pub use routes::router;
pub use task_events::{
    ingest_host_task_event, record_host_operation_receipt, ClaimDeviceEventView,
    ClaimReconcileView, HostOperationReceiptIn, HostOperationReceiptResult, HostTaskEventIn,
    IngestTaskEventResult,
};
pub use tasks::{
    ClientTaskActionReq, InternalTasksListResp, ListTasksQuery, MessageTaskLinkView,
    OperateTaskReq, OperateTaskResp, ReconcileOperationReq, TaskAttachmentView, TaskEventView,
    TaskOperationView, TaskView,
};

pub const DEFAULT_DISPLAY_NAME: &str = "个人 Agent";
pub const MAX_DISPLAY_NAME_CHARS: usize = 50;
pub const MAX_PERSONA_CHARS: usize = 8000;
pub const DEFAULT_HARNESS_OPTIONS: &[&str] = &[
    "auto",
    "antigravity",
    "codex",
    "pi",
    "deepseek",
    "claude",
];

#[derive(Debug, Clone, Serialize)]
pub struct PersonalAgentView {
    pub enabled: bool,
    pub agent_user_id: Option<Uuid>,
    pub dm_id: Option<Uuid>,
    pub username: Option<String>,
    pub display_name: String,
    pub persona: String,
    pub default_harness: String,
    pub has_avatar: bool,
    pub avatar_version: i32,
    pub primary_model_id: Option<Uuid>,
    pub summary_model_id: Option<Uuid>,
    pub summary_follows_primary: bool,
    pub effective_summary_model_id: Option<Uuid>,
    pub stt_model_id: Option<Uuid>,
    pub updated_at: Option<DateTime<Utc>>,
}

impl PersonalAgentView {
    pub fn unprovisioned() -> Self {
        Self {
            enabled: false,
            agent_user_id: None,
            dm_id: None,
            username: None,
            display_name: DEFAULT_DISPLAY_NAME.to_string(),
            persona: String::new(),
            default_harness: "auto".to_string(),
            has_avatar: false,
            avatar_version: 0,
            primary_model_id: None,
            summary_model_id: None,
            summary_follows_primary: true,
            effective_summary_model_id: None,
            stt_model_id: None,
            updated_at: None,
        }
    }
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
pub struct UpdatePersonalAgentReq {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub persona: Option<String>,
    #[serde(default)]
    pub default_harness: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub primary_model_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub summary_model_id: Option<Option<Uuid>>,
    #[serde(default)]
    pub summary_follow_primary: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub stt_model_id: Option<Option<Uuid>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CancelBatchResp {
    pub batch_id: String,
    pub status: String,
    pub received_count: i64,
    pub item_count: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct RetryInputResp {
    pub input_id: Uuid,
    pub seq: i64,
    pub status: String,
}

pub(crate) fn normalize_display_name(raw: &str) -> AppResult<String> {
    let name = raw.trim();
    let len = name.chars().count();
    if len == 0 || len > MAX_DISPLAY_NAME_CHARS {
        return Err(AppError::bad_request("display_name must be 1-50 chars"));
    }
    Ok(name.to_string())
}

pub(crate) fn normalize_persona(raw: &str) -> AppResult<String> {
    let persona = raw.trim();
    if persona.chars().count() > MAX_PERSONA_CHARS {
        return Err(AppError::bad_request("persona exceeds 8000 chars"));
    }
    Ok(persona.to_string())
}

pub(crate) fn normalize_default_harness(raw: &str) -> AppResult<String> {
    let val = raw.trim();
    if !DEFAULT_HARNESS_OPTIONS.contains(&val) {
        return Err(AppError::bad_request(
            "default_harness must be one of auto, antigravity, codex, pi, deepseek, claude",
        ));
    }
    Ok(val.to_string())
}

pub(crate) fn generate_agent_username() -> String {
    let hex = Uuid::new_v4().simple().to_string();
    format!("pa_{}", &hex[..16])
}

/// 校验用户列表中是否包含个人 Agent 账号（M1 禁止拉群）。
pub(crate) async fn contains_personal_agent<'e, E>(
    executor: E,
    user_ids: &[Uuid],
) -> AppResult<bool>
where
    E: sqlx::PgExecutor<'e>,
{
    if user_ids.is_empty() {
        return Ok(false);
    }
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM personal_agents WHERE agent_user_id = ANY($1))",
    )
    .bind(user_ids)
    .fetch_one(executor)
    .await?)
}

/// 校验 (a, b) 是否为某个人 Agent 与其主人的绑定好友关系（禁止删除好友破坏关联）。
pub(crate) async fn is_personal_agent_pair<'e, E>(
    executor: E,
    a: Uuid,
    b: Uuid,
) -> AppResult<bool>
where
    E: sqlx::PgExecutor<'e>,
{
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1 FROM personal_agents
              WHERE (owner_id = $1 AND agent_user_id = $2)
                 OR (owner_id = $2 AND agent_user_id = $1)
         )",
    )
    .bind(a)
    .bind(b)
    .fetch_one(executor)
    .await?)
}

/// 校验是否尝试让非本人与某个个人 Agent 建立私聊（禁止另建 DM）。
pub(crate) async fn is_foreign_personal_agent_dm<'e, E>(
    executor: E,
    a: Uuid,
    b: Uuid,
) -> AppResult<bool>
where
    E: sqlx::PgExecutor<'e>,
{
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1 FROM personal_agents
              WHERE (agent_user_id = $1 AND owner_id <> $2)
                 OR (agent_user_id = $2 AND owner_id <> $1)
         )",
    )
    .bind(a)
    .bind(b)
    .fetch_one(executor)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_display_name_persona_and_username_shape() {
        assert_eq!(normalize_display_name("  小助手  ").unwrap(), "小助手");
        assert!(normalize_display_name("   ").is_err());
        assert!(normalize_display_name(&"a".repeat(51)).is_err());
        assert_eq!(normalize_display_name(&"中".repeat(50)).unwrap().chars().count(), 50);

        assert_eq!(normalize_persona("  冷静简洁  ").unwrap(), "冷静简洁");
        assert_eq!(normalize_persona("   ").unwrap(), "");
        assert!(normalize_persona(&"x".repeat(MAX_PERSONA_CHARS + 1)).is_err());

        let uname = generate_agent_username();
        assert_eq!(uname.len(), 19);
        assert!(uname.starts_with("pa_"));
        assert!(uname.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
    }

    #[test]
    fn update_req_distinguishes_omitted_vs_explicit_null_models() {
        let omitted: UpdatePersonalAgentReq = serde_json::from_str(r#"{"persona":"hi"}"#).unwrap();
        assert_eq!(omitted.primary_model_id, None);
        assert_eq!(omitted.summary_model_id, None);
        assert_eq!(omitted.stt_model_id, None);

        let cleared: UpdatePersonalAgentReq =
            serde_json::from_str(r#"{"primary_model_id":null,"summary_model_id":null}"#).unwrap();
        assert_eq!(cleared.primary_model_id, Some(None));
        assert_eq!(cleared.summary_model_id, Some(None));
        assert_eq!(cleared.stt_model_id, None);

        let id = Uuid::new_v4();
        let set_val: UpdatePersonalAgentReq =
            serde_json::from_str(&format!(r#"{{"primary_model_id":"{id}"}}"#)).unwrap();
        assert_eq!(set_val.primary_model_id, Some(Some(id)));
    }
}
