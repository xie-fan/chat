use crate::domain::{PostError, WriteError};
use crate::model::AiBatchContext;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

/// 校验消息携带的组合批次参数与“每条一个附件”约束（不依赖会话是否已启用个人 Agent）。
pub(crate) fn validate_batch_for_message(
    batch: &AiBatchContext,
    has_attachment: bool,
    is_special_kind: bool,
) -> Result<(), PostError> {
    batch
        .validate()
        .map_err(|msg| PostError::deny("bad_message", msg))?;
    if is_special_kind {
        return Err(PostError::deny(
            "bad_message",
            "special message cannot use compose batch",
        ));
    }
    if !has_attachment {
        return Err(PostError::deny(
            "bad_message",
            "batch message requires an attachment",
        ));
    }
    Ok(())
}

/// 在 `write_message` 同一事务内登记个人 Agent 待处理输入（或组合批次项）。
/// 锁序与 put_personal_agent / cancel_batch / T06 finish 一致：
/// 调用方已持有 conversations(dm_id) FOR UPDATE，本函数再锁 personal_agents(owner_id) FOR UPDATE，
/// 随后按需锁 agent_input_batches，并递增 personal_agents.last_input_seq 赋予可恢复的确定顺序。
///
/// - 非个人 Agent DM：普通消息直接跳过；携带 batch 拒绝以防跨 DM 伪造。
/// - Agent 自身回复：跳过（且不允许携带 batch）。
/// - 个人 Agent 已停用（或 Agent 账号被禁用）：普通消息正常落库且不登记输入（重开不回填）；
///   新组合批次消息直接拒绝，避免接受批次却无声丢弃（已落库消息的原 client_msg_id 重试在进入本函数前已幂等返回）。
pub(crate) async fn register_message_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    conv_id: Uuid,
    conv_kind: &str,
    sender_id: Uuid,
    message_id: Uuid,
    msg_kind: &str,
    batch: Option<&AiBatchContext>,
) -> Result<(), WriteError> {
    if conv_kind != "dm" {
        if batch.is_some() {
            return Err(PostError::deny(
                "bad_message",
                "compose batch is only supported in personal agent DM",
            )
            .into());
        }
        return Ok(());
    }

    let agent = sqlx::query_as::<_, (Uuid, Uuid, bool, bool)>(
        "SELECT pa.owner_id, pa.agent_user_id, pa.enabled, au.disabled_at IS NOT NULL
           FROM personal_agents pa
           JOIN users au ON au.id = pa.agent_user_id
          WHERE pa.dm_id = $1
            FOR UPDATE OF pa",
    )
    .bind(conv_id)
    .fetch_optional(&mut **tx)
    .await?;

    let Some((owner_id, agent_user_id, enabled, agent_disabled)) = agent else {
        if batch.is_some() {
            return Err(PostError::deny(
                "bad_message",
                "compose batch is only supported in personal agent DM",
            )
            .into());
        }
        return Ok(());
    };

    if sender_id == agent_user_id {
        if batch.is_some() {
            return Err(
                PostError::deny("bad_message", "agent replies cannot use compose batch").into(),
            );
        }
        return Ok(());
    }

    if sender_id != owner_id {
        if batch.is_some() {
            return Err(PostError::deny(
                "forbidden",
                "only the owner can send compose batches",
            )
            .into());
        }
        return Ok(());
    }

    if matches!(
        msg_kind,
        "system" | "poll" | "supervisor_card" | "supervisor_approval"
    ) {
        return Ok(());
    }

    if !enabled || agent_disabled {
        if batch.is_some() {
            return Err(PostError::deny("conflict", "personal agent is disabled").into());
        }
        return Ok(());
    }

    if let Some(batch) = batch {
        return register_batch_in_tx(tx, owner_id, conv_id, message_id, batch).await;
    }

    let seq = next_input_seq(tx, owner_id).await?;
    sqlx::query(
        "INSERT INTO agent_inputs (owner_id, dm_id, seq, source_kind, source_key, message_id, status)
         VALUES ($1, $2, $3, 'message', $4, $5, 'pending')",
    )
    .bind(owner_id)
    .bind(conv_id)
    .bind(seq)
    .bind(message_id.to_string())
    .bind(message_id)
    .execute(&mut **tx)
    .await?;

    Ok(())
}

pub(crate) async fn next_input_seq(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar::<_, i64>(
        "UPDATE personal_agents
            SET last_input_seq = last_input_seq + 1
          WHERE owner_id = $1
          RETURNING last_input_seq",
    )
    .bind(owner_id)
    .fetch_one(&mut **tx)
    .await
}

async fn register_batch_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    dm_id: Uuid,
    message_id: Uuid,
    batch: &AiBatchContext,
) -> Result<(), WriteError> {
    let existing = sqlx::query_as::<_, (Uuid, Uuid, i32, String)>(
        "SELECT id, dm_id, item_count, status
           FROM agent_input_batches
          WHERE owner_id = $1 AND batch_key = $2
          FOR UPDATE",
    )
    .bind(owner_id)
    .bind(&batch.id)
    .fetch_optional(&mut **tx)
    .await?;

    let batch_row_id = match existing {
        Some((id, batch_dm_id, item_count, status)) => {
            if batch_dm_id != dm_id {
                return Err(PostError::deny(
                    "conflict",
                    "batch belongs to another conversation",
                )
                .into());
            }
            if status == "cancelled" {
                return Err(PostError::deny("conflict", "batch already cancelled").into());
            }
            if status == "completed" {
                return Err(PostError::deny("conflict", "batch already completed").into());
            }
            if item_count != batch.count {
                return Err(PostError::deny("conflict", "batch count mismatch").into());
            }
            id
        }
        None => {
            sqlx::query_scalar::<_, Uuid>(
                "INSERT INTO agent_input_batches (owner_id, dm_id, batch_key, item_count, status)
                 VALUES ($1, $2, $3, $4, 'collecting')
                 RETURNING id",
            )
            .bind(owner_id)
            .bind(dm_id)
            .bind(&batch.id)
            .bind(batch.count)
            .fetch_one(&mut **tx)
            .await?
        }
    };

    let inserted = sqlx::query(
        "INSERT INTO agent_input_batch_items (batch_id, item_index, message_id)
         VALUES ($1, $2, $3)
         ON CONFLICT (batch_id, item_index) DO NOTHING",
    )
    .bind(batch_row_id)
    .bind(batch.index)
    .bind(message_id)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Err(PostError::deny("conflict", "duplicate batch index").into());
    }

    let items = sqlx::query_as::<_, (i32, Uuid)>(
        "SELECT item_index, message_id
           FROM agent_input_batch_items
          WHERE batch_id = $1
          ORDER BY item_index ASC",
    )
    .bind(batch_row_id)
    .fetch_all(&mut **tx)
    .await?;

    if items.len() < batch.count as usize {
        sqlx::query("UPDATE agent_input_batches SET updated_at = now() WHERE id = $1")
            .bind(batch_row_id)
            .execute(&mut **tx)
            .await?;
        return Ok(());
    }

    // 所有 0..count 索引均应连续就位，以末条（item_index = count - 1）作为批次主消息（携带要求和引用）。
    let complete = items.len() == batch.count as usize
        && items
            .iter()
            .enumerate()
            .all(|(expected, (idx, _))| *idx == expected as i32);
    if !complete {
        return Err(PostError::deny("conflict", "incomplete batch sequence").into());
    }
    let last_message_id = items.last().expect("count >= 2").1;

    sqlx::query(
        "UPDATE agent_input_batches
            SET status = 'completed', updated_at = now()
          WHERE id = $1",
    )
    .bind(batch_row_id)
    .execute(&mut **tx)
    .await?;

    let seq = next_input_seq(tx, owner_id).await?;
    sqlx::query(
        "INSERT INTO agent_inputs
             (owner_id, dm_id, seq, source_kind, source_key, message_id, batch_id, status)
         VALUES ($1, $2, $3, 'batch', $4, $5, $6, 'pending')",
    )
    .bind(owner_id)
    .bind(dm_id)
    .bind(seq)
    .bind(&batch.id)
    .bind(last_message_id)
    .bind(batch_row_id)
    .execute(&mut **tx)
    .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_batch_enforces_attachment_and_special_kind() {
        let valid = AiBatchContext {
            id: "b1".into(),
            index: 0,
            count: 2,
        };
        assert!(validate_batch_for_message(&valid, true, false).is_ok());
        assert!(validate_batch_for_message(&valid, false, false).is_err());
        assert!(validate_batch_for_message(&valid, true, true).is_err());
    }
}
