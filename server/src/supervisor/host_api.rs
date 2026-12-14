use axum::{
    extract::{DefaultBodyLimit, Multipart, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Duration, Utc};
use dashmap::DashMap;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use std::{collections::VecDeque, sync::OnceLock, time::Instant};
use uuid::Uuid;

use crate::{
    acp::authz::{self, HostRole},
    auth::require_host_auth,
    domain::{self, PostError},
    error::{is_unique_violation, AppError, AppResult},
    state::SharedState,
    supervisor::{self, SubagentRefView, SupervisorDelegationView},
};

static RATE: OnceLock<DashMap<Uuid, VecDeque<Instant>>> = OnceLock::new();

#[derive(Deserialize)]
struct HostMessageReq {
    conversation_id: Uuid,
    #[serde(default)]
    content: String,
    client_msg_id: Option<String>,
    #[serde(default)]
    attachment_id: Option<Uuid>,
    reply_to_id: Option<Uuid>,
    subagent_refs: Option<Vec<SubagentRefView>>,
}
#[derive(Deserialize)]
struct RecentQuery {
    limit: Option<i64>,
}
#[derive(Deserialize)]
struct ByIdsQuery {
    ids: Option<String>,
}
#[derive(Deserialize)]
struct ApprovalReq {
    id: Option<Uuid>,
    conversation_id: Uuid,
    subagent_run_id: String,
    identity_name: String,
    project_name: Option<String>,
    tool_kind: Option<String>,
    tool_title: String,
    command_preview: String,
    expires_at: Option<DateTime<Utc>>,
    timeout_secs: Option<i64>,
    client_msg_id: Option<String>,
}
#[derive(Deserialize)]
struct ResolveReq {
    decision: String,
    decided_by_user_id: Option<Uuid>,
    decided_by_name: Option<String>,
}
#[derive(Deserialize)]
struct DelegationReq {
    target_host_id: Option<Uuid>,
    target_supervisor_id: Option<Uuid>,
    target_supervisor: Option<String>,
    parent_delegation_id: Option<Uuid>,
    conversation_id: Option<Uuid>,
    title: Option<String>,
    goal: String,
    repo_url: Option<String>,
    branch_or_commit: Option<String>,
    constraints_json: Option<Value>,
    acceptance: Option<String>,
    idempotency_key: Option<String>,
}
#[derive(Deserialize)]
struct CompleteReq {
    state: String,
    result_summary: Option<String>,
    error_text: Option<String>,
}
#[derive(Deserialize)]
struct CancelDelegationReq {
    reason: Option<String>,
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}
async fn require_active_host_supervisor(
    st: &SharedState,
    h: &HeaderMap,
) -> AppResult<(Uuid, supervisor::SupervisorRow)> {
    let hid = require_host_auth(st, h).await?.host_id;
    let s = supervisor::load_supervisor_row_by_host(st, hid)
        .await?
        .ok_or_else(|| AppError::not_found("supervisor not found"))?;
    if s.disabled_at.is_some() {
        return Err(AppError::forbidden("supervisor disabled"));
    }
    Ok((hid, s))
}
fn rate_limit(host: Uuid) -> AppResult<()> {
    let m = RATE.get_or_init(DashMap::new);
    let now = Instant::now();
    let mut q = m.entry(host).or_default();
    while q
        .front()
        .map(|t| now.duration_since(*t).as_secs() >= 60)
        .unwrap_or(false)
    {
        q.pop_front();
    }
    if q.len() >= 60 {
        return Err(AppError::coded(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "host message rate limit exceeded (60/min)",
        ));
    }
    q.push_back(now);
    Ok(())
}
fn post_err(e: PostError) -> AppError {
    let (c, m) = e.into_ws();
    if c == "internal" {
        AppError::coded(StatusCode::INTERNAL_SERVER_ERROR, c, m)
    } else if c == "forbidden" || c == "not_member" {
        AppError::forbidden(m)
    } else {
        AppError::bad_request(m)
    }
}

async fn post_host_message(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<HostMessageReq>,
) -> AppResult<Json<Value>> {
    let (host, sup) = require_active_host_supervisor(&st, &headers).await?;
    rate_limit(host)?;
    let trimmed = req.content.trim();
    if (trimmed.is_empty() && req.attachment_id.is_none()) || trimmed.chars().count() > 4000 {
        return Err(AppError::bad_request("content must be 1..=4000 characters"));
    }
    if domain::membership(&st.pool, req.conversation_id, sup.bot_user_id)
        .await?
        .is_none()
    {
        return Err(AppError::forbidden("supervisor is not a member"));
    }
    let mut refs = req.subagent_refs.unwrap_or_default();
    refs.truncate(20);
    for r in &mut refs {
        r.host_id = host;
        r.conversation_id = Some(req.conversation_id);
        r.title = truncate(&r.title, 200);
        if let Some(s) = &r.summary {
            r.summary = Some(truncate(s, 1000));
        }
    }
    let posted = domain::post_message(
        &st.pool,
        domain::PostMessage {
            client_msg_id: req.client_msg_id.as_deref(),
            attachment_id: req.attachment_id,
            reply_to_id: req.reply_to_id,
            supervisor_approval: false,
            no_mentions: false,
            ..domain::PostMessage::text(req.conversation_id, sup.bot_user_id, trimmed)
        },
    )
    .await
    .map_err(post_err)?;
    if posted.inserted {
        if !refs.is_empty() {
            sqlx::query("UPDATE messages SET subagent_refs=$2 WHERE id=$1")
                .bind(posted.message.id)
                .bind(serde_json::to_value(&refs).unwrap())
                .execute(&st.pool)
                .await
                .map_err(|e| {
                    AppError::coded(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string())
                })?;
        }
        supervisor::broadcast_supervisor_message(
            &st,
            &posted,
            host,
            if refs.is_empty() { None } else { Some(&refs) },
            None,
            req.client_msg_id.as_deref(),
        )
        .await;
        crate::push::schedule(&st, req.conversation_id, &posted);
        crate::fcm::schedule(&st, &posted.message);
    }
    Ok(Json(
        json!({"id":posted.message.id,"seq":posted.message.seq,"inserted":posted.inserted,"message":posted.message}),
    ))
}

async fn recent_messages(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<RecentQuery>,
) -> AppResult<Json<Vec<crate::model::MessageView>>> {
    let (_, sup) = require_active_host_supervisor(&st, &headers).await?;
    if domain::membership(&st.pool, id, sup.bot_user_id)
        .await?
        .is_none()
    {
        return Err(AppError::forbidden("supervisor is not a member"));
    }
    Ok(Json(
        domain::messages_latest(
            &st.pool,
            id,
            sup.bot_user_id,
            q.limit.unwrap_or(16).clamp(1, 50),
        )
        .await?,
    ))
}

async fn messages_by_ids_for_host(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<ByIdsQuery>,
) -> AppResult<Json<Vec<crate::model::MessageView>>> {
    let (_, sup) = require_active_host_supervisor(&st, &headers).await?;
    if domain::membership(&st.pool, id, sup.bot_user_id)
        .await?
        .is_none()
    {
        return Err(AppError::forbidden("supervisor is not a member"));
    }
    let mut seen = std::collections::HashSet::new();
    let uuids: Vec<Uuid> = q
        .ids
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|s| Uuid::parse_str(s).ok())
        .filter(|u| seen.insert(*u))
        .take(20)
        .collect();
    if uuids.is_empty() {
        return Ok(Json(Vec::new()));
    }
    Ok(Json(
        domain::messages_by_ids(&st.pool, id, sup.bot_user_id, &uuids).await?,
    ))
}

async fn approvals_by_ids(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<ByIdsQuery>,
) -> AppResult<Json<Vec<Value>>> {
    let (host, _) = require_active_host_supervisor(&st, &headers).await?;
    let mut ids = Vec::new();
    for id in q.ids.as_deref().unwrap_or_default().split(',') {
        if ids.len() == 100 {
            return Err(AppError::bad_request("at most 100 approval ids"));
        }
        ids.push(
            Uuid::parse_str(id.trim()).map_err(|_| AppError::bad_request("invalid approval id"))?,
        );
    }
    let approvals = sqlx::query_scalar::<_, Value>(
        "SELECT json_build_object('id', id, 'status', status,
                                  'decided_by_name', decided_by_name, 'decided_at', decided_at)
         FROM supervisor_approvals WHERE host_id = $1 AND id = ANY($2)",
    )
    .bind(host)
    .bind(&ids)
    .fetch_all(&st.pool)
    .await?;
    Ok(Json(approvals))
}

async fn create_approval(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<ApprovalReq>,
) -> AppResult<impl IntoResponse> {
    let (host, sup) = require_active_host_supervisor(&st, &headers).await?;
    if domain::membership(&st.pool, req.conversation_id, sup.bot_user_id)
        .await?
        .is_none()
    {
        return Err(AppError::forbidden("supervisor is not a member"));
    }
    if req.tool_title.trim().is_empty() || req.command_preview.trim().is_empty() {
        return Err(AppError::bad_request(
            "tool_title and command_preview are required",
        ));
    }
    let exp = req.expires_at.unwrap_or_else(|| {
        Utc::now() + Duration::seconds(req.timeout_secs.unwrap_or(600).clamp(30, 3600))
    });
    let tool_kind = req
        .tool_kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("execute");
    let inserted_row = sqlx::query(
        "INSERT INTO supervisor_approvals
            (id,host_id,supervisor_bot_id,conversation_id,subagent_run_id,identity_name,project_name,tool_kind,tool_title,command_preview,status,expires_at,created_at)
         VALUES (COALESCE($1,gen_random_uuid()),$2,$3,$4,$5,$6,COALESCE($7,''),$8,$9,$10,'pending',$11,now())
         ON CONFLICT (id) DO NOTHING
         RETURNING *",
    )
    .bind(req.id)
    .bind(host)
    .bind(sup.bot_user_id)
    .bind(req.conversation_id)
    .bind(&req.subagent_run_id)
    .bind(&req.identity_name)
    .bind(&req.project_name)
    .bind(tool_kind)
    .bind(&req.tool_title)
    .bind(&req.command_preview)
    .bind(exp)
    .fetch_optional(&st.pool)
    .await?;
    let Some(row) = inserted_row else {
        let existing_id = req
            .id
            .ok_or_else(|| AppError::conflict("approval conflict"))?;
        let existing = sqlx::query("SELECT * FROM supervisor_approvals WHERE id=$1 AND host_id=$2")
            .bind(existing_id)
            .bind(host)
            .fetch_optional(&st.pool)
            .await?
            .ok_or_else(|| AppError::conflict("approval id conflict"))?;
        let appr = supervisor::approval_from_row(&existing);
        return Ok((
            StatusCode::OK,
            Json(json!({"approval": appr, "message_id": appr.message_id})),
        ));
    };
    let mut appr = supervisor::approval_from_row(&row);
    // 中性占位正文，防止群聊中无主机授权成员通过 WS/历史消息 `content` 绕过 `supervisor_approval` 脱敏。
    let content = "[权限审批]";
    let posted = domain::post_message(
        &st.pool,
        domain::PostMessage {
            client_msg_id: req.client_msg_id.as_deref(),
            supervisor_approval: true,
            no_mentions: true,
            ..domain::PostMessage::text(req.conversation_id, sup.bot_user_id, content)
        },
    )
    .await
    .map_err(post_err)?;
    sqlx::query("UPDATE messages SET approval_id=$2 WHERE id=$1")
        .bind(posted.message.id)
        .bind(appr.id)
        .execute(&st.pool)
        .await
        .map_err(|e| {
            AppError::coded(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string())
        })?;
    sqlx::query("UPDATE supervisor_approvals SET message_id=$2 WHERE id=$1")
        .bind(appr.id)
        .bind(posted.message.id)
        .execute(&st.pool)
        .await
        .map_err(|e| {
            AppError::coded(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string())
        })?;
    appr.message_id = Some(posted.message.id);
    supervisor::broadcast_supervisor_message(
        &st,
        &posted,
        host,
        None,
        Some(&appr),
        req.client_msg_id.as_deref(),
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(json!({"approval":appr,"message_id":posted.message.id,"seq":posted.message.seq})),
    ))
}

async fn resolve_approval_from_host(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<ResolveReq>,
) -> AppResult<Response> {
    let (host, _) = require_active_host_supervisor(&st, &headers).await?;
    if ![
        "allow_once",
        "allow_always",
        "reject_once",
        "reject_always",
        "timed_out",
        "cancelled",
    ]
    .contains(&req.decision.as_str())
    {
        return Err(AppError::bad_request("invalid decision"));
    }
    let row=sqlx::query("UPDATE supervisor_approvals SET status=$2,decided_by_user_id=$3,decided_by_name=$4,decided_at=now() WHERE id=$1 AND host_id=$5 AND status='pending' RETURNING *").bind(id).bind(&req.decision).bind(req.decided_by_user_id).bind(req.decided_by_name).bind(host).fetch_optional(&st.pool).await.map_err(|e|AppError::coded(StatusCode::INTERNAL_SERVER_ERROR,"internal",e.to_string()))?;
    let row = match row {
        Some(r) => r,
        None => {
            let ex = sqlx::query("SELECT * FROM supervisor_approvals WHERE id=$1 AND host_id=$2")
                .bind(id)
                .bind(host)
                .fetch_optional(&st.pool)
                .await
                .map_err(|e| {
                    AppError::coded(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string())
                })?
                .ok_or_else(|| AppError::not_found("approval not found"))?;
            return Ok((StatusCode::CONFLICT,Json(json!({"error":"already_resolved","code":"already_resolved","approval":supervisor::approval_from_row(&ex)}))).into_response());
        }
    };
    let appr = supervisor::approval_from_row(&row);
    if !appr.conversation_id.is_nil() {
        let members = domain::member_ids(&st.pool, appr.conversation_id).await?;
        supervisor::broadcast_approval_updated(
            &st,
            &members,
            host,
            appr.conversation_id,
            appr.message_id,
            &appr,
        )
        .await;
    }
    Ok((StatusCode::OK, Json(json!({"approval":appr}))).into_response())
}
async fn create_delegation(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<DelegationReq>,
) -> AppResult<impl IntoResponse> {
    let (host, sup) = require_active_host_supervisor(&st, &headers).await?;
    if req.goal.trim().is_empty() {
        return Err(AppError::bad_request("goal is required"));
    }
    if let Some(k) = req.idempotency_key.as_deref().filter(|s| !s.is_empty()) {
        if let Some(r) = sqlx::query(
            "SELECT * FROM supervisor_delegations WHERE idempotency_key=$1 AND source_host_id=$2",
        )
        .bind(k)
        .bind(host)
        .fetch_optional(&st.pool)
        .await
        .map_err(|e| {
            AppError::coded(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string())
        })? {
            return Ok((StatusCode::OK, Json(supervisor::delegation_from_row(&r))));
        }
    }
    let target = if let Some(id) = req.target_supervisor_id {
        supervisor::load_supervisor_row(&st, id).await?
    } else if let Some(h) = req.target_host_id {
        supervisor::load_supervisor_row_by_host(&st, h)
            .await?
            .ok_or_else(|| AppError::not_found("target supervisor not found"))?
    } else if let Some(name) = req.target_supervisor.as_deref() {
        let r = sqlx::query(
            "SELECT id FROM users WHERE lower(username)=lower($1) AND account_kind='supervisor'",
        )
        .bind(name)
        .fetch_optional(&st.pool)
        .await
        .map_err(|e| AppError::coded(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?
        .ok_or_else(|| AppError::not_found("target supervisor not found"))?;
        supervisor::load_supervisor_row(&st, r.get("id")).await?
    } else {
        return Err(AppError::not_found("target supervisor not found"));
    };
    if target.disabled_at.is_some() {
        return Err(AppError::forbidden("target supervisor disabled"));
    }
    // 严格由服务端根据已认证源主机主管的创建者推导操作者，绝不信任宿主上报的 requester_user_id。
    let actor = sup
        .created_by_user_id
        .ok_or_else(|| AppError::forbidden("requester required"))?;
    authz::require_host_role(&st.pool, actor, target.host_id, HostRole::Operator).await?;
    let (id, root, hop, mut visited, max) = if let Some(pid) = req.parent_delegation_id {
        let p = sqlx::query("SELECT * FROM supervisor_delegations WHERE id=$1")
            .bind(pid)
            .fetch_optional(&st.pool)
            .await
            .map_err(|e| {
                AppError::coded(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string())
            })?
            .ok_or_else(|| AppError::not_found("parent delegation not found"))?;
        if p.get::<Uuid, _>("target_host_id") != host {
            return Err(AppError::forbidden("parent delegation target mismatch"));
        }
        let state: String = p.get("state");
        if !["pending", "running"].contains(&state.as_str()) {
            return Err(AppError::conflict("parent delegation is not active"));
        }
        (
            Uuid::new_v4(),
            p.get("root_delegation_id"),
            p.get::<i32, _>("hop_depth") + 1,
            supervisor::json_uuid_vec(&p.get::<Value, _>("visited_hosts")),
            p.get::<i32, _>("max_hops")
                .min(sup.max_hop_depth)
                .min(target.max_hop_depth),
        )
    } else {
        let id = Uuid::new_v4();
        (
            id,
            id,
            1,
            vec![host],
            sup.max_hop_depth.min(target.max_hop_depth).clamp(1, 8),
        )
    };
    if !visited.contains(&host) {
        visited.push(host);
    }
    if target.host_id == host || visited.contains(&target.host_id) {
        return Err(AppError::coded(
            StatusCode::BAD_REQUEST,
            "delegation_loop",
            "delegation loop detected",
        ));
    }
    if hop > max {
        return Err(AppError::coded(
            StatusCode::BAD_REQUEST,
            "max_hop_depth_exceeded",
            "max delegation hop depth exceeded",
        ));
    }
    visited.push(target.host_id);
    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate(s, 120))
        .unwrap_or_else(|| truncate(req.goal.trim(), 120));
    let constraints_val = req.constraints_json.clone().unwrap_or_else(|| json!({}));
    let r = sqlx::query(
        "INSERT INTO supervisor_delegations
            (id,parent_delegation_id,root_delegation_id,hop_depth,visited_hosts,source_host_id,target_host_id,source_supervisor_id,target_supervisor_id,conversation_id,requester_user_id,title,goal,repo_url,branch_or_commit,constraints_json,acceptance,state,max_hops,idempotency_key,created_at,updated_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,'pending',$18,$19,now(),now())
         RETURNING *",
    )
    .bind(id)
    .bind(req.parent_delegation_id)
    .bind(root)
    .bind(hop)
    .bind(json!(visited))
    .bind(host)
    .bind(target.host_id)
    .bind(sup.bot_user_id)
    .bind(target.bot_user_id)
    .bind(req.conversation_id)
    .bind(actor)
    .bind(&title)
    .bind(req.goal.trim())
    .bind(&req.repo_url)
    .bind(&req.branch_or_commit)
    .bind(&constraints_val)
    .bind(&req.acceptance)
    .bind(max)
    .bind(&req.idempotency_key)
    .fetch_one(&st.pool)
    .await;
    let r = match r {
        Ok(r) => r,
        Err(e) => {
            if is_unique_violation(&e) {
                if let Some(k) = req.idempotency_key.as_deref() {
                    if let Some(x)=sqlx::query("SELECT * FROM supervisor_delegations WHERE idempotency_key=$1 AND source_host_id=$2").bind(k).bind(host).fetch_optional(&st.pool).await.map_err(|_|AppError::conflict("idempotency conflict"))?{return Ok((StatusCode::OK,Json(supervisor::delegation_from_row(&x))))}
                }
            }
            return Err(AppError::coded(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                e.to_string(),
            ));
        }
    };
    let view = supervisor::delegation_from_row(&r);
    supervisor::relay::notify_host_control_frame(
        &st,
        target.host_id,
        &json!({"type":"delegation_dispatch","delegation":view,"repo_url":req.repo_url,"branch_or_commit":req.branch_or_commit,"constraints_json":req.constraints_json,"acceptance":req.acceptance}),
    );
    Ok((StatusCode::CREATED, Json(view)))
}

async fn complete_delegation(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<CompleteReq>,
) -> AppResult<Json<SupervisorDelegationView>> {
    let (host, _) = require_active_host_supervisor(&st, &headers).await?;
    if !["running", "completed", "failed"].contains(&req.state.as_str()) {
        return Err(AppError::bad_request("invalid state"));
    }
    let r=sqlx::query("UPDATE supervisor_delegations SET state=$2,result_summary=COALESCE($3,result_summary),error_text=COALESCE($4,error_text),updated_at=now() WHERE id=$1 AND target_host_id=$5 AND state IN ('pending','running') RETURNING *").bind(id).bind(&req.state).bind(&req.result_summary).bind(&req.error_text).bind(host).fetch_optional(&st.pool).await.map_err(|e|AppError::coded(StatusCode::INTERNAL_SERVER_ERROR,"internal",e.to_string()))?;
    let r = match r {
        Some(r) => r,
        None => {
            let _x = sqlx::query(
                "SELECT id FROM supervisor_delegations WHERE id=$1 AND target_host_id=$2",
            )
            .bind(id)
            .bind(host)
            .fetch_optional(&st.pool)
            .await
            .map_err(|e| {
                AppError::coded(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string())
            })?
            .ok_or_else(|| AppError::not_found("delegation not found"))?;
            return Err(AppError::coded(
                StatusCode::CONFLICT,
                "delegation_terminal",
                "delegation already settled or cancelled",
            ));
        }
    };
    let v = supervisor::delegation_from_row(&r);
    if ["completed", "failed"].contains(&req.state.as_str()) {
        supervisor::relay::notify_host_control_frame(
            &st,
            v.source_host_id,
            &json!({"type":"delegation_result","delegation":v}),
        );
    }
    Ok(Json(v))
}

async fn cancel_delegation(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    body: Option<Json<CancelDelegationReq>>,
) -> AppResult<Json<Value>> {
    let (host, _) = require_active_host_supervisor(&st, &headers).await?;
    let row =
        sqlx::query("SELECT source_host_id,target_host_id FROM supervisor_delegations WHERE id=$1")
            .bind(id)
            .fetch_optional(&st.pool)
            .await
            .map_err(|e| {
                AppError::coded(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string())
            })?
            .ok_or_else(|| AppError::not_found("delegation not found"))?;
    if row.get::<Uuid, _>("source_host_id") != host && row.get::<Uuid, _>("target_host_id") != host
    {
        return Err(AppError::forbidden("delegation access denied"));
    }
    let reason = body.and_then(|b| b.reason.clone());
    let rows = sqlx::query(
        "WITH RECURSIVE tree AS (
            SELECT id FROM supervisor_delegations WHERE id=$1
            UNION ALL
            SELECT d.id FROM supervisor_delegations d JOIN tree t ON d.parent_delegation_id=t.id
         )
         UPDATE supervisor_delegations
            SET state='cancelled',
                error_text=COALESCE($2,error_text,'cancelled'),
                updated_at=now()
          WHERE id IN (SELECT id FROM tree) AND state IN ('pending','running')
          RETURNING *",
    )
    .bind(id)
    .bind(&reason)
    .fetch_all(&st.pool)
    .await?;
    let mut out = Vec::new();
    for r in rows {
        let v = supervisor::delegation_from_row(&r);
        supervisor::relay::notify_host_control_frame(
            &st,
            v.target_host_id,
            &json!({"type":"delegation_cancel","delegation_id":v.id,"root_delegation_id":v.root_delegation_id,"reason":reason}),
        );
        out.push(v);
    }
    Ok(Json(json!({"cancelled_count":out.len(),"delegations":out})))
}

pub async fn cancel_delegations_for_supervisor(
    st: &SharedState,
    bot_user_id: Uuid,
    reason: &str,
) -> AppResult<usize> {
    let rows=sqlx::query("UPDATE supervisor_delegations SET state='cancelled',error_text=COALESCE(error_text,$1),updated_at=now() WHERE (source_supervisor_id=$2 OR target_supervisor_id=$2) AND state IN ('pending','running') RETURNING *").bind(reason).bind(bot_user_id).fetch_all(&st.pool).await.map_err(|e|AppError::coded(StatusCode::INTERNAL_SERVER_ERROR,"internal",e.to_string()))?;
    for r in &rows {
        let v = supervisor::delegation_from_row(r);
        supervisor::relay::notify_host_control_frame(
            st,
            v.target_host_id,
            &json!({"type":"delegation_cancel","delegation_id":v.id,"root_delegation_id":v.root_delegation_id,"reason":reason}),
        );
    }
    Ok(rows.len())
}

async fn upload_host_file(
    State(st): State<SharedState>,
    headers: HeaderMap,
    mp: Multipart,
) -> AppResult<Json<crate::model::AttachmentView>> {
    let (_, sup) = require_active_host_supervisor(&st, &headers).await?;
    crate::api::upload_file_for_user(&st, sup.bot_user_id, mp).await
}

async fn download_host_file(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<crate::api::FileQuery>,
    req: axum::extract::Request,
) -> AppResult<Response> {
    let (_, sup) = require_active_host_supervisor(&st, &headers).await?;
    crate::api::download_file_for_user(&st, sup.bot_user_id, id, &q, req).await
}

pub fn router(cfg: &crate::config::Config) -> Router<SharedState> {
    Router::new()
        .route("/messages", post(post_host_message))
        .route(
            "/files",
            post(upload_host_file).layer(DefaultBodyLimit::max(
                cfg.upload_max_bytes + crate::api::UPLOAD_BODY_MARGIN,
            )),
        )
        .route("/files/{id}", get(download_host_file))
        .route("/conversations/{id}/recent", get(recent_messages))
        .route(
            "/conversations/{id}/messages",
            get(messages_by_ids_for_host),
        )
        .route("/approvals", post(create_approval).get(approvals_by_ids))
        .route("/approvals/{id}/resolve", post(resolve_approval_from_host))
        .route("/delegations", post(create_delegation))
        .route("/delegations/{id}/complete", post(complete_delegation))
        .route("/delegations/{id}/cancel", post(cancel_delegation))
}
