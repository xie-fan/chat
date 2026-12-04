//! 主管与 Worker 专用最小权限工具 API（`/v1/supervisor-tools`）。
//! HTTP 端点与 `BuiltinApiDriver` 共用 `execute_tool_call`，保证安全边界、预算与 5 条/唤醒限额完全一致。

use super::*;
use crate::acp::authz::{self, HostRole};
use crate::auth::{self, WakeupClaims};
use crate::domain;
use crate::error::{AppError, AppResult};
use crate::model::WsOut;
use crate::state::{ConnMsg, SharedState};
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::Row;
use uuid::Uuid;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/capabilities", get(http_capabilities))
        .route("/dispatch-worker", post(http_dispatch_worker))
        .route("/followup-worker", post(http_followup_worker))
        .route("/tasks/{id}", get(http_get_task))
        .route("/tasks/{id}/turns", get(http_get_task_turns))
        .route("/tasks/{id}/diff", get(http_get_task_diff))
        .route("/tasks/{id}/cancel", post(http_cancel_task))
        .route("/tasks/{id}/plan", post(http_update_plan))
        .route("/post-message", post(http_post_message))
        .route("/schedule-wakeup", post(http_schedule_wakeup))
        .route("/propose-memory", post(http_propose_memory))
        .route("/delegate", post(http_delegate))
        .route("/complete", post(http_complete))
        .route("/report-progress", post(http_report_progress))
}

async fn http_capabilities(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let claims = auth::require_wakeup_auth(&st, &headers).await?;
    Ok(Json(
        execute_tool_call(&st, &claims, "list_capabilities", json!({})).await?,
    ))
}

async fn http_dispatch_worker(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let claims = auth::require_wakeup_auth(&st, &headers).await?;
    Ok(Json(
        execute_tool_call(&st, &claims, "dispatch_worker", body).await?,
    ))
}

async fn http_followup_worker(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<(StatusCode, Json<Value>)> {
    let claims = auth::require_wakeup_auth(&st, &headers).await?;
    let val = execute_tool_call(&st, &claims, "followup_worker", body).await?;
    let code = if val["queued"].as_bool() == Some(true) {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    Ok((code, Json(val)))
}

async fn http_get_task(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    let claims = auth::require_wakeup_auth(&st, &headers).await?;
    Ok(Json(
        execute_tool_call(&st, &claims, "get_task", json!({ "task_id": id })).await?,
    ))
}

#[derive(Deserialize)]
struct TurnsQuery {
    after_seq: Option<i64>,
    limit: Option<i64>,
}

async fn http_get_task_turns(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(q): Query<TurnsQuery>,
) -> AppResult<Json<Value>> {
    let claims = auth::require_wakeup_auth(&st, &headers).await?;
    Ok(Json(
        execute_tool_call(
            &st,
            &claims,
            "read_worker_turns",
            json!({ "task_id": id, "after_seq": q.after_seq, "limit": q.limit }),
        )
        .await?,
    ))
}

async fn http_get_task_diff(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    let claims = auth::require_wakeup_auth(&st, &headers).await?;
    Ok(Json(
        execute_tool_call(&st, &claims, "read_worker_diff", json!({ "task_id": id })).await?,
    ))
}

async fn http_cancel_task(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    body: Option<Json<Value>>,
) -> AppResult<Json<Value>> {
    let claims = auth::require_wakeup_auth(&st, &headers).await?;
    let mut args = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    if let Some(obj) = args.as_object_mut() {
        obj.insert("task_id".into(), json!(id));
    }
    Ok(Json(
        execute_tool_call(&st, &claims, "cancel_task", args).await?,
    ))
}

async fn http_update_plan(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(mut body): Json<Value>,
) -> AppResult<Json<Value>> {
    let claims = auth::require_wakeup_auth(&st, &headers).await?;
    if let Some(obj) = body.as_object_mut() {
        obj.insert("task_id".into(), json!(id));
    }
    Ok(Json(
        execute_tool_call(&st, &claims, "update_plan", body).await?,
    ))
}

async fn http_post_message(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let claims = auth::require_wakeup_auth(&st, &headers).await?;
    Ok(Json(
        execute_tool_call(&st, &claims, "post_message", body).await?,
    ))
}

async fn http_schedule_wakeup(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let claims = auth::require_wakeup_auth(&st, &headers).await?;
    Ok(Json(
        execute_tool_call(&st, &claims, "schedule_wakeup", body).await?,
    ))
}

async fn http_propose_memory(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let claims = auth::require_wakeup_auth(&st, &headers).await?;
    Ok(Json(
        execute_tool_call(&st, &claims, "propose_memory", body).await?,
    ))
}

async fn http_delegate(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let claims = auth::require_wakeup_auth(&st, &headers).await?;
    Ok(Json(
        execute_tool_call(&st, &claims, "delegate_supervisor", body).await?,
    ))
}

async fn http_complete(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let claims = auth::require_wakeup_auth(&st, &headers).await?;
    Ok(Json(
        execute_tool_call(&st, &claims, "complete_task", body).await?,
    ))
}

/// 校验后台/定时/外部事件目标会话是否属于 `notify_conv_ids` 或与未禁用 owner 的 DM。
pub(crate) async fn is_allowed_background_conv(
    pool: &PgPool,
    sup: &SupervisorRow,
    conv_id: Uuid,
) -> AppResult<bool> {
    if sup.notify_conv_ids.contains(&conv_id) {
        let is_mem = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM memberships WHERE conversation_id = $1 AND user_id = $2)",
        )
        .bind(conv_id)
        .bind(sup.bot_user_id)
        .fetch_one(pool)
        .await?;
        return Ok(is_mem);
    }
    let is_owner_dm = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1
               FROM conversations c
               JOIN memberships ms ON ms.conversation_id = c.id AND ms.user_id = $2
               JOIN memberships mo ON mo.conversation_id = c.id AND mo.user_id <> $2
               JOIN acp_host_grants g ON g.host_id = $3 AND g.user_id = mo.user_id AND g.role = 'owner'
               JOIN users u ON u.id = mo.user_id AND u.disabled_at IS NULL
              WHERE c.id = $1 AND c.type = 'dm' AND c.dissolved_at IS NULL
         )",
    )
    .bind(conv_id)
    .bind(sup.bot_user_id)
    .bind(sup.host_id)
    .fetch_one(pool)
    .await?;
    Ok(is_owner_dm)
}

fn parse_uuid_arg(args: &Value, key: &str) -> AppResult<Uuid> {
    args.get(key)
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s.trim()).ok())
        .ok_or_else(|| AppError::bad_request(format!("missing or invalid {key}")))
}

fn parse_opt_uuid(args: &Value, key: &str) -> AppResult<Option<Uuid>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Uuid::parse_str(s.trim())
            .map(Some)
            .map_err(|_| AppError::bad_request(format!("invalid {key}"))),
        _ => Err(AppError::bad_request(format!("invalid {key}"))),
    }
}

/// 统一执行主管工具调用（供 HTTP `/v1/supervisor-tools/*` 与 `BuiltinApiDriver` 共享）。
pub async fn execute_tool_call(
    st: &SharedState,
    claims: &WakeupClaims,
    name: &str,
    args: Value,
) -> AppResult<Value> {
    let sup = load_supervisor_row(st, claims.supervisor_bot_id).await?;
    if sup.disabled_at.is_some() {
        return Err(AppError::forbidden("supervisor is disabled"));
    }
    if sup.host_id != claims.host_id {
        return Err(AppError::forbidden("wakeup host mismatch"));
    }

    match name {
        "list_capabilities" | "get_capabilities" => tool_capabilities(st, claims, &sup).await,
        "dispatch_worker" => tool_dispatch_worker(st, claims, &sup, args).await,
        "followup_worker" => tool_followup_worker(st, claims, &sup, args).await,
        "get_task" => tool_get_task(st, &sup, args).await,
        "read_worker_turns" | "get_task_turns" => tool_get_task_turns(st, &sup, args).await,
        "read_worker_diff" | "get_task_diff" => tool_get_task_diff(st, &sup, args).await,
        "cancel_task" => tool_cancel_task(st, &sup, args).await,
        "update_plan" => tool_update_plan(st, &sup, args).await,
        "post_message" => tool_post_message(st, claims, &sup, args).await,
        "schedule_wakeup" => tool_schedule_wakeup(st, claims, &sup, args).await,
        "propose_memory" => tool_propose_memory(st, claims, &sup, args).await,
        "delegate_supervisor" | "delegate_task" | "delegate" => {
            tool_delegate(st, claims, &sup, args).await
        }
        "complete_task" | "complete" => tool_complete(st, &sup, args).await,
        _ => Err(AppError::bad_request(format!("unknown supervisor tool: {name}"))),
    }
}

async fn tool_capabilities(
    st: &SharedState,
    claims: &WakeupClaims,
    sup: &SupervisorRow,
) -> AppResult<Value> {
    let agents = sqlx::query(
        "SELECT id, preset, name, default_model, model_options, status, capabilities
           FROM acp_agents WHERE acp_host_id = $1 ORDER BY created_at ASC",
    )
    .bind(sup.host_id)
    .fetch_all(&st.pool)
    .await?;
    let workspaces = sqlx::query(
        "SELECT id, cwd, name, branch, write_lease_task_id, write_lease_until
           FROM acp_workspaces
          WHERE acp_host_id = $1 AND cwd <> '__supervisor_brain__'
          ORDER BY updated_at DESC",
    )
    .bind(sup.host_id)
    .fetch_all(&st.pool)
    .await?;
    let actor_uid = claims.requester_user_id.or(sup.created_by_user_id);
    let peers = sqlx::query(
        "SELECT s.bot_user_id, u.username::text AS username, u.display_name,
                h.id AS host_id, h.name AS host_name, h.online
           FROM supervisors s
           JOIN users u ON u.id = s.bot_user_id
           JOIN acp_hosts h ON h.id = s.host_id
          WHERE s.host_id <> $1
            AND s.bot_user_id <> $2
            AND s.disabled_at IS NULL
            AND u.disabled_at IS NULL
            AND (
                (
                    $4::uuid IS NOT NULL
                    AND EXISTS (
                        SELECT 1
                          FROM acp_host_grants g
                          JOIN users actor ON actor.id = g.user_id
                         WHERE g.host_id = s.host_id
                           AND g.user_id = $4
                           AND g.role IN ('operator', 'owner')
                           AND actor.disabled_at IS NULL
                    )
                )
                OR (
                    EXISTS (
                        SELECT 1
                          FROM memberships m
                         WHERE m.conversation_id = $3
                           AND m.user_id = s.bot_user_id
                    )
                    AND (
                        s.trigger_policy = 'group_any'
                        OR (
                            s.trigger_policy = 'allowlist'
                            AND $4::uuid IS NOT NULL
                            AND EXISTS (SELECT 1 FROM users actor WHERE actor.id = $4 AND actor.disabled_at IS NULL)
                            AND s.allowed_sender_ids ? ($4::uuid::text)
                        )
                    )
                )
            )
          ORDER BY u.username ASC
          LIMIT 50",
    )
    .bind(sup.host_id)
    .bind(sup.bot_user_id)
    .bind(claims.conversation_id)
    .bind(actor_uid)
    .fetch_all(&st.pool)
    .await?;

    Ok(json!({
        "supervisor_bot_id": sup.bot_user_id,
        "username": sup.username,
        "host_id": sup.host_id,
        "host_name": sup.host_name,
        "host_online": st.acp_hosts.contains_key(&sup.host_id),
        "max_parallel_workers": sup.max_parallel_workers,
        "max_hop_depth": sup.max_hop_depth,
        "agents": agents.iter().map(|r| json!({
            "id": r.get::<Uuid, _>("id"),
            "preset": r.get::<String, _>("preset"),
            "name": r.get::<String, _>("name"),
            "default_model": r.get::<String, _>("default_model"),
            "model_options": r.get::<Value, _>("model_options"),
            "status": r.get::<String, _>("status"),
            "capabilities": r.get::<Value, _>("capabilities"),
        })).collect::<Vec<_>>(),
        "workspaces": workspaces.iter().map(|r| json!({
            "id": r.get::<Uuid, _>("id"),
            "cwd": r.get::<String, _>("cwd"),
            "name": r.get::<String, _>("name"),
            "branch": r.get::<String, _>("branch"),
            "write_lease_task_id": r.get::<Option<Uuid>, _>("write_lease_task_id"),
            "write_lease_until": r.get::<Option<DateTime<Utc>>, _>("write_lease_until"),
        })).collect::<Vec<_>>(),
        "peer_supervisors": peers.iter().map(|r| {
            let hid: Uuid = r.get("host_id");
            json!({
                "bot_user_id": r.get::<Uuid, _>("bot_user_id"),
                "username": r.get::<String, _>("username"),
                "display_name": r.get::<String, _>("display_name"),
                "host_id": hid,
                "host_name": r.get::<String, _>("host_name"),
                "host_online": st.acp_hosts.contains_key(&hid) || r.get::<bool, _>("online"),
            })
        }).collect::<Vec<_>>(),
    }))
}

async fn load_scoped_task(
    pool: &PgPool,
    sup_bot_id: Uuid,
    task_id: Uuid,
    allow_direct_child: bool,
) -> AppResult<SupervisorTaskView> {
    let tv = load_task_view(pool, task_id).await?;
    if tv.supervisor_bot_id == sup_bot_id {
        return Ok(tv);
    }
    if allow_direct_child {
        if let Some(pid) = tv.parent_task_id {
            let parent_sup = sqlx::query_scalar::<_, Uuid>(
                "SELECT supervisor_bot_id FROM supervisor_tasks WHERE id = $1",
            )
            .bind(pid)
            .fetch_optional(pool)
            .await?;
            if parent_sup == Some(sup_bot_id) {
                return Ok(tv);
            }
        }
    }
    Err(AppError::not_found("supervisor task not found"))
}

async fn tool_dispatch_worker(
    st: &SharedState,
    claims: &WakeupClaims,
    sup: &SupervisorRow,
    args: Value,
) -> AppResult<Value> {
    let prompt = args["prompt"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::bad_request("prompt is required"))?;
    let prompt: String = prompt.chars().take(16_384).collect();
    let mode = args["mode"].as_str().unwrap_or("read").trim();
    if !matches!(mode, "read" | "write") {
        return Err(AppError::bad_request("mode must be 'read' or 'write'"));
    }
    let requested_worktree = args.get("use_worktree").and_then(Value::as_bool);
    let base_branch = args["base_branch"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(120).collect::<String>());
    let requested_model = args["model"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(120).collect::<String>());

    let workspace_id = if let Some(wid) = parse_opt_uuid(&args, "workspace_id")? {
        let ok = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM acp_workspaces WHERE id = $1 AND acp_host_id = $2 AND cwd <> '__supervisor_brain__')",
        )
        .bind(wid)
        .bind(sup.host_id)
        .fetch_one(&st.pool)
        .await?;
        if !ok {
            return Err(AppError::not_found("workspace not found on host"));
        }
        wid
    } else if let Some(cwd) = args["cwd"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM acp_workspaces WHERE acp_host_id = $1 AND cwd = $2 LIMIT 1",
        )
        .bind(sup.host_id)
        .bind(cwd)
        .fetch_optional(&st.pool)
        .await?
        .ok_or_else(|| AppError::not_found("workspace not found for cwd"))?
    } else {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM acp_workspaces
              WHERE acp_host_id = $1 AND cwd <> '__supervisor_brain__'
              ORDER BY updated_at DESC LIMIT 1",
        )
        .bind(sup.host_id)
        .fetch_optional(&st.pool)
        .await?
        .ok_or_else(|| AppError::bad_request("no workspace configured on host"))?
    };

    let agent_id = match parse_opt_uuid(&args, "agent_id")?.or(sup.driver_agent_id) {
        Some(aid) => {
            let ok = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM acp_agents WHERE id = $1 AND acp_host_id = $2)",
            )
            .bind(aid)
            .bind(sup.host_id)
            .fetch_one(&st.pool)
            .await?;
            if !ok {
                return Err(AppError::not_found("agent not found on host"));
            }
            aid
        }
        None => sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM acp_agents WHERE acp_host_id = $1 ORDER BY created_at ASC LIMIT 1",
        )
        .bind(sup.host_id)
        .fetch_optional(&st.pool)
        .await?
        .ok_or_else(|| AppError::bad_request("no agent configured on host"))?,
    };

    let host_tx = {
        let Some(conn) = st.acp_hosts.get(&sup.host_id) else {
            return Err(AppError::coded(
                StatusCode::SERVICE_UNAVAILABLE,
                "host_offline",
                "宿主机器当前离线",
            ));
        };
        conn.tx.clone()
    };

    let ag_row = sqlx::query(
        "SELECT id, preset, name, cmd, env_json, default_model, permission_override
           FROM acp_agents WHERE id = $1",
    )
    .bind(agent_id)
    .fetch_one(&st.pool)
    .await?;
    let ws_cwd: String =
        sqlx::query_scalar("SELECT cwd FROM acp_workspaces WHERE id = $1")
            .bind(workspace_id)
            .fetch_one(&st.pool)
            .await?;
    let owner_uid = primary_host_owner(&st.pool, sup.host_id, sup.bot_user_id).await;
    let model = requested_model.unwrap_or_else(|| ag_row.get("default_model"));
    let permission_policy = match ag_row.get::<String, _>("permission_override").as_str() {
        "ask" | "auto_read" | "allow_all" => ag_row.get::<String, _>("permission_override"),
        _ => "auto_read".to_string(),
    };

    let _lifecycle = st.lock_acp_host(sup.host_id).await;
    let mut tx = st.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 3))")
        .bind(sup.bot_user_id)
        .execute(&mut *tx)
        .await?;

    let active_workers: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM supervisor_tasks
          WHERE supervisor_bot_id = $1
            AND state IN ('running', 'waiting_permission')
            AND acp_session_id IS NOT NULL",
    )
    .bind(sup.bot_user_id)
    .fetch_one(&mut *tx)
    .await?;
    if active_workers >= sup.max_parallel_workers as i64 {
        return Err(AppError::coded(
            StatusCode::TOO_MANY_REQUESTS,
            "max_parallel_workers",
            format!("parallel worker limit ({}) reached", sup.max_parallel_workers),
        ));
    }

    let idle_timeout_secs = args["idle_timeout_secs"]
        .as_i64()
        .map(|v| v.clamp(10, 7200) as i32)
        .unwrap_or(300);
    let approval_timeout_secs = args["approval_timeout_secs"]
        .as_i64()
        .map(|v| v.clamp(10, 7200) as i32)
        .unwrap_or(600);
    let hard_deadline_at = args["hard_deadline_secs"]
        .as_i64()
        .map(|v| Utc::now() + Duration::seconds(v.clamp(10, 86_400)));

    let existing_task_id = parse_opt_uuid(&args, "task_id")?;
    let (task_id, root_task_id, title) = if let Some(tid) = existing_task_id {
        let row = sqlx::query_as::<_, (Uuid, Uuid, String, String)>(
            "SELECT supervisor_bot_id, root_task_id, title, state
               FROM supervisor_tasks WHERE id = $1 FOR UPDATE",
        )
        .bind(tid)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::not_found("supervisor task not found"))?;
        if row.0 != sup.bot_user_id {
            return Err(AppError::not_found("supervisor task not found"));
        }
        if !is_active_task_state(&row.3) {
            return Err(AppError::conflict("task is already terminal"));
        }
        (tid, row.1, row.2)
    } else {
        let tid = Uuid::new_v4();
        let root_id = claims.root_task_id.unwrap_or(tid);
        let raw_title = args["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| prompt.lines().next().unwrap_or("Worker task"));
        let title: String = raw_title.chars().take(160).collect();
        let title = if title.is_empty() {
            "Worker task".to_string()
        } else {
            title
        };
        let budget = args
            .get("budget")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| {
                json!({ "max_wakeups": 12, "used_wakeups": 0, "max_workers": 4, "used_workers": 0 })
            });
        sqlx::query(
            "INSERT INTO supervisor_tasks
                (id, root_task_id, hop_depth, supervisor_bot_id, host_id, conversation_id,
                 requester_user_id, title, origin_prompt, state, hard_deadline_at,
                 idle_timeout_secs, approval_timeout_secs, budget_json, visited_hosts)
             VALUES ($1, $2, 0, $3, $4, $5, $6, $7, $8, 'running', $9, $10, $11, $12, $13)",
        )
        .bind(tid)
        .bind(root_id)
        .bind(sup.bot_user_id)
        .bind(sup.host_id)
        .bind(claims.conversation_id)
        .bind(claims.requester_user_id)
        .bind(&title)
        .bind(&prompt)
        .bind(hard_deadline_at)
        .bind(idle_timeout_secs)
        .bind(approval_timeout_secs)
        .bind(&budget)
        .bind(json!([sup.host_id]))
        .execute(&mut *tx)
        .await?;
        (tid, root_id, title)
    };

    // 原子扣减根任务 worker 预算
    let budget_ok = sqlx::query(
        "UPDATE supervisor_tasks
            SET budget_json = jsonb_set(
                    budget_json,
                    '{used_workers}',
                    to_jsonb(COALESCE((budget_json->>'used_workers')::int, 0) + 1)
                ),
                updated_at = now()
          WHERE id = $1
            AND COALESCE((budget_json->>'used_workers')::int, 0) < COALESCE((budget_json->>'max_workers')::int, 1)",
    )
    .bind(root_task_id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if !budget_ok {
        return Err(AppError::coded(
            StatusCode::TOO_MANY_REQUESTS,
            "budget_exhausted",
            "root task worker budget exhausted",
        ));
    }

    // 工作区写租约校验与自动 worktree 升级
    let mut effective_worktree = requested_worktree.unwrap_or(false);
    let mut leased = false;
    if mode == "write" {
        let (lease_tid, lease_until): (Option<Uuid>, Option<DateTime<Utc>>) = sqlx::query_as(
            "SELECT write_lease_task_id, write_lease_until
               FROM acp_workspaces WHERE id = $1 FOR UPDATE",
        )
        .bind(workspace_id)
        .fetch_one(&mut *tx)
        .await?;
        let held_by_other = lease_tid.is_some_and(|holder| holder != task_id)
            && lease_until.is_some_and(|until| until > Utc::now());
        if held_by_other {
            if requested_worktree == Some(false) {
                return Err(AppError::coded(
                    StatusCode::CONFLICT,
                    "workspace_leased",
                    "workspace write lease is currently held by another task",
                ));
            }
            effective_worktree = true;
        } else if !effective_worktree {
            sqlx::query(
                "UPDATE acp_workspaces
                    SET write_lease_task_id = $2,
                        write_lease_until = $3,
                        updated_at = now()
                  WHERE id = $1",
            )
            .bind(workspace_id)
            .bind(task_id)
            .bind(Utc::now() + Duration::minutes(WRITE_LEASE_MINS))
            .execute(&mut *tx)
            .await?;
            leased = true;
        }
    }

    let run_id = Uuid::new_v4();
    let session_id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO acp_sessions
            (user_id, acp_workspace_id, acp_agent_id, title, selected_model,
             thinking_level, permission_policy, running, run_id, origin, task_id)
         VALUES ($1, $2, $3, $4, $5, '中', $6, true, $7, 'supervisor_worker', $8)
         RETURNING id",
    )
    .bind(owner_uid)
    .bind(workspace_id)
    .bind(agent_id)
    .bind(&title)
    .bind(&model)
    .bind(&permission_policy)
    .bind(run_id)
    .bind(task_id)
    .fetch_one(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO acp_turns (acp_session_id, user_id, seq, role, status, payload)
         VALUES ($1, $2, 1, 'user', 'done', $3)",
    )
    .bind(session_id)
    .bind(owner_uid)
    .bind(json!({ "text": prompt, "run_id": run_id }))
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "UPDATE supervisor_tasks
            SET state = 'running',
                acp_workspace_id = $2,
                acp_agent_id = $3,
                acp_session_id = $4,
                brain_session_id = COALESCE($5, brain_session_id),
                run_id = $6,
                last_activity_at = now(),
                updated_at = now()
          WHERE id = $1",
    )
    .bind(task_id)
    .bind(workspace_id)
    .bind(agent_id)
    .bind(session_id)
    .bind(claims.brain_session_id)
    .bind(run_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let worker_progress_token = auth::issue_worker_progress_token(
        task_id,
        session_id,
        run_id,
        sup.bot_user_id,
        sup.host_id,
        &st.cfg.jwt_secret,
    )?;
    let server_http_url = resolve_tool_base_url(st).await;
    let start_frame = json!({
        "type": "prompt_start",
        "session_id": session_id,
        "run_id": run_id,
        "acp_session_key": Value::Null,
        "cwd": ws_cwd,
        "agent": {
            "id": agent_id,
            "preset": ag_row.get::<String, _>("preset"),
            "name": ag_row.get::<String, _>("name"),
            "cmd": ag_row.get::<String, _>("cmd"),
            "env": ag_row.get::<Value, _>("env_json"),
        },
        "model": model,
        "thinking_level": "中",
        "permission_policy": permission_policy,
        "text": prompt,
        "files": [],
        "attachments": [],
        "worker_progress_token": worker_progress_token,
        "server_http_url": server_http_url,
        "use_worktree": effective_worktree,
        "task_id": task_id,
        "base_branch": base_branch,
    })
    .to_string();

    if host_tx.try_send(ConnMsg::Frame(start_frame)).is_err() {
        let _ = sqlx::query(
            "UPDATE acp_sessions SET running = false, run_id = NULL, updated_at = now() WHERE id = $1",
        )
        .bind(session_id)
        .execute(&st.pool)
        .await;
        if leased {
            release_workspace_lease(&st.pool, task_id).await;
        }
        return Err(AppError::coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "host_offline",
            "无法送达 Worker 指令到宿主机器",
        ));
    }

    let tv = load_task_view(&st.pool, task_id).await?;
    broadcast_task_upserted(st, &tv);
    let _ = sync_task_card(st, &tv).await;
    Ok(json!({
        "task_id": task_id,
        "session_id": session_id,
        "run_id": run_id,
        "use_worktree": effective_worktree,
        "write_leased": leased,
        "task": tv,
    }))
}

async fn tool_followup_worker(
    st: &SharedState,
    _claims: &WakeupClaims,
    sup: &SupervisorRow,
    args: Value,
) -> AppResult<Value> {
    let task_id = parse_uuid_arg(&args, "task_id")?;
    let prompt = args["prompt"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::bad_request("prompt is required"))?;
    let prompt: String = prompt.chars().take(16_384).collect();
    let req_model = args["model"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(120).collect::<String>());

    let tv = load_scoped_task(&st.pool, sup.bot_user_id, task_id, false).await?;
    if !is_active_task_state(&tv.state) {
        return Err(AppError::conflict("task is already terminal"));
    }
    let session_id = tv
        .acp_session_id
        .ok_or_else(|| AppError::bad_request("task has no worker session yet"))?;

    let _lifecycle = st.lock_acp_host(sup.host_id).await;
    let mut tx = st.pool.begin().await?;
    let srow = sqlx::query(
        "SELECT running, acp_workspace_id, acp_agent_id, selected_model,
                permission_policy, acp_session_key, followup_queue, user_id
           FROM acp_sessions WHERE id = $1 FOR UPDATE",
    )
    .bind(session_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("worker session not found"))?;
    let running: bool = srow.get("running");
    if running {
        let mut queue: Vec<Value> = srow
            .get::<Value, _>("followup_queue")
            .as_array()
            .cloned()
            .unwrap_or_default();
        if queue.len() >= MAX_FOLLOWUP_QUEUE_LEN {
            return Err(AppError::coded(
                StatusCode::TOO_MANY_REQUESTS,
                "followup_queue_full",
                format!("followup queue capped at {MAX_FOLLOWUP_QUEUE_LEN}"),
            ));
        }
        queue.push(json!({
            "prompt": prompt,
            "model": req_model,
            "queued_at": Utc::now().to_rfc3339(),
        }));
        let qlen = queue.len();
        sqlx::query(
            "UPDATE acp_sessions SET followup_queue = $2, updated_at = now() WHERE id = $1",
        )
        .bind(session_id)
        .bind(Value::Array(queue))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(json!({
            "queued": true,
            "queued_followups": qlen,
            "task_id": task_id,
            "session_id": session_id,
        }));
    }

    let host_tx = {
        let Some(conn) = st.acp_hosts.get(&sup.host_id) else {
            return Err(AppError::coded(
                StatusCode::SERVICE_UNAVAILABLE,
                "host_offline",
                "宿主机器当前离线",
            ));
        };
        conn.tx.clone()
    };

    let ws_id: Uuid = srow.get("acp_workspace_id");
    let agent_id: Uuid = srow.get("acp_agent_id");
    let model = req_model.unwrap_or_else(|| srow.get("selected_model"));
    let permission_policy: String = srow.get("permission_policy");
    let acp_session_key: Option<String> = srow.get("acp_session_key");
    let owner_uid: Uuid = srow.get("user_id");
    let run_id = Uuid::new_v4();

    sqlx::query(
        "UPDATE acp_sessions
            SET running = true, run_id = $2, selected_model = $3, updated_at = now()
          WHERE id = $1",
    )
    .bind(session_id)
    .bind(run_id)
    .bind(&model)
    .execute(&mut *tx)
    .await?;

    let next_seq: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(seq), 0) + 1 FROM acp_turns WHERE acp_session_id = $1",
    )
    .bind(session_id)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO acp_turns (acp_session_id, user_id, seq, role, status, payload)
         VALUES ($1, $2, $3, 'user', 'done', $4)",
    )
    .bind(session_id)
    .bind(owner_uid)
    .bind(next_seq)
    .bind(json!({ "text": prompt, "run_id": run_id }))
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "UPDATE supervisor_tasks
            SET state = 'running', run_id = $2, last_activity_at = now(), updated_at = now()
          WHERE id = $1",
    )
    .bind(task_id)
    .bind(run_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let ws_cwd: String = sqlx::query_scalar("SELECT cwd FROM acp_workspaces WHERE id = $1")
        .bind(ws_id)
        .fetch_one(&st.pool)
        .await?;
    let ag_row =
        sqlx::query("SELECT preset, name, cmd, env_json FROM acp_agents WHERE id = $1")
            .bind(agent_id)
            .fetch_one(&st.pool)
            .await?;

    let worker_progress_token = auth::issue_worker_progress_token(
        task_id,
        session_id,
        run_id,
        sup.bot_user_id,
        sup.host_id,
        &st.cfg.jwt_secret,
    )?;
    let server_http_url = resolve_tool_base_url(st).await;
    let start_frame = json!({
        "type": "prompt_start",
        "session_id": session_id,
        "run_id": run_id,
        "acp_session_key": acp_session_key,
        "cwd": ws_cwd,
        "agent": {
            "id": agent_id,
            "preset": ag_row.get::<String, _>("preset"),
            "name": ag_row.get::<String, _>("name"),
            "cmd": ag_row.get::<String, _>("cmd"),
            "env": ag_row.get::<Value, _>("env_json"),
        },
        "model": model,
        "thinking_level": "中",
        "permission_policy": permission_policy,
        "text": prompt,
        "files": [],
        "attachments": [],
        "worker_progress_token": worker_progress_token,
        "server_http_url": server_http_url,
        "task_id": task_id,
    })
    .to_string();

    if host_tx.try_send(ConnMsg::Frame(start_frame)).is_err() {
        let _ = sqlx::query(
            "UPDATE acp_sessions SET running = false, run_id = NULL, updated_at = now()
              WHERE id = $1 AND run_id = $2",
        )
        .bind(session_id)
        .bind(run_id)
        .execute(&st.pool)
        .await;
        return Err(AppError::coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "host_offline",
            "无法送达追问指令到宿主机器",
        ));
    }

    let updated = load_task_view(&st.pool, task_id).await?;
    broadcast_task_upserted(st, &updated);
    let _ = sync_task_card(st, &updated).await;
    Ok(json!({
        "queued": false,
        "queued_followups": 0,
        "task_id": task_id,
        "session_id": session_id,
        "run_id": run_id,
    }))
}

async fn tool_get_task(st: &SharedState, sup: &SupervisorRow, args: Value) -> AppResult<Value> {
    let task_id = parse_uuid_arg(&args, "task_id")?;
    let tv = load_scoped_task(&st.pool, sup.bot_user_id, task_id, true).await?;
    Ok(json!(tv))
}

async fn tool_get_task_turns(
    st: &SharedState,
    sup: &SupervisorRow,
    args: Value,
) -> AppResult<Value> {
    let task_id = parse_uuid_arg(&args, "task_id")?;
    let tv = load_scoped_task(&st.pool, sup.bot_user_id, task_id, false).await?;
    let Some(sess_id) = tv.acp_session_id else {
        return Ok(json!({ "turns": [], "has_more": false }));
    };
    let after_seq = args["after_seq"].as_i64().unwrap_or(0);
    let limit = args["limit"].as_i64().unwrap_or(30).clamp(1, 100);
    let rows = sqlx::query(
        "SELECT id, acp_session_id, seq, role, status, payload, created_at, updated_at
           FROM acp_turns
          WHERE acp_session_id = $1 AND seq > $2
          ORDER BY seq ASC
          LIMIT $3",
    )
    .bind(sess_id)
    .bind(after_seq)
    .bind(limit + 1)
    .fetch_all(&st.pool)
    .await?;
    let has_more = rows.len() as i64 > limit;
    let turns: Vec<Value> = rows
        .iter()
        .take(limit as usize)
        .map(|r| {
            let p: Value = r.get("payload");
            json!({
                "id": r.get::<Uuid, _>("id"),
                "seq": r.get::<i64, _>("seq"),
                "role": r.get::<String, _>("role"),
                "status": r.get::<String, _>("status"),
                "payload_excerpt": context::truncate_chars(&p.to_string(), 1200),
                "created_at": r.get::<DateTime<Utc>, _>("created_at"),
            })
        })
        .collect();
    Ok(json!({ "session_id": sess_id, "turns": turns, "has_more": has_more }))
}

async fn tool_get_task_diff(
    st: &SharedState,
    sup: &SupervisorRow,
    args: Value,
) -> AppResult<Value> {
    let task_id = parse_uuid_arg(&args, "task_id")?;
    let tv = load_scoped_task(&st.pool, sup.bot_user_id, task_id, false).await?;
    let Some(sess_id) = tv.acp_session_id else {
        return Ok(json!({ "diffs": [] }));
    };
    let diffs: Value = sqlx::query_scalar("SELECT diffs_json FROM acp_sessions WHERE id = $1")
        .bind(sess_id)
        .fetch_optional(&st.pool)
        .await?
        .unwrap_or_else(|| json!([]));
    Ok(json!({ "session_id": sess_id, "diffs": diffs }))
}

async fn tool_cancel_task(st: &SharedState, sup: &SupervisorRow, args: Value) -> AppResult<Value> {
    let task_id = parse_uuid_arg(&args, "task_id")?;
    let _ = load_scoped_task(&st.pool, sup.bot_user_id, task_id, true).await?;
    let reason = args["reason"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("cancelled_by_supervisor");
    let updated = cancel_task_cascade(st, task_id, reason).await?;
    Ok(json!(updated))
}

async fn tool_update_plan(st: &SharedState, sup: &SupervisorRow, args: Value) -> AppResult<Value> {
    let task_id = parse_uuid_arg(&args, "task_id")?;
    let _ = load_scoped_task(&st.pool, sup.bot_user_id, task_id, false).await?;
    let plan = args
        .get("plan")
        .filter(|v| v.is_array())
        .ok_or_else(|| AppError::bad_request("plan must be an array"))?
        .clone();
    if plan.as_array().is_some_and(|a| a.len() > 50) {
        return Err(AppError::bad_request("plan exceeds 50 items"));
    }
    sqlx::query(
        "UPDATE supervisor_tasks
            SET plan_json = $2,
                state = CASE WHEN state = 'pending' THEN 'planning' ELSE state END,
                last_activity_at = now(),
                updated_at = now()
          WHERE id = $1",
    )
    .bind(task_id)
    .bind(&plan)
    .execute(&st.pool)
    .await?;
    let tv = load_task_view(&st.pool, task_id).await?;
    broadcast_task_upserted(st, &tv);
    let _ = sync_task_card(st, &tv).await;
    Ok(json!(tv))
}

/// 主管向聊天会话发消息的**唯一**入口（每唤醒最多 5 条 + 幂等去重 + 目标会话强锁定）。
async fn tool_post_message(
    st: &SharedState,
    claims: &WakeupClaims,
    sup: &SupervisorRow,
    args: Value,
) -> AppResult<Value> {
    let content = args["content"]
        .as_str()
        .or_else(|| args["text"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::bad_request("content is required"))?;
    if content.chars().count() > 4000 {
        return Err(AppError::bad_request("message too long (max 4000 chars)"));
    }
    let target_conv = parse_opt_uuid(&args, "conversation_id")?.unwrap_or(claims.conversation_id);
    if claims.source_kind == "chat" {
        if target_conv != claims.conversation_id {
            return Err(AppError::forbidden(
                "chat-triggered wakeup can only post to source conversation",
            ));
        }
    } else if !is_allowed_background_conv(&st.pool, sup, target_conv).await? {
        return Err(AppError::forbidden(
            "background wakeup target conversation not in notify_conv_ids or owner DM",
        ));
    }

    let reply_to_id = parse_opt_uuid(&args, "reply_to_id")?;
    let dedupe_raw = args["dedupe_key"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let client_msg_id = dedupe_raw.map(|k| {
        let mut h = Sha256::new();
        h.update(k.as_bytes());
        let dig = hex::encode(h.finalize());
        format!("supmsg:{}:{}", claims.wakeup_id.simple(), &dig[..24])
    });

    // 若命中幂等键，直接返回旧消息且不重复计数
    if let Some(ref ckey) = client_msg_id {
        if let Some(existing_id) = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM messages
              WHERE conversation_id = $1 AND sender_id = $2 AND client_msg_id = $3",
        )
        .bind(target_conv)
        .bind(sup.bot_user_id)
        .bind(ckey)
        .fetch_optional(&st.pool)
        .await?
        {
            return Ok(json!({
                "message_id": existing_id,
                "conversation_id": target_conv,
                "deduplicated": true,
            }));
        }
    }

    // 原子检查并预占本次唤醒的 5 条消息配额
    {
        let mut count = st.wakeup_msg_counts.entry(claims.wakeup_id).or_insert(0);
        if *count >= MAX_POST_MESSAGES_PER_WAKEUP {
            return Err(AppError::coded(
                StatusCode::TOO_MANY_REQUESTS,
                "wakeup_message_limit",
                format!("max {MAX_POST_MESSAGES_PER_WAKEUP} messages per wakeup"),
            ));
        }
        *count += 1;
    }

    let mut post = domain::PostMessage::text(target_conv, sup.bot_user_id, content);
    post.reply_to_id = reply_to_id;
    post.no_mentions = true;
    post.client_msg_id = client_msg_id.as_deref();

    let posted = match domain::post_message(&st.pool, post).await {
        Ok(p) => p,
        Err(e) => {
            if let Some(mut c) = st.wakeup_msg_counts.get_mut(&claims.wakeup_id) {
                *c = c.saturating_sub(1);
            }
            return Err(match e {
                domain::PostError::Deny { code: "forbidden" | "not_friends", message } => {
                    AppError::forbidden(message)
                }
                domain::PostError::Deny { code: "not_found", message } => {
                    AppError::not_found(message)
                }
                domain::PostError::Deny { message, .. } => AppError::bad_request(message),
                domain::PostError::Db(d) => d.into(),
            });
        }
    };

    if !posted.inserted {
        if let Some(mut c) = st.wakeup_msg_counts.get_mut(&claims.wakeup_id) {
            *c = c.saturating_sub(1);
        }
        return Ok(json!({
            "message_id": posted.message.id,
            "seq": posted.message.seq,
            "conversation_id": target_conv,
            "deduplicated": true,
        }));
    }

    let frame = serde_json::to_string(&WsOut::Message {
        message: posted.message.clone(),
        client_msg_id: None,
    })
    .unwrap_or_default();
    st.send_to_users(&posted.member_ids, &frame);
    // 硬性防环：绝不在此触发 bots::dispatch 或 supervisor::dispatcher::dispatch_chat_message
    Ok(json!({
        "message_id": posted.message.id,
        "seq": posted.message.seq,
        "conversation_id": target_conv,
        "deduplicated": false,
    }))
}

async fn tool_schedule_wakeup(
    st: &SharedState,
    claims: &WakeupClaims,
    sup: &SupervisorRow,
    args: Value,
) -> AppResult<Value> {
    let prompt = args["prompt"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::bad_request("prompt is required"))?;
    if prompt.chars().count() > 2000 {
        return Err(AppError::bad_request("prompt must be 1-2000 chars"));
    }
    let name: String = args["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("scheduled-check")
        .chars()
        .take(80)
        .collect();
    let target_conv = parse_opt_uuid(&args, "conversation_id")?.unwrap_or(claims.conversation_id);
    if target_conv != claims.conversation_id
        && !is_allowed_background_conv(&st.pool, sup, target_conv).await?
    {
        return Err(AppError::forbidden("target conversation not allowed"));
    }
    let kind = args["schedule_kind"]
        .as_str()
        .unwrap_or_else(|| {
            if args.get("cron_expr").and_then(Value::as_str).is_some() {
                "cron"
            } else if args.get("interval_secs").and_then(Value::as_i64).is_some() {
                "interval"
            } else {
                "once"
            }
        })
        .trim();
    let run_at = args["run_at"]
        .as_str()
        .or_else(|| args["at"].as_str())
        .map(|s| {
            DateTime::parse_from_rfc3339(s.trim())
                .map(|d| d.with_timezone(&Utc))
                .map_err(|_| AppError::bad_request("invalid run_at RFC3339 timestamp"))
        })
        .transpose()?;
    let interval_secs = args["interval_secs"].as_i64().map(|v| v as i32);
    let cron_expr = args["cron_expr"].as_str();
    let (interval_secs, cron_expr, next_run_at) =
        routes::compute_next_run(kind, interval_secs, cron_expr, run_at, Utc::now())?;
    let max_runs = args["max_runs"].as_i64().map(|v| v as i32);
    if max_runs.is_some_and(|m| m < 1) {
        return Err(AppError::bad_request("max_runs must be >= 1"));
    }

    let mut tx = st.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 2))")
        .bind(sup.bot_user_id)
        .execute(&mut *tx)
        .await?;
    let active_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM supervisor_schedules WHERE supervisor_bot_id = $1 AND enabled = true",
    )
    .bind(sup.bot_user_id)
    .fetch_one(&mut *tx)
    .await?;
    if active_count >= MAX_ACTIVE_SCHEDULES_PER_SUPERVISOR {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "schedule_limit",
            format!("active schedules capped at {MAX_ACTIVE_SCHEDULES_PER_SUPERVISOR}"),
        ));
    }
    let sched_id: Uuid = sqlx::query_scalar(
        "INSERT INTO supervisor_schedules
            (supervisor_bot_id, conversation_id, name, schedule_kind, interval_secs,
             cron_expr, prompt, max_runs, next_run_at, created_by_user_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         RETURNING id",
    )
    .bind(sup.bot_user_id)
    .bind(target_conv)
    .bind(&name)
    .bind(kind)
    .bind(interval_secs)
    .bind(&cron_expr)
    .bind(prompt)
    .bind(max_runs)
    .bind(next_run_at)
    .bind(sup.bot_user_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(json!({
        "schedule_id": sched_id,
        "schedule_kind": kind,
        "next_run_at": next_run_at,
    }))
}

async fn tool_propose_memory(
    st: &SharedState,
    claims: &WakeupClaims,
    sup: &SupervisorRow,
    args: Value,
) -> AppResult<Value> {
    let proposed = args["proposed_append"]
        .as_str()
        .or_else(|| args["text"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::bad_request("proposed_append is required"))?;
    if proposed.chars().count() > 2000 {
        return Err(AppError::bad_request("proposed_append exceeds 2000 chars"));
    }
    let reason: String = args["reason"]
        .as_str()
        .unwrap_or("")
        .trim()
        .chars()
        .take(500)
        .collect();
    let task_id = parse_opt_uuid(&args, "task_id")?;
    let dedupe = format!("memprop:{}:{}", sup.bot_user_id, Uuid::new_v4());
    let eid = dispatcher::enqueue_event(
        &st.pool,
        sup.bot_user_id,
        claims.conversation_id,
        claims.root_task_id,
        task_id,
        "memory_proposal",
        json!({
            "proposed_append": proposed,
            "reason": reason,
            "status": "pending",
        }),
        &dedupe,
        false, // 绝不自动唤醒，也绝不自动改写 HOST.md
    )
    .await?;
    Ok(json!({
        "event_id": eid,
        "status": "pending",
        "requires_owner_approval": true,
    }))
}

async fn tool_delegate(
    st: &SharedState,
    claims: &WakeupClaims,
    sup: &SupervisorRow,
    args: Value,
) -> AppResult<Value> {
    let target_ref = args["target_supervisor"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::bad_request("target_supervisor is required"))?;
    let goal = args["goal"]
        .as_str()
        .or_else(|| args["prompt"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::bad_request("goal is required"))?;
    let idempotency_key = args["idempotency_key"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(120).collect::<String>());

    if let Some(ref ikey) = idempotency_key {
        if let Some(existing_id) = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM supervisor_tasks WHERE idempotency_key = $1",
        )
        .bind(ikey)
        .fetch_optional(&st.pool)
        .await?
        {
            let tv = load_task_view(&st.pool, existing_id).await?;
            return Ok(json!({ "child_task_id": tv.id, "deduplicated": true, "task": tv }));
        }
    }

    let target_bot_id = if let Ok(uid) = Uuid::parse_str(target_ref) {
        uid
    } else {
        let uname = target_ref.trim_start_matches('@');
        sqlx::query_scalar::<_, Uuid>(
            "SELECT s.bot_user_id
               FROM supervisors s
               JOIN users u ON u.id = s.bot_user_id
              WHERE lower(u.username::text) = lower($1)",
        )
        .bind(uname)
        .fetch_optional(&st.pool)
        .await?
        .ok_or_else(|| AppError::not_found("target supervisor not found"))?
    };
    let target = load_supervisor_row(st, target_bot_id).await?;
    if target.disabled_at.is_some() {
        return Err(AppError::conflict("target supervisor is disabled"));
    }
    if target.host_id == sup.host_id {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "delegation_cycle",
            "cannot delegate to the same host",
        ));
    }

    // 校验发起者对目标主管的跨机委派权限
    let actor_uid = claims.requester_user_id.or(sup.created_by_user_id);
    let mut authorized = false;
    if let Some(actor) = actor_uid {
        if authz::require_host_role(&st.pool, actor, target.host_id, HostRole::Operator)
            .await
            .is_ok()
        {
            authorized = true;
        }
    }
    if !authorized {
        let target_in_conv = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM memberships WHERE conversation_id = $1 AND user_id = $2)",
        )
        .bind(claims.conversation_id)
        .bind(target.bot_user_id)
        .fetch_one(&st.pool)
        .await?;
        if target_in_conv {
            authorized = match target.trigger_policy.as_str() {
                "group_any" => true,
                "allowlist" => actor_uid.is_some_and(|a| target.allowed_sender_ids.contains(&a)),
                _ => false,
            };
        }
    }
    if !authorized {
        return Err(AppError::forbidden(
            "not authorized to delegate to target supervisor",
        ));
    }

    // 定位或创建父任务
    let parent_id = if let Some(pid) = parse_opt_uuid(&args, "parent_task_id")? {
        let p = load_scoped_task(&st.pool, sup.bot_user_id, pid, false).await?;
        if !is_active_task_state(&p.state) {
            return Err(AppError::conflict("parent task is already terminal"));
        }
        p.id
    } else if let Some(existing) = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM supervisor_tasks
          WHERE supervisor_bot_id = $1 AND conversation_id = $2
            AND state IN ('pending','planning','running','waiting_delegation')
          ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(sup.bot_user_id)
    .bind(claims.conversation_id)
    .fetch_optional(&st.pool)
    .await?
    {
        existing
    } else {
        let pid = Uuid::new_v4();
        let root_id = claims.root_task_id.unwrap_or(pid);
        let ptitle: String = args["title"]
            .as_str()
            .unwrap_or(goal)
            .trim()
            .chars()
            .take(160)
            .collect();
        sqlx::query(
            "INSERT INTO supervisor_tasks
                (id, root_task_id, hop_depth, supervisor_bot_id, host_id, conversation_id,
                 requester_user_id, title, origin_prompt, state, visited_hosts)
             VALUES ($1, $2, 0, $3, $4, $5, $6, $7, $8, 'waiting_delegation', $9)",
        )
        .bind(pid)
        .bind(root_id)
        .bind(sup.bot_user_id)
        .bind(sup.host_id)
        .bind(claims.conversation_id)
        .bind(actor_uid)
        .bind(if ptitle.is_empty() { "Delegated task" } else { &ptitle })
        .bind(goal)
        .bind(json!([sup.host_id]))
        .execute(&st.pool)
        .await?;
        pid
    };

    let parent = load_task_view(&st.pool, parent_id).await?;
    let mut visited = parent.visited_hosts.clone();
    if !visited.contains(&sup.host_id) {
        visited.push(sup.host_id);
    }
    if visited.contains(&target.host_id) {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "delegation_cycle",
            "delegation cycle detected in visited_hosts",
        ));
    }
    let next_hop = parent.hop_depth + 1;
    let hop_limit = sup.max_hop_depth.min(target.max_hop_depth);
    if next_hop > hop_limit {
        return Err(AppError::coded(
            StatusCode::BAD_REQUEST,
            "max_hop_depth_exceeded",
            format!("hop_depth {next_hop} exceeds limit {hop_limit}"),
        ));
    }
    visited.push(target.host_id);

    // 确定子任务目标会话（绝不泄露无权访问的私聊）
    let target_in_same_conv = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM memberships WHERE conversation_id = $1 AND user_id = $2)",
    )
    .bind(claims.conversation_id)
    .bind(target.bot_user_id)
    .fetch_one(&st.pool)
    .await?;
    let child_conv_id = if target_in_same_conv {
        claims.conversation_id
    } else if let Some(&nc) = target.notify_conv_ids.first() {
        nc
    } else {
        let peer_uid = primary_host_owner(&st.pool, target.host_id, actor_uid.unwrap_or(target.bot_user_id)).await;
        let mut tx = st.pool.begin().await?;
        let (lo, hi) = domain::canonical_pair(peer_uid, target.bot_user_id);
        sqlx::query(
            "INSERT INTO friendships (user_a, user_b) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(lo)
        .bind(hi)
        .execute(&mut *tx)
        .await?;
        let dm = domain::ensure_dm(&mut tx, peer_uid, target.bot_user_id).await?;
        tx.commit().await?;
        dm
    };

    // 仅传递结构化自包含 brief，不传递父会话原始聊天记录
    let brief = json!({
        "from_supervisor": sup.username,
        "from_host_name": sup.host_name,
        "goal": context::truncate_chars(goal, 2000),
        "repo_url": args["repo_url"].as_str(),
        "branch_or_commit": args["branch_or_commit"].as_str(),
        "constraints": args["constraints"],
        "acceptance": args["acceptance"],
    });
    let child_title: String = args["title"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| goal.lines().next().unwrap_or("Delegated task"))
        .chars()
        .take(160)
        .collect();
    let child_title = if child_title.is_empty() {
        "Delegated task".to_string()
    } else {
        child_title
    };

    let child_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO supervisor_tasks
            (id, parent_task_id, root_task_id, hop_depth, supervisor_bot_id, host_id,
             conversation_id, requester_user_id, title, origin_prompt, state,
             correlation_id, visited_hosts, idempotency_key)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'pending', $11, $12, $13)",
    )
    .bind(child_id)
    .bind(parent.id)
    .bind(parent.root_task_id)
    .bind(next_hop)
    .bind(target.bot_user_id)
    .bind(target.host_id)
    .bind(child_conv_id)
    .bind(parent.requester_user_id.or(actor_uid))
    .bind(&child_title)
    .bind(brief.to_string())
    .bind(parent.correlation_id)
    .bind(json!(visited))
    .bind(&idempotency_key)
    .execute(&st.pool)
    .await?;

    sqlx::query(
        "UPDATE supervisor_tasks
            SET state = 'waiting_delegation', last_activity_at = now(), updated_at = now()
          WHERE id = $1",
    )
    .bind(parent.id)
    .execute(&st.pool)
    .await?;

    let parent_updated = load_task_view(&st.pool, parent.id).await?;
    broadcast_task_upserted(st, &parent_updated);
    let _ = sync_task_card(st, &parent_updated).await;

    let child_view = load_task_view(&st.pool, child_id).await?;
    broadcast_task_upserted(st, &child_view);

    let dedupe = format!("deleg:{}:{}", parent.id, child_id);
    let _ = dispatcher::enqueue_event(
        &st.pool,
        target.bot_user_id,
        child_conv_id,
        Some(parent.root_task_id),
        Some(child_id),
        "delegated_task",
        json!({
            "source_kind": "delegation",
            "parent_task_id": parent.id,
            "child_task_id": child_id,
            "hop_depth": next_hop,
            "brief": brief,
        }),
        &dedupe,
        true,
    )
    .await?;
    st.supervisor_wake.notify_waiters();

    Ok(json!({
        "parent_task_id": parent.id,
        "child_task_id": child_id,
        "root_task_id": parent.root_task_id,
        "hop_depth": next_hop,
        "target_supervisor": target.username,
        "deduplicated": false,
    }))
}

async fn tool_complete(st: &SharedState, sup: &SupervisorRow, args: Value) -> AppResult<Value> {
    let task_id = parse_uuid_arg(&args, "task_id")?;
    let tv = load_scoped_task(&st.pool, sup.bot_user_id, task_id, false).await?;
    let next_state = match args["state"].as_str().unwrap_or("completed") {
        "completed" => "completed",
        "failed" => "failed",
        _ => return Err(AppError::bad_request("state must be 'completed' or 'failed'")),
    };
    let narrative = args["narrative"]
        .as_str()
        .or_else(|| args["summary"].as_str())
        .unwrap_or("")
        .trim();
    let narrative = context::truncate_chars(narrative, 4000);
    let mut handover = tv.handover.unwrap_or_else(|| json!({}));
    if !handover.is_object() {
        handover = json!({});
    }
    if let Some(obj) = handover.as_object_mut() {
        obj.insert("narrative".into(), json!(narrative));
        obj.insert("completed_at".into(), json!(Utc::now().to_rfc3339()));
    }

    sqlx::query(
        "UPDATE supervisor_tasks
            SET state = $2,
                handover_json = $3,
                approval_waiting_since = NULL,
                last_activity_at = now(),
                updated_at = now()
          WHERE id = $1",
    )
    .bind(task_id)
    .bind(next_state)
    .bind(&handover)
    .execute(&st.pool)
    .await?;

    release_workspace_lease(&st.pool, task_id).await;
    let updated = load_task_view(&st.pool, task_id).await?;
    broadcast_task_upserted(st, &updated);
    let _ = sync_task_card(st, &updated).await;

    if let Some(pid) = updated.parent_task_id {
        let _ = notify_parent_delegation_settled(st, pid, &updated).await;
    }
    Ok(json!(updated))
}

#[derive(Deserialize)]
struct ReportProgressReq {
    kind: String, // "milestone" | "question" | "blocker"
    summary: String,
}

/// Worker 唯一允许调用的回传工具（绝不直接写聊天消息）。
/// `milestone` 静默更新任务进度与卡片（`wake_required = false`）；`question`/`blocker` 唤醒主管（`wake_required = true`）。
async fn http_report_progress(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<ReportProgressReq>,
) -> AppResult<Json<Value>> {
    let claims = auth::require_worker_progress_auth(&st, &headers).await?;
    let kind = req.kind.trim();
    if !matches!(kind, "milestone" | "question" | "blocker") {
        return Err(AppError::bad_request(
            "kind must be 'milestone', 'question', or 'blocker'",
        ));
    }
    let summary = req.summary.trim();
    if summary.is_empty() {
        return Err(AppError::bad_request("summary is required"));
    }
    let summary = context::truncate_chars(summary, 500);

    let mut tx = st.pool.begin().await?;
    let row = sqlx::query(
        "SELECT t.supervisor_bot_id, t.host_id, t.conversation_id, t.root_task_id,
                t.acp_session_id, t.run_id, t.state, t.progress_json,
                w.acp_host_id AS ws_host_id,
                COALESCE(sup.disabled_at, u.disabled_at) AS sup_disabled_at
           FROM supervisor_tasks t
           JOIN supervisors sup ON sup.bot_user_id = t.supervisor_bot_id
           JOIN users u ON u.id = sup.bot_user_id
           LEFT JOIN acp_sessions sess ON sess.id = t.acp_session_id
           LEFT JOIN acp_workspaces w ON w.id = sess.acp_workspace_id
          WHERE t.id = $1
          FOR UPDATE OF t",
    )
    .bind(claims.task_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("task not found"))?;
    let sup_id: Uuid = row.get("supervisor_bot_id");
    let task_host_id: Uuid = row.get("host_id");
    let ws_host_id: Option<Uuid> = row.get("ws_host_id");
    let sup_disabled_at: Option<DateTime<Utc>> = row.get("sup_disabled_at");
    let conv_id: Uuid = row.get("conversation_id");
    let root_id: Uuid = row.get("root_task_id");
    let sess_id: Option<Uuid> = row.get("acp_session_id");
    let run_id: Option<Uuid> = row.get("run_id");
    let state: String = row.get("state");

    if sup_disabled_at.is_some()
        || sup_id != claims.supervisor_bot_id
        || task_host_id != claims.host_id
        || ws_host_id != Some(claims.host_id)
        || sess_id != Some(claims.session_id)
        || run_id != Some(claims.run_id)
    {
        return Err(AppError::forbidden("stale or mismatched worker progress token"));
    }
    if !is_active_task_state(&state) {
        return Err(AppError::conflict("task is no longer active"));
    }

    let mut items: Vec<Value> = row
        .get::<Value, _>("progress_json")
        .as_array()
        .cloned()
        .unwrap_or_default();
    let entry = json!({
        "kind": kind,
        "summary": summary,
        "ts": Utc::now().to_rfc3339(),
    });
    items.push(entry.clone());
    if items.len() > MAX_PROGRESS_ENTRIES {
        let drop_n = items.len() - MAX_PROGRESS_ENTRIES;
        items.drain(0..drop_n);
    }

    sqlx::query(
        "UPDATE supervisor_tasks
            SET progress_json = $2, last_activity_at = now(), updated_at = now()
          WHERE id = $1",
    )
    .bind(claims.task_id)
    .bind(Value::Array(items))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let tv = load_task_view(&st.pool, claims.task_id).await?;
    broadcast_task_upserted(&st, &tv);
    let _ = sync_task_card(&st, &tv).await;

    let wake_required = matches!(kind, "question" | "blocker");
    let dedupe = format!("wprog:{}:{}", claims.run_id, Uuid::new_v4());
    let event_id = dispatcher::enqueue_event(
        &st.pool,
        sup_id,
        conv_id,
        Some(root_id),
        Some(claims.task_id),
        "worker_progress",
        json!({
            "task_id": claims.task_id,
            "session_id": claims.session_id,
            "run_id": claims.run_id,
            "kind": kind,
            "summary": summary,
        }),
        &dedupe,
        wake_required,
    )
    .await?;
    if wake_required {
        st.supervisor_wake.notify_waiters();
    }

    Ok(Json(json!({
        "ok": true,
        "wake_required": wake_required,
        "event_id": event_id,
        "entry": entry,
    })))
}

/// 供 `BuiltinApiDriver`（OpenAI 兼容 `/chat/completions`）使用的工具 schema 定义。
pub fn openai_tool_schemas() -> Value {
    let def = |name: &str, desc: &str, props: Value, required: Value| {
        json!({
            "type": "function",
            "function": {
                "name": name,
                "description": desc,
                "parameters": {
                    "type": "object",
                    "properties": props,
                    "required": required
                }
            }
        })
    };
    json!([
        def("list_capabilities", "List agents, workspaces, write leases, and peer supervisors.", json!({}), json!([])),
        def("dispatch_worker", "Start a new ACP worker session on this host.", json!({
            "title": { "type": "string" },
            "prompt": { "type": "string" },
            "workspace_id": { "type": "string" },
            "cwd": { "type": "string" },
            "agent_id": { "type": "string" },
            "mode": { "type": "string", "enum": ["read", "write"] },
            "use_worktree": { "type": "boolean" },
            "task_id": { "type": "string" },
            "model": { "type": "string" }
        }), json!(["prompt"])),
        def("followup_worker", "Send a follow-up prompt to a task worker (queues automatically if running).", json!({
            "task_id": { "type": "string" },
            "prompt": { "type": "string" },
            "model": { "type": "string" }
        }), json!(["task_id", "prompt"])),
        def("get_task", "Get full supervisor task state and handover brief.", json!({
            "task_id": { "type": "string" }
        }), json!(["task_id"])),
        def("read_worker_turns", "Read paginated turns from a worker session.", json!({
            "task_id": { "type": "string" },
            "after_seq": { "type": "integer" },
            "limit": { "type": "integer" }
        }), json!(["task_id"])),
        def("read_worker_diff", "Read recorded file diffs from a worker session.", json!({
            "task_id": { "type": "string" }
        }), json!(["task_id"])),
        def("cancel_task", "Recursively cancel a task and any delegated children.", json!({
            "task_id": { "type": "string" },
            "reason": { "type": "string" }
        }), json!(["task_id"])),
        def("update_plan", "Update structured step plan on a task card.", json!({
            "task_id": { "type": "string" },
            "plan": { "type": "array", "items": { "type": "object" } }
        }), json!(["task_id", "plan"])),
        def("post_message", "Send a chat message to humans (ONLY way to speak in chat; max 5 per wakeup).", json!({
            "content": { "type": "string" },
            "conversation_id": { "type": "string" },
            "reply_to_id": { "type": "string" },
            "dedupe_key": { "type": "string" }
        }), json!(["content"])),
        def("schedule_wakeup", "Schedule a future wakeup (once, interval >= 60s, or 5-field UTC cron).", json!({
            "name": { "type": "string" },
            "schedule_kind": { "type": "string", "enum": ["once", "interval", "cron"] },
            "interval_secs": { "type": "integer" },
            "cron_expr": { "type": "string" },
            "run_at": { "type": "string" },
            "prompt": { "type": "string" },
            "max_runs": { "type": "integer" }
        }), json!(["prompt"])),
        def("propose_memory", "Submit a HOST.md memory append proposal requiring owner approval.", json!({
            "proposed_append": { "type": "string" },
            "reason": { "type": "string" },
            "task_id": { "type": "string" }
        }), json!(["proposed_append"])),
        def("delegate_supervisor", "Delegate a self-contained brief asynchronously to another machine supervisor.", json!({
            "target_supervisor": { "type": "string" },
            "parent_task_id": { "type": "string" },
            "title": { "type": "string" },
            "goal": { "type": "string" },
            "repo_url": { "type": "string" },
            "branch_or_commit": { "type": "string" },
            "constraints": { "type": "array", "items": { "type": "string" } },
            "acceptance": { "type": "string" },
            "idempotency_key": { "type": "string" }
        }), json!(["target_supervisor", "goal"])),
        def("complete_task", "Mark a supervisor task completed or failed with narrative handover.", json!({
            "task_id": { "type": "string" },
            "state": { "type": "string", "enum": ["completed", "failed"] },
            "narrative": { "type": "string" }
        }), json!(["task_id"]))
    ])
}
