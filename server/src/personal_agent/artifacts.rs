//! 个人 Agent 受控产物表与标准聊天附件消息投递核心：
//! - 统一管理 Hook 产物、宿主受限上传产物与按需索取产物的权威归属（`agent_artifacts`）；
//! - 产物一律复用 Chat 标准 `attachments` 与 `messages`（以 `agent_user_id` 身份静默分条发送，
//!   `notify_silent = true`，不二次唤醒主模型、不连响提醒、重试严格幂等）；
//! - 严格校验宿主 WS 事件中声明的 `attachment_id`，杜绝任意 JSON 冒用他人或其他任务的附件。

use crate::domain::{self, PostError, PostMessage, WriteError};
use crate::error::{AppError, AppResult};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::{PgExecutor, Postgres, Transaction};
use std::collections::HashSet;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize)]
pub struct TaskArtifactView {
    pub artifact_id: Uuid,
    pub attachment_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<Uuid>,
    pub task_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_id: Option<Uuid>,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<i32>,
    pub has_thumb: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct ArtifactQueryRow {
    artifact_id: Uuid,
    attachment_id: Uuid,
    message_id: Option<Uuid>,
    task_id: Uuid,
    operation_id: Option<Uuid>,
    event_id: Option<Uuid>,
    source: String,
    source_path: Option<String>,
    file_name: String,
    mime: String,
    size: i64,
    width: Option<i32>,
    height: Option<i32>,
    has_thumb: bool,
    created_at: DateTime<Utc>,
}

impl ArtifactQueryRow {
    fn into_view(self, include_source_path: bool) -> TaskArtifactView {
        TaskArtifactView {
            artifact_id: self.artifact_id,
            attachment_id: self.attachment_id,
            message_id: self.message_id,
            task_id: self.task_id,
            operation_id: self.operation_id,
            event_id: self.event_id,
            source: self.source,
            source_path: if include_source_path {
                self.source_path
            } else {
                None
            },
            available: true,
            file_name: Some(self.file_name),
            mime: Some(self.mime),
            size: Some(self.size),
            width: self.width,
            height: self.height,
            has_thumb: self.has_thumb,
            created_at: self.created_at,
        }
    }

    fn to_event_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("artifact_id".into(), json!(self.artifact_id));
        obj.insert("attachment_id".into(), json!(self.attachment_id));
        if let Some(mid) = self.message_id {
            obj.insert("message_id".into(), json!(mid));
        }
        obj.insert("file_name".into(), json!(self.file_name));
        obj.insert("mime".into(), json!(self.mime));
        obj.insert("size".into(), json!(self.size));
        obj.insert("source".into(), json!(self.source));
        Value::Object(obj)
    }
}

const VISIBLE_ARTIFACT_SELECT: &str = "\
    SELECT aa.id AS artifact_id, aa.attachment_id, aa.message_id,
           aa.task_id, aa.operation_id, aa.event_id,
           aa.source, aa.source_path,
           a.file_name, a.mime, a.size, a.width, a.height,
           (a.thumb_path IS NOT NULL) AS has_thumb,
           aa.created_at
      FROM agent_artifacts aa
      JOIN attachments a ON a.id = aa.attachment_id
      LEFT JOIN messages m ON m.id = aa.message_id";

const VISIBLE_ARTIFACT_FILTER: &str = "\
    a.recalled_at IS NULL AND (aa.message_id IS NULL OR m.deleted_at IS NULL)";

fn map_post_err(err: WriteError) -> AppError {
    match err {
        WriteError::IdempotentHit => AppError::conflict("duplicate artifact message"),
        WriteError::Fail(PostError::Deny { code, message }) => match code {
            "forbidden" | "not_friends" => AppError::forbidden(message),
            "not_found" => AppError::not_found(message),
            "conflict" => AppError::conflict(message),
            _ => AppError::bad_request(message),
        },
        WriteError::Fail(PostError::Db(e)) => e.into(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn insert_agent_artifact_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    dm_id: Uuid,
    task_id: Uuid,
    operation_id: Option<Uuid>,
    event_id: Option<Uuid>,
    attachment_id: Uuid,
    message_id: Option<Uuid>,
    source: &str,
    source_path: Option<&str>,
    sha256: Option<&str>,
) -> AppResult<Uuid> {
    let clean_path = source_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(1024).collect::<String>());
    let clean_sha = sha256
        .map(str::trim)
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|s| s.to_ascii_lowercase());

    if let Some(id) = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO agent_artifacts
             (owner_id, dm_id, task_id, operation_id, event_id, attachment_id,
              message_id, source, source_path, sha256)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         ON CONFLICT (attachment_id) DO NOTHING
         RETURNING id",
    )
    .bind(owner_id)
    .bind(dm_id)
    .bind(task_id)
    .bind(operation_id)
    .bind(event_id)
    .bind(attachment_id)
    .bind(message_id)
    .bind(source)
    .bind(&clean_path)
    .bind(&clean_sha)
    .fetch_optional(&mut **tx)
    .await?
    {
        return Ok(id);
    }

    let existing =
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM agent_artifacts WHERE attachment_id = $1")
            .bind(attachment_id)
            .fetch_one(&mut **tx)
            .await?;
    Ok(existing)
}

/// 将单个受控产物以 `agent_user_id` 身份发成标准静默聊天附件消息（`notify_silent = true`）。
/// 使用 `client_msg_id = "pa_art:{attachment_id}"` 保证重试与并发绝对幂等、绝不重复发送。
/// 返回 `Some((message_id, Some(posted)))` 表示本次新写入需提交后广播；
/// `Some((message_id, None))` 表示此前已发送（幂等命中）。
pub(crate) async fn send_artifact_message_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    dm_id: Uuid,
    agent_user_id: Uuid,
    artifact_id: Uuid,
    attachment_id: Uuid,
    reply_to_id: Option<Uuid>,
    caption: Option<&str>,
) -> AppResult<Option<(Uuid, Option<domain::Posted>)>> {
    let existing_msg = sqlx::query_scalar::<_, Option<Uuid>>(
        "SELECT message_id FROM agent_artifacts WHERE id = $1 FOR UPDATE",
    )
    .bind(artifact_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(cur_msg_id) = existing_msg else {
        return Ok(None);
    };
    if let Some(mid) = cur_msg_id {
        return Ok(Some((mid, None)));
    }

    // 若附件已在 messages 中（例如历史回放），直接回填链接而不重复发消息。
    if let Some(already_mid) =
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM messages WHERE attachment_id = $1 LIMIT 1")
            .bind(attachment_id)
            .fetch_optional(&mut **tx)
            .await?
    {
        sqlx::query("UPDATE agent_artifacts SET message_id = $2 WHERE id = $1")
            .bind(artifact_id)
            .bind(already_mid)
            .execute(&mut **tx)
            .await?;
        return Ok(Some((already_mid, None)));
    }

    let alive = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(
             SELECT 1 FROM attachments
              WHERE id = $1 AND conv_id = $2 AND uploader_id = $3 AND recalled_at IS NULL
         )",
    )
    .bind(attachment_id)
    .bind(dm_id)
    .bind(agent_user_id)
    .fetch_one(&mut **tx)
    .await?;
    if !alive {
        return Ok(None);
    }

    let valid_reply_to = match reply_to_id {
        Some(rt) => {
            let ok = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(
                     SELECT 1 FROM messages
                      WHERE id = $1 AND conversation_id = $2 AND deleted_at IS NULL
                 )",
            )
            .bind(rt)
            .bind(dm_id)
            .fetch_one(&mut **tx)
            .await?;
            ok.then_some(rt)
        }
        None => None,
    };

    let client_key = format!("pa_art:{attachment_id}");
    let body = caption.map(str::trim).unwrap_or("");
    let posted = domain::write_message(
        tx,
        &PostMessage {
            client_msg_id: Some(&client_key),
            attachment_id: Some(attachment_id),
            reply_to_id: valid_reply_to,
            notify_silent: true,
            ..PostMessage::text(dm_id, agent_user_id, body)
        },
        Some(&client_key),
    )
    .await
    .map_err(map_post_err)?;

    sqlx::query("UPDATE agent_artifacts SET message_id = $2 WHERE id = $1")
        .bind(artifact_id)
        .bind(posted.message.id)
        .execute(&mut **tx)
        .await?;

    let msg_id = posted.message.id;
    let newly_posted = posted.inserted.then_some(posted);
    Ok(Some((msg_id, newly_posted)))
}

/// 在事件摘要送达后（或独立投递时），按创建顺序将同一事件尚未发成消息的全部受控产物分条静默送达。
pub(crate) async fn deliver_pending_event_artifacts_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    dm_id: Uuid,
    agent_user_id: Uuid,
    event_id: Uuid,
    reply_to_id: Option<Uuid>,
) -> AppResult<Vec<domain::Posted>> {
    let pending = sqlx::query_as::<_, (Uuid, Uuid)>(
        "SELECT aa.id, aa.attachment_id
           FROM agent_artifacts aa
           JOIN attachments a ON a.id = aa.attachment_id
          WHERE aa.owner_id = $1
            AND aa.event_id = $2
            AND aa.message_id IS NULL
            AND a.recalled_at IS NULL
          ORDER BY aa.created_at ASC
          FOR UPDATE OF aa",
    )
    .bind(owner_id)
    .bind(event_id)
    .fetch_all(&mut **tx)
    .await?;

    if pending.is_empty() {
        return Ok(Vec::new());
    }

    let mut posted_list = Vec::new();
    let mut linked_any = false;
    for (artifact_id, attachment_id) in pending {
        if let Some((_mid, maybe_posted)) = send_artifact_message_in_tx(
            tx,
            dm_id,
            agent_user_id,
            artifact_id,
            attachment_id,
            reply_to_id,
            None,
        )
        .await?
        {
            linked_any = true;
            if let Some(p) = maybe_posted {
                posted_list.push(p);
            }
        }
    }

    if linked_any {
        sync_event_artifacts_json_in_tx(tx, owner_id, event_id).await?;
    }

    Ok(posted_list)
}

/// 同步指定事件的 `artifacts_json`：确保每条关联到 `agent_artifacts` 的可见产物都带有权威
/// `artifact_id`/`attachment_id`/`message_id`/`file_name`/`mime`/`size`/`source`，保留无附件标签项。
pub(crate) async fn sync_event_artifacts_json_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    event_id: Uuid,
) -> AppResult<()> {
    let Some(existing_json) = sqlx::query_scalar::<_, Value>(
        "SELECT artifacts_json FROM agent_events WHERE id = $1 AND owner_id = $2 FOR UPDATE",
    )
    .bind(event_id)
    .bind(owner_id)
    .fetch_optional(&mut **tx)
    .await?
    else {
        return Ok(());
    };

    let sql = format!(
        "{VISIBLE_ARTIFACT_SELECT}
          WHERE aa.owner_id = $1 AND aa.event_id = $2 AND {VISIBLE_ARTIFACT_FILTER}
          ORDER BY aa.created_at ASC"
    );
    let rows = sqlx::query_as::<_, ArtifactQueryRow>(&sql)
        .bind(owner_id)
        .bind(event_id)
        .fetch_all(&mut **tx)
        .await?;

    let mut out = Vec::new();
    let mut seen_atts = HashSet::new();
    for r in &rows {
        seen_atts.insert(r.attachment_id);
        out.push(r.to_event_json());
    }
    if let Some(arr) = existing_json.as_array() {
        for item in arr {
            // 仅保留非附件类文本标签项（不含 attachment_id），杜绝已被撤回或伪造的 attachment_id 残留。
            let has_att = item.get("attachment_id").is_some_and(|v| !v.is_null());
            if !has_att {
                out.push(item.clone());
            }
        }
    }

    let _ = seen_atts;
    sqlx::query("UPDATE agent_events SET artifacts_json = $2 WHERE id = $1")
        .bind(event_id)
        .bind(Value::Array(out))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// 严格校验宿主 WS 事件上报的 `artifacts` JSON 数组：
/// - 任何声明了 `attachment_id` 的条目必须能在 `agent_artifacts(owner_id, task_id, attachment_id)` 中
///   验证为当前任务与当前轮次真实已上传/转入且未撤回的受控产物，且不得盗用已绑定到其他事件或
///   其他 `operation_id` 的产物，并以服务端权威元数据替换；
/// - 未经证实、跨用户、跨任务、跨轮次或已撤回的 `attachment_id` 条目一律剔除，绝不信任任意 JSON 声明；
/// - 不含 `attachment_id` 的轻量展示标签（如 `{ "name": "report.txt" }`）原样保留。
pub(crate) async fn sanitize_and_link_host_event_artifacts_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    task_id: Uuid,
    expected_operation_id: Option<Uuid>,
    existing_event_id: Option<Uuid>,
    incoming: &Value,
) -> AppResult<(Value, Vec<Uuid>, bool)> {
    let Some(arr) = incoming.as_array() else {
        return Ok((json!([]), Vec::new(), false));
    };
    if arr.is_empty() {
        return Ok((json!([]), Vec::new(), false));
    }

    let mut candidate_att_ids: Vec<Uuid> = Vec::new();
    let mut seen_cand = HashSet::new();
    for item in arr {
        if let Some(raw_id) = item.get("attachment_id").and_then(Value::as_str) {
            if let Ok(uid) = Uuid::parse_str(raw_id.trim()) {
                if seen_cand.insert(uid) {
                    candidate_att_ids.push(uid);
                }
            }
        }
    }

    let mut verified_by_att = std::collections::HashMap::<Uuid, ArtifactQueryRow>::new();
    if !candidate_att_ids.is_empty() {
        let sql = format!(
            "{VISIBLE_ARTIFACT_SELECT}
              WHERE aa.owner_id = $1
                AND aa.task_id = $2
                AND aa.attachment_id = ANY($3)
                AND (aa.event_id IS NULL OR ($4::uuid IS NOT NULL AND aa.event_id = $4))
                AND (aa.operation_id IS NULL OR ($5::uuid IS NOT NULL AND aa.operation_id = $5))
                AND {VISIBLE_ARTIFACT_FILTER}"
        );
        let rows = sqlx::query_as::<_, ArtifactQueryRow>(&sql)
            .bind(owner_id)
            .bind(task_id)
            .bind(&candidate_att_ids)
            .bind(existing_event_id)
            .bind(expected_operation_id)
            .fetch_all(&mut **tx)
            .await?;
        for r in rows {
            verified_by_att.insert(r.attachment_id, r);
        }
    }

    let mut sanitized = Vec::with_capacity(arr.len());
    let mut verified_artifact_ids = Vec::new();
    let mut seen_verified = HashSet::new();
    let mut stripped_any = false;

    for item in arr {
        match item.get("attachment_id") {
            None | Some(Value::Null) => {
                sanitized.push(item.clone());
            }
            Some(Value::String(raw_id)) => {
                if let Ok(uid) = Uuid::parse_str(raw_id.trim()) {
                    if let Some(row) = verified_by_att.get(&uid) {
                        if seen_verified.insert(row.artifact_id) {
                            verified_artifact_ids.push(row.artifact_id);
                            sanitized.push(row.to_event_json());
                        }
                        continue;
                    }
                }
                stripped_any = true;
            }
            Some(_) => {
                stripped_any = true;
            }
        }
    }

    Ok((Value::Array(sanitized), verified_artifact_ids, stripped_any))
}

pub(crate) async fn link_verified_artifacts_to_event_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    task_id: Uuid,
    event_id: Uuid,
    operation_id: Option<Uuid>,
    artifact_ids: &[Uuid],
) -> AppResult<()> {
    if artifact_ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE agent_artifacts
            SET event_id = COALESCE(event_id, $4),
                operation_id = COALESCE(operation_id, $5)
          WHERE id = ANY($1)
            AND owner_id = $2
            AND task_id = $3
            AND (event_id IS NULL OR event_id = $4)
            AND (operation_id IS NULL OR ($5::uuid IS NOT NULL AND operation_id = $5))",
    )
    .bind(artifact_ids)
    .bind(owner_id)
    .bind(task_id)
    .bind(event_id)
    .bind(operation_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub(crate) async fn load_task_artifacts<'e, E>(
    executor: E,
    owner_id: Uuid,
    task_id: Uuid,
    include_source_path: bool,
) -> AppResult<Vec<TaskArtifactView>>
where
    E: PgExecutor<'e>,
{
    let sql = format!(
        "{VISIBLE_ARTIFACT_SELECT}
          WHERE aa.owner_id = $1 AND aa.task_id = $2 AND {VISIBLE_ARTIFACT_FILTER}
          ORDER BY aa.created_at ASC"
    );
    let rows = sqlx::query_as::<_, ArtifactQueryRow>(&sql)
        .bind(owner_id)
        .bind(task_id)
        .fetch_all(executor)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| r.into_view(include_source_path))
        .collect())
}

pub(crate) async fn load_event_artifacts<'e, E>(
    executor: E,
    owner_id: Uuid,
    event_id: Uuid,
    include_source_path: bool,
) -> AppResult<Vec<TaskArtifactView>>
where
    E: PgExecutor<'e>,
{
    let sql = format!(
        "{VISIBLE_ARTIFACT_SELECT}
          WHERE aa.owner_id = $1 AND aa.event_id = $2 AND {VISIBLE_ARTIFACT_FILTER}
          ORDER BY aa.created_at ASC"
    );
    let rows = sqlx::query_as::<_, ArtifactQueryRow>(&sql)
        .bind(owner_id)
        .bind(event_id)
        .fetch_all(executor)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| r.into_view(include_source_path))
        .collect())
}

pub(crate) async fn load_operation_artifacts<'e, E>(
    executor: E,
    owner_id: Uuid,
    operation_id: Uuid,
    include_source_path: bool,
) -> AppResult<Vec<TaskArtifactView>>
where
    E: PgExecutor<'e>,
{
    let sql = format!(
        "{VISIBLE_ARTIFACT_SELECT}
          WHERE aa.owner_id = $1 AND aa.operation_id = $2 AND {VISIBLE_ARTIFACT_FILTER}
          ORDER BY aa.created_at ASC"
    );
    let rows = sqlx::query_as::<_, ArtifactQueryRow>(&sql)
        .bind(owner_id)
        .bind(operation_id)
        .fetch_all(executor)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| r.into_view(include_source_path))
        .collect())
}

/// 加载同一轮次的可见产物（包含绑定到该轮 event 的产物，以及直接绑定到该轮 operation 且 event_id 为空的按需产物）。
pub(crate) async fn load_turn_artifacts<'e, E>(
    executor: E,
    owner_id: Uuid,
    event_id: Option<Uuid>,
    operation_id: Option<Uuid>,
    include_source_path: bool,
) -> AppResult<Vec<TaskArtifactView>>
where
    E: PgExecutor<'e>,
{
    let sql = format!(
        "{VISIBLE_ARTIFACT_SELECT}
          WHERE aa.owner_id = $1
            AND {VISIBLE_ARTIFACT_FILTER}
            AND (
                ($2::uuid IS NOT NULL AND aa.event_id = $2)
                OR ($3::uuid IS NOT NULL AND aa.operation_id = $3 AND ($2::uuid IS NULL OR aa.event_id IS NULL))
            )
          ORDER BY aa.created_at ASC"
    );
    let rows = sqlx::query_as::<_, ArtifactQueryRow>(&sql)
        .bind(owner_id)
        .bind(event_id)
        .bind(operation_id)
        .fetch_all(executor)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| r.into_view(include_source_path))
        .collect())
}

pub(crate) async fn load_artifact_by_message_id<'e, E>(
    executor: E,
    owner_id: Uuid,
    message_id: Uuid,
    include_source_path: bool,
) -> AppResult<Option<TaskArtifactView>>
where
    E: PgExecutor<'e>,
{
    let sql = format!(
        "{VISIBLE_ARTIFACT_SELECT}
          WHERE aa.owner_id = $1 AND aa.message_id = $2 AND {VISIBLE_ARTIFACT_FILTER}
          LIMIT 1"
    );
    let row = sqlx::query_as::<_, ArtifactQueryRow>(&sql)
        .bind(owner_id)
        .bind(message_id)
        .fetch_optional(executor)
        .await?;
    Ok(row.map(|r| r.into_view(include_source_path)))
}

pub(crate) async fn count_visible_task_artifacts<'e, E>(
    executor: E,
    owner_id: Uuid,
    task_id: Uuid,
) -> AppResult<i64>
where
    E: PgExecutor<'e>,
{
    let sql = format!(
        "SELECT count(*)
           FROM agent_artifacts aa
           JOIN attachments a ON a.id = aa.attachment_id
           LEFT JOIN messages m ON m.id = aa.message_id
          WHERE aa.owner_id = $1 AND aa.task_id = $2 AND {VISIBLE_ARTIFACT_FILTER}"
    );
    let n = sqlx::query_scalar::<_, i64>(&sql)
        .bind(owner_id)
        .bind(task_id)
        .fetch_one(executor)
        .await?;
    Ok(n)
}
