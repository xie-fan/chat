//! 个人 Agent 统一通知策略与离开补提醒：
//! - 复用 `harness_tokens.send_policy`（auto/always/muted）与 `harness_settings.present_token_id` 判定目标设备在场态。
//! - 每条受控设备事件私聊汇报与无法定位来源提示统一生成 `notify_silent` 标记，供服务端推送、WS 增量与客户端本地提醒共用。
//! - 仅对在目标设备原生界面已呈现且用户当下在场的待审批事件登记一次离开补提醒，按权威 `message_id` 发出 `personal_agent_reminder`，绝不新发重复聊天消息。

use super::devices;
use super::tasks::{harness_enabled_in_snapshot, load_owner_snapshot_in_tx};
use crate::backup;
use crate::error::AppResult;
use crate::model::WsOut;
use crate::state::SharedState;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceNotifyPolicyInput<'a> {
    pub send_policy: Option<&'a str>, // auto | always | muted
    pub is_present_on_target: bool,
    pub is_approval: bool,
    pub is_still_pending_approval: bool,
    pub presented_on_native: bool,
    pub force: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceNotifyDecision {
    pub silent: bool,
    pub reason: &'static str,
    pub defer_reminder_on_away: bool,
}

pub fn evaluate_device_notification_policy(
    input: DeviceNotifyPolicyInput<'_>,
) -> DeviceNotifyDecision {
    if input.force {
        return DeviceNotifyDecision {
            silent: false,
            reason: "force",
            defer_reminder_on_away: false,
        };
    }
    if input.send_policy == Some("always") {
        return DeviceNotifyDecision {
            silent: false,
            reason: "policy_always",
            defer_reminder_on_away: false,
        };
    }
    if input.is_approval && input.is_still_pending_approval {
        if input.presented_on_native && input.is_present_on_target {
            return DeviceNotifyDecision {
                silent: true,
                reason: "native_approval_present",
                defer_reminder_on_away: true,
            };
        }
        return DeviceNotifyDecision {
            silent: false,
            reason: "approval",
            defer_reminder_on_away: false,
        };
    }
    if input.send_policy == Some("muted") {
        return DeviceNotifyDecision {
            silent: true,
            reason: "machine_muted",
            defer_reminder_on_away: false,
        };
    }
    if input.is_present_on_target {
        return DeviceNotifyDecision {
            silent: true,
            reason: "user_present_on_machine",
            defer_reminder_on_away: false,
        };
    }
    DeviceNotifyDecision {
        silent: false,
        reason: "user_away_from_machine",
        defer_reminder_on_away: false,
    }
}

pub(crate) struct TargetMachinePolicy {
    pub machine_id: Uuid,
    pub send_policy: String,
    pub is_present: bool,
}

pub(crate) async fn load_target_machine_policy_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    host_id: Uuid,
) -> AppResult<Option<TargetMachinePolicy>> {
    let row = sqlx::query_as::<_, (Uuid, String, Option<Uuid>)>(
        "SELECT t.id, t.send_policy, cfg.present_token_id
           FROM harness_tokens t
           LEFT JOIN harness_settings cfg ON cfg.user_id = t.user_id
          WHERE t.user_id = $1
            AND t.host_id = $2
            AND EXISTS (
                SELECT 1 FROM acp_host_grants g
                 WHERE g.host_id = t.host_id
                   AND g.user_id = t.user_id
                   AND g.role IN ('owner', 'operator')
            )
            AND EXISTS (
                SELECT 1 FROM acp_host_grants og
                  JOIN users ou ON ou.id = og.user_id
                 WHERE og.host_id = t.host_id
                   AND og.role = 'owner'
                   AND ou.disabled_at IS NULL
            )
            AND EXISTS (
                SELECT 1 FROM acp_host_tokens ht
                 WHERE ht.host_id = t.host_id
                   AND ht.revoked_at IS NULL
                   AND (ht.expires_at IS NULL OR ht.expires_at > now())
            )
          LIMIT 1",
    )
    .bind(owner_id)
    .bind(host_id)
    .fetch_optional(&mut **tx)
    .await?;

    Ok(row.map(
        |(machine_id, send_policy, present_token_id)| TargetMachinePolicy {
            is_present: present_token_id == Some(machine_id),
            machine_id,
            send_policy,
        },
    ))
}

pub(crate) struct DeviceEventNotifyEval {
    pub event_id: Uuid,
    pub machine_id: Option<Uuid>,
    pub decision: DeviceNotifyDecision,
}

fn approval_expired(payload: &Value, now: DateTime<Utc>) -> bool {
    if let Some(raw_exp) = payload.get("expires_at").and_then(Value::as_str) {
        if let Ok(exp) = DateTime::parse_from_rfc3339(raw_exp.trim()) {
            if exp.with_timezone(&Utc) <= now {
                return true;
            }
        }
    }
    false
}

#[derive(sqlx::FromRow)]
struct DeviceEventNotifyRow {
    event_id: Uuid,
    host_id: Uuid,
    event_kind: String,
    payload_json: Value,
    native_presented: bool,
    task_status: String,
    cancel_requested: bool,
    last_event_id: Option<Uuid>,
    operation_id: Option<Uuid>,
    op_status: Option<String>,
    op_approval_status: Option<String>,
}

pub(crate) async fn evaluate_device_event_reply_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    input_id: Uuid,
) -> AppResult<Option<DeviceEventNotifyEval>> {
    let Some(row) = sqlx::query_as::<_, DeviceEventNotifyRow>(
        "SELECT e.id AS event_id, e.host_id, e.kind AS event_kind, e.payload_json,
                e.native_presented,
                t.status AS task_status, t.cancel_requested, t.last_event_id,
                e.operation_id, o.status AS op_status, o.approval_status AS op_approval_status
           FROM agent_events e
           JOIN agent_tasks t ON t.id = e.task_id AND t.owner_id = $1
           LEFT JOIN agent_operations o ON o.id = e.operation_id AND o.owner_id = $1
          WHERE e.owner_id = $1 AND e.input_id = $2
          LIMIT 1",
    )
    .bind(owner_id)
    .bind(input_id)
    .fetch_optional(&mut **tx)
    .await?
    else {
        return Ok(None);
    };

    let machine = load_target_machine_policy_in_tx(tx, owner_id, row.host_id).await?;
    let is_approval = row.event_kind == "waiting"
        && (row
            .payload_json
            .get("approval_required")
            .and_then(Value::as_bool)
            == Some(true)
            || row.payload_json.get("harness_kind").and_then(Value::as_str) == Some("approval")
            || row.op_approval_status.as_deref() == Some("pending"));

    let now = Utc::now();
    let is_still_pending_approval = is_approval
        && !row.cancel_requested
        && !approval_expired(&row.payload_json, now)
        && match row.operation_id {
            Some(_) => {
                row.op_status.as_deref() == Some("waiting")
                    && !matches!(
                        row.op_approval_status.as_deref(),
                        Some("approved" | "rejected")
                    )
            }
            None => row.task_status == "waiting" && row.last_event_id == Some(row.event_id),
        };

    let force = row
        .payload_json
        .get("force")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let decision = evaluate_device_notification_policy(DeviceNotifyPolicyInput {
        send_policy: machine.as_ref().map(|m| m.send_policy.as_str()),
        is_present_on_target: machine.as_ref().is_some_and(|m| m.is_present),
        is_approval,
        is_still_pending_approval,
        presented_on_native: row.native_presented,
        force,
    });

    Ok(Some(DeviceEventNotifyEval {
        event_id: row.event_id,
        machine_id: machine.map(|m| m.machine_id),
        decision,
    }))
}

pub(crate) async fn record_event_reply_notification_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    eval: &DeviceEventNotifyEval,
    allow_defer_reminder: bool,
) -> AppResult<()> {
    let defer_pending =
        allow_defer_reminder && eval.decision.defer_reminder_on_away && eval.machine_id.is_some();
    sqlx::query(
        "UPDATE agent_events
            SET notify_machine_id = $2,
                notify_silent = $3,
                notify_reason = $4,
                deferred_reminder_state = CASE
                    WHEN $5 THEN 'pending'
                    ELSE deferred_reminder_state
                END
          WHERE id = $1",
    )
    .bind(eval.event_id)
    .bind(eval.machine_id)
    .bind(eval.decision.silent)
    .bind(eval.decision.reason)
    .bind(defer_pending)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// 当任务操作完成、失败、取消、恢复运行或主人审批决定后，收敛该任务/操作的待补提醒，避免离开时误补发。
pub(crate) async fn resolve_pending_reminders_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    task_id: Uuid,
    operation_id: Option<Uuid>,
) -> AppResult<()> {
    sqlx::query(
        "UPDATE agent_events
            SET deferred_reminder_state = 'resolved'
          WHERE task_id = $1
            AND deferred_reminder_state = 'pending'
            AND ($2::uuid IS NULL OR operation_id IS NULL OR operation_id = $2)",
    )
    .bind(task_id)
    .bind(operation_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// 当机器被删除或解绑时，收敛该机器关联的全部待补提醒，避免已删除/解绑机器触发误提醒。
pub(crate) async fn resolve_machine_reminders_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    machine_id: Uuid,
) -> AppResult<()> {
    sqlx::query(
        "UPDATE agent_events
            SET deferred_reminder_state = 'resolved'
          WHERE owner_id = $1
            AND notify_machine_id = $2
            AND deferred_reminder_state = 'pending'",
    )
    .bind(owner_id)
    .bind(machine_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct PendingReminderRow {
    event_id: Uuid,
    task_id: Uuid,
    operation_id: Option<Uuid>,
    host_id: Uuid,
    reply_message_id: Option<Uuid>,
    summary: String,
    payload_json: Value,
    task_kind: String,
    executor: String,
    task_status: String,
    cancel_requested: bool,
    last_event_id: Option<Uuid>,
    op_status: Option<String>,
    op_approval_status: Option<String>,
    message_seq: Option<i64>,
    message_content: Option<String>,
    message_deleted_at: Option<DateTime<Utc>>,
    machine_host_id: Option<Uuid>,
}

struct ClaimedReminder {
    dm_id: Uuid,
    message_id: Uuid,
    message_seq: i64,
    task_id: Uuid,
    operation_id: Option<Uuid>,
    event_id: Uuid,
    host_id: Uuid,
    machine_id: Uuid,
    title: String,
    summary: String,
    reminded_at: DateTime<Utc>,
}

/// 当用户离开某台机器（手动切走、锁屏/休眠/RDP 断开或 WS 断线宽限到期）时，
/// 核对这台机器上曾因本机在场而静默的原生待审批事件：仍未处理且未过期、未撤权、未撤回的仅补发一次，
/// 按权威 `message_id` 推送 `personal_agent_reminder`、ntfy 与 Android FCM，绝不新发重复聊天消息。
pub async fn dispatch_deferred_approval_reminders(
    st: &SharedState,
    owner_id: Uuid,
    left_machine_id: Uuid,
) {
    let Some(_storage) = backup::storage_operation(st) else {
        return;
    };
    if let Err(err) =
        dispatch_deferred_approval_reminders_inner(st, owner_id, left_machine_id).await
    {
        tracing::warn!(%owner_id, %left_machine_id, error = ?err, "deferred approval reminder dispatch failed");
    }
}

async fn dispatch_deferred_approval_reminders_inner(
    st: &SharedState,
    owner_id: Uuid,
    left_machine_id: Uuid,
) -> AppResult<()> {
    let Some(dm_id) =
        sqlx::query_scalar::<_, Uuid>("SELECT dm_id FROM personal_agents WHERE owner_id = $1")
            .bind(owner_id)
            .fetch_optional(&st.pool)
            .await?
    else {
        return Ok(());
    };

    let mut tx = st.pool.begin().await?;
    // 统一锁序：conversations(dm_id) -> personal_agents(owner_id) -> agent_events
    sqlx::query("SELECT 1 FROM conversations WHERE id = $1 FOR UPDATE")
        .bind(dm_id)
        .execute(&mut *tx)
        .await?;

    let Some((pa_enabled, agent_display_name, owner_disabled, agent_disabled)) =
        sqlx::query_as::<_, (bool, String, bool, bool)>(
            "SELECT pa.enabled, au.display_name,
                    (ou.disabled_at IS NOT NULL), (au.disabled_at IS NOT NULL)
               FROM personal_agents pa
               JOIN users ou ON ou.id = pa.owner_id
               JOIN users au ON au.id = pa.agent_user_id
              WHERE pa.owner_id = $1
              FOR UPDATE OF pa",
        )
        .bind(owner_id)
        .fetch_optional(&mut *tx)
        .await?
    else {
        tx.rollback().await?;
        return Ok(());
    };

    if !pa_enabled || owner_disabled || agent_disabled {
        tx.rollback().await?;
        return Ok(());
    }

    // 复核最新在场状态：若并发中用户已重新回到这台机器，则不补提醒。
    let current_present: Option<Uuid> =
        sqlx::query_scalar("SELECT present_token_id FROM harness_settings WHERE user_id = $1")
            .bind(owner_id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    if current_present == Some(left_machine_id) {
        tx.rollback().await?;
        return Ok(());
    }

    let rows = sqlx::query_as::<_, PendingReminderRow>(
        "SELECT e.id AS event_id, e.task_id, e.operation_id, e.host_id,
                e.reply_message_id, e.summary, e.payload_json,
                t.task_kind, t.executor, t.status AS task_status, t.cancel_requested, t.last_event_id,
                o.status AS op_status, o.approval_status AS op_approval_status,
                m.seq AS message_seq, m.content AS message_content, m.deleted_at AS message_deleted_at,
                ht.host_id AS machine_host_id
           FROM agent_events e
           JOIN agent_tasks t ON t.id = e.task_id AND t.owner_id = e.owner_id
           LEFT JOIN agent_operations o ON o.id = e.operation_id AND o.owner_id = e.owner_id
           LEFT JOIN messages m ON m.id = e.reply_message_id AND m.conversation_id = $3
           LEFT JOIN harness_tokens ht ON ht.id = e.notify_machine_id AND ht.user_id = e.owner_id
          WHERE e.owner_id = $1
            AND e.notify_machine_id = $2
            AND e.deferred_reminder_state = 'pending'
          ORDER BY e.created_at ASC
          FOR UPDATE OF e",
    )
    .bind(owner_id)
    .bind(left_machine_id)
    .bind(dm_id)
    .fetch_all(&mut *tx)
    .await?;

    if rows.is_empty() {
        tx.rollback().await?;
        return Ok(());
    }

    let now = Utc::now();
    let mut claimed = Vec::new();
    for row in rows {
        let still_pending = !row.cancel_requested
            && !approval_expired(&row.payload_json, now)
            && match row.operation_id {
                Some(_) => {
                    row.op_status.as_deref() == Some("waiting")
                        && !matches!(
                            row.op_approval_status.as_deref(),
                            Some("approved" | "rejected")
                        )
                }
                None => row.task_status == "waiting" && row.last_event_id == Some(row.event_id),
            };
        let msg_valid = row.reply_message_id.is_some()
            && row.message_seq.is_some()
            && row.message_deleted_at.is_none();
        let binding_valid = row.machine_host_id == Some(row.host_id);
        let auth_valid = if still_pending && msg_valid && binding_valid {
            let host_ok =
                devices::require_paired_host_operator_in_tx(&mut tx, owner_id, row.host_id)
                    .await
                    .is_ok();
            if host_ok {
                let snap = load_owner_snapshot_in_tx(&mut tx, row.host_id, owner_id).await?;
                row.task_kind != "harness"
                    || harness_enabled_in_snapshot(&snap.harnesses_json, &row.executor)
            } else {
                false
            }
        } else {
            false
        };

        if !still_pending || !msg_valid || !binding_valid || !auth_valid {
            sqlx::query(
                "UPDATE agent_events SET deferred_reminder_state = 'resolved' WHERE id = $1",
            )
            .bind(row.event_id)
            .execute(&mut *tx)
            .await?;
            continue;
        }

        let reminded_at: Option<DateTime<Utc>> = sqlx::query_scalar(
            "UPDATE agent_events
                SET deferred_reminder_state = 'sent',
                    deferred_reminded_at = now()
              WHERE id = $1 AND deferred_reminder_state = 'pending'
             RETURNING deferred_reminded_at",
        )
        .bind(row.event_id)
        .fetch_optional(&mut *tx)
        .await?
        .flatten();

        if let Some(reminded_at) = reminded_at {
            let summary = row
                .message_content
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(row.summary.trim())
                .chars()
                .take(200)
                .collect::<String>();
            claimed.push(ClaimedReminder {
                dm_id,
                message_id: row.reply_message_id.expect("checked"),
                message_seq: row.message_seq.expect("checked"),
                task_id: row.task_id,
                operation_id: row.operation_id,
                event_id: row.event_id,
                host_id: row.host_id,
                machine_id: left_machine_id,
                title: agent_display_name.clone(),
                summary,
                reminded_at,
            });
        }
    }

    tx.commit().await?;

    for item in claimed {
        let ws_frame = serde_json::to_string(&WsOut::PersonalAgentReminder {
            conversation_id: item.dm_id,
            message_id: item.message_id,
            message_seq: item.message_seq,
            task_id: item.task_id,
            operation_id: item.operation_id,
            event_id: item.event_id,
            host_id: item.host_id,
            machine_id: item.machine_id,
            title: item.title.clone(),
            summary: item.summary.clone(),
            reason: "away_pending_approval",
            reminded_at: item.reminded_at,
        })
        .unwrap();
        st.send_to_user(owner_id, &ws_frame);
        crate::push::schedule_personal_agent_reminder(
            st,
            owner_id,
            item.dm_id,
            item.title,
            item.summary,
        );
        crate::fcm::schedule_reminder(st, owner_id, item.dm_id, item.message_id);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_matrix_covers_auto_always_muted_and_native_vs_chat_approvals() {
        // Auto + present on target machine: routine silences
        let d = evaluate_device_notification_policy(DeviceNotifyPolicyInput {
            send_policy: Some("auto"),
            is_present_on_target: true,
            is_approval: false,
            is_still_pending_approval: false,
            presented_on_native: false,
            force: false,
        });
        assert_eq!(
            d,
            DeviceNotifyDecision {
                silent: true,
                reason: "user_present_on_machine",
                defer_reminder_on_away: false,
            }
        );

        // Auto + away/other-machine/unknown: routine notifies
        for policy in [Some("auto"), None] {
            let d = evaluate_device_notification_policy(DeviceNotifyPolicyInput {
                send_policy: policy,
                is_present_on_target: false,
                is_approval: false,
                is_still_pending_approval: false,
                presented_on_native: false,
                force: false,
            });
            assert_eq!(d.silent, false);
            assert_eq!(d.reason, "user_away_from_machine");
        }

        // Always + present: notifies immediately
        let d = evaluate_device_notification_policy(DeviceNotifyPolicyInput {
            send_policy: Some("always"),
            is_present_on_target: true,
            is_approval: false,
            is_still_pending_approval: false,
            presented_on_native: false,
            force: false,
        });
        assert_eq!(d.silent, false);
        assert_eq!(d.reason, "policy_always");

        // Muted + away: routine silences
        let d = evaluate_device_notification_policy(DeviceNotifyPolicyInput {
            send_policy: Some("muted"),
            is_present_on_target: false,
            is_approval: false,
            is_still_pending_approval: false,
            presented_on_native: false,
            force: false,
        });
        assert_eq!(d.silent, true);
        assert_eq!(d.reason, "machine_muted");

        // Native-presented pending approval while present on target -> silent + defer reminder once on away
        let d = evaluate_device_notification_policy(DeviceNotifyPolicyInput {
            send_policy: Some("auto"),
            is_present_on_target: true,
            is_approval: true,
            is_still_pending_approval: true,
            presented_on_native: true,
            force: false,
        });
        assert_eq!(
            d,
            DeviceNotifyDecision {
                silent: true,
                reason: "native_approval_present",
                defer_reminder_on_away: true,
            }
        );

        // Chat-side pending approval (NOT native-presented) even while present -> immediate approval alert
        let d = evaluate_device_notification_policy(DeviceNotifyPolicyInput {
            send_policy: Some("auto"),
            is_present_on_target: true,
            is_approval: true,
            is_still_pending_approval: true,
            presented_on_native: false,
            force: false,
        });
        assert_eq!(
            d,
            DeviceNotifyDecision {
                silent: false,
                reason: "approval",
                defer_reminder_on_away: false,
            }
        );

        // Native-presented pending approval when away (or sitting on another machine) -> immediate approval alert
        let d = evaluate_device_notification_policy(DeviceNotifyPolicyInput {
            send_policy: Some("auto"),
            is_present_on_target: false,
            is_approval: true,
            is_still_pending_approval: true,
            presented_on_native: true,
            force: false,
        });
        assert_eq!(d.silent, false);
        assert_eq!(d.reason, "approval");
        assert_eq!(d.defer_reminder_on_away, false);

        // Already resolved approval while present -> treated as routine (silent, NO deferred reminder)
        let d = evaluate_device_notification_policy(DeviceNotifyPolicyInput {
            send_policy: Some("auto"),
            is_present_on_target: true,
            is_approval: true,
            is_still_pending_approval: false,
            presented_on_native: true,
            force: false,
        });
        assert_eq!(d.silent, true);
        assert_eq!(d.defer_reminder_on_away, false);
    }

    #[test]
    fn approval_expiry_honors_only_explicit_native_expires_at() {
        let now = Utc::now();
        // 无原生 expires_at 时不设人为时限（即便等待超过 24 小时仍有效）
        assert!(!approval_expired(&serde_json::json!({}), now));
        assert!(!approval_expired(
            &serde_json::json!({ "expires_at": (now + chrono::Duration::hours(1)).to_rfc3339() }),
            now
        ));
        assert!(approval_expired(
            &serde_json::json!({ "expires_at": (now - chrono::Duration::seconds(1)).to_rfc3339() }),
            now
        ));
    }
}
