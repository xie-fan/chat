use super::*;
use crate::api::{self, AVATAR_MAX_BYTES, UPLOAD_BODY_MARGIN};
use crate::auth;
use crate::domain;
use crate::error::{AppError, AppResult};
use crate::model::AiBatchContext;
use crate::state::SharedState;
use axum::{
    extract::{DefaultBodyLimit, Multipart, Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post, put},
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use uuid::Uuid;

pub fn router(cfg: &crate::config::Config) -> Router<SharedState> {
    Router::new()
        .route("/", get(get_personal_agent).put(put_personal_agent))
        .route("/models", get(list_my_models))
        .route("/hosts", get(list_my_hosts))
        .route("/hosts/{host_id}", get(get_my_host))
        .route(
            "/hosts/{host_id}/binding",
            put(bind_my_host_harness).delete(unbind_my_host_harness),
        )
        .route("/hosts/{host_id}/verify-legacy", post(verify_my_legacy_host))
        .route(
            "/avatar",
            put(put_personal_agent_avatar)
                .delete(delete_personal_agent_avatar)
                .layer(DefaultBodyLimit::max(AVATAR_MAX_BYTES + UPLOAD_BODY_MARGIN)),
        )
        .route("/batches/{batch_id}/cancel", post(cancel_batch))
        .route("/inputs/{input_id}/retry", post(retry_failed_input))
        .route("/messages/{message_id}/detail", get(get_my_message_detail))
        .route("/tasks", get(list_my_tasks))
        .route("/tasks/{task_id}", get(get_my_task))
        .route("/tasks/{task_id}/actions", post(post_my_task_action))
        .route(
            "/host-ops/{task_id}/artifacts",
            post(host_attachments::upload_host_task_artifact).layer(DefaultBodyLimit::max(
                cfg.upload_max_bytes + UPLOAD_BODY_MARGIN,
            )),
        )
        .route(
            "/host-ops/{task_id}/{operation_id}/attachments/{attachment_id}",
            get(host_attachments::download_host_op_attachment),
        )
}

#[derive(sqlx::FromRow)]
struct PersonalAgentRow {
    enabled: bool,
    agent_user_id: Uuid,
    dm_id: Uuid,
    username: String,
    display_name: String,
    persona: String,
    default_harness: String,
    has_avatar: bool,
    avatar_version: i32,
    primary_model_id: Option<Uuid>,
    summary_model_id: Option<Uuid>,
    stt_model_id: Option<Uuid>,
    updated_at: DateTime<Utc>,
}

impl From<PersonalAgentRow> for PersonalAgentView {
    fn from(r: PersonalAgentRow) -> Self {
        let summary_follows_primary = r.summary_model_id.is_none();
        let effective_summary_model_id = r.summary_model_id.or(r.primary_model_id);
        Self {
            enabled: r.enabled,
            agent_user_id: Some(r.agent_user_id),
            dm_id: Some(r.dm_id),
            username: Some(r.username),
            display_name: r.display_name,
            persona: r.persona,
            default_harness: r.default_harness,
            has_avatar: r.has_avatar,
            avatar_version: r.avatar_version,
            primary_model_id: r.primary_model_id,
            summary_model_id: r.summary_model_id,
            summary_follows_primary,
            effective_summary_model_id,
            stt_model_id: r.stt_model_id,
            updated_at: Some(r.updated_at),
        }
    }
}

async fn require_human_owner(st: &SharedState, headers: &HeaderMap) -> AppResult<Uuid> {
    let user = auth::require_user(st, headers).await?;
    let is_human =
        sqlx::query_scalar::<_, bool>("SELECT account_kind = 'human' FROM users WHERE id = $1")
            .bind(user.id)
            .fetch_one(&st.pool)
            .await?;
    if !is_human {
        return Err(AppError::forbidden("只有普通用户账号可以使用个人 Agent"));
    }
    Ok(user.id)
}

async fn load_view<'e, E>(executor: E, owner_id: Uuid) -> AppResult<PersonalAgentView>
where
    E: sqlx::PgExecutor<'e>,
{
    let row = sqlx::query_as::<_, PersonalAgentRow>(
        "SELECT pa.enabled, pa.agent_user_id, pa.dm_id,
                u.username::text AS username, u.display_name,
                pa.persona, pa.default_harness, (u.avatar_path IS NOT NULL) AS has_avatar,
                u.avatar_version, pa.primary_model_id, pa.summary_model_id,
                pa.stt_model_id, pa.updated_at
           FROM personal_agents pa
           JOIN users u ON u.id = pa.agent_user_id
          WHERE pa.owner_id = $1",
    )
    .bind(owner_id)
    .fetch_optional(executor)
    .await?;
    Ok(row
        .map(PersonalAgentView::from)
        .unwrap_or_else(PersonalAgentView::unprovisioned))
}

fn notify_owner(st: &SharedState, owner_id: Uuid) {
    api::notify(st, &[owner_id], "friends");
    api::notify(st, &[owner_id], "conversations");
    api::notify(st, &[owner_id], "personal_agent");
}

async fn insert_agent_user(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner_id: Uuid,
    display_name: &str,
) -> AppResult<Uuid> {
    // 密码哈希固定为不可解析的 '!'，且 account_kind='bot'，天然禁登录、禁搜、禁加好友。
    // 用 ON CONFLICT (username) DO NOTHING 避免用户名冲突导致事务中止，其他错误照常返回。
    for _ in 0..5 {
        let username = generate_agent_username();
        let id = sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO users (username, display_name, password_hash, bot_owner_id, account_kind)
             VALUES ($1, $2, '!', $3, 'bot')
             ON CONFLICT (username) DO NOTHING
             RETURNING id",
        )
        .bind(&username)
        .bind(display_name)
        .bind(owner_id)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some(id) = id {
            return Ok(id);
        }
    }
    Err(AppError::internal("failed to allocate personal agent username"))
}

fn resolve_summary_patch(req: &UpdatePersonalAgentReq) -> AppResult<Option<Option<Uuid>>> {
    match (req.summary_follow_primary, req.summary_model_id) {
        (Some(true), Some(Some(_))) => Err(AppError::bad_request(
            "summary_follow_primary=true cannot be combined with summary_model_id",
        )),
        (Some(true), _) => Ok(Some(None)),
        (Some(false), Some(None)) => Err(AppError::bad_request(
            "summary_follow_primary=false requires a non-null summary_model_id",
        )),
        _ => Ok(req.summary_model_id),
    }
}

async fn validate_model_patches(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner_id: Uuid,
    primary_patch: Option<Option<Uuid>>,
    summary_patch: Option<Option<Uuid>>,
    stt_patch: Option<Option<Uuid>>,
) -> AppResult<()> {
    if let Some(Some(mid)) = primary_patch {
        models::validate_owner_model_selection(tx, owner_id, mid, models::KIND_LLM).await?;
    }
    if let Some(Some(mid)) = summary_patch {
        models::validate_owner_model_selection(tx, owner_id, mid, models::KIND_LLM).await?;
    }
    if let Some(Some(mid)) = stt_patch {
        models::validate_owner_model_selection(tx, owner_id, mid, models::KIND_STT).await?;
    }
    Ok(())
}

/// GET /v1/personal-agent：返回当前用户的个人 Agent 身份与设置（未启用过时返回未初始化态）。
async fn get_personal_agent(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<PersonalAgentView>> {
    let uid = require_human_owner(&st, &headers).await?;
    Ok(Json(load_view(&st.pool, uid).await?))
}

/// GET /v1/personal-agent/models：返回当前用户已获授权且处于启用状态的模型列表（不含密钥/地址）。
async fn list_my_models(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<Vec<models::UserModelView>>> {
    let uid = require_human_owner(&st, &headers).await?;
    Ok(Json(
        models::list_authorized_models_for_user(&st.pool, uid).await?,
    ))
}

#[derive(Default, Deserialize)]
struct HostsQuery {
    #[serde(default)]
    refresh: Option<u8>,
}

/// GET /v1/personal-agent/hosts：返回当前主人拥有 owner/operator 授权的机器、绑定状态、项目清单与入口。
async fn list_my_hosts(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<HostsQuery>,
) -> AppResult<Json<Vec<PersonalAgentHostView>>> {
    let uid = require_human_owner(&st, &headers).await?;
    Ok(Json(
        devices::list_allowed_hosts_for_owner(&st, uid, q.refresh == Some(1)).await?,
    ))
}

/// GET /v1/personal-agent/hosts/{host_id}：返回单台获准机器的状态、项目清单与入口。
async fn get_my_host(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
    Query(q): Query<HostsQuery>,
) -> AppResult<Json<PersonalAgentHostView>> {
    let uid = require_human_owner(&st, &headers).await?;
    Ok(Json(
        devices::get_allowed_host_for_owner(&st, uid, host_id, q.refresh == Some(1)).await?,
    ))
}

/// PUT /v1/personal-agent/hosts/{host_id}/binding：在 owner/operator 授权与配对凭据校验通过后绑定机器通知令牌。
async fn bind_my_host_harness(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
    Json(req): Json<BindHostHarnessReq>,
) -> AppResult<Json<HostHarnessBindingView>> {
    let uid = require_human_owner(&st, &headers).await?;
    Ok(Json(
        devices::bind_host_harness(&st, uid, host_id, req).await?,
    ))
}

/// DELETE /v1/personal-agent/hosts/{host_id}/binding：解绑当前用户在该宿主上的机器通知令牌与本机快照。
async fn unbind_my_host_harness(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
) -> AppResult<StatusCode> {
    let uid = require_human_owner(&st, &headers).await?;
    devices::unbind_host_harness(&st, uid, host_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// POST /v1/personal-agent/hosts/{host_id}/verify-legacy：校验旧版无 account_user_id 的 host-auth.json 归属。
async fn verify_my_legacy_host(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(host_id): Path<Uuid>,
    Json(req): Json<VerifyLegacyHostReq>,
) -> AppResult<Json<LegacyHostClaimView>> {
    let uid = require_human_owner(&st, &headers).await?;
    Ok(Json(
        devices::verify_legacy_host_claim(&st, uid, host_id, req).await?,
    ))
}

/// PUT /v1/personal-agent：启停或更新昵称/性格/模型选择；首次启用原子建号、建好友、建唯一 DM，
/// 多端并发启用或停用后重开均复用同一 agent_user_id 与 dm_id。
/// 已初始化后的更新与 write_message / cancel_batch / claim / finish 保持统一锁序：
/// 先 conversations(dm_id)，后 personal_agents(owner_id)，再 agent_input_batches / agent_inputs。
async fn put_personal_agent(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<UpdatePersonalAgentReq>,
) -> AppResult<Json<PersonalAgentView>> {
    let uid = require_human_owner(&st, &headers).await?;
    let display_name = req
        .display_name
        .as_deref()
        .map(normalize_display_name)
        .transpose()?;
    let persona = req.persona.as_deref().map(normalize_persona).transpose()?;
    let default_harness = req
        .default_harness
        .as_deref()
        .map(normalize_default_harness)
        .transpose()?;
    let primary_patch = req.primary_model_id;
    let summary_patch = resolve_summary_patch(&req)?;
    let stt_patch = req.stt_model_id;
    let has_setting_patch = display_name.is_some()
        || persona.is_some()
        || default_harness.is_some()
        || primary_patch.is_some()
        || summary_patch.is_some()
        || stt_patch.is_some();

    for _ in 0..2 {
        let mut tx = st.pool.begin().await?;
        let existing_dm = sqlx::query_scalar::<_, Uuid>(
            "SELECT dm_id FROM personal_agents WHERE owner_id = $1",
        )
        .bind(uid)
        .fetch_optional(&mut *tx)
        .await?;

        if let Some(dm_id) = existing_dm {
            // 与 write_message / finish / cancel_batch 保持一致的锁序：conversations → personal_agents → batches → inputs。
            sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
                .bind(dm_id)
                .execute(&mut *tx)
                .await?;
            let (account_kind, disabled) = sqlx::query_as::<_, (String, bool)>(
                "SELECT account_kind, disabled_at IS NOT NULL FROM users WHERE id = $1",
            )
            .bind(uid)
            .fetch_one(&mut *tx)
            .await?;
            if disabled {
                return Err(AppError::forbidden("账号已被禁用"));
            }
            if account_kind != "human" {
                return Err(AppError::forbidden("只有普通用户账号可以使用个人 Agent"));
            }

            let (
                agent_user_id,
                cur_enabled,
                cur_persona,
                cur_default_harness,
                cur_primary,
                cur_summary,
                cur_stt,
            ) = sqlx::query_as::<
                _,
                (
                    Uuid,
                    bool,
                    String,
                    String,
                    Option<Uuid>,
                    Option<Uuid>,
                    Option<Uuid>,
                ),
            >(
                "SELECT agent_user_id, enabled, persona, default_harness,
                        primary_model_id, summary_model_id, stt_model_id
                   FROM personal_agents
                  WHERE owner_id = $1
                  FOR UPDATE",
            )
            .bind(uid)
            .fetch_one(&mut *tx)
            .await?;

            validate_model_patches(&mut tx, uid, primary_patch, summary_patch, stt_patch).await?;

            let next_enabled = req.enabled.unwrap_or(cur_enabled);
            let next_persona = persona.as_deref().unwrap_or(&cur_persona);
            let next_default_harness = default_harness.as_deref().unwrap_or(&cur_default_harness);
            let next_primary = primary_patch.unwrap_or(cur_primary);
            let next_summary = summary_patch.unwrap_or(cur_summary);
            let next_stt = stt_patch.unwrap_or(cur_stt);

            sqlx::query(
                "UPDATE personal_agents
                    SET enabled = $2, persona = $3, default_harness = $4,
                        primary_model_id = $5, summary_model_id = $6, stt_model_id = $7,
                        updated_at = now()
                  WHERE owner_id = $1",
            )
            .bind(uid)
            .bind(next_enabled)
            .bind(next_persona)
            .bind(next_default_harness)
            .bind(next_primary)
            .bind(next_summary)
            .bind(next_stt)
            .execute(&mut *tx)
            .await?;
            let disabled_retry_notices = if cur_enabled && !next_enabled {
                // 停用时关闭未完成的组合批次，并作废在途已领取租约，保证关闭后无延迟回复。
                sqlx::query(
                    "UPDATE agent_input_batches
                        SET status = 'cancelled', updated_at = now()
                      WHERE owner_id = $1 AND status = 'collecting'",
                )
                .bind(uid)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "UPDATE agent_inputs
                        SET status = 'failed',
                            last_error = 'personal_agent_disabled',
                            claim_token_hash = NULL,
                            lease_expires_at = NULL,
                            updated_at = now()
                      WHERE owner_id = $1 AND status IN ('pending', 'claimed')",
                )
                .bind(uid)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "UPDATE agent_events
                        SET deferred_reminder_state = 'resolved'
                      WHERE owner_id = $1 AND deferred_reminder_state = 'pending'",
                )
                .bind(uid)
                .execute(&mut *tx)
                .await?;
                sqlx::query_scalar::<_, String>(
                    "SELECT result_summary->>'notice_message_id'
                       FROM agent_inputs
                      WHERE owner_id = $1
                        AND dm_id = $2
                        AND status = 'failed'
                        AND result_summary->>'notice_message_id' IS NOT NULL
                      ORDER BY updated_at DESC
                      LIMIT 50",
                )
                .bind(uid)
                .bind(dm_id)
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .filter_map(|raw| Uuid::parse_str(raw.trim()).ok())
                .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            if let Some(name) = display_name.as_deref() {
                sqlx::query("UPDATE users SET display_name = $2 WHERE id = $1")
                    .bind(agent_user_id)
                    .bind(name)
                    .execute(&mut *tx)
                    .await?;
            }
            let view = load_view(&mut *tx, uid).await?;
            tx.commit().await?;
            notify_owner(&st, uid);
            detail::emit_retry_notice_updates(&st, uid, dm_id, &disabled_retry_notices).await;
            return Ok(Json(view));
        }

        // 首次初始化路径：锁主人行串行化多端并发首次启用；若竞争中已被另一端建好，则回滚重走上面的统一锁序路径。
        let (account_kind, disabled) = sqlx::query_as::<_, (String, bool)>(
            "SELECT account_kind, disabled_at IS NOT NULL FROM users WHERE id = $1 FOR UPDATE",
        )
        .bind(uid)
        .fetch_one(&mut *tx)
        .await?;
        if disabled {
            return Err(AppError::forbidden("账号已被禁用"));
        }
        if account_kind != "human" {
            return Err(AppError::forbidden("只有普通用户账号可以使用个人 Agent"));
        }

        let raced = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM personal_agents WHERE owner_id = $1)",
        )
        .bind(uid)
        .fetch_one(&mut *tx)
        .await?;
        if raced {
            tx.rollback().await?;
            continue;
        }

        match req.enabled {
            Some(true) => {
                validate_model_patches(&mut tx, uid, primary_patch, summary_patch, stt_patch)
                    .await?;
                let name = display_name.as_deref().unwrap_or(DEFAULT_DISPLAY_NAME);
                let persona_val = persona.as_deref().unwrap_or_default();
                let default_harness_val = default_harness.as_deref().unwrap_or("auto");
                let next_primary = primary_patch.flatten();
                let next_summary = summary_patch.flatten();
                let next_stt = stt_patch.flatten();
                let agent_user_id = insert_agent_user(&mut tx, uid, name).await?;
                let (lo, hi) = domain::canonical_pair(uid, agent_user_id);
                sqlx::query(
                    "INSERT INTO friendships (user_a, user_b) VALUES ($1, $2) ON CONFLICT DO NOTHING",
                )
                .bind(lo)
                .bind(hi)
                .execute(&mut *tx)
                .await?;
                let dm_id = domain::ensure_dm(&mut tx, uid, agent_user_id).await?;
                sqlx::query(
                    "INSERT INTO personal_agents
                         (owner_id, agent_user_id, dm_id, enabled, persona, default_harness,
                          primary_model_id, summary_model_id, stt_model_id)
                     VALUES ($1, $2, $3, true, $4, $5, $6, $7, $8)",
                )
                .bind(uid)
                .bind(agent_user_id)
                .bind(dm_id)
                .bind(persona_val)
                .bind(default_harness_val)
                .bind(next_primary)
                .bind(next_summary)
                .bind(next_stt)
                .execute(&mut *tx)
                .await?;
                let view = load_view(&mut *tx, uid).await?;
                tx.commit().await?;
                notify_owner(&st, uid);
                return Ok(Json(view));
            }
            Some(false) if !has_setting_patch => {
                tx.commit().await?;
                return Ok(Json(PersonalAgentView::unprovisioned()));
            }
            _ => {
                return Err(AppError::bad_request("请先启用个人 Agent"));
            }
        }
    }

    Err(AppError::conflict("personal agent state changed, retry"))
}

async fn require_agent_user_id(st: &SharedState, owner_id: Uuid) -> AppResult<Uuid> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT agent_user_id FROM personal_agents WHERE owner_id = $1",
    )
    .bind(owner_id)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("personal agent not found"))
}

/// PUT /v1/personal-agent/avatar：复用现有头像上传、魔数校验、存储、版本递增与通知机制。
async fn put_personal_agent_avatar(
    State(st): State<SharedState>,
    headers: HeaderMap,
    mp: Multipart,
) -> AppResult<Json<PersonalAgentView>> {
    let uid = require_human_owner(&st, &headers).await?;
    let agent_user_id = require_agent_user_id(&st, uid).await?;
    api::put_avatar_for_user(&st, agent_user_id, mp).await?;
    api::notify(&st, &[uid], "friends");
    api::notify(&st, &[uid], "personal_agent");
    Ok(Json(load_view(&st.pool, uid).await?))
}

/// DELETE /v1/personal-agent/avatar：复用现有头像移除与同步机制。
async fn delete_personal_agent_avatar(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<PersonalAgentView>> {
    let uid = require_human_owner(&st, &headers).await?;
    let agent_user_id = require_agent_user_id(&st, uid).await?;
    api::delete_avatar_for_user(&st, agent_user_id).await?;
    api::notify(&st, &[uid], "friends");
    api::notify(&st, &[uid], "personal_agent");
    Ok(Json(load_view(&st.pool, uid).await?))
}

/// POST /v1/personal-agent/batches/{batch_id}/cancel：
/// 仅当前主人可取消自己的未完成组合批次；重复取消幂等返回 cancelled，已完成批次返回 409。
async fn cancel_batch(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(batch_id): Path<String>,
) -> AppResult<Json<CancelBatchResp>> {
    let uid = require_human_owner(&st, &headers).await?;
    if !AiBatchContext::valid_id(&batch_id) {
        return Err(AppError::bad_request("invalid batch id"));
    }

    let mut tx = st.pool.begin().await?;
    let Some(dm_id) = sqlx::query_scalar::<_, Uuid>(
        "SELECT dm_id FROM personal_agents WHERE owner_id = $1",
    )
    .bind(uid)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Err(AppError::not_found("batch not found"));
    };

    // 与 write_message / put_personal_agent 保持相同锁序（conversations → agent_input_batches），避免死锁。
    sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await?;

    let Some((row_id, item_count, status)) = sqlx::query_as::<_, (Uuid, i32, String)>(
        "SELECT id, item_count, status
           FROM agent_input_batches
          WHERE owner_id = $1 AND batch_key = $2
          FOR UPDATE",
    )
    .bind(uid)
    .bind(&batch_id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Err(AppError::not_found("batch not found"));
    };

    if status == "completed" {
        return Err(AppError::conflict("batch already completed"));
    }
    if status == "collecting" {
        sqlx::query(
            "UPDATE agent_input_batches
                SET status = 'cancelled', updated_at = now()
              WHERE id = $1",
        )
        .bind(row_id)
        .execute(&mut *tx)
        .await?;
    }

    let received_count = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM agent_input_batch_items WHERE batch_id = $1",
    )
    .bind(row_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(Json(CancelBatchResp {
        batch_id,
        status: "cancelled".to_string(),
        received_count,
        item_count,
    }))
}

/// POST /v1/personal-agent/inputs/{input_id}/retry：
/// 仅主人可将自己失败、未产出最终回复、未禁用、未撤回且未显式标为 retryable=false 的输入重新放回待处理队列
/// （保留原 input_id、attempt_count 与已登记 agent_operations，防止重复回复、重复派发任务或跨账号访问），
/// 并向在线主人全端同步失效旧失败提示消息的重试入口。
async fn retry_failed_input(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(input_id): Path<Uuid>,
) -> AppResult<Json<RetryInputResp>> {
    let uid = require_human_owner(&st, &headers).await?;
    let mut tx = st.pool.begin().await?;
    let Some(dm_id) = sqlx::query_scalar::<_, Uuid>(
        "SELECT dm_id FROM personal_agents WHERE owner_id = $1",
    )
    .bind(uid)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Err(AppError::not_found("input not found"));
    };

    sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await?;
    let (enabled, owner_disabled, agent_disabled) = sqlx::query_as::<_, (bool, bool, bool)>(
        "SELECT pa.enabled, (ou.disabled_at IS NOT NULL), (au.disabled_at IS NOT NULL)
           FROM personal_agents pa
           JOIN users ou ON ou.id = pa.owner_id
           JOIN users au ON au.id = pa.agent_user_id
          WHERE pa.owner_id = $1
            FOR UPDATE OF pa",
    )
    .bind(uid)
    .fetch_one(&mut *tx)
    .await?;
    if !enabled || owner_disabled || agent_disabled {
        return Err(AppError::conflict("personal agent is disabled"));
    }

    #[derive(sqlx::FromRow)]
    struct RetryInputRow {
        seq: i64,
        message_id: Option<Uuid>,
        batch_id: Option<Uuid>,
        status: String,
        reply_message_id: Option<Uuid>,
        last_error: Option<String>,
        result_summary: Option<serde_json::Value>,
    }

    let Some(row) = sqlx::query_as::<_, RetryInputRow>(
        "SELECT seq, message_id, batch_id, status, reply_message_id, last_error, result_summary
           FROM agent_inputs
          WHERE id = $1 AND owner_id = $2 AND dm_id = $3
          FOR UPDATE",
    )
    .bind(input_id)
    .bind(uid)
    .bind(dm_id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Err(AppError::not_found("input not found"));
    };

    if row.status == "done" || row.reply_message_id.is_some() {
        return Err(AppError::conflict("input already completed"));
    }
    if row.status != "failed" {
        return Err(AppError::conflict("only failed inputs can be retried"));
    }
    if row.last_error.as_deref() == Some("personal_agent_disabled") {
        return Err(AppError::conflict("input is not retryable"));
    }
    let explicit_non_retryable = row
        .result_summary
        .as_ref()
        .and_then(|v| v.get("retryable"))
        .and_then(serde_json::Value::as_bool)
        == Some(false);
    if explicit_non_retryable {
        return Err(AppError::conflict("input is not retryable"));
    }

    let notice_message_id = row
        .result_summary
        .as_ref()
        .and_then(|v| v.get("notice_message_id"))
        .and_then(serde_json::Value::as_str)
        .and_then(|raw| Uuid::parse_str(raw.trim()).ok());
    if let Some(nid) = notice_message_id {
        let notice_recalled = sqlx::query_scalar::<_, bool>(
            "SELECT deleted_at IS NOT NULL FROM messages WHERE id = $1 AND conversation_id = $2",
        )
        .bind(nid)
        .bind(dm_id)
        .fetch_optional(&mut *tx)
        .await?;
        if notice_recalled == Some(true) {
            return Err(AppError::conflict("retry notice was recalled"));
        }
    }

    if let Some(mid) = row.message_id {
        let active_source = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(
                 SELECT 1 FROM messages
                  WHERE id = $1 AND conversation_id = $2 AND deleted_at IS NULL
             )",
        )
        .bind(mid)
        .bind(dm_id)
        .fetch_one(&mut *tx)
        .await?;
        if !active_source {
            return Err(AppError::conflict("source message was recalled"));
        }
    }

    if let Some(bid) = row.batch_id {
        let active_batch = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM agent_input_batch_items WHERE batch_id = $1)
                AND NOT EXISTS(
                    SELECT 1
                      FROM agent_input_batch_items bi
                      JOIN messages m ON m.id = bi.message_id
                     WHERE bi.batch_id = $1 AND m.deleted_at IS NOT NULL
                )",
        )
        .bind(bid)
        .fetch_one(&mut *tx)
        .await?;
        if !active_batch {
            return Err(AppError::conflict("source message was recalled"));
        }
    }

    sqlx::query(
        "UPDATE agent_inputs
            SET status = 'pending',
                last_error = NULL,
                claim_token_hash = NULL,
                finished_token_hash = NULL,
                claim_worker_id = NULL,
                claim_instance_id = NULL,
                claim_restore_epoch = NULL,
                claim_history_version = NULL,
                claimed_at = NULL,
                lease_expires_at = NULL,
                result_summary = NULL,
                updated_at = now()
          WHERE id = $1",
    )
    .bind(input_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    if let Some(nid) = notice_message_id {
        detail::emit_retry_notice_updates(&st, uid, dm_id, &[nid]).await;
    }

    Ok(Json(RetryInputResp {
        input_id,
        seq: row.seq,
        status: "pending".to_string(),
    }))
}

/// GET /v1/personal-agent/messages/{message_id}/detail：
/// 按需获取单条私聊消息对应的当轮任务详情（实际发出指令、附件、原文 Markdown、精准目标、允许操作与产物）；
/// 跨用户、非成员、非任务消息或已撤回消息均返回 404。
async fn get_my_message_detail(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(message_id): Path<Uuid>,
) -> AppResult<Json<detail::MessageTaskDetailView>> {
    let uid = require_human_owner(&st, &headers).await?;
    Ok(Json(
        detail::get_message_detail_for_owner(&st, uid, message_id).await?,
    ))
}

/// GET /v1/personal-agent/tasks：返回当前主人自己的个人 Agent 任务清单（支持按状态、宿主、消息引用筛选）。
async fn list_my_tasks(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<tasks::ListTasksQuery>,
) -> AppResult<Json<Vec<tasks::TaskView>>> {
    let uid = require_human_owner(&st, &headers).await?;
    Ok(Json(tasks::list_tasks_for_owner(&st, uid, &q).await?))
}

/// GET /v1/personal-agent/tasks/{task_id}：返回当前主人单条任务的完整操作与事件记录（跨用户 404）。
async fn get_my_task(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(task_id): Path<Uuid>,
) -> AppResult<Json<tasks::TaskView>> {
    let uid = require_human_owner(&st, &headers).await?;
    Ok(Json(tasks::get_task_for_owner(&st, uid, task_id).await?))
}

/// POST /v1/personal-agent/tasks/{task_id}/actions：客户端主人处理取消等任务动作。
async fn post_my_task_action(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(task_id): Path<Uuid>,
    Json(req): Json<tasks::ClientTaskActionReq>,
) -> AppResult<Json<tasks::OperateTaskResp>> {
    let uid = require_human_owner(&st, &headers).await?;
    Ok(Json(
        tasks::execute_client_task_action(&st, uid, task_id, req).await?,
    ))
}
