//! 个人 Agent 内部工作核心：顺序领取、租约/代次校验、上下文/原消息/语音转写与原子 finish/fail。

use super::artifacts;
use super::crypto::{MAX_LEASE_TTL_SECS, MIN_LEASE_TTL_SECS};
use super::models::{self, ResolvedModelConfig};
use super::notifications;
use super::task_events::{self, ClaimDeviceEventView};
use super::tasks::{self, MessageTaskLinkView, TaskOperationView};
use crate::domain::{self, MsgViewRow, PostError, PostMessage, WriteError};
use crate::error::{AppError, AppResult};
use crate::model::MessageView;
use crate::state::SharedState;
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgExecutor, Postgres, Transaction};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use uuid::Uuid;

const MAX_CLAIM_SCAN_PASSES: usize = 16;
const MAX_WORKER_ID_LEN: usize = 128;
const MAX_TRANSCRIPT_CHARS: usize = 32_000;
const MAX_ERROR_CODE_LEN: usize = 64;
const MAX_ERROR_MSG_CHARS: usize = 1000;
const MAX_HISTORY_APPEND_PER_TURN: usize = 500;
const MAX_USAGE_RECORDS_PER_TURN: usize = 200;

// ---------- DTOs ----------

#[derive(Debug, Default, Deserialize)]
pub struct ClaimReq {
    #[serde(default)]
    pub worker_id: Option<String>,
    #[serde(default)]
    pub owner_id: Option<Uuid>,
    #[serde(default)]
    pub lease_ttl_secs: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct ClaimResp {
    pub claimed: bool,
    pub job: Option<ClaimJob>,
}

#[derive(Debug, Serialize)]
pub struct ClaimJob {
    pub lease: LeaseView,
    pub agent: ClaimAgentView,
    pub input: ClaimInputView,
    pub models: ClaimModelsView,
}

#[derive(Debug, Serialize)]
pub struct LeaseView {
    pub token: String,
    pub input_id: Uuid,
    pub owner_id: Uuid,
    pub server_instance_id: Uuid,
    pub restore_epoch: i64,
    pub history_version: i64,
    pub attempt: i32,
    pub claimed_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct ClaimAgentView {
    pub owner_id: Uuid,
    pub agent_user_id: Uuid,
    pub dm_id: Uuid,
    pub display_name: String,
    pub persona: String,
    pub default_harness: String,
    pub history_version: i64,
    pub last_history_seq: i64,
    pub compacted_through_seq: i64,
}

#[derive(Debug, Serialize)]
pub struct ClaimInputView {
    pub id: Uuid,
    pub seq: i64,
    pub source_kind: String,
    pub source_key: String,
    pub message_id: Option<Uuid>,
    pub batch_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub messages: Vec<InternalMessageView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_event: Option<ClaimDeviceEventView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub registered_operations: Vec<TaskOperationView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub referenced_tasks: Vec<MessageTaskLinkView>,
}

#[derive(Debug, Serialize)]
pub struct ClaimModelsView {
    pub primary: ResolvedModelConfig,
    pub summary: Option<ResolvedModelConfig>,
    pub summary_follows_primary: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary_error: Option<&'static str>,
    pub stt: Option<ResolvedModelConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stt_error: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct InternalMessageView {
    #[serde(flatten)]
    pub message: MessageView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
pub struct RenewReq {
    #[serde(default)]
    pub lease_token: Option<String>,
    #[serde(default)]
    pub lease_ttl_secs: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct RenewResp {
    pub input_id: Uuid,
    pub owner_id: Uuid,
    pub server_instance_id: Uuid,
    pub restore_epoch: i64,
    pub history_version: i64,
    pub attempt: i32,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct InputStatusResp {
    pub input_id: Uuid,
    pub owner_id: Uuid,
    pub seq: i64,
    pub source_kind: String,
    pub status: String,
    pub attempt: i32,
    pub history_version: i64,
    pub last_history_seq: i64,
    pub compacted_through_seq: i64,
    pub reply_message_id: Option<Uuid>,
    pub last_error: Option<String>,
    pub result: Option<Value>,
    pub updated_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_matches: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ContextQuery {
    #[serde(default)]
    pub after_seq: Option<i64>,
    #[serde(default)]
    pub from_checkpoint: Option<bool>,
    #[serde(default)]
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct HistoryRecordView {
    pub seq: i64,
    pub timestamp: DateTime<Utc>,
    pub message: Value,
}

#[derive(Debug, Serialize)]
pub struct ContextResp {
    pub owner_id: Uuid,
    pub agent_user_id: Uuid,
    pub dm_id: Uuid,
    pub display_name: String,
    pub persona: String,
    pub default_harness: String,
    pub history_version: i64,
    pub last_history_seq: i64,
    pub compacted_through_seq: i64,
    pub checkpoint: Option<Value>,
    pub records: Vec<HistoryRecordView>,
}

#[derive(Debug, Default, Deserialize)]
pub struct InternalSearchQuery {
    pub q: Option<String>,
    pub conversation_id: Option<Uuid>,
    pub sender_id: Option<Uuid>,
    pub kind: Option<String>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    pub before: Option<DateTime<Utc>>,
    pub before_id: Option<Uuid>,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct InternalMessagesPage {
    pub messages: Vec<InternalMessageView>,
    pub has_more: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct MessageDetailQuery {
    pub include_record: Option<u8>,
}

#[derive(Debug, Deserialize)]
pub struct SaveTranscriptReq {
    #[serde(default)]
    pub lease_token: Option<String>,
    pub transcript: String,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub model_id: Option<Uuid>,
    #[serde(default)]
    pub provider_model: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct TranscriptView {
    pub message_id: Uuid,
    pub transcript: String,
    pub language: Option<String>,
    pub model_id: Option<Uuid>,
    pub provider_model: Option<String>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
pub struct HistoryRecordIn {
    #[serde(default)]
    pub seq: Option<i64>,
    #[serde(default)]
    pub timestamp: Option<DateTime<Utc>>,
    pub message: Value,
}

#[derive(Debug, Deserialize)]
pub struct CheckpointIn {
    pub compacted_through_seq: i64,
    pub prefix: Vec<Value>,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Deserialize)]
pub struct UsageRecordIn {
    #[serde(default = "default_usage_source")]
    pub source: String,
    #[serde(default)]
    pub provider_id: Option<Uuid>,
    #[serde(default)]
    pub model_id: Option<Uuid>,
    #[serde(default)]
    pub provider_model: String,
    #[serde(default)]
    pub step: i32,
    #[serde(default)]
    pub input_tokens: i32,
    #[serde(default)]
    pub output_tokens: i32,
    #[serde(default)]
    pub cached_tokens: i32,
    #[serde(default)]
    pub cache_write_tokens: i32,
    #[serde(default)]
    pub reasoning_tokens: i32,
    #[serde(default)]
    pub total_tokens: i32,
    #[serde(default)]
    pub timestamp: Option<DateTime<Utc>>,
}

fn default_usage_source() -> String {
    "agent".to_string()
}

#[derive(Debug, Deserialize)]
pub struct FinishReplyIn {
    pub content: String,
    #[serde(default)]
    pub reply_to_id: Option<Uuid>,
}

#[derive(Debug, Deserialize)]
pub struct FinishReq {
    #[serde(default)]
    pub lease_token: Option<String>,
    pub base_history_version: i64,
    #[serde(default)]
    pub history_append: Vec<HistoryRecordIn>,
    #[serde(default)]
    pub checkpoint: Option<CheckpointIn>,
    #[serde(default)]
    pub usage: Vec<UsageRecordIn>,
    #[serde(default)]
    pub reply: Option<FinishReplyIn>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FinishResp {
    pub input_id: Uuid,
    pub owner_id: Uuid,
    pub status: String,
    pub history_version: i64,
    pub last_history_seq: i64,
    pub compacted_through_seq: i64,
    pub appended_seqs: Vec<i64>,
    pub reply_message_id: Option<Uuid>,
    pub reply_seq: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct FailReq {
    #[serde(default)]
    pub lease_token: Option<String>,
    pub error_code: String,
    #[serde(default)]
    pub error_message: String,
    #[serde(default)]
    pub user_notice: Option<String>,
    #[serde(default = "default_retryable")]
    pub retryable: bool,
    #[serde(default)]
    pub usage: Vec<UsageRecordIn>,
}

fn default_retryable() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailResp {
    pub input_id: Uuid,
    pub owner_id: Uuid,
    pub status: String,
    pub error_code: String,
    pub retryable: bool,
    pub notice_message_id: Option<Uuid>,
}

pub(crate) struct ActiveLeaseCtx {
    pub input_id: Uuid,
    pub owner_id: Uuid,
    pub agent_user_id: Uuid,
    pub dm_id: Uuid,
    pub attempt: i32,
    pub history_version: i64,
}

// ---------- Helpers ----------

fn mint_lease_token() -> (String, String) {
    let mut buf = [0u8; 32];
    OsRng.fill_bytes(&mut buf);
    let raw = format!("pat_{}", hex::encode(buf));
    let hash = hash_lease_token(&raw);
    (raw, hash)
}

pub(crate) fn hash_lease_token(raw: &str) -> String {
    hex::encode(Sha256::digest(raw.as_bytes()))
}

fn current_restore_epoch(st: &SharedState) -> i64 {
    st.restore_epoch.load(Ordering::Acquire) as i64
}

fn effective_lease_ttl(st: &SharedState, requested: Option<u64>) -> u64 {
    requested
        .unwrap_or_else(|| st.personal_agent.lease_ttl_secs())
        .clamp(MIN_LEASE_TTL_SECS, MAX_LEASE_TTL_SECS)
}

fn normalize_worker_id(raw: Option<&str>) -> String {
    let s = raw.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("agentd");
    s.chars().take(MAX_WORKER_ID_LEN).collect()
}

fn map_write_err(err: WriteError) -> AppError {
    match err {
        WriteError::IdempotentHit => AppError::conflict("duplicate reply"),
        WriteError::Fail(PostError::Deny { code, message }) => match code {
            "forbidden" | "not_friends" => AppError::forbidden(message),
            "not_found" => AppError::not_found(message),
            "conflict" => AppError::conflict(message),
            _ => AppError::bad_request(message),
        },
        WriteError::Fail(PostError::Db(e)) => e.into(),
    }
}

/// 校验 SDK JSONL 兼容的消息结构（storage/jsonl/codec.go）：保留全部字段（含 thought_signature、tool_call/tool_result）。
pub(crate) fn validate_sdk_message(val: &Value) -> AppResult<()> {
    let Some(obj) = val.as_object() else {
        return Err(AppError::bad_request("history message must be a JSON object"));
    };
    let Some(role) = obj.get("role").and_then(Value::as_str).map(str::trim) else {
        return Err(AppError::bad_request("history message missing role"));
    };
    if role.is_empty() || role.len() > 32 {
        return Err(AppError::bad_request("invalid history message role"));
    }
    if let Some(parts) = obj.get("parts") {
        let Some(arr) = parts.as_array() else {
            return Err(AppError::bad_request("history message parts must be an array"));
        };
        for p in arr {
            let Some(pobj) = p.as_object() else {
                return Err(AppError::bad_request("history message part must be an object"));
            };
            let Some(kind) = pobj.get("type").and_then(Value::as_str) else {
                return Err(AppError::bad_request("history message part missing type"));
            };
            if !matches!(
                kind,
                "text" | "thinking" | "image" | "audio" | "video" | "tool_call" | "tool_result"
            ) {
                return Err(AppError::bad_request(format!(
                    "unsupported history message part type: {kind}"
                )));
            }
        }
    }
    Ok(())
}

fn validate_usage_records(records: &[UsageRecordIn]) -> AppResult<()> {
    if records.len() > MAX_USAGE_RECORDS_PER_TURN {
        return Err(AppError::bad_request("too many usage records"));
    }
    for r in records {
        if !matches!(r.source.as_str(), "agent" | "compaction" | "stt" | "other") {
            return Err(AppError::bad_request(
                "usage source must be agent, compaction, stt, or other",
            ));
        }
        if r.provider_model.chars().count() > 160 {
            return Err(AppError::bad_request("usage provider_model too long"));
        }
        if r.step < 0
            || r.input_tokens < 0
            || r.output_tokens < 0
            || r.cached_tokens < 0
            || r.cache_write_tokens < 0
            || r.reasoning_tokens < 0
            || r.total_tokens < 0
        {
            return Err(AppError::bad_request("usage counts must be non-negative"));
        }
    }
    Ok(())
}

async fn insert_usage_records(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    input_id: Uuid,
    records: &[UsageRecordIn],
) -> AppResult<()> {
    for r in records {
        let total = if r.total_tokens > 0 {
            r.total_tokens
        } else {
            r.input_tokens.saturating_add(r.output_tokens)
        };
        let recorded_at = r.timestamp.unwrap_or_else(Utc::now);
        sqlx::query(
            "INSERT INTO agent_usage_records
                 (owner_id, input_id, provider_id, model_id, source, provider_model, step,
                  input_tokens, output_tokens, cached_tokens, cache_write_tokens,
                  reasoning_tokens, total_tokens, recorded_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
        )
        .bind(owner_id)
        .bind(input_id)
        .bind(r.provider_id)
        .bind(r.model_id)
        .bind(&r.source)
        .bind(r.provider_model.trim())
        .bind(r.step)
        .bind(r.input_tokens)
        .bind(r.output_tokens)
        .bind(r.cached_tokens)
        .bind(r.cache_write_tokens)
        .bind(r.reasoning_tokens)
        .bind(total)
        .bind(recorded_at)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

async fn load_transcripts_map<'e, E>(
    executor: E,
    owner_id: Uuid,
    message_ids: &[Uuid],
) -> AppResult<HashMap<Uuid, String>>
where
    E: PgExecutor<'e>,
{
    if message_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT message_id, transcript
           FROM agent_message_transcripts
          WHERE message_id = ANY($1) AND owner_id = $2",
    )
    .bind(message_ids)
    .bind(owner_id)
    .fetch_all(executor)
    .await?;
    Ok(rows.into_iter().collect())
}

async fn hydrate_internal_messages(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    ordered_ids: &[Uuid],
) -> AppResult<Vec<InternalMessageView>> {
    if ordered_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows = sqlx::query_as::<_, MsgViewRow>(domain::msg_view_select!("WHERE id = ANY($1)"))
        .bind(ordered_ids)
        .fetch_all(&mut **tx)
        .await?;
    domain::hydrate_reply_visibility(&mut **tx, &mut rows, &[owner_id]).await?;
    let transcripts = load_transcripts_map(&mut **tx, owner_id, ordered_ids).await?;
    let mut by_id: HashMap<Uuid, MsgViewRow> = rows.into_iter().map(|r| (r.id, r)).collect();
    let mut out = Vec::with_capacity(ordered_ids.len());
    for id in ordered_ids {
        if let Some(row) = by_id.remove(id) {
            let view = row.into_view(owner_id);
            let transcript = if view.deleted_at.is_none() {
                transcripts.get(&view.id).cloned()
            } else {
                None
            };
            out.push(InternalMessageView {
                message: view,
                transcript,
                record: None,
            });
        }
    }
    Ok(out)
}

#[derive(sqlx::FromRow)]
pub(crate) struct LeaseRow {
    pub input_id: Uuid,
    pub owner_id: Uuid,
    pub agent_user_id: Uuid,
    pub dm_id: Uuid,
    pub enabled: bool,
    pub owner_disabled: bool,
    pub agent_disabled: bool,
    pub history_version: i64,
    pub status: String,
    pub claim_token_hash: Option<String>,
    pub claim_instance_id: Option<Uuid>,
    pub claim_restore_epoch: Option<i64>,
    pub claim_history_version: Option<i64>,
    pub lease_live: bool,
    pub attempt_count: i32,
}

pub(crate) fn check_active_lease_row(
    st: &SharedState,
    row: &LeaseRow,
    token_hash: &str,
) -> AppResult<ActiveLeaseCtx> {
    if !row.enabled || row.owner_disabled || row.agent_disabled {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "agent_disabled",
            "personal agent or account is disabled",
        ));
    }
    if row.status != "claimed" {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "lease_not_active",
            "input lease is not active",
        ));
    }
    if row.claim_token_hash.as_deref() != Some(token_hash) {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "lease_superseded",
            "lease token has been superseded",
        ));
    }
    if row.claim_instance_id != Some(st.instance_id) {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "lease_stale_instance",
            "server restarted; lease is no longer valid",
        ));
    }
    if row.claim_restore_epoch != Some(current_restore_epoch(st)) {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "lease_stale_epoch",
            "backup restore occurred; lease is no longer valid",
        ));
    }
    if !row.lease_live {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "lease_expired",
            "input lease has expired",
        ));
    }
    if row.claim_history_version != Some(row.history_version) {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "history_version_conflict",
            "history version changed since claim",
        ));
    }
    Ok(ActiveLeaseCtx {
        input_id: row.input_id,
        owner_id: row.owner_id,
        agent_user_id: row.agent_user_id,
        dm_id: row.dm_id,
        attempt: row.attempt_count,
        history_version: row.history_version,
    })
}

/// 只读端点（context / search / message / attachment / transcript）统一使用的活跃租约校验。
pub(crate) async fn verify_active_lease(
    st: &SharedState,
    input_id: Uuid,
    lease_token: &str,
) -> AppResult<ActiveLeaseCtx> {
    let token_hash = hash_lease_token(lease_token);
    let row = sqlx::query_as::<_, LeaseRow>(
        "SELECT i.id AS input_id, i.owner_id, pa.agent_user_id, pa.dm_id,
                pa.enabled, (ou.disabled_at IS NOT NULL) AS owner_disabled,
                (au.disabled_at IS NOT NULL) AS agent_disabled,
                pa.history_version,
                i.status, i.claim_token_hash, i.claim_instance_id,
                i.claim_restore_epoch, i.claim_history_version,
                (i.lease_expires_at IS NOT NULL AND i.lease_expires_at > now()) AS lease_live,
                i.attempt_count
           FROM agent_inputs i
           JOIN personal_agents pa ON pa.owner_id = i.owner_id
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
          WHERE i.id = $1",
    )
    .bind(input_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("input not found"))?;
    check_active_lease_row(st, &row, &token_hash)
}

// ---------- Claim ----------

#[derive(sqlx::FromRow)]
struct CandidateInputRow {
    id: Uuid,
    seq: i64,
    source_kind: String,
    source_key: String,
    message_id: Option<Uuid>,
    batch_id: Option<Uuid>,
    status: String,
    claim_instance_id: Option<Uuid>,
    claim_restore_epoch: Option<i64>,
    lease_live: bool,
    attempt_count: i32,
    created_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct LockedAgentRow {
    agent_user_id: Uuid,
    enabled: bool,
    display_name: String,
    persona: String,
    default_harness: String,
    primary_model_id: Option<Uuid>,
    summary_model_id: Option<Uuid>,
    stt_model_id: Option<Uuid>,
    history_version: i64,
    last_history_seq: i64,
    compacted_through_seq: i64,
    owner_disabled: bool,
    agent_disabled: bool,
}

enum TryClaimOwnerOutcome {
    Claimed(ClaimJob),
    AutoFailed {
        dm_id: Uuid,
        posted: domain::Posted,
    },
    SkippedBusy,
    NoActionable,
}

#[allow(clippy::too_many_arguments)]
async fn try_claim_owner(
    st: &SharedState,
    owner_id: Uuid,
    dm_id: Uuid,
    worker_id: &str,
    ttl_secs: u64,
    skip_locked: bool,
) -> AppResult<TryClaimOwnerOutcome> {
    let instance_id = st.instance_id;
    let restore_epoch = current_restore_epoch(st);
    let mut tx = st.pool.begin().await?;

    // 统一锁序：conversations(dm_id) -> personal_agents(owner_id) -> agent_inputs(owner_id)
    let lock_sql = if skip_locked {
        "SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE SKIP LOCKED"
    } else {
        "SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE"
    };
    let locked_conv = sqlx::query_scalar::<_, i32>(lock_sql)
        .bind(dm_id)
        .fetch_optional(&mut *tx)
        .await?;
    if locked_conv.is_none() {
        tx.rollback().await?;
        return Ok(TryClaimOwnerOutcome::SkippedBusy);
    }

    let Some(pa) = sqlx::query_as::<_, LockedAgentRow>(
        "SELECT pa.agent_user_id, pa.enabled, au.display_name, pa.persona,
                pa.default_harness,
                pa.primary_model_id, pa.summary_model_id, pa.stt_model_id,
                pa.history_version, pa.last_history_seq, pa.compacted_through_seq,
                (ou.disabled_at IS NOT NULL) AS owner_disabled,
                (au.disabled_at IS NOT NULL) AS agent_disabled
           FROM personal_agents pa
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
          WHERE pa.owner_id = $1 AND pa.dm_id = $2
            FOR UPDATE OF pa",
    )
    .bind(owner_id)
    .bind(dm_id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        tx.rollback().await?;
        return Ok(TryClaimOwnerOutcome::NoActionable);
    };

    if !pa.enabled || pa.owner_disabled || pa.agent_disabled {
        tx.rollback().await?;
        return Ok(TryClaimOwnerOutcome::NoActionable);
    }

    let rows = sqlx::query_as::<_, CandidateInputRow>(
        "SELECT id, seq, source_kind, source_key, message_id, batch_id, status,
                claim_instance_id, claim_restore_epoch,
                (lease_expires_at IS NOT NULL AND lease_expires_at > now()) AS lease_live,
                attempt_count, created_at
           FROM agent_inputs
          WHERE owner_id = $1 AND status IN ('pending', 'claimed')
          ORDER BY seq ASC
            FOR UPDATE",
    )
    .bind(owner_id)
    .fetch_all(&mut *tx)
    .await?;

    if rows.is_empty() {
        tx.rollback().await?;
        return Ok(TryClaimOwnerOutcome::NoActionable);
    }

    // 同一主人同一时间只允许一轮活跃执行。
    let has_active_turn = rows.iter().any(|r| {
        r.status == "claimed"
            && r.claim_instance_id == Some(instance_id)
            && r.claim_restore_epoch == Some(restore_epoch)
            && r.lease_live
    });
    if has_active_turn {
        tx.rollback().await?;
        return Ok(TryClaimOwnerOutcome::NoActionable);
    }

    // 严格按 seq 顺序领取队首（pending 或租约已失效/重启/恢复后可接管的 claimed）。
    let target = &rows[0];
    let resolved = models::resolve_owner_models_in_tx(
        st,
        &mut tx,
        owner_id,
        pa.primary_model_id,
        pa.summary_model_id,
        pa.stt_model_id,
    )
    .await?;

    let primary = match resolved.primary {
        Ok(cfg) => cfg,
        Err(err) => {
            let next_attempt = target.attempt_count + 1;
            let client_key = format!("pa_nomodel:{}:{next_attempt}", target.id);
            let reply_to = match target.message_id {
                Some(mid) => {
                    let in_dm = sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS(SELECT 1 FROM messages WHERE id = $1 AND conversation_id = $2)",
                    )
                    .bind(mid)
                    .bind(dm_id)
                    .fetch_one(&mut *tx)
                    .await?;
                    in_dm.then_some(mid)
                }
                None => None,
            };
            let notify_eval = if target.source_kind == "device_event" {
                notifications::evaluate_device_event_reply_in_tx(&mut tx, owner_id, target.id)
                    .await?
            } else {
                None
            };
            let posted = domain::write_message(
                &mut tx,
                &PostMessage {
                    client_msg_id: Some(&client_key),
                    reply_to_id: reply_to,
                    notify_silent: notify_eval.as_ref().is_some_and(|e| e.decision.silent),
                    ..PostMessage::text(dm_id, pa.agent_user_id, err.user_hint())
                },
                Some(&client_key),
            )
            .await
            .map_err(map_write_err)?;
            if let Some(eval) = &notify_eval {
                notifications::record_event_reply_notification_in_tx(&mut tx, eval, false).await?;
            }

            let summary = json!({
                "error_code": err.code(),
                "retryable": true,
                "notice_message_id": posted.message.id,
            });
            sqlx::query(
                "UPDATE agent_inputs
                    SET status = 'failed',
                        last_error = $2,
                        claim_token_hash = NULL,
                        finished_token_hash = NULL,
                        claim_worker_id = NULL,
                        claim_instance_id = NULL,
                        claim_restore_epoch = NULL,
                        claim_history_version = NULL,
                        claimed_at = NULL,
                        lease_expires_at = NULL,
                        attempt_count = $3,
                        result_summary = $4,
                        updated_at = now()
                  WHERE id = $1",
            )
            .bind(target.id)
            .bind(err.code())
            .bind(next_attempt)
            .bind(&summary)
            .execute(&mut *tx)
            .await?;

            tx.commit().await?;
            return Ok(TryClaimOwnerOutcome::AutoFailed { dm_id, posted });
        }
    };

    let (lease_token, token_hash) = mint_lease_token();
    let (attempt, claimed_at, expires_at): (i32, DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
        "UPDATE agent_inputs
            SET status = 'claimed',
                claim_token_hash = $2,
                claim_worker_id = $3,
                claim_instance_id = $4,
                claim_restore_epoch = $5,
                claim_history_version = $6,
                claimed_at = now(),
                lease_expires_at = now() + make_interval(secs => $7),
                attempt_count = attempt_count + 1,
                last_error = NULL,
                updated_at = now()
          WHERE id = $1
         RETURNING attempt_count, claimed_at, lease_expires_at",
    )
    .bind(target.id)
    .bind(&token_hash)
    .bind(worker_id)
    .bind(instance_id)
    .bind(restore_epoch)
    .bind(pa.history_version)
    .bind(ttl_secs as f64)
    .fetch_one(&mut *tx)
    .await?;

    let ordered_msg_ids: Vec<Uuid> = if target.source_kind == "batch" {
        if let Some(bid) = target.batch_id {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT message_id FROM agent_input_batch_items
                  WHERE batch_id = $1 ORDER BY item_index ASC",
            )
            .bind(bid)
            .fetch_all(&mut *tx)
            .await?
        } else {
            Vec::new()
        }
    } else if target.source_kind == "device_event" {
        Vec::new()
    } else {
        target.message_id.into_iter().collect()
    };
    let messages = hydrate_internal_messages(&mut tx, owner_id, &ordered_msg_ids).await?;
    let device_event = if target.source_kind == "device_event" {
        task_events::load_device_event_for_input_in_tx(&mut tx, owner_id, target.id).await?
    } else {
        None
    };
    let registered_operations =
        tasks::list_input_operations_in_tx(&mut tx, owner_id, target.id).await?;
    let referenced_tasks = if !messages.is_empty() {
        let mut ref_ids = Vec::new();
        for m in &messages {
            if let Some(rt) = m.message.reply_to_id {
                ref_ids.push(rt);
            }
            if let Some(ref ai_ctx) = m.message.ai_context {
                for raw in &ai_ctx.referenced_message_ids {
                    if let Ok(uid) = Uuid::parse_str(raw.trim()) {
                        ref_ids.push(uid);
                    }
                }
            }
        }
        tasks::lookup_message_task_links_in_tx(&mut tx, owner_id, &ref_ids).await?
    } else {
        Vec::new()
    };

    tx.commit().await?;

    let (summary, summary_error) = match resolved.summary {
        Ok(cfg) => (Some(cfg), None),
        Err(e) => (None, Some(e.code())),
    };
    let (stt, stt_error) = match resolved.stt {
        Some(Ok(cfg)) => (Some(cfg), None),
        Some(Err(e)) => (None, Some(e.code())),
        None => (None, None),
    };

    Ok(TryClaimOwnerOutcome::Claimed(ClaimJob {
        lease: LeaseView {
            token: lease_token,
            input_id: target.id,
            owner_id,
            server_instance_id: instance_id,
            restore_epoch,
            history_version: pa.history_version,
            attempt,
            claimed_at,
            expires_at,
        },
        agent: ClaimAgentView {
            owner_id,
            agent_user_id: pa.agent_user_id,
            dm_id,
            display_name: pa.display_name,
            persona: pa.persona,
            default_harness: pa.default_harness,
            history_version: pa.history_version,
            last_history_seq: pa.last_history_seq,
            compacted_through_seq: pa.compacted_through_seq,
        },
        input: ClaimInputView {
            id: target.id,
            seq: target.seq,
            source_kind: target.source_kind.clone(),
            source_key: target.source_key.clone(),
            message_id: target.message_id,
            batch_id: target.batch_id,
            created_at: target.created_at,
            messages,
            device_event,
            registered_operations,
            referenced_tasks,
        },
        models: ClaimModelsView {
            primary,
            summary,
            summary_follows_primary: resolved.summary_follows_primary,
            summary_error,
            stt,
            stt_error,
        },
    }))
}

pub(crate) async fn claim_next_input(st: &SharedState, req: ClaimReq) -> AppResult<ClaimResp> {
    let worker_id = normalize_worker_id(req.worker_id.as_deref());
    let ttl_secs = effective_lease_ttl(st, req.lease_ttl_secs);
    let instance_id = st.instance_id;
    let restore_epoch = current_restore_epoch(st);

    let mut auto_failed_owners: HashSet<Uuid> = HashSet::new();

    for _ in 0..MAX_CLAIM_SCAN_PASSES {
        let candidates = sqlx::query_as::<_, (Uuid, Uuid)>(
            "SELECT pa.owner_id, pa.dm_id
               FROM personal_agents pa
               JOIN users ou ON ou.id = pa.owner_id AND ou.disabled_at IS NULL
               JOIN users au ON au.id = pa.agent_user_id AND au.disabled_at IS NULL
              WHERE pa.enabled = true
                AND ($1::uuid IS NULL OR pa.owner_id = $1)
                AND NOT EXISTS (
                    SELECT 1 FROM agent_inputs active
                     WHERE active.owner_id = pa.owner_id
                       AND active.status = 'claimed'
                       AND active.claim_instance_id = $2
                       AND active.claim_restore_epoch = $3
                       AND active.lease_expires_at > now()
                )
                AND EXISTS (
                    SELECT 1 FROM agent_inputs cand
                     WHERE cand.owner_id = pa.owner_id
                       AND (
                           cand.status = 'pending'
                           OR (
                               cand.status = 'claimed'
                               AND (
                                   cand.claim_instance_id IS DISTINCT FROM $2
                                   OR cand.claim_restore_epoch IS DISTINCT FROM $3
                                   OR cand.lease_expires_at IS NULL
                                   OR cand.lease_expires_at <= now()
                               )
                           )
                       )
                )
              ORDER BY (
                  SELECT min(cand.created_at)
                    FROM agent_inputs cand
                   WHERE cand.owner_id = pa.owner_id
                     AND cand.status IN ('pending', 'claimed')
              ) ASC, pa.owner_id ASC
              LIMIT 32",
        )
        .bind(req.owner_id)
        .bind(instance_id)
        .bind(restore_epoch)
        .fetch_all(&st.pool)
        .await?;

        let mut skipped_busy = Vec::new();
        let mut progressed = false;

        for (owner_id, dm_id) in candidates {
            if auto_failed_owners.contains(&owner_id) {
                continue;
            }
            match try_claim_owner(st, owner_id, dm_id, &worker_id, ttl_secs, true).await? {
                TryClaimOwnerOutcome::Claimed(job) => {
                    return Ok(ClaimResp {
                        claimed: true,
                        job: Some(job),
                    });
                }
                TryClaimOwnerOutcome::AutoFailed { dm_id, posted } => {
                    crate::ws::broadcast_posted(st, dm_id, &posted).await;
                    auto_failed_owners.insert(owner_id);
                    progressed = true;
                    break;
                }
                TryClaimOwnerOutcome::SkippedBusy => skipped_busy.push((owner_id, dm_id)),
                TryClaimOwnerOutcome::NoActionable => {}
            }
        }

        if progressed {
            continue;
        }

        if let Some((owner_id, dm_id)) = skipped_busy.into_iter().next() {
            match try_claim_owner(st, owner_id, dm_id, &worker_id, ttl_secs, false).await? {
                TryClaimOwnerOutcome::Claimed(job) => {
                    return Ok(ClaimResp {
                        claimed: true,
                        job: Some(job),
                    });
                }
                TryClaimOwnerOutcome::AutoFailed { dm_id, posted } => {
                    crate::ws::broadcast_posted(st, dm_id, &posted).await;
                    auto_failed_owners.insert(owner_id);
                    continue;
                }
                TryClaimOwnerOutcome::SkippedBusy | TryClaimOwnerOutcome::NoActionable => {}
            }
        }

        break;
    }

    Ok(ClaimResp {
        claimed: false,
        job: None,
    })
}

// ---------- Renew & Status ----------

pub(crate) async fn renew_lease(
    st: &SharedState,
    input_id: Uuid,
    lease_token: &str,
    requested_ttl: Option<u64>,
) -> AppResult<RenewResp> {
    let token_hash = hash_lease_token(lease_token);
    let ttl_secs = effective_lease_ttl(st, requested_ttl);

    let (owner_id, dm_id) = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT owner_id, dm_id FROM agent_inputs WHERE id = $1",
    )
    .bind(input_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("input not found"))?;

    let mut tx = st.pool.begin().await?;
    sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await?;
    let row = sqlx::query_as::<_, LeaseRow>(
        "SELECT i.id AS input_id, i.owner_id, pa.agent_user_id, pa.dm_id,
                pa.enabled, (ou.disabled_at IS NOT NULL) AS owner_disabled,
                (au.disabled_at IS NOT NULL) AS agent_disabled,
                pa.history_version,
                i.status, i.claim_token_hash, i.claim_instance_id,
                i.claim_restore_epoch, i.claim_history_version,
                (i.lease_expires_at IS NOT NULL AND i.lease_expires_at > now()) AS lease_live,
                i.attempt_count
           FROM personal_agents pa
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
           JOIN agent_inputs i ON i.owner_id = pa.owner_id AND i.id = $2
          WHERE pa.owner_id = $1
            FOR UPDATE OF pa, i",
    )
    .bind(owner_id)
    .bind(input_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("input not found"))?;

    let ctx = check_active_lease_row(st, &row, &token_hash)?;
    let expires_at = sqlx::query_scalar::<_, DateTime<Utc>>(
        "UPDATE agent_inputs
            SET lease_expires_at = now() + make_interval(secs => $2),
                updated_at = now()
          WHERE id = $1
         RETURNING lease_expires_at",
    )
    .bind(input_id)
    .bind(ttl_secs as f64)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(RenewResp {
        input_id: ctx.input_id,
        owner_id: ctx.owner_id,
        server_instance_id: st.instance_id,
        restore_epoch: current_restore_epoch(st),
        history_version: ctx.history_version,
        attempt: ctx.attempt,
        expires_at,
    })
}

pub(crate) async fn get_input_status(
    st: &SharedState,
    input_id: Uuid,
    lease_token: Option<&str>,
) -> AppResult<InputStatusResp> {
    #[derive(sqlx::FromRow)]
    struct StatusRow {
        input_id: Uuid,
        owner_id: Uuid,
        seq: i64,
        source_kind: String,
        status: String,
        attempt_count: i32,
        history_version: i64,
        last_history_seq: i64,
        compacted_through_seq: i64,
        reply_message_id: Option<Uuid>,
        last_error: Option<String>,
        result_summary: Option<Value>,
        updated_at: DateTime<Utc>,
        claim_token_hash: Option<String>,
        finished_token_hash: Option<String>,
    }

    let r = sqlx::query_as::<_, StatusRow>(
        "SELECT i.id AS input_id, i.owner_id, i.seq, i.source_kind, i.status,
                i.attempt_count, pa.history_version, pa.last_history_seq,
                pa.compacted_through_seq, i.reply_message_id, i.last_error,
                i.result_summary, i.updated_at,
                i.claim_token_hash, i.finished_token_hash
           FROM agent_inputs i
           JOIN personal_agents pa ON pa.owner_id = i.owner_id
          WHERE i.id = $1",
    )
    .bind(input_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("input not found"))?;

    let lease_matches = lease_token
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|tok| {
            let h = hash_lease_token(tok);
            if r.status == "done" || r.status == "failed" {
                r.finished_token_hash.as_deref() == Some(h.as_str())
            } else {
                r.claim_token_hash.as_deref() == Some(h.as_str())
            }
        });

    Ok(InputStatusResp {
        input_id: r.input_id,
        owner_id: r.owner_id,
        seq: r.seq,
        source_kind: r.source_kind,
        status: r.status,
        attempt: r.attempt_count,
        history_version: r.history_version,
        last_history_seq: r.last_history_seq,
        compacted_through_seq: r.compacted_through_seq,
        reply_message_id: r.reply_message_id,
        last_error: r.last_error,
        result: r.result_summary,
        updated_at: r.updated_at,
        lease_matches,
    })
}

// ---------- Context, Original Messages, Transcript ----------

pub(crate) async fn get_context(
    st: &SharedState,
    input_id: Uuid,
    lease_token: &str,
    q: ContextQuery,
) -> AppResult<ContextResp> {
    let ctx = verify_active_lease(st, input_id, lease_token).await?;
    let (
        display_name,
        persona,
        default_harness,
        history_version,
        last_history_seq,
        compacted_through_seq,
        checkpoint,
    ): (String, String, String, i64, i64, i64, Option<Value>) = sqlx::query_as(
        "SELECT au.display_name, pa.persona, pa.default_harness, pa.history_version,
                pa.last_history_seq, pa.compacted_through_seq, pa.compaction_checkpoint
           FROM personal_agents pa
           JOIN users au ON au.id = pa.agent_user_id
          WHERE pa.owner_id = $1",
    )
    .bind(ctx.owner_id)
    .fetch_one(&st.pool)
    .await?;

    let mut min_seq = q.after_seq.unwrap_or(0).max(0);
    if q.from_checkpoint == Some(true) {
        min_seq = min_seq.max(compacted_through_seq);
    }
    let limit = q.limit.unwrap_or(1000).clamp(1, 5000);

    let rows = sqlx::query_as::<_, (i64, DateTime<Utc>, Value)>(
        "SELECT seq, recorded_at, message
           FROM agent_history
          WHERE owner_id = $1 AND seq > $2
          ORDER BY seq ASC
          LIMIT $3",
    )
    .bind(ctx.owner_id)
    .bind(min_seq)
    .bind(limit)
    .fetch_all(&st.pool)
    .await?;

    let records = rows
        .into_iter()
        .map(|(seq, timestamp, message)| HistoryRecordView {
            seq,
            timestamp,
            message,
        })
        .collect();

    Ok(ContextResp {
        owner_id: ctx.owner_id,
        agent_user_id: ctx.agent_user_id,
        dm_id: ctx.dm_id,
        display_name,
        persona,
        default_harness,
        history_version,
        last_history_seq,
        compacted_through_seq,
        checkpoint,
        records,
    })
}

pub(crate) async fn search_owner_messages(
    st: &SharedState,
    input_id: Uuid,
    lease_token: &str,
    q: InternalSearchQuery,
) -> AppResult<InternalMessagesPage> {
    let ctx = verify_active_lease(st, input_id, lease_token).await?;
    let needle = q.q.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if let Some(n) = &needle {
        if n.chars().count() > 100 {
            return Err(AppError::bad_request("q must be 1-100 characters"));
        }
    }
    if let Some(k) = &q.kind {
        if !matches!(k.as_str(), "text" | "image" | "file" | "audio" | "chat_record") {
            return Err(AppError::bad_request(
                "kind must be text/image/file/audio/chat_record",
            ));
        }
    }
    if needle.is_none()
        && q.conversation_id.is_none()
        && q.sender_id.is_none()
        && q.kind.is_none()
        && q.from.is_none()
        && q.to.is_none()
    {
        return Err(AppError::bad_request("q or at least one filter is required"));
    }
    if let Some(conv) = q.conversation_id {
        if domain::membership(&st.pool, conv, ctx.owner_id)
            .await?
            .is_none()
        {
            return Err(AppError::forbidden("not a member of this conversation"));
        }
    }

    let limit = q.limit.unwrap_or(30).clamp(1, 100);
    let (messages, has_more) = domain::search_global(
        &st.pool,
        ctx.owner_id,
        &domain::SearchFilter {
            q: needle,
            conversation_id: q.conversation_id,
            sender_id: q.sender_id,
            kind: q.kind,
            from: q.from,
            to: q.to,
            before: q.before,
            before_id: q.before_id,
        },
        limit,
    )
    .await?;

    let ids: Vec<Uuid> = messages.iter().map(|m| m.id).collect();
    let transcripts = load_transcripts_map(&st.pool, ctx.owner_id, &ids).await?;
    let out = messages
        .into_iter()
        .map(|m| {
            let transcript = if m.deleted_at.is_none() {
                transcripts.get(&m.id).cloned()
            } else {
                None
            };
            InternalMessageView {
                message: m,
                transcript,
                record: None,
            }
        })
        .collect();
    Ok(InternalMessagesPage {
        messages: out,
        has_more,
    })
}

pub(crate) async fn get_owner_message(
    st: &SharedState,
    input_id: Uuid,
    lease_token: &str,
    message_id: Uuid,
    include_record: bool,
) -> AppResult<InternalMessageView> {
    let ctx = verify_active_lease(st, input_id, lease_token).await?;
    let mut row = sqlx::query_as::<_, MsgViewRow>(domain::msg_view_select!(
        "WHERE message_views.id = $1
           AND EXISTS(
               SELECT 1 FROM memberships mb
                WHERE mb.conversation_id = message_views.conversation_id
                  AND mb.user_id = $2
           )"
    ))
    .bind(message_id)
    .bind(ctx.owner_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("message not found"))?;

    domain::hydrate_reply_visibility(&st.pool, std::slice::from_mut(&mut row), &[ctx.owner_id])
        .await?;
    let view = row.into_view(ctx.owner_id);
    let transcript = if view.deleted_at.is_none() {
        sqlx::query_scalar::<_, String>(
            "SELECT transcript
               FROM agent_message_transcripts
              WHERE message_id = $1 AND owner_id = $2",
        )
        .bind(message_id)
        .bind(ctx.owner_id)
        .fetch_optional(&st.pool)
        .await?
    } else {
        None
    };
    let record = if include_record && view.kind == "chat_record" && view.deleted_at.is_none() {
        domain::get_record(&st.pool, ctx.owner_id, message_id)
            .await
            .ok()
    } else {
        None
    };
    Ok(InternalMessageView {
        message: view,
        transcript,
        record,
    })
}

pub(crate) async fn save_message_transcript(
    st: &SharedState,
    input_id: Uuid,
    lease_token: &str,
    message_id: Uuid,
    req: SaveTranscriptReq,
) -> AppResult<TranscriptView> {
    let ctx = verify_active_lease(st, input_id, lease_token).await?;
    let transcript = req.transcript.trim();
    if transcript.is_empty() || transcript.chars().count() > MAX_TRANSCRIPT_CHARS {
        return Err(AppError::bad_request(
            "transcript must be 1-32000 chars",
        ));
    }
    let language = req
        .language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.chars().count() > 32 {
                Err(AppError::bad_request("language too long"))
            } else {
                Ok(s.to_string())
            }
        })
        .transpose()?;
    let provider_model = req
        .provider_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.chars().count() > 160 {
                Err(AppError::bad_request("provider_model too long"))
            } else {
                Ok(s.to_string())
            }
        })
        .transpose()?;

    // 校验消息对本轮主人可见、未撤回且为语音消息（非成员与已撤回统一 404，防止跨账号探测）。
    let msg_kind = sqlx::query_scalar::<_, String>(
        "SELECT m.kind
           FROM messages m
           JOIN memberships mb ON mb.conversation_id = m.conversation_id AND mb.user_id = $2
          WHERE m.id = $1 AND m.deleted_at IS NULL",
    )
    .bind(message_id)
    .bind(ctx.owner_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("message not found"))?;
    if msg_kind != "audio" {
        return Err(AppError::bad_request(
            "transcript is only supported for audio messages",
        ));
    }

    if let Some(mid) = req.model_id {
        let exists =
            sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM agent_models WHERE id = $1)")
                .bind(mid)
                .fetch_one(&st.pool)
                .await?;
        if !exists {
            return Err(AppError::bad_request("unknown model_id"));
        }
    }

    let updated_at = sqlx::query_scalar::<_, DateTime<Utc>>(
        "INSERT INTO agent_message_transcripts
             (message_id, owner_id, transcript, language, model_id, provider_model)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (message_id, owner_id) DO UPDATE
            SET transcript = EXCLUDED.transcript,
                language = EXCLUDED.language,
                model_id = EXCLUDED.model_id,
                provider_model = EXCLUDED.provider_model,
                updated_at = now()
         RETURNING updated_at",
    )
    .bind(message_id)
    .bind(ctx.owner_id)
    .bind(transcript)
    .bind(&language)
    .bind(req.model_id)
    .bind(&provider_model)
    .fetch_one(&st.pool)
    .await?;

    Ok(TranscriptView {
        message_id,
        transcript: transcript.to_string(),
        language,
        model_id: req.model_id,
        provider_model,
        updated_at,
    })
}

// ---------- Finish & Fail ----------

#[derive(sqlx::FromRow)]
struct FinishLockRow {
    input_id: Uuid,
    owner_id: Uuid,
    agent_user_id: Uuid,
    enabled: bool,
    owner_disabled: bool,
    agent_disabled: bool,
    history_version: i64,
    last_history_seq: i64,
    compacted_through_seq: i64,
    source_kind: String,
    status: String,
    claim_token_hash: Option<String>,
    finished_token_hash: Option<String>,
    claim_instance_id: Option<Uuid>,
    claim_restore_epoch: Option<i64>,
    claim_history_version: Option<i64>,
    lease_live: bool,
    attempt_count: i32,
    reply_message_id: Option<Uuid>,
    result_summary: Option<Value>,
}

pub(crate) async fn finish_input(
    st: &SharedState,
    input_id: Uuid,
    lease_token: &str,
    req: FinishReq,
) -> AppResult<FinishResp> {
    if req.history_append.len() > MAX_HISTORY_APPEND_PER_TURN {
        return Err(AppError::bad_request("history_append exceeds max turn size"));
    }
    for rec in &req.history_append {
        validate_sdk_message(&rec.message)?;
    }
    if let Some(cp) = &req.checkpoint {
        if cp.compacted_through_seq < 0 {
            return Err(AppError::bad_request("compacted_through_seq must be >= 0"));
        }
        for msg in &cp.prefix {
            validate_sdk_message(msg)?;
        }
    }
    validate_usage_records(&req.usage)?;

    let reply_spec = match &req.reply {
        Some(r) => {
            let trimmed = r.content.trim();
            if trimmed.is_empty() {
                None
            } else {
                if trimmed.chars().count() > 4000 {
                    return Err(AppError::bad_request("reply exceeds 4000 chars"));
                }
                Some((trimmed.to_string(), r.reply_to_id))
            }
        }
        None => None,
    };

    let token_hash = hash_lease_token(lease_token);
    let (owner_id, dm_id) = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT owner_id, dm_id FROM agent_inputs WHERE id = $1",
    )
    .bind(input_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("input not found"))?;

    let mut tx = st.pool.begin().await?;
    // 统一锁序：conversations(dm_id) -> personal_agents(owner_id) -> agent_inputs(id)
    sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await?;

    let row = sqlx::query_as::<_, FinishLockRow>(
        "SELECT i.id AS input_id, i.owner_id, pa.agent_user_id,
                pa.enabled, (ou.disabled_at IS NOT NULL) AS owner_disabled,
                (au.disabled_at IS NOT NULL) AS agent_disabled,
                pa.history_version, pa.last_history_seq, pa.compacted_through_seq,
                i.source_kind, i.status, i.claim_token_hash, i.finished_token_hash, i.claim_instance_id,
                i.claim_restore_epoch, i.claim_history_version,
                (i.lease_expires_at IS NOT NULL AND i.lease_expires_at > now()) AS lease_live,
                i.attempt_count, i.reply_message_id, i.result_summary
           FROM personal_agents pa
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
           JOIN agent_inputs i ON i.owner_id = pa.owner_id AND i.id = $2
          WHERE pa.owner_id = $1
            FOR UPDATE OF pa, i",
    )
    .bind(owner_id)
    .bind(input_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("input not found"))?;

    // 幂等重放：响应丢失后同一持租者重试 finish 返回同一已提交结果，不重复写消息/历史/用量/广播。
    if row.status == "done" {
        if row.finished_token_hash.as_deref() == Some(token_hash.as_str()) {
            let resp = row
                .result_summary
                .and_then(|v| serde_json::from_value::<FinishResp>(v).ok())
                .unwrap_or(FinishResp {
                    input_id: row.input_id,
                    owner_id: row.owner_id,
                    status: "done".to_string(),
                    history_version: row.history_version,
                    last_history_seq: row.last_history_seq,
                    compacted_through_seq: row.compacted_through_seq,
                    appended_seqs: Vec::new(),
                    reply_message_id: row.reply_message_id,
                    reply_seq: None,
                });
            tx.rollback().await?;
            return Ok(resp);
        }
        tx.rollback().await?;
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "lease_superseded",
            "input already finished by another lease",
        ));
    }

    if row.status != "claimed" {
        tx.rollback().await?;
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "lease_not_active",
            "input lease is not active",
        ));
    }

    if row.claim_token_hash.as_deref() != Some(token_hash.as_str()) {
        tx.rollback().await?;
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "lease_superseded",
            "lease token has been superseded",
        ));
    }
    if row.claim_instance_id != Some(st.instance_id) {
        tx.rollback().await?;
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "lease_stale_instance",
            "server restarted; lease is no longer valid",
        ));
    }
    if row.claim_restore_epoch != Some(current_restore_epoch(st)) {
        tx.rollback().await?;
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "lease_stale_epoch",
            "backup restore occurred; lease is no longer valid",
        ));
    }
    if !row.lease_live {
        tx.rollback().await?;
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "lease_expired",
            "input lease has expired",
        ));
    }
    if req.base_history_version != row.history_version
        || row.claim_history_version != Some(row.history_version)
    {
        tx.rollback().await?;
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "history_version_conflict",
            "base_history_version does not match current history_version",
        ));
    }

    // 停用兜底：若个人 Agent 在推理期间被关闭，作废该租约且不发回复、不写历史、不广播。
    if !row.enabled || row.owner_disabled || row.agent_disabled {
        sqlx::query(
            "UPDATE agent_inputs
                SET status = 'failed',
                    last_error = 'personal_agent_disabled',
                    claim_token_hash = NULL,
                    lease_expires_at = NULL,
                    updated_at = now()
              WHERE id = $1",
        )
        .bind(input_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "agent_disabled",
            "personal agent is disabled",
        ));
    }

    // 1. 增量历史：严格连续 seq，保留 SDK 带类型 JSON。
    let mut appended_seqs = Vec::with_capacity(req.history_append.len());
    let mut next_seq = row.last_history_seq;
    for rec in &req.history_append {
        next_seq += 1;
        if let Some(given_seq) = rec.seq {
            if given_seq != next_seq {
                tx.rollback().await?;
                return Err(AppError::coded(
                    StatusCode::BAD_REQUEST,
                    "non_contiguous_history_seq",
                    format!("expected history seq {next_seq}, got {given_seq}"),
                ));
            }
        }
        let recorded_at = rec.timestamp.unwrap_or_else(Utc::now);
        sqlx::query(
            "INSERT INTO agent_history (owner_id, seq, input_id, message, recorded_at)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(owner_id)
        .bind(next_seq)
        .bind(input_id)
        .bind(&rec.message)
        .bind(recorded_at)
        .execute(&mut *tx)
        .await?;
        appended_seqs.push(next_seq);
    }

    // 2. 压缩检查点校验与更新。
    let (new_compacted_seq, new_checkpoint_json) = match req.checkpoint {
        Some(cp) => {
            if cp.compacted_through_seq < row.compacted_through_seq
                || cp.compacted_through_seq > next_seq
            {
                tx.rollback().await?;
                return Err(AppError::bad_request(
                    "compacted_through_seq must be within [current, new_last_history_seq]",
                ));
            }
            let updated_at = cp.updated_at.unwrap_or_else(Utc::now);
            let stored = json!({
                "compacted_through_seq": cp.compacted_through_seq,
                "prefix": cp.prefix,
                "updated_at": updated_at,
            });
            (cp.compacted_through_seq, Some(stored))
        }
        None => (row.compacted_through_seq, None),
    };

    // 3. 短回复通过 write_message 同事务落库（空回复则跳过，仅记上下文）。
    // 设备事件汇报受统一在场/静默/审批策略约束；普通闲聊沿用原规则（notify_silent = false）。
    let notify_eval = if row.source_kind == "device_event" {
        notifications::evaluate_device_event_reply_in_tx(&mut tx, owner_id, input_id).await?
    } else {
        None
    };
    let posted = match reply_spec {
        Some((content, mut reply_to_id)) => {
            // device_event 汇报时，若原触发消息已撤回或不在私聊内，降级为无引用回复，避免阻塞事件回报。
            if row.source_kind == "device_event" {
                if let Some(rt) = reply_to_id {
                    let valid = sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS(
                             SELECT 1 FROM messages
                              WHERE id = $1 AND conversation_id = $2 AND deleted_at IS NULL
                         )",
                    )
                    .bind(rt)
                    .bind(dm_id)
                    .fetch_one(&mut *tx)
                    .await?;
                    if !valid {
                        reply_to_id = None;
                    }
                }
            }
            let client_key = format!("pa_reply:{input_id}");
            let p = domain::write_message(
                &mut tx,
                &PostMessage {
                    client_msg_id: Some(&client_key),
                    reply_to_id,
                    notify_silent: notify_eval.as_ref().is_some_and(|e| e.decision.silent),
                    ..PostMessage::text(dm_id, row.agent_user_id, &content)
                },
                Some(&client_key),
            )
            .await
            .map_err(map_write_err)?;
            Some(p)
        }
        None => None,
    };

    if let Some(p) = &posted {
        tasks::bind_reply_message_in_tx(&mut tx, owner_id, input_id, p.message.id).await?;
    }
    if let Some(eval) = &notify_eval {
        notifications::record_event_reply_notification_in_tx(&mut tx, eval, posted.is_some())
            .await?;
    }

    // 若为 device_event 回报，将本事件待送达的全部受控产物在摘要之后按序分条静默发成标准聊天附件消息
    // （`notify_silent = true`，不二次唤醒主模型、不连响提醒）。
    let artifact_posteds = if row.source_kind == "device_event" {
        let ev_id = sqlx::query_scalar::<_, Uuid>(
            "SELECT id
               FROM agent_events
              WHERE owner_id = $1 AND input_id = $2
              LIMIT 1",
        )
        .bind(owner_id)
        .bind(input_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(ev_id) = ev_id {
            let reply_to = posted.as_ref().map(|p| p.message.id);
            artifacts::deliver_pending_event_artifacts_in_tx(
                &mut tx,
                owner_id,
                dm_id,
                row.agent_user_id,
                ev_id,
                reply_to,
            )
            .await?
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    // 4. 更新 personal_agents 版本、历史水位与检查点；写入用量。
    let new_history_version = row.history_version + 1;
    if let Some(cp_val) = &new_checkpoint_json {
        sqlx::query(
            "UPDATE personal_agents
                SET history_version = $2,
                    last_history_seq = $3,
                    compacted_through_seq = $4,
                    compaction_checkpoint = $5,
                    updated_at = now()
              WHERE owner_id = $1",
        )
        .bind(owner_id)
        .bind(new_history_version)
        .bind(next_seq)
        .bind(new_compacted_seq)
        .bind(cp_val)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            "UPDATE personal_agents
                SET history_version = $2,
                    last_history_seq = $3,
                    updated_at = now()
              WHERE owner_id = $1",
        )
        .bind(owner_id)
        .bind(new_history_version)
        .bind(next_seq)
        .execute(&mut *tx)
        .await?;
    }

    insert_usage_records(&mut tx, owner_id, input_id, &req.usage).await?;

    let reply_message_id = posted.as_ref().map(|p| p.message.id);
    let reply_seq = posted.as_ref().map(|p| p.message.seq);
    let resp = FinishResp {
        input_id,
        owner_id,
        status: "done".to_string(),
        history_version: new_history_version,
        last_history_seq: next_seq,
        compacted_through_seq: new_compacted_seq,
        appended_seqs,
        reply_message_id,
        reply_seq,
    };
    let summary_val = serde_json::to_value(&resp).map_err(AppError::internal)?;

    sqlx::query(
        "UPDATE agent_inputs
            SET status = 'done',
                reply_message_id = $2,
                last_error = NULL,
                finished_token_hash = claim_token_hash,
                claim_token_hash = NULL,
                lease_expires_at = NULL,
                result_summary = $3,
                updated_at = now()
          WHERE id = $1",
    )
    .bind(input_id)
    .bind(reply_message_id)
    .bind(&summary_val)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    // 提交成功且释放所有 DB 锁后再广播新消息（先广播摘要，再按序广播各条静默产物附件消息）。
    if let Some(p) = &posted {
        crate::ws::broadcast_posted(st, dm_id, p).await;
    }
    for art_p in &artifact_posteds {
        crate::ws::broadcast_posted(st, dm_id, art_p).await;
    }

    Ok(resp)
}

pub(crate) async fn fail_input(
    st: &SharedState,
    input_id: Uuid,
    lease_token: &str,
    req: FailReq,
) -> AppResult<FailResp> {
    let error_code = req.error_code.trim();
    if error_code.is_empty() || error_code.chars().count() > MAX_ERROR_CODE_LEN {
        return Err(AppError::bad_request("error_code must be 1-64 chars"));
    }
    let error_message: String = req.error_message.trim().chars().take(MAX_ERROR_MSG_CHARS).collect();
    let user_notice = req
        .user_notice
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.chars().count() > 4000 {
                Err(AppError::bad_request("user_notice exceeds 4000 chars"))
            } else {
                Ok(s.to_string())
            }
        })
        .transpose()?;
    validate_usage_records(&req.usage)?;

    let token_hash = hash_lease_token(lease_token);
    let (owner_id, dm_id) = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT owner_id, dm_id FROM agent_inputs WHERE id = $1",
    )
    .bind(input_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("input not found"))?;

    let mut tx = st.pool.begin().await?;
    sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await?;

    let row = sqlx::query_as::<_, FinishLockRow>(
        "SELECT i.id AS input_id, i.owner_id, pa.agent_user_id,
                pa.enabled, (ou.disabled_at IS NOT NULL) AS owner_disabled,
                (au.disabled_at IS NOT NULL) AS agent_disabled,
                pa.history_version, pa.last_history_seq, pa.compacted_through_seq,
                i.source_kind, i.status, i.claim_token_hash, i.finished_token_hash, i.claim_instance_id,
                i.claim_restore_epoch, i.claim_history_version,
                (i.lease_expires_at IS NOT NULL AND i.lease_expires_at > now()) AS lease_live,
                i.attempt_count, i.reply_message_id, i.result_summary
           FROM personal_agents pa
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
           JOIN agent_inputs i ON i.owner_id = pa.owner_id AND i.id = $2
          WHERE pa.owner_id = $1
            FOR UPDATE OF pa, i",
    )
    .bind(owner_id)
    .bind(input_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("input not found"))?;

    // 幂等重放：同一持租者重试 fail 返回原结果，不重复发错误提示/用量。
    if row.status == "failed" && row.finished_token_hash.as_deref() == Some(token_hash.as_str()) {
        let resp = row
            .result_summary
            .and_then(|v| serde_json::from_value::<FailResp>(v).ok())
            .unwrap_or(FailResp {
                input_id: row.input_id,
                owner_id: row.owner_id,
                status: "failed".to_string(),
                error_code: error_code.to_string(),
                retryable: req.retryable,
                notice_message_id: None,
            });
        tx.rollback().await?;
        return Ok(resp);
    }

    if row.status == "done" {
        tx.rollback().await?;
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "already_finished",
            "input already finished",
        ));
    }

    if row.status != "claimed" {
        tx.rollback().await?;
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "lease_not_active",
            "input lease is not active",
        ));
    }
    if row.claim_token_hash.as_deref() != Some(token_hash.as_str()) {
        tx.rollback().await?;
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "lease_superseded",
            "lease token has been superseded",
        ));
    }
    if row.claim_instance_id != Some(st.instance_id) {
        tx.rollback().await?;
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "lease_stale_instance",
            "server restarted; lease is no longer valid",
        ));
    }
    if row.claim_restore_epoch != Some(current_restore_epoch(st)) {
        tx.rollback().await?;
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "lease_stale_epoch",
            "backup restore occurred; lease is no longer valid",
        ));
    }
    if !row.lease_live {
        tx.rollback().await?;
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "lease_expired",
            "input lease has expired",
        ));
    }
    if row.claim_history_version != Some(row.history_version) {
        tx.rollback().await?;
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "history_version_conflict",
            "history version changed since claim",
        ));
    }
    let notify_eval = if row.source_kind == "device_event" {
        notifications::evaluate_device_event_reply_in_tx(&mut tx, owner_id, input_id).await?
    } else {
        None
    };
    let posted = match user_notice {
        Some(notice) if row.enabled && !row.owner_disabled && !row.agent_disabled => {
            let client_key = format!("pa_fail:{input_id}:{}", row.attempt_count);
            let p = domain::write_message(
                &mut tx,
                &PostMessage {
                    client_msg_id: Some(&client_key),
                    notify_silent: notify_eval.as_ref().is_some_and(|e| e.decision.silent),
                    ..PostMessage::text(dm_id, row.agent_user_id, &notice)
                },
                Some(&client_key),
            )
            .await
            .map_err(map_write_err)?;
            Some(p)
        }
        _ => None,
    };
    if let Some(eval) = &notify_eval {
        notifications::record_event_reply_notification_in_tx(&mut tx, eval, false).await?;
    }

    // 即使主模型摘要失败，也确保已入库的受控设备产物按序静默送达，避免产物孤立遗失。
    let artifact_posteds = if row.source_kind == "device_event"
        && row.enabled
        && !row.owner_disabled
        && !row.agent_disabled
    {
        let ev_id = sqlx::query_scalar::<_, Uuid>(
            "SELECT id
                   FROM agent_events
                  WHERE owner_id = $1 AND input_id = $2
                  LIMIT 1",
        )
        .bind(owner_id)
        .bind(input_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(ev_id) = ev_id {
            artifacts::deliver_pending_event_artifacts_in_tx(
                &mut tx,
                owner_id,
                dm_id,
                row.agent_user_id,
                ev_id,
                posted.as_ref().map(|p| p.message.id),
            )
            .await?
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    insert_usage_records(&mut tx, owner_id, input_id, &req.usage).await?;

    let stored_error = if error_message.is_empty() {
        error_code.to_string()
    } else {
        format!("{error_code}: {error_message}")
    };
    let resp = FailResp {
        input_id,
        owner_id,
        status: "failed".to_string(),
        error_code: error_code.to_string(),
        retryable: req.retryable,
        notice_message_id: posted.as_ref().map(|p| p.message.id),
    };
    let summary_val = serde_json::to_value(&resp).map_err(AppError::internal)?;

    sqlx::query(
        "UPDATE agent_inputs
            SET status = 'failed',
                last_error = $2,
                finished_token_hash = claim_token_hash,
                claim_token_hash = NULL,
                lease_expires_at = NULL,
                result_summary = $3,
                updated_at = now()
          WHERE id = $1",
    )
    .bind(input_id)
    .bind(&stored_error)
    .bind(&summary_val)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    if let Some(p) = &posted {
        crate::ws::broadcast_posted(st, dm_id, p).await;
    }
    for art_p in &artifact_posteds {
        crate::ws::broadcast_posted(st, dm_id, art_p).await;
    }

    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_sdk_typed_history_json_shape() {
        let valid = json!({
            "role": "assistant",
            "parts": [
                {"type": "thinking", "text": "plan", "thought_signature": "sig-1"},
                {"type": "tool_call", "id": "tc1", "name": "search", "arguments": "{\"q\":\"a\"}", "thought_signature": "sig-2"},
                {"type": "text", "text": "done"}
            ]
        });
        assert!(validate_sdk_message(&valid).is_ok());
        assert!(validate_sdk_message(&json!({"role": "user"})).is_ok());
        assert!(validate_sdk_message(&json!({"parts": []})).is_err());
        assert!(validate_sdk_message(&json!({"role": "user", "parts": [{"type": "bogus"}]})).is_err());
    }
}
