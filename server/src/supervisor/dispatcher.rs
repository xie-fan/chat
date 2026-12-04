//! 主管事件收件箱、串行调度器、定时唤醒、三类超时清扫与追问队列自动 drain（ADR-002 P3-P5）。

use super::*;
use crate::auth;
use crate::error::AppResult;
use crate::model::MessageView;
use crate::state::{ConnMsg, SharedState};
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use std::sync::atomic::Ordering;
use uuid::Uuid;

const MAX_EVENT_ATTEMPTS: i32 = 5;
const LEASE_SECS: i64 = 630;

/// 在已有事务内原子入队主管事件（供 `enqueue_event` 与 `tick_schedules_once` 共用，防止 schedule 更新与事件入队分裂）。
#[allow(clippy::too_many_arguments)]
pub async fn enqueue_event_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    supervisor_bot_id: Uuid,
    conversation_id: Uuid,
    root_task_id: Option<Uuid>,
    task_id: Option<Uuid>,
    event_type: &str,
    payload: Value,
    dedupe_key: &str,
    wake_required: bool,
) -> AppResult<Option<Uuid>> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 1))")
        .bind(supervisor_bot_id)
        .execute(&mut **tx)
        .await?;
    let next_seq: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(seq), 0) + 1 FROM supervisor_events WHERE supervisor_bot_id = $1",
    )
    .bind(supervisor_bot_id)
    .fetch_one(&mut **tx)
    .await?;
    let inserted = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO supervisor_events
            (supervisor_bot_id, seq, conversation_id, root_task_id, task_id,
             event_type, payload, dedupe_key, wake_required)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         ON CONFLICT (dedupe_key) DO NOTHING
         RETURNING id",
    )
    .bind(supervisor_bot_id)
    .bind(next_seq)
    .bind(conversation_id)
    .bind(root_task_id)
    .bind(task_id)
    .bind(event_type)
    .bind(payload)
    .bind(dedupe_key)
    .bind(wake_required)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(inserted)
}

/// 原子入队主管事件（按 `supervisor_bot_id` 事务级顾问锁分配单调 `seq`，`dedupe_key` 幂等去重）。
#[allow(clippy::too_many_arguments)]
pub async fn enqueue_event(
    pool: &PgPool,
    supervisor_bot_id: Uuid,
    conversation_id: Uuid,
    root_task_id: Option<Uuid>,
    task_id: Option<Uuid>,
    event_type: &str,
    payload: Value,
    dedupe_key: &str,
    wake_required: bool,
) -> AppResult<Option<Uuid>> {
    let mut tx = pool.begin().await?;
    let inserted = enqueue_event_tx(
        &mut tx,
        supervisor_bot_id,
        conversation_id,
        root_task_id,
        task_id,
        event_type,
        payload,
        dedupe_key,
        wake_required,
    )
    .await?;
    tx.commit().await?;
    Ok(inserted)
}

/// 聊天消息入站分发到机器主管（硬防环：仅 `s.account_kind = 'human'` 允许触发）。
pub async fn dispatch_chat_message(st: &SharedState, conv_id: Uuid, msg: &MessageView) {
    if msg.kind == "system" || msg.kind == "supervisor_card" || msg.deleted_at.is_some() {
        return;
    }
    let rows = match sqlx::query(
        "SELECT sup.bot_user_id, sup.host_id, sup.trigger_policy, sup.allowed_sender_ids,
                c.type AS conv_type,
                EXISTS(
                    SELECT 1 FROM acp_host_grants g
                     WHERE g.host_id = sup.host_id AND g.user_id = $2 AND g.role = 'owner'
                ) AS sender_is_owner
           FROM supervisors sup
           JOIN users su ON su.id = sup.bot_user_id
           JOIN memberships m ON m.conversation_id = $1 AND m.user_id = sup.bot_user_id
           JOIN conversations c ON c.id = $1
           JOIN users sender ON sender.id = $2
          WHERE sup.bot_user_id <> $2
            AND sender.account_kind = 'human'
            AND sender.disabled_at IS NULL
            AND sup.disabled_at IS NULL
            AND su.disabled_at IS NULL
            AND c.dissolved_at IS NULL
            AND (c.type = 'dm' OR sup.bot_user_id = ANY($3))",
    )
    .bind(conv_id)
    .bind(msg.sender_id)
    .bind(&msg.mentions)
    .fetch_all(&st.pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "supervisor chat dispatch lookup failed");
            return;
        }
    };

    let mut woke = false;
    for r in rows {
        let sup_id: Uuid = r.get("bot_user_id");
        let conv_type: String = r.get("conv_type");
        let policy: String = r.get("trigger_policy");
        let is_owner: bool = r.get("sender_is_owner");
        let allowed = json_uuid_vec(&r.get::<Value, _>("allowed_sender_ids"));

        if conv_type == "group" {
            let ok = match policy.as_str() {
                "owner_only" => is_owner,
                "allowlist" => is_owner || allowed.contains(&msg.sender_id),
                "group_any" => true,
                _ => false,
            };
            if !ok {
                continue;
            }
        }

        let dedupe = format!("msg:{}:{}", sup_id, msg.id);
        let payload = json!({
            "source_kind": "chat",
            "message_id": msg.id,
            "seq": msg.seq,
            "sender_id": msg.sender_id,
            "sender_username": msg.sender_username,
            "sender_name": msg.sender_name,
            "content": msg.content,
            "kind": msg.kind,
            "conversation_type": conv_type,
        });
        if let Ok(Some(_)) = enqueue_event(
            &st.pool,
            sup_id,
            conv_id,
            None,
            None,
            "user_message",
            payload,
            &dedupe,
            true,
        )
        .await
        {
            woke = true;
        }
    }
    if woke {
        st.supervisor_wake.notify_waiters();
    }
}

/// 执行一轮主管唤醒调度（按 `(supervisor_bot_id, conversation_id)` 严格串行 lease）；返回本轮处理的事件批次数（0 或 1）。
pub async fn run_dispatcher_once(st: &SharedState) -> usize {
    let lease_owner = format!("srv:{}", Uuid::new_v4().simple());
    let lease_until = Utc::now() + Duration::seconds(LEASE_SECS);

    let mut tx = match st.pool.begin().await {
        Ok(t) => t,
        Err(_) => return 0,
    };

    let pair = match sqlx::query_as::<_, (Uuid, Uuid, Option<Uuid>)>(
        "SELECT e.supervisor_bot_id, e.conversation_id, e.root_task_id
           FROM supervisor_events e
           JOIN supervisors s ON s.bot_user_id = e.supervisor_bot_id
           JOIN users u ON u.id = s.bot_user_id
          WHERE e.acked_at IS NULL
            AND e.wake_required = true
            AND e.attempts < $1
            AND e.next_retry_at <= now()
            AND (e.lease_until IS NULL OR e.lease_until <= now())
            AND s.disabled_at IS NULL
            AND u.disabled_at IS NULL
            AND NOT EXISTS (
                SELECT 1 FROM supervisor_events busy
                 WHERE busy.supervisor_bot_id = e.supervisor_bot_id
                   AND busy.conversation_id = e.conversation_id
                   AND busy.acked_at IS NULL
                   AND busy.lease_until > now()
            )
          ORDER BY e.next_retry_at ASC, e.seq ASC
          LIMIT 1
          FOR UPDATE OF e SKIP LOCKED",
    )
    .bind(MAX_EVENT_ATTEMPTS)
    .fetch_optional(&mut *tx)
    .await
    {
        Ok(Some(p)) => p,
        _ => return 0,
    };

    let (sup_id, conv_id, seed_root_task_id) = pair;
    let leased_rows = match sqlx::query(
        "UPDATE supervisor_events
            SET lease_owner = $3, lease_until = $4
          WHERE id IN (
              SELECT id FROM supervisor_events
               WHERE supervisor_bot_id = $1
                 AND conversation_id = $2
                 AND acked_at IS NULL
                 AND wake_required = true
                 AND attempts < $5
                 AND root_task_id IS NOT DISTINCT FROM $6
                 AND next_retry_at <= now()
                 AND (lease_until IS NULL OR lease_until <= now())
               ORDER BY seq ASC
               LIMIT 25
               FOR UPDATE SKIP LOCKED
          )
          RETURNING id, seq, root_task_id, task_id, event_type, payload, attempts, created_at",
    )
    .bind(sup_id)
    .bind(conv_id)
    .bind(&lease_owner)
    .bind(lease_until)
    .bind(MAX_EVENT_ATTEMPTS)
    .bind(seed_root_task_id)
    .fetch_all(&mut *tx)
    .await
    {
        Ok(r) if !r.is_empty() => r,
        _ => return 0,
    };
    if tx.commit().await.is_err() {
        return 0;
    }

    let event_ids: Vec<Uuid> = leased_rows.iter().map(|r| r.get("id")).collect();
    let sup = match load_supervisor_row(st, sup_id).await {
        Ok(s) if s.disabled_at.is_none() => s,
        _ => {
            ack_events(&st.pool, &event_ids, &lease_owner, Some("supervisor_disabled")).await;
            return 1;
        }
    };

    let mut source_kind = "background".to_string();
    let root_task_id = seed_root_task_id;
    let mut requester_user_id: Option<Uuid> = None;
    let mut ctx_events = Vec::with_capacity(leased_rows.len());
    let mut raw_events = Vec::with_capacity(leased_rows.len());

    let mut sorted = leased_rows;
    sorted.sort_by_key(|r| r.get::<i64, _>("seq"));
    for r in &sorted {
        let etype: String = r.get("event_type");
        let payload: Value = r.get("payload");
        if etype == "user_message" {
            source_kind = "chat".to_string();
            if requester_user_id.is_none() {
                requester_user_id = payload["sender_id"]
                    .as_str()
                    .and_then(|s| Uuid::parse_str(s).ok());
            }
        } else if etype == "delegated_task" && source_kind != "chat" {
            source_kind = "delegation".to_string();
        }
        let seq: i64 = r.get("seq");
        let created_at: DateTime<Utc> = r.get("created_at");
        ctx_events.push(context::ContextEventItem {
            seq,
            event_type: etype.clone(),
            payload: payload.clone(),
            created_at,
        });
        raw_events.push(json!({
            "id": r.get::<Uuid, _>("id"),
            "seq": seq,
            "event_type": etype,
            "task_id": r.get::<Option<Uuid>, _>("task_id"),
            "payload": payload,
            "created_at": created_at,
        }));
    }

    // 根任务唤醒预算检查与原子扣减
    if let Some(root_id) = root_task_id {
        match consume_root_budget(&st.pool, root_id, "wakeups").await {
            Ok(true) => {}
            Ok(false) => {
                ack_events(&st.pool, &event_ids, &lease_owner, Some("wakeup_budget_exhausted")).await;
                return 1;
            }
            Err(e) => {
                retry_events(
                    &st.pool,
                    &event_ids,
                    &lease_owner,
                    &format!("budget check error: {e:?}"),
                )
                .await;
                return 1;
            }
        }
        if requester_user_id.is_none() {
            requester_user_id = sqlx::query_scalar::<_, Option<Uuid>>(
                "SELECT requester_user_id FROM supervisor_tasks WHERE id = $1",
            )
            .bind(root_id)
            .fetch_optional(&st.pool)
            .await
            .ok()
            .flatten()
            .flatten();
        }
    }

    // 加载 L1 任务账本（当前会话活跃及最近任务，上限 12 条）
    let task_rows = sqlx::query(
        "SELECT id, title, state, hop_depth, origin_prompt, plan_json, progress_json, handover_json
           FROM supervisor_tasks
          WHERE supervisor_bot_id = $1 AND conversation_id = $2
          ORDER BY (state IN ('pending','planning','running','waiting_permission','waiting_delegation')) DESC,
                   updated_at DESC
          LIMIT 12",
    )
    .bind(sup_id)
    .bind(conv_id)
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();
    let ctx_tasks: Vec<context::ContextTaskItem> = task_rows
        .iter()
        .map(|r| context::ContextTaskItem {
            id: r.get::<Uuid, _>("id").to_string(),
            title: r.get("title"),
            state: r.get("state"),
            hop_depth: r.get("hop_depth"),
            origin_prompt: r.get("origin_prompt"),
            plan_json: r.get("plan_json"),
            progress_json: r.get("progress_json"),
            handover_json: r.get("handover_json"),
        })
        .collect();

    let built = context::build_wakeup_context(&context::ContextInput {
        supervisor_name: &sup.display_name,
        supervisor_username: &sup.username,
        host_name: &sup.host_name,
        host_online: st.acp_hosts.contains_key(&sup.host_id),
        conversation_id: &conv_id.to_string(),
        source_kind: &source_kind,
        profile_version: sup.profile_version,
        profile_md: &sup.profile_md,
        tasks: &ctx_tasks,
        events: &ctx_events,
    });

    let wakeup_id = Uuid::new_v4();
    let brain_session_id = ensure_brain_session(st, &sup, sup.driver_agent_id)
        .await
        .ok()
        .flatten();
    let claims = auth::WakeupClaims {
        wakeup_id,
        supervisor_bot_id: sup.bot_user_id,
        host_id: sup.host_id,
        conversation_id: conv_id,
        source_kind: source_kind.clone(),
        root_task_id,
        requester_user_id,
        brain_session_id,
    };
    let wakeup_token = match auth::issue_wakeup_token(&claims, &st.cfg.jwt_secret) {
        Ok(t) => t,
        Err(e) => {
            retry_events(&st.pool, &event_ids, &lease_owner, &format!("{e:?}")).await;
            return 1;
        }
    };

    let packet = WakeupPacket {
        wakeup_id,
        supervisor_bot_id: sup.bot_user_id,
        host_id: sup.host_id,
        conversation_id: conv_id,
        source_kind,
        root_task_id,
        prompt: built.prompt,
        covered_seq_from: built.covered_seq_from,
        covered_seq_to: built.covered_seq_to,
        input_hash: built.input_hash,
        events: raw_events,
    };

    let result = drivers::execute_wakeup(st, &sup, &packet, &wakeup_token, &claims).await;
    st.wakeup_msg_counts.remove(&wakeup_id);

    match result {
        Ok(outcome) if outcome.status == "ok" => {
            ack_events(&st.pool, &event_ids, &lease_owner, None).await;
        }
        Ok(outcome) if outcome.status == "policy_violation" => {
            // 策略违规视为终态错误，不反复重试刷屏
            ack_events(
                &st.pool,
                &event_ids,
                &lease_owner,
                Some(outcome.error.as_deref().unwrap_or("policy_violation")),
            )
            .await;
        }
        Ok(outcome) => {
            let err = outcome
                .error
                .unwrap_or_else(|| format!("wakeup ended with status {}", outcome.status));
            retry_events(&st.pool, &event_ids, &lease_owner, &err).await;
        }
        Err(err) => {
            retry_events(&st.pool, &event_ids, &lease_owner, &err).await;
        }
    }
    1
}

/// 仅当 `lease_owner` 仍属于本次调度器租约时才确认事件（fencing 防旧调度器误 ack 新租约）。
pub async fn ack_events(
    pool: &PgPool,
    ids: &[Uuid],
    lease_owner: &str,
    last_error: Option<&str>,
) -> u64 {
    sqlx::query(
        "UPDATE supervisor_events
            SET acked_at = now(), lease_owner = NULL, lease_until = NULL,
                last_error = COALESCE($3, last_error)
          WHERE id = ANY($1) AND lease_owner = $2 AND acked_at IS NULL",
    )
    .bind(ids)
    .bind(lease_owner)
    .bind(last_error)
    .execute(pool)
    .await
    .map(|r| r.rows_affected())
    .unwrap_or(0)
}

/// 仅当 `lease_owner` 仍属于本次调度器租约时才回退/退避事件。
pub async fn retry_events(
    pool: &PgPool,
    ids: &[Uuid],
    lease_owner: &str,
    err: &str,
) -> u64 {
    let err_trimmed = context::truncate_chars(err, 500);
    sqlx::query(
        "UPDATE supervisor_events
           SET attempts = attempts + 1,
               last_error = $3,
               acked_at = CASE WHEN attempts + 1 >= $4 THEN now() ELSE NULL END,
               next_retry_at = CASE
                   WHEN attempts + 1 >= $4 THEN next_retry_at
                   ELSE now() + make_interval(secs => (5 * power(2, LEAST(attempts + 1, 6)))::double precision)
               END,
               lease_owner = NULL,
               lease_until = NULL
         WHERE id = ANY($1) AND lease_owner = $2 AND acked_at IS NULL"
    )
    .bind(ids)
    .bind(lease_owner)
    .bind(&err_trimmed)
    .bind(MAX_EVENT_ATTEMPTS)
    .execute(pool)
    .await
    .map(|r| r.rows_affected())
    .unwrap_or(0)
}

/// 扫描并触发到期的定时唤醒任务（单轮，便于测试确定性调用）。
pub async fn tick_schedules_once(st: &SharedState) -> usize {
    let now = Utc::now();
    let mut tx = match st.pool.begin().await {
        Ok(t) => t,
        Err(_) => return 0,
    };
    let rows = match sqlx::query(
        "SELECT sc.id, sc.supervisor_bot_id, sc.conversation_id, sc.name, sc.schedule_kind,
                sc.interval_secs, sc.cron_expr, sc.prompt, sc.max_runs, sc.run_count,
                sc.next_run_at, sc.expires_at
           FROM supervisor_schedules sc
           JOIN supervisors s ON s.bot_user_id = sc.supervisor_bot_id
           JOIN users u ON u.id = s.bot_user_id
          WHERE sc.enabled = true
            AND sc.next_run_at <= $1
            AND s.disabled_at IS NULL
            AND u.disabled_at IS NULL
          ORDER BY sc.next_run_at ASC
          LIMIT 50
          FOR UPDATE OF sc SKIP LOCKED",
    )
    .bind(now)
    .fetch_all(&mut *tx)
    .await
    {
        Ok(r) => r,
        Err(_) => return 0,
    };

    let mut count = 0usize;
    for r in rows {
        let id: Uuid = r.get("id");
        let sup_id: Uuid = r.get("supervisor_bot_id");
        let conv_id: Uuid = r.get("conversation_id");
        let name: String = r.get("name");
        let kind: String = r.get("schedule_kind");
        let interval_secs: Option<i32> = r.get("interval_secs");
        let cron_expr: Option<String> = r.get("cron_expr");
        let prompt: String = r.get("prompt");
        let max_runs: Option<i32> = r.get("max_runs");
        let run_count: i32 = r.get("run_count");
        let scheduled_for: DateTime<Utc> = r.get("next_run_at");
        let expires_at: Option<DateTime<Utc>> = r.get("expires_at");

        if expires_at.is_some_and(|exp| exp <= now) {
            if let Err(e) = sqlx::query(
                "UPDATE supervisor_schedules SET enabled = false, updated_at = now() WHERE id = $1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await
            {
                tracing::warn!(error = %e, schedule_id = %id, "failed to disable expired schedule");
                return 0;
            }
            continue;
        }

        let next_count = run_count + 1;
        let hit_max = max_runs.is_some_and(|m| next_count >= m);
        let (next_enabled, next_run) = if kind == "once" || hit_max {
            (false, scheduled_for)
        } else if kind == "interval" {
            let secs = interval_secs.unwrap_or(60).max(60) as i64;
            let nr = now + Duration::seconds(secs);
            (!expires_at.is_some_and(|exp| nr > exp), nr)
        } else if kind == "cron" {
            match cron_expr
                .as_deref()
                .and_then(|e| cron::next_cron_after(e, now).ok())
            {
                Some(nr) => (!expires_at.is_some_and(|exp| nr > exp), nr),
                None => (false, scheduled_for),
            }
        } else {
            (false, scheduled_for)
        };

        // 与 schedule 状态更新处于同一事务：若事件入队失败则整体回滚，不丢触发次数
        if let Err(e) = sqlx::query(
            "UPDATE supervisor_schedules
                SET run_count = $2, last_run_at = $3, enabled = $4,
                    next_run_at = $5, updated_at = now()
              WHERE id = $1",
        )
        .bind(id)
        .bind(next_count)
        .bind(now)
        .bind(next_enabled)
        .bind(next_run)
        .execute(&mut *tx)
        .await
        {
            tracing::warn!(error = %e, schedule_id = %id, "failed to advance schedule");
            return 0;
        }

        let dedupe = format!("sched:{id}:{next_count}");
        match enqueue_event_tx(
            &mut tx,
            sup_id,
            conv_id,
            None,
            None,
            "timer_fired",
            json!({
                "source_kind": "background",
                "schedule_id": id,
                "name": name,
                "prompt": prompt,
                "run_count": next_count,
                "scheduled_for": scheduled_for,
            }),
            &dedupe,
            true,
        )
        .await
        {
            Ok(Some(_)) => count += 1,
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(error = ?e, schedule_id = %id, "failed to enqueue timer_fired; rolling back schedule tx");
                return 0;
            }
        }
    }

    if let Err(e) = tx.commit().await {
        tracing::warn!(error = %e, "failed to commit schedule tick tx");
        return 0;
    }
    if count > 0 {
        st.supervisor_wake.notify_waiters();
    }
    count
}

/// 清扫断线宽限到期会话、三类任务超时（`hard_deadline` / `idle_timeout` / `approval_timeout`）。
pub async fn sweep_timeouts_once(st: &SharedState) -> usize {
    let mut swept = 0usize;

    // 1. 超过 90s run-survival 断线宽限期仍未重连恢复的运行中会话
    let expired_hosts: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT w.acp_host_id
           FROM acp_sessions s
           JOIN acp_workspaces w ON w.id = s.acp_workspace_id
          WHERE s.running = true
            AND s.disconnect_grace_until IS NOT NULL
            AND s.disconnect_grace_until <= now()",
    )
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();
    for hid in expired_hosts {
        let _lifecycle = st.lock_acp_host(hid).await;
        let owner_uid = primary_host_owner(&st.pool, hid, Uuid::nil()).await;
        let settled = crate::acp::host_ws::settle_expired_grace_sessions(st, owner_uid, hid).await;
        swept += settled;
    }

    // 2. hard_deadline_at 到期
    let hard_rows = sqlx::query_as::<_, (Uuid, Uuid, Uuid, Uuid, Uuid, Option<Uuid>, Option<Uuid>)>(
        "UPDATE supervisor_tasks
            SET state = 'timed_out',
                cancel_reason = 'hard_deadline_exceeded',
                approval_waiting_since = NULL,
                updated_at = now()
          WHERE state IN ('pending','planning','running','waiting_permission','waiting_delegation')
            AND hard_deadline_at IS NOT NULL
            AND hard_deadline_at <= now()
          RETURNING id, supervisor_bot_id, host_id, conversation_id, root_task_id, acp_session_id, run_id",
    )
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();
    for (tid, sup_id, hid, conv_id, root_id, sess_opt, run_opt) in hard_rows {
        finalize_timed_out_task(
            st,
            tid,
            sup_id,
            hid,
            conv_id,
            root_id,
            sess_opt,
            run_opt,
            "task_timed_out",
            "hard_deadline_exceeded",
            false,
        )
        .await;
        swept += 1;
    }

    // 3. idle_timeout_secs 到期（planning / running 无活动）
    let idle_rows = sqlx::query_as::<_, (Uuid, Uuid, Uuid, Uuid, Uuid, Option<Uuid>, Option<Uuid>)>(
        "UPDATE supervisor_tasks
            SET state = 'timed_out',
                cancel_reason = 'idle_timeout',
                updated_at = now()
          WHERE state IN ('planning', 'running')
            AND last_activity_at + make_interval(secs => idle_timeout_secs) <= now()
          RETURNING id, supervisor_bot_id, host_id, conversation_id, root_task_id, acp_session_id, run_id",
    )
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();
    for (tid, sup_id, hid, conv_id, root_id, sess_opt, run_opt) in idle_rows {
        finalize_timed_out_task(
            st,
            tid,
            sup_id,
            hid,
            conv_id,
            root_id,
            sess_opt,
            run_opt,
            "task_timed_out",
            "idle_timeout",
            false,
        )
        .await;
        swept += 1;
    }

    // 4. approval_timeout_secs 到期：自动拒绝挂起权限卡片（reject_once）+ 通知宿主与主管
    let appr_rows = sqlx::query_as::<_, (Uuid, Uuid, Uuid, Uuid, Uuid, Option<Uuid>, Option<Uuid>)>(
        "UPDATE supervisor_tasks
            SET state = 'timed_out',
                cancel_reason = 'approval_timeout',
                approval_waiting_since = NULL,
                updated_at = now()
          WHERE state = 'waiting_permission'
            AND approval_waiting_since IS NOT NULL
            AND approval_waiting_since + make_interval(secs => approval_timeout_secs) <= now()
          RETURNING id, supervisor_bot_id, host_id, conversation_id, root_task_id, acp_session_id, run_id",
    )
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();
    for (tid, sup_id, hid, conv_id, root_id, sess_opt, run_opt) in appr_rows {
        finalize_timed_out_task(
            st,
            tid,
            sup_id,
            hid,
            conv_id,
            root_id,
            sess_opt,
            run_opt,
            "approval_timed_out",
            "approval_timeout",
            true,
        )
        .await;
        swept += 1;
    }

    if swept > 0 {
        st.supervisor_wake.notify_waiters();
    }
    swept
}

#[allow(clippy::too_many_arguments)]
async fn finalize_timed_out_task(
    st: &SharedState,
    task_id: Uuid,
    sup_id: Uuid,
    host_id: Uuid,
    conv_id: Uuid,
    root_id: Uuid,
    sess_opt: Option<Uuid>,
    run_opt: Option<Uuid>,
    event_type: &str,
    reason: &str,
    auto_reject_perm: bool,
) {
    release_workspace_lease(&st.pool, task_id).await;
    if let Some(sid) = sess_opt {
        st.clear_host_seq_for_session(sid);
        let rejected_turns = sqlx::query(
            "UPDATE acp_turns
                SET status = 'rejected',
                    payload = payload || jsonb_build_object('chosen_option', $2),
                    updated_at = now()
              WHERE acp_session_id = $1 AND role = 'permission' AND status = 'pending'
              RETURNING payload",
        )
        .bind(sid)
        .bind(if auto_reject_perm {
            "reject_once"
        } else {
            "cancelled"
        })
        .fetch_all(&st.pool)
        .await
        .unwrap_or_default();

        if let Some(conn) = st.acp_hosts.get(&host_id) {
            if auto_reject_perm {
                for r in &rejected_turns {
                    let p: Value = r.get("payload");
                    if let Some(req_id) = p["req_id"].as_str().filter(|s| !s.is_empty()) {
                        let _ = conn.tx.try_send(ConnMsg::Frame(
                            json!({
                                "type": "permission_reply",
                                "req_id": req_id,
                                "option_id": "reject_once",
                            })
                            .to_string(),
                        ));
                    }
                }
            }
            let _ = conn.tx.try_send(ConnMsg::Frame(
                json!({
                    "type": "prompt_cancel",
                    "session_id": sid,
                    "run_id": run_opt,
                })
                .to_string(),
            ));
        }

        let _ = sqlx::query(
            "UPDATE acp_sessions
                SET running = false, run_id = NULL, followup_queue = '[]'::jsonb,
                    disconnect_grace_until = NULL, updated_at = now()
              WHERE id = $1",
        )
        .bind(sid)
        .execute(&st.pool)
        .await;
    }

    if let Ok(tv) = load_task_view(&st.pool, task_id).await {
        broadcast_task_upserted(st, &tv);
        let _ = sync_task_card(st, &tv).await;
        if let Some(pid) = tv.parent_task_id {
            let _ = notify_parent_delegation_settled(st, pid, &tv).await;
        }
    }

    let dedupe = format!("timeout:{task_id}:{reason}");
    let _ = enqueue_event(
        &st.pool,
        sup_id,
        conv_id,
        Some(root_id),
        Some(task_id),
        event_type,
        json!({ "task_id": task_id, "reason": reason }),
        &dedupe,
        true,
    )
    .await;
}

/// Worker 完成一轮 `prompt_done` 后调用：若 `followup_queue` 非空且任务仍活跃，原子弹出队头并立即下发下一轮 `prompt_start`。
pub async fn drain_followup_queue(
    st: &SharedState,
    host_id: Uuid,
    session_id: Uuid,
) -> bool {
    let host_tx = match st.acp_hosts.get(&host_id) {
        Some(c) => c.tx.clone(),
        None => return false,
    };

    let mut tx = match st.pool.begin().await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "failed to begin followup transaction");
            return false;
        }
    };
    let srow = match sqlx::query(
        "SELECT s.running, s.followup_queue, s.acp_workspace_id, s.acp_agent_id,
                s.selected_model, s.permission_policy, s.acp_session_key, s.user_id,
                s.task_id, t.supervisor_bot_id, t.state AS task_state
           FROM acp_sessions s
           JOIN supervisor_tasks t ON t.id = s.task_id
          WHERE s.id = $1 AND s.origin = 'supervisor_worker'
          FOR UPDATE OF s, t",
    )
    .bind(session_id)
    .fetch_optional(&mut *tx)
    .await
    {
        Ok(Some(r)) => r,
        Ok(None) => return false,
        Err(e) => {
            tracing::warn!(error = %e, session_id = %session_id, "failed to load followup session");
            return false;
        }
    };

    if srow.get::<bool, _>("running") {
        return false;
    }
    let task_state: String = srow.get("task_state");
    if !is_active_task_state(&task_state) {
        return false;
    }
    let mut queue: Vec<Value> = srow
        .get::<Value, _>("followup_queue")
        .as_array()
        .cloned()
        .unwrap_or_default();
    if queue.is_empty() {
        return false;
    }
    let head = queue.remove(0);
    let Some(prompt) = head["prompt"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        match sqlx::query("UPDATE acp_sessions SET followup_queue = $2 WHERE id = $1")
            .bind(session_id)
            .bind(Value::Array(queue))
            .execute(&mut *tx)
            .await
        {
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(error = %e, session_id = %session_id, "failed to drop empty followup prompt");
                return false;
            }
        }
        if let Err(e) = tx.commit().await {
            tracing::warn!(error = %e, session_id = %session_id, "failed to commit empty followup cleanup");
        }
        return false;
    };

    let task_id: Uuid = srow.get("task_id");
    let sup_id: Uuid = srow.get("supervisor_bot_id");
    let ws_id: Uuid = srow.get("acp_workspace_id");
    let agent_id: Uuid = srow.get("acp_agent_id");
    let model = head["model"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| srow.get("selected_model"));
    let permission_policy: String = srow.get("permission_policy");
    let acp_session_key: Option<String> = srow.get("acp_session_key");
    let owner_uid: Uuid = srow.get("user_id");
    let run_id = Uuid::new_v4();

    if let Err(e) = sqlx::query(
        "UPDATE acp_sessions
            SET running = true, run_id = $2, selected_model = $3,
                followup_queue = $4, updated_at = now()
          WHERE id = $1",
    )
    .bind(session_id)
    .bind(run_id)
    .bind(&model)
    .bind(Value::Array(queue))
    .execute(&mut *tx)
    .await
    {
        tracing::warn!(error = %e, session_id = %session_id, "failed to start followup session");
        return false;
    }

    let next_seq: i64 = match sqlx::query_scalar(
        "SELECT COALESCE(MAX(seq), 0) + 1 FROM acp_turns WHERE acp_session_id = $1",
    )
    .bind(session_id)
    .fetch_one(&mut *tx)
    .await
    {
        Ok(seq) => seq,
        Err(e) => {
            tracing::warn!(error = %e, session_id = %session_id, "failed to allocate followup turn sequence");
            return false;
        }
    };
    if let Err(e) = sqlx::query(
        "INSERT INTO acp_turns (acp_session_id, user_id, seq, role, status, payload)
         VALUES ($1, $2, $3, 'user', 'done', $4)",
    )
    .bind(session_id)
    .bind(owner_uid)
    .bind(next_seq)
    .bind(json!({ "text": prompt, "run_id": run_id, "from_followup_queue": true }))
    .execute(&mut *tx)
    .await
    {
        tracing::warn!(error = %e, session_id = %session_id, "failed to insert followup turn");
        return false;
    }

    let res = match sqlx::query(
        "UPDATE supervisor_tasks
            SET state = 'running', run_id = $2, last_activity_at = now(), updated_at = now()
          WHERE id = $1
            AND state IN ('pending','planning','running','waiting_permission','waiting_delegation')",
    )
    .bind(task_id)
    .bind(run_id)
    .execute(&mut *tx)
    .await
    {
        Ok(res) => res,
        Err(e) => {
            tracing::warn!(error = %e, task_id = %task_id, "failed to update followup task");
            return false;
        }
    };
    if res.rows_affected() != 1 {
        tracing::warn!(task_id = %task_id, "followup task was no longer active");
        return false;
    }

    let ws_cwd: String = match sqlx::query_scalar("SELECT cwd FROM acp_workspaces WHERE id = $1")
        .bind(ws_id)
        .fetch_one(&mut *tx)
        .await
    {
        Ok(cwd) => cwd,
        Err(e) => {
            tracing::warn!(error = %e, workspace_id = %ws_id, "failed to load followup workspace");
            return false;
        }
    };
    let ag_row = match sqlx::query("SELECT preset, name, cmd, env_json FROM acp_agents WHERE id = $1")
        .bind(agent_id)
        .fetch_one(&mut *tx)
        .await
    {
        Ok(row) => row,
        Err(e) => {
            tracing::warn!(error = %e, agent_id = %agent_id, "failed to load followup agent");
            return false;
        }
    };
    let worker_progress_token = match auth::issue_worker_progress_token(
        task_id,
        session_id,
        run_id,
        sup_id,
        host_id,
        &st.cfg.jwt_secret,
    ) {
        Ok(token) => token,
        Err(e) => {
            tracing::warn!(error = ?e, task_id = %task_id, "failed to issue worker progress token");
            return false;
        }
    };

    if let Err(e) = tx.commit().await {
        tracing::warn!(error = %e, session_id = %session_id, "failed to commit followup transaction");
        return false;
    }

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

    if let Err(e) = host_tx.try_send(ConnMsg::Frame(start_frame)) {
        tracing::warn!(error = ?e, session_id = %session_id, "failed to send followup prompt");
        let _ = sqlx::query(
            "UPDATE acp_sessions SET running = false, run_id = NULL, updated_at = now()
              WHERE id = $1 AND run_id = $2",
        )
        .bind(session_id)
        .bind(run_id)
        .execute(&st.pool)
        .await;
        return false;
    }
    true
}

/// 启动后台事件调度与 5 秒定时/超时扫描循环（受 `storage_barrier` 与 `restore_epoch` 保护）。
pub fn spawn_background_loops(st: SharedState) {
    let st_disp = st.clone();
    tokio::spawn(async move {
        loop {
            let epoch = st_disp.restore_epoch.load(Ordering::Acquire);
            let processed = if let Some(_guard) = crate::backup::storage_operation(&st_disp) {
                if st_disp.restore_epoch.load(Ordering::Acquire) == epoch {
                    run_dispatcher_once(&st_disp).await
                } else {
                    0
                }
            } else {
                0
            };
            if processed > 0 {
                continue;
            }
            tokio::select! {
                _ = st_disp.supervisor_wake.notified() => {}
                _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => {}
            }
        }
    });

    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let Some(_guard) = crate::backup::storage_operation(&st) else {
                continue;
            };
            let _ = tick_schedules_once(&st).await;
            let _ = sweep_timeouts_once(&st).await;
        }
    });
}
