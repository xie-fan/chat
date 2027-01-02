//! 个人 Agent 独立内网 HTTP listener 与服务鉴权路由（绝不挂载到公开 /v1）。

use super::devices::{self, PersonalAgentHostView};
use super::host_attachments::{self, FetchTaskArtifactReq, HostArtifactUploadResp};
use super::tasks::{
    self, InternalTasksListResp, ListTasksQuery, OperateTaskReq, OperateTaskResp,
    ReconcileOperationReq, TaskView,
};
use super::worker::{
    self, ClaimReq, ContextQuery, FailReq, FinishReq, InternalSearchQuery, MessageDetailQuery,
    RenewReq, SaveTranscriptReq,
};
use crate::api::{download_file_for_user, FileQuery};
use crate::backup;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;
use axum::{
    body::Body,
    extract::{Path, Query, Request, State},
    http::{header, HeaderMap},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use std::net::SocketAddr;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::trace::TraceLayer;
use uuid::Uuid;

pub const LEASE_TOKEN_HEADER: &str = "x-agent-lease-token";

/// 构建仅供内网监听的个人 Agent 内部工作路由：
/// 经过 `maintenance_gate`（恢复维护阻断 + 短时 storage_barrier 读锁）与独立强服务凭据认证。
pub fn build_internal_router(state: SharedState) -> Router {
    let agent = Router::new()
        .route("/claim", post(claim_handler))
        .route("/inputs/{input_id}", get(get_input_handler))
        .route("/inputs/{input_id}/renew", post(renew_handler))
        .route("/inputs/{input_id}/context", get(context_handler))
        .route("/inputs/{input_id}/hosts", get(list_hosts_handler))
        .route("/inputs/{input_id}/tasks", get(list_tasks_handler))
        .route(
            "/inputs/{input_id}/tasks/operate",
            post(operate_task_handler),
        )
        .route(
            "/inputs/{input_id}/tasks/reconcile",
            post(reconcile_task_handler),
        )
        .route("/inputs/{input_id}/tasks/{task_id}", get(get_task_handler))
        .route(
            "/inputs/{input_id}/tasks/{task_id}/artifacts/fetch",
            post(fetch_task_artifact_handler),
        )
        .route(
            "/inputs/{input_id}/messages/search",
            get(search_messages_handler),
        )
        .route(
            "/inputs/{input_id}/messages/{message_id}",
            get(get_message_handler),
        )
        .route(
            "/inputs/{input_id}/messages/{message_id}/transcript",
            put(save_transcript_handler),
        )
        .route(
            "/inputs/{input_id}/attachments/{attachment_id}",
            get(download_attachment_handler),
        )
        .route("/inputs/{input_id}/finish", post(finish_handler))
        .route("/inputs/{input_id}/fail", post(fail_handler))
        .fallback(|| async { AppError::not_found("unknown_internal_api") })
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_service_token,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            backup::maintenance_gate,
        ));

    Router::new()
        .nest("/internal/agent", agent)
        .fallback(|| async { AppError::not_found("unknown_internal_api") })
        .layer(CatchPanicLayer::custom(
            |err: Box<dyn std::any::Any + Send>| {
                let msg = err
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| err.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("unknown");
                AppError::internal(format!("internal handler panic: {msg}")).into_response()
            },
        ))
        .layer(middleware::from_fn(crate::log_http_anomalies))
        .layer(
            TraceLayer::new_for_http().make_span_with(|req: &axum::http::Request<_>| {
                tracing::debug_span!(
                    "internal_request",
                    method = %req.method(),
                    path = %req.uri().path()
                )
            }),
        )
        .with_state(state)
}

/// 当同时配置 `AGENT_INTERNAL_BIND` 与有效 `AGENT_SERVICE_TOKEN` 时启动独立内网 listener；
/// 缺失配置时记录日志并返回，旧版 Chat 服务正常启动。
pub async fn spawn_internal_listener(state: SharedState) {
    let Some(bind_raw) = state.personal_agent.internal_bind().map(str::to_string) else {
        tracing::info!("personal agent internal listener disabled (AGENT_INTERNAL_BIND not set)");
        return;
    };
    if !state.personal_agent.has_service_token() {
        tracing::warn!(
            bind = %bind_raw,
            "personal agent internal listener disabled (valid AGENT_SERVICE_TOKEN not set)"
        );
        return;
    }
    let addr: SocketAddr = bind_raw
        .parse()
        .expect("AGENT_INTERNAL_BIND must be a valid host:port socket address");
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("personal agent internal bind failed");
    let app = build_internal_router(state);
    tracing::info!(%addr, "personal agent internal listener started");
    tokio::spawn(async move {
        if let Err(e) = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        {
            tracing::error!(error = %e, "personal agent internal listener stopped");
        }
    });
}

async fn require_service_token(
    State(st): State<SharedState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let Some(raw) = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return AppError::unauthorized("missing service bearer token").into_response();
    };
    if let Err(err) = st.personal_agent.verify_service_token(raw) {
        return err.into_response();
    }
    next.run(req).await
}

fn extract_lease_token(headers: &HeaderMap, body_token: Option<&str>) -> AppResult<String> {
    let hdr = headers
        .get(LEASE_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let body = body_token.map(str::trim).filter(|s| !s.is_empty());
    match (hdr, body) {
        (Some(h), Some(b)) if h != b => Err(AppError::bad_request("conflicting lease tokens")),
        (Some(t), _) | (_, Some(t)) => Ok(t.to_string()),
        (None, None) => Err(AppError::unauthorized("missing lease token")),
    }
}

async fn claim_handler(
    State(st): State<SharedState>,
    req: Option<Json<ClaimReq>>,
) -> AppResult<Json<worker::ClaimResp>> {
    let payload = req.map(|Json(v)| v).unwrap_or_default();
    Ok(Json(worker::claim_next_input(&st, payload).await?))
}

async fn get_input_handler(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(input_id): Path<Uuid>,
) -> AppResult<Json<worker::InputStatusResp>> {
    let lease_token = headers
        .get(LEASE_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    Ok(Json(
        worker::get_input_status(&st, input_id, lease_token).await?,
    ))
}

async fn renew_handler(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(input_id): Path<Uuid>,
    req: Option<Json<RenewReq>>,
) -> AppResult<Json<worker::RenewResp>> {
    let payload = req.map(|Json(v)| v).unwrap_or_default();
    let token = extract_lease_token(&headers, payload.lease_token.as_deref())?;
    Ok(Json(
        worker::renew_lease(&st, input_id, &token, payload.lease_ttl_secs).await?,
    ))
}

async fn context_handler(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(input_id): Path<Uuid>,
    Query(q): Query<ContextQuery>,
) -> AppResult<Json<worker::ContextResp>> {
    let token = extract_lease_token(&headers, None)?;
    Ok(Json(worker::get_context(&st, input_id, &token, q).await?))
}

#[derive(Default, serde::Deserialize)]
struct InternalHostsQuery {
    #[serde(default)]
    refresh: Option<u8>,
}

async fn list_hosts_handler(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(input_id): Path<Uuid>,
    Query(q): Query<InternalHostsQuery>,
) -> AppResult<Json<Vec<PersonalAgentHostView>>> {
    let token = extract_lease_token(&headers, None)?;
    let ctx = worker::verify_active_lease(&st, input_id, &token).await?;
    Ok(Json(
        devices::list_allowed_hosts_for_owner(&st, ctx.owner_id, q.refresh == Some(1)).await?,
    ))
}

async fn operate_task_handler(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(input_id): Path<Uuid>,
    Json(req): Json<OperateTaskReq>,
) -> AppResult<Json<OperateTaskResp>> {
    let token = extract_lease_token(&headers, req.lease_token.as_deref())?;
    Ok(Json(
        tasks::operate_task_for_lease(&st, input_id, &token, req).await?,
    ))
}

async fn reconcile_task_handler(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(input_id): Path<Uuid>,
    Json(req): Json<ReconcileOperationReq>,
) -> AppResult<Json<OperateTaskResp>> {
    let token = extract_lease_token(&headers, req.lease_token.as_deref())?;
    Ok(Json(
        tasks::reconcile_operation_for_lease(&st, input_id, &token, req).await?,
    ))
}

async fn list_tasks_handler(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(input_id): Path<Uuid>,
    Query(q): Query<ListTasksQuery>,
) -> AppResult<Json<InternalTasksListResp>> {
    let token = extract_lease_token(&headers, None)?;
    let ctx = worker::verify_active_lease(&st, input_id, &token).await?;
    Ok(Json(
        tasks::list_tasks_for_internal(&st, ctx.owner_id, input_id, &q).await?,
    ))
}

async fn get_task_handler(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((input_id, task_id)): Path<(Uuid, Uuid)>,
) -> AppResult<Json<TaskView>> {
    let token = extract_lease_token(&headers, None)?;
    let ctx = worker::verify_active_lease(&st, input_id, &token).await?;
    Ok(Json(
        tasks::get_task_for_owner(&st, ctx.owner_id, task_id).await?,
    ))
}

async fn fetch_task_artifact_handler(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((input_id, task_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<FetchTaskArtifactReq>,
) -> AppResult<Json<HostArtifactUploadResp>> {
    let token = extract_lease_token(&headers, req.lease_token.as_deref())?;
    Ok(Json(
        host_attachments::fetch_task_artifact_for_lease(&st, input_id, &token, task_id, req)
            .await?,
    ))
}

async fn search_messages_handler(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(input_id): Path<Uuid>,
    Query(q): Query<InternalSearchQuery>,
) -> AppResult<Json<worker::InternalMessagesPage>> {
    let token = extract_lease_token(&headers, None)?;
    Ok(Json(
        worker::search_owner_messages(&st, input_id, &token, q).await?,
    ))
}

async fn get_message_handler(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((input_id, message_id)): Path<(Uuid, Uuid)>,
    Query(q): Query<MessageDetailQuery>,
) -> AppResult<Json<worker::InternalMessageView>> {
    let token = extract_lease_token(&headers, None)?;
    Ok(Json(
        worker::get_owner_message(&st, input_id, &token, message_id, q.include_record == Some(1))
            .await?,
    ))
}

async fn save_transcript_handler(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((input_id, message_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<SaveTranscriptReq>,
) -> AppResult<Json<worker::TranscriptView>> {
    let token = extract_lease_token(&headers, req.lease_token.as_deref())?;
    Ok(Json(
        worker::save_message_transcript(&st, input_id, &token, message_id, req).await?,
    ))
}

async fn download_attachment_handler(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((input_id, attachment_id)): Path<(Uuid, Uuid)>,
    Query(q): Query<FileQuery>,
    req: Request,
) -> AppResult<Response> {
    let token = extract_lease_token(&headers, None)?;
    let ctx = worker::verify_active_lease(&st, input_id, &token).await?;
    download_file_for_user(&st, ctx.owner_id, attachment_id, &q, req).await
}

async fn finish_handler(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(input_id): Path<Uuid>,
    Json(req): Json<FinishReq>,
) -> AppResult<Json<worker::FinishResp>> {
    let token = extract_lease_token(&headers, req.lease_token.as_deref())?;
    Ok(Json(worker::finish_input(&st, input_id, &token, req).await?))
}

async fn fail_handler(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(input_id): Path<Uuid>,
    Json(req): Json<FailReq>,
) -> AppResult<Json<worker::FailResp>> {
    let token = extract_lease_token(&headers, req.lease_token.as_deref())?;
    Ok(Json(worker::fail_input(&st, input_id, &token, req).await?))
}
