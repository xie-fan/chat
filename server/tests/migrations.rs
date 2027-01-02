use chat_server::domain;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::str::FromStr;
use uuid::Uuid;

// MM5：所有测试库经 TempDb 守卫创建（作用域结束含 panic 即删库）。
#[path = "common/testdb.rs"]
mod testdb;

#[tokio::test]
async fn upgrade_preserves_shared_attachment_references_and_cleanup() {
    let db = testdb::TempDb::create(&format!("chat_t_mig_{}", Uuid::new_v4().simple())).await;
    let options = PgConnectOptions::from_str(&testdb::admin_db_url()).unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.database(db.name()))
        .await
        .unwrap();
    for script in [
        include_str!("../migrations/0001_init.sql"),
        include_str!("../migrations/0002_attachments.sql"),
        include_str!("../migrations/0003_mentions.sql"),
        include_str!("../migrations/0004_admin.sql"),
    ] {
        sqlx::raw_sql(script).execute(&pool).await.unwrap();
    }

    let user = Uuid::new_v4();
    let conv = Uuid::new_v4();
    let attachment = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id,username,display_name,password_hash) VALUES ($1,'migration_user','Migration','unused')")
        .bind(user).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO conversations (id,type,name,owner_id,last_seq) VALUES ($1,'group','Migration',$2,3)")
        .bind(conv).bind(user).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO memberships (conversation_id,user_id,role) VALUES ($1,$2,'owner')")
        .bind(conv)
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO attachments (id,uploader_id,conv_id,file_name,mime,size,storage_path,created_at) VALUES ($1,$2,$3,'shared.txt','text/plain',7,'migration-shared-path','2026-01-01T00:00:00Z')")
        .bind(attachment).bind(user).bind(conv).execute(&pool).await.unwrap();
    let mut ids = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    ids.sort();
    for (index, id) in ids.iter().enumerate() {
        sqlx::query("INSERT INTO messages (id,conversation_id,seq,sender_id,content,kind,attachment_id,created_at) VALUES ($1,$2,$3,$4,'[file] shared.txt','file',$5,'2026-01-02T00:00:00Z')")
            .bind(id).bind(conv).bind((index + 1) as i64).bind(user).bind(attachment)
            .execute(&pool).await.unwrap();
    }
    for script in [
        include_str!("../migrations/0005_sync_invariants.sql"),
        include_str!("../migrations/0006_session_version.sql"),
        include_str!("../migrations/0007_message_lifecycle.sql"),
        include_str!("../migrations/0008_conversation_preferences.sql"),
        include_str!("../migrations/0009_polls.sql"),
        // 新迁移必须追加到这里：夹具之后调用的领域函数读取最新 message_views 列
        include_str!("../migrations/0010_server_settings_invites.sql"),
        include_str!("../migrations/0011_sessions.sql"),
        include_str!("../migrations/0012_v2_media.sql"),
        include_str!("../migrations/0015_self_conversations.sql"),
        include_str!("../migrations/0016_search_trgm.sql"),
        include_str!("../migrations/0017_announcements_pins.sql"),
        include_str!("../migrations/0018_push.sql"),
        include_str!("../migrations/0019_agents.sql"),
        include_str!("../migrations/0020_agent_settings.sql"),
        include_str!("../migrations/0021_agent_queue.sql"),
        include_str!("../migrations/0022_agent_contexts.sql"),
        include_str!("../migrations/0023_agent_config.sql"),
        include_str!("../migrations/0024_agent_steps.sql"),
        include_str!("../migrations/0025_agent_access.sql"),
        include_str!("../migrations/0026_agent_attachments.sql"),
        include_str!("../migrations/0027_agent_schedules.sql"),
        include_str!("../migrations/0028_agent_approvals.sql"),
        include_str!("../migrations/0029_agent_calls.sql"),
        include_str!("../migrations/0030_invocation_root_index.sql"),
        include_str!("../migrations/0031_agent_context_epoch.sql"),
        include_str!("../migrations/0032_host_offline_grace.sql"),
        include_str!("../migrations/0033_agent_workspaces.sql"),
        include_str!("../migrations/0034_agent_scratch_workspace.sql"),
        include_str!("../migrations/0035_drop_agents.sql"),
        include_str!("../migrations/0036_bots.sql"),
        include_str!("../migrations/0037_bot_tokens.sql"),
        include_str!("../migrations/0038_push_devices.sql"),
        include_str!("../migrations/0039_message_recall.sql"),
        include_str!("../migrations/0040_chat_record.sql"),
        include_str!("../migrations/0041_bot_delivery.sql"),
        include_str!("../migrations/0042_acp_workspace.sql"),
        include_str!("../migrations/0043_acp_hardening.sql"),
        include_str!("../migrations/0044_android_fcm.sql"),
        include_str!("../migrations/0045_acp_turn_activity.sql"),
        include_str!("../migrations/0046_restore_recovery.sql"),
        include_str!("../migrations/0047_acp_run_identity.sql"),
        include_str!("../migrations/0048_acp_snapshot_import.sql"),
        include_str!("../migrations/0049_attachment_upload_retry.sql"),
        include_str!("../migrations/0050_host_scoped_auth.sql"),
        include_str!("../migrations/0051_acp_host_grants.sql"),
        include_str!("../migrations/0052_machine_supervisors.sql"),
        include_str!("../migrations/0053_host_first_supervisor.sql"),
        include_str!("../migrations/0054_acp_host_grant_version.sql"),
        include_str!("../migrations/0055_record_preview.sql"),
        include_str!("../migrations/0057_message_ai_context.sql"),
        include_str!("../migrations/0058_friendships_user_b_index.sql"),
        include_str!("../migrations/0059_harness_sessions.sql"),
        include_str!("../migrations/0060_harness_machine_notify.sql"),
    ] {
        sqlx::raw_sql(script).execute(&pool).await.unwrap();
    }
    // 0039 起发送者撤回限 24h（库 now() 判定）：把夹具消息拨到当下使其可撤回
    sqlx::query("UPDATE messages SET created_at = now()")
        .execute(&pool)
        .await
        .unwrap();

    let references = sqlx::query_as::<_, (Uuid, Option<Uuid>)>(
        "SELECT id,attachment_id FROM messages ORDER BY seq",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(references.len(), 3);
    assert!(
        references.iter().all(|(_, att)| att.is_some()),
        "upgrade must preserve every historical attachment association"
    );
    assert_eq!(references[0], (ids[0], Some(attachment)));
    let distinct =
        sqlx::query_scalar::<_, i64>("SELECT count(DISTINCT attachment_id) FROM messages")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(distinct, 3);
    let preserved = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM attachments WHERE uploader_id=$1 AND conv_id=$2 AND file_name='shared.txt' AND mime='text/plain' AND size=7 AND storage_path='migration-shared-path' AND created_at='2026-01-01T00:00:00Z'",
    )
    .bind(user)
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(preserved, 3);
    let visible =
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM message_views WHERE att_id IS NOT NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(visible, 3);

    // 0039 撤回语义：附件行不删，标 recalled_at 并在读模型掩去；物理文件由清扫按引用计数删
    let att_ids: Vec<Uuid> = sqlx::query_scalar("SELECT attachment_id FROM messages ORDER BY seq")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(att_ids.len(), 3);
    let files_dir =
        std::env::temp_dir().join(format!("chat-migration-files-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&files_dir).unwrap();
    std::fs::write(files_dir.join("migration-shared-path"), b"shared").unwrap();

    for (index, id) in ids.iter().enumerate() {
        let recalled = domain::recall_message(&pool, *id, user, 86400)
            .await
            .unwrap();
        // 发起者是上传者 → REST 响应带撤回附件 id
        assert_eq!(recalled.recalled_attachment_id, Some(att_ids[index]));
        let remaining = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM message_views WHERE att_id IS NOT NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(remaining, 2 - index as i64);
    }
    let marked = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM attachments WHERE recalled_at IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(marked, 3, "撤回只打 recalled_at，不删附件行");

    // 前两行先过期清扫：行删、messages 引用摘掉，但物理文件被第三行引用而保留
    sqlx::query(
        "UPDATE attachments SET recalled_at = now() - interval '2 days' WHERE id = ANY($1)",
    )
    .bind(&att_ids[..2])
    .execute(&pool)
    .await
    .unwrap();
    let n = domain::sweep_recalled_attachments(
        &pool,
        files_dir.to_str().unwrap(),
        std::time::Duration::from_secs(86400),
    )
    .await
    .unwrap();
    assert_eq!(n, 2);
    assert!(
        files_dir.join("migration-shared-path").exists(),
        "仍有行引用 storage_path 时文件不得删除"
    );

    // 第三行过期：最后一个引用消失，物理文件删除
    sqlx::query("UPDATE attachments SET recalled_at = now() - interval '2 days' WHERE id = $1")
        .bind(att_ids[2])
        .execute(&pool)
        .await
        .unwrap();
    let n = domain::sweep_recalled_attachments(
        &pool,
        files_dir.to_str().unwrap(),
        std::time::Duration::from_secs(86400),
    )
    .await
    .unwrap();
    assert_eq!(n, 1);
    assert!(!files_dir.join("migration-shared-path").exists());
    let dangling = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM messages WHERE attachment_id IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(dangling, 0, "清扫后消息上的附件引用必须置空");
    std::fs::remove_dir_all(&files_dir).unwrap();
    // 0035 把 Agent 的表、列和设置全部拿掉
    let leftovers = sqlx::query_scalar::<_, i64>(
        "SELECT (SELECT count(*) FROM information_schema.tables WHERE table_name LIKE 'agent%')
              + (SELECT count(*) FROM information_schema.columns
                  WHERE column_name IN ('agent_id', 'agent_access', 'agent_steps', 'workspace_id'))
              + (SELECT count(*) FROM server_settings WHERE key LIKE 'agent%')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        leftovers, 0,
        "0035 drops every agent table, column and setting"
    );

    pool.close().await;
}

/// V2 P2-4：0015 为 0015 之前已存在的用户回填 type='self' 会话与 owner 成员；
/// 重复执行幂等（uq_self_conversation 部分唯一索引 + memberships PK 兜底）。
#[tokio::test]
async fn upgrade_backfills_self_conversations() {
    let db = testdb::TempDb::create(&format!("chat_t_mig_{}", Uuid::new_v4().simple())).await;
    let options = PgConnectOptions::from_str(&testdb::admin_db_url()).unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.database(db.name()))
        .await
        .unwrap();
    for script in [
        include_str!("../migrations/0001_init.sql"),
        include_str!("../migrations/0002_attachments.sql"),
        include_str!("../migrations/0003_mentions.sql"),
        include_str!("../migrations/0004_admin.sql"),
        include_str!("../migrations/0005_sync_invariants.sql"),
        include_str!("../migrations/0006_session_version.sql"),
        include_str!("../migrations/0007_message_lifecycle.sql"),
        include_str!("../migrations/0008_conversation_preferences.sql"),
        include_str!("../migrations/0009_polls.sql"),
        include_str!("../migrations/0010_server_settings_invites.sql"),
        include_str!("../migrations/0011_sessions.sql"),
        include_str!("../migrations/0012_v2_media.sql"),
    ] {
        sqlx::raw_sql(script).execute(&pool).await.unwrap();
    }

    // 旧 schema 上的两个既有用户
    let u1 = Uuid::new_v4();
    let u2 = Uuid::new_v4();
    for (u, name) in [(u1, "old_user_a"), (u2, "old_user_b")] {
        sqlx::query(
            "INSERT INTO users (id,username,display_name,password_hash) VALUES ($1,$2,$3,'unused')",
        )
        .bind(u)
        .bind(name)
        .bind(name)
        .execute(&pool)
        .await
        .unwrap();
    }

    // 0015 跑两遍：回填必须幂等（不重复建会话、不重复建成员）
    for _ in 0..2 {
        sqlx::raw_sql(include_str!("../migrations/0015_self_conversations.sql"))
            .execute(&pool)
            .await
            .unwrap();
    }

    let total =
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM conversations WHERE type = 'self'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(total, 2, "每个用户恰一个 self 会话");

    for u in [u1, u2] {
        let (name_null, owners): (bool, i64) = sqlx::query_as(
            "SELECT c.name IS NULL,
                    (SELECT count(*) FROM memberships mb
                      WHERE mb.conversation_id = c.id AND mb.user_id = $1 AND mb.role = 'owner')
               FROM conversations c
              WHERE c.type = 'self' AND c.owner_id = $1",
        )
        .bind(u)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(name_null, "self 会话 name 必须为 NULL");
        assert_eq!(owners, 1, "self 会话恰一个 owner 成员");
    }

    // 注册/兜底共用的领域函数在已迁移库上同样幂等
    let again = domain::ensure_self_conversation(&pool, u1).await.unwrap();
    let total = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM conversations WHERE type = 'self' AND owner_id = $1",
    )
    .bind(u1)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(total, 1);
    let member_count =
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM memberships WHERE conversation_id = $1")
            .bind(again)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(member_count, 1);

    // 0018：push_settings 建表
    sqlx::raw_sql(include_str!("../migrations/0018_push.sql"))
        .execute(&pool)
        .await
        .unwrap();

    pool.close().await;
}

/// V2 P3-1：0016 在已有数据上创建 pg_trgm 扩展与 messages.content 部分 GIN 索引。
#[tokio::test]
async fn upgrade_creates_search_trgm_index() {
    let db = testdb::TempDb::create(&format!("chat_t_mig_{}", Uuid::new_v4().simple())).await;
    let options = PgConnectOptions::from_str(&testdb::admin_db_url()).unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.database(db.name()))
        .await
        .unwrap();
    for script in [
        include_str!("../migrations/0001_init.sql"),
        include_str!("../migrations/0002_attachments.sql"),
        include_str!("../migrations/0003_mentions.sql"),
        include_str!("../migrations/0004_admin.sql"),
        include_str!("../migrations/0005_sync_invariants.sql"),
        include_str!("../migrations/0006_session_version.sql"),
        include_str!("../migrations/0007_message_lifecycle.sql"),
        include_str!("../migrations/0008_conversation_preferences.sql"),
        include_str!("../migrations/0009_polls.sql"),
        include_str!("../migrations/0010_server_settings_invites.sql"),
        include_str!("../migrations/0011_sessions.sql"),
        include_str!("../migrations/0012_v2_media.sql"),
        include_str!("../migrations/0015_self_conversations.sql"),
    ] {
        sqlx::raw_sql(script).execute(&pool).await.unwrap();
    }

    // 0016 之前已存在的数据：一条活消息 + 一条墓碑（content 已被占位文本覆写）
    let u = Uuid::new_v4();
    let conv = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id,username,display_name,password_hash) VALUES ($1,'trgm_user','Trgm','unused')")
        .bind(u).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO conversations (id,type,name,owner_id) VALUES ($1,'group','Trgm',$2)")
        .bind(conv)
        .bind(u)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO memberships (conversation_id,user_id,role) VALUES ($1,$2,'owner')")
        .bind(conv)
        .bind(u)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO messages (conversation_id,seq,sender_id,content) VALUES ($1,1,$2,'live keyword')")
        .bind(conv).bind(u).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO messages (conversation_id,seq,sender_id,content,deleted_at) VALUES ($1,2,$2,'消息已删除',now())")
        .bind(conv).bind(u).execute(&pool).await.unwrap();

    sqlx::raw_sql(include_str!("../migrations/0016_search_trgm.sql"))
        .execute(&pool)
        .await
        .unwrap();

    let ext = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM pg_extension WHERE extname = 'pg_trgm')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(ext, "pg_trgm extension must exist");
    let idx = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM pg_indexes
          WHERE tablename = 'messages' AND indexname = 'idx_messages_content_trgm')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(idx, "trgm index must exist on existing data");

    // 部分索引只覆盖未删除行：活消息可命中，墓碑行被 deleted_at 条件排除
    let hits = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM messages
          WHERE deleted_at IS NULL AND content ILIKE '%keyword%' ESCAPE '\\'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(hits, 1);

    pool.close().await;
}

/// MF1 0040：messages.record jsonb、attachments.record_message_id + 部分索引、
/// client_msg_id 上限放宽到 120、message_views 追加末尾列 record（墓碑掩 NULL）。
#[tokio::test]
async fn upgrade_0040_chat_record() {
    let db = testdb::TempDb::create(&format!("chat_t_mig_{}", Uuid::new_v4().simple())).await;
    let options = PgConnectOptions::from_str(&testdb::admin_db_url()).unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.database(db.name()))
        .await
        .unwrap();
    let mut files: Vec<_> = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    for p in files
        .iter()
        .filter(|p| p.file_name().unwrap().to_str().unwrap() <= "0040_chat_record.sql")
    {
        sqlx::raw_sql(&std::fs::read_to_string(p).unwrap())
            .execute(&pool)
            .await
            .unwrap();
    }

    // 列与索引
    let cols: Vec<(String, String)> = sqlx::query_as(
        "SELECT column_name, data_type FROM information_schema.columns
          WHERE table_name IN ('messages','attachments')
            AND column_name IN ('record','record_message_id')",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(
        cols.contains(&("record".into(), "jsonb".into())),
        "{cols:?}"
    );
    assert!(cols.contains(&("record_message_id".into(), "uuid".into())));
    let idx = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM pg_indexes
          WHERE tablename = 'attachments' AND indexname = 'idx_attachments_record_message'
            AND indexdef LIKE '%WHERE%record_message_id%')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(idx, "record_message_id 需要部分索引");

    // message_views 最后一列必须是 record（只允许追加）
    let last_col: String = sqlx::query_scalar(
        "SELECT column_name FROM information_schema.columns
          WHERE table_name = 'message_views'
          ORDER BY ordinal_position DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(last_col, "record");

    // client_msg_id 上限 120：120 通过、121 被拒
    let u = Uuid::new_v4();
    let conv = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id,username,display_name,password_hash) VALUES ($1,'mig40','Mig40','x')")
        .bind(u).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO conversations (id,type,name,owner_id,last_seq) VALUES ($1,'group','G',$2,0)",
    )
    .bind(conv)
    .bind(u)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO memberships (conversation_id,user_id,role) VALUES ($1,$2,'owner')")
        .bind(conv)
        .bind(u)
        .execute(&pool)
        .await
        .unwrap();
    let k120 = "k".repeat(120);
    sqlx::query("INSERT INTO messages (conversation_id,seq,sender_id,content,client_msg_id) VALUES ($1,1,$2,'x',$3)")
        .bind(conv).bind(u).bind(&k120).execute(&pool).await.unwrap();
    let too_long = "k".repeat(121);
    let e = sqlx::query("INSERT INTO messages (conversation_id,seq,sender_id,content,client_msg_id) VALUES ($1,2,$2,'x',$3)")
        .bind(conv).bind(u).bind(&too_long).execute(&pool).await;
    assert!(e.is_err(), "121 字符的 client_msg_id 必须被 CHECK 拒掉");

    // 墓碑掩 record：deleted_at 非空时视图里 record 为 NULL
    sqlx::query(
        "UPDATE messages SET record = '{\"v\":1}'::jsonb, deleted_at = now() WHERE seq = 1",
    )
    .execute(&pool)
    .await
    .unwrap();
    let rec: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT record FROM message_views WHERE seq = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(rec.is_none(), "墓碑消息的 record 必须掩去");

    pool.close().await;
}

/// 0035：Agent 专属会话整个删掉；Agent 在群里发的消息删掉，人发的留下。
#[tokio::test]
async fn drop_agents_removes_agent_messages_and_conversations() {
    let db = testdb::TempDb::create(&format!("chat_t_mig_{}", Uuid::new_v4().simple())).await;
    let options = PgConnectOptions::from_str(&testdb::admin_db_url()).unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.database(db.name()))
        .await
        .unwrap();
    let mut files: Vec<_> = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    let (before, after): (Vec<_>, Vec<_>) = files
        .into_iter()
        .partition(|p| p.file_name().unwrap().to_str().unwrap() < "0035");
    for p in &before {
        sqlx::raw_sql(&std::fs::read_to_string(p).unwrap())
            .execute(&pool)
            .await
            .unwrap();
    }

    let owner = Uuid::new_v4();
    let group = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id,username,display_name,password_hash) VALUES ($1,'owner','Owner','x')")
        .bind(owner).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO conversations (id,type,name,owner_id,last_seq) VALUES ($1,'group','G',$2,2)",
    )
    .bind(group)
    .bind(owner)
    .execute(&pool)
    .await
    .unwrap();
    let host: Uuid = sqlx::query_scalar(
        "INSERT INTO agent_hosts (user_id,install_id) VALUES ($1,gen_random_uuid()) RETURNING id",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    let agent: Uuid = sqlx::query_scalar(
        "INSERT INTO agents (owner_id,host_id,name,runtime) VALUES ($1,$2,'bot','{}') RETURNING id",
    )
    .bind(owner)
    .bind(host)
    .fetch_one(&pool)
    .await
    .unwrap();
    let agent_conv: Uuid = sqlx::query_scalar("INSERT INTO conversations (type,owner_id,agent_id,last_seq) VALUES ('agent',$1,$2,1) RETURNING id")
        .bind(owner).bind(agent).fetch_one(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO messages (conversation_id,seq,sender_id,content) VALUES ($1,1,$2,'hi agent')",
    )
    .bind(agent_conv)
    .bind(owner)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO messages (conversation_id,seq,sender_id,content) VALUES ($1,1,$2,'@bot hi')",
    )
    .bind(group)
    .bind(owner)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO messages (conversation_id,seq,sender_id,content,agent_id) VALUES ($1,2,$2,'reply',$3)")
        .bind(group).bind(owner).bind(agent).execute(&pool).await.unwrap();

    for p in &after {
        sqlx::raw_sql(&std::fs::read_to_string(p).unwrap())
            .execute(&pool)
            .await
            .unwrap();
    }

    let left: Vec<String> =
        sqlx::query_scalar("SELECT content FROM message_views WHERE conversation_id = $1")
            .bind(group)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(left, vec!["@bot hi".to_string()]);
    let agent_convs: i64 = sqlx::query_scalar("SELECT count(*) FROM conversations WHERE id = $1")
        .bind(agent_conv)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(agent_convs, 0);

    pool.close().await;
}

/// 0042：清空历史会话归档标记并创建 acp_* 工作区与会话表，且不触碰历史 agent* 禁区。
#[tokio::test]
async fn upgrade_0042_acp_workspace() {
    let db = testdb::TempDb::create(&format!("chat_t_mig_{}", Uuid::new_v4().simple())).await;
    let options = PgConnectOptions::from_str(&testdb::admin_db_url()).unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.database(db.name()))
        .await
        .unwrap();

    let mut files: Vec<_> = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    let (before, after): (Vec<_>, Vec<_>) = files
        .into_iter()
        .partition(|p| p.file_name().unwrap().to_str().unwrap() < "0042");
    for p in &before {
        sqlx::raw_sql(&std::fs::read_to_string(p).unwrap())
            .execute(&pool)
            .await
            .unwrap();
    }

    let u = Uuid::new_v4();
    let conv = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id,username,display_name,password_hash) VALUES ($1,'mig41','Mig41','x')")
        .bind(u).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO conversations (id,type,name,owner_id,last_seq) VALUES ($1,'self','助手',$2,0)",
    )
    .bind(conv)
    .bind(u)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO memberships (conversation_id,user_id,role) VALUES ($1,$2,'owner')")
        .bind(conv)
        .bind(u)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO conversation_preferences (conversation_id,user_id,archived_at) VALUES ($1,$2,now())")
        .bind(conv).bind(u).execute(&pool).await.unwrap();

    for p in &after {
        sqlx::raw_sql(&std::fs::read_to_string(p).unwrap())
            .execute(&pool)
            .await
            .unwrap();
    }

    let remaining_archived: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM conversation_preferences WHERE archived_at IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(remaining_archived, 0, "0042 应清空所有历史归档状态");

    let acp_tables: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM information_schema.tables
          WHERE table_schema='public' AND table_name LIKE 'acp_%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        acp_tables, 9,
        "应创建 9 张 acp_* 表（0042 的 7 张 + 0050 acp_host_tokens + 0051 acp_host_grants）"
    );

    let sup_tables: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM information_schema.tables
          WHERE table_schema='public' AND table_name LIKE 'supervisor%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        sup_tables, 6,
        "0052+0053 应保留原有 4 张并新增 supervisor_delegations 与 supervisor_approvals 共 6 张 supervisor* 表"
    );

    let host_id = Uuid::new_v4();
    let agent_id = Uuid::new_v4();
    let ws_id = Uuid::new_v4();
    let sess_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO acp_hosts (id,user_id,install_id,name,online) VALUES ($1,$2,$3,'DevBox',true)",
    )
    .bind(host_id)
    .bind(u)
    .bind(Uuid::new_v4())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO acp_agents (id,user_id,acp_host_id,name,cmd) VALUES ($1,$2,$3,'Claude Code','npx @zed-industries/claude-agent-acp')")
        .bind(agent_id).bind(u).bind(host_id).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO acp_workspaces (id,user_id,acp_host_id,cwd,name) VALUES ($1,$2,$3,'~/code/chat','chat')")
        .bind(ws_id).bind(u).bind(host_id).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO acp_sessions (id,user_id,acp_workspace_id,acp_agent_id,title) VALUES ($1,$2,$3,$4,'Init')")
        .bind(sess_id).bind(u).bind(ws_id).bind(agent_id).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO acp_turns (acp_session_id,user_id,seq,role,payload) VALUES ($1,$2,1,'user','{\"text\":\"hi\"}')")
        .bind(sess_id).bind(u).execute(&pool).await.unwrap();
    let bad_role = sqlx::query(
        "INSERT INTO acp_turns (acp_session_id,user_id,seq,role) VALUES ($1,$2,2,'invalid')",
    )
    .bind(sess_id)
    .bind(u)
    .execute(&pool)
    .await;
    assert!(bad_role.is_err(), "非法 turn role 必须被 CHECK 约束拒绝");

    let dup_idx: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_indexes WHERE schemaname='public' AND indexname='idx_acp_turns_session_seq'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        dup_idx, 0,
        "0043 应移除与 UNIQUE 重复的 idx_acp_turns_session_seq"
    );

    for idx_name in [
        "idx_acp_sessions_agent",
        "idx_acp_turns_user",
        "idx_acp_attachments_session",
    ] {
        let cnt: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_indexes WHERE schemaname='public' AND indexname=$1",
        )
        .bind(idx_name)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(cnt, 1, "0043 应创建索引 {idx_name}");
    }

    pool.close().await;
}

/// 0055：物化 messages.record_preview，精确回填历史快照，重建 message_views 投影 record_preview（墓碑掩 NULL）。
#[tokio::test]
async fn upgrade_0055_record_preview() {
    let db = testdb::TempDb::create(&format!("chat_t_mig_{}", Uuid::new_v4().simple())).await;
    let options = PgConnectOptions::from_str(&testdb::admin_db_url()).unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.database(db.name()))
        .await
        .unwrap();

    let mut files: Vec<_> = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    // 仅运行到 0055，避免后续迁移合入后干扰 0055 的未回填/视图状态断言
    files.retain(|p| p.file_name().unwrap().to_str().unwrap() <= "0055_record_preview.sql");
    let (before, after): (Vec<_>, Vec<_>) = files
        .into_iter()
        .partition(|p| p.file_name().unwrap().to_str().unwrap() < "0055");
    for p in &before {
        sqlx::raw_sql(&std::fs::read_to_string(p).unwrap())
            .execute(&pool)
            .await
            .unwrap();
    }

    let u = Uuid::new_v4();
    let conv = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id,username,display_name,password_hash) VALUES ($1,'mig55','Mig55','x')")
        .bind(u).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO conversations (id,type,name,owner_id,last_seq) VALUES ($1,'group','G55',$2,10)",
    )
    .bind(conv)
    .bind(u)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO memberships (conversation_id,user_id,role) VALUES ($1,$2,'owner')")
        .bind(conv)
        .bind(u)
        .execute(&pool)
        .await
        .unwrap();

    let long_cjk = "这是一段超过六十个字符的中文测试正文用于验证数据库回填与Rust预览截断逻辑在UTF8多字节字符上的完全一致性不会错位也不会乱码尾巴";
    let long_file = "一个超级长的附件文件名_0123456789_abcdefghijklmnopqrstuvwxyz_超过六十字符截断测试.pdf";

    // 1. 文本(>60字)、图片、语音、文件(>60字)、第5条(应被截掉)
    let snap_media_and_trunc = serde_json::json!({
        "v": 1,
        "title": "群聊的聊天记录",
        "source_kind": "group",
        "count": 5,
        "items": [
            { "sender_name": "张三", "kind": "text", "content": long_cjk, "attachment": null, "record": null },
            { "sender_name": "李四", "kind": "image", "content": "[图片]", "attachment": { "id": Uuid::new_v4(), "file_name": "a.png" }, "record": null },
            { "sender_name": "王五", "kind": "audio", "content": "[语音]", "attachment": { "id": Uuid::new_v4(), "file_name": "v.ogg" }, "record": null },
            { "sender_name": "赵六", "kind": "file", "content": "[文件]", "attachment": { "id": Uuid::new_v4(), "file_name": long_file }, "record": null },
            { "sender_name": "第五人", "kind": "text", "content": "不应出现在预览中", "attachment": null, "record": null }
        ]
    });

    // 2. 已撤回附件（attachment=null 退回 content）、嵌套 chat_record（有标题 + 损坏无 record）
    let snap_recalled_and_nested = serde_json::json!({
        "v": 1,
        "title": "A 和 B 的聊天记录",
        "source_kind": "dm",
        "count": 4,
        "items": [
            { "sender_name": "A", "kind": "image", "content": "[已撤回的附件]", "attachment": null, "record": null },
            { "sender_name": "B", "kind": "file", "content": "保留的说明文字", "attachment": null, "record": null },
            { "sender_name": "A", "kind": "chat_record", "content": "[聊天记录]", "attachment": null, "record": { "v": 1, "title": "子聊天记录标题", "count": 2, "items": [] } },
            { "sender_name": "B", "kind": "chat_record", "content": "[聊天记录]", "attachment": null, "record": null }
        ]
    });

    // 3. 空 items 与缺失 count
    let snap_empty = serde_json::json!({
        "v": 1,
        "title": "空记录",
        "items": []
    });

    // 4. 损坏快照（缺少 title → NULL）
    let snap_malformed = serde_json::json!({
        "v": 1,
        "count": 1,
        "items": []
    });

    // 5. 已撤回的 chat_record（messages.record_preview 仍回填，但 message_views 必须掩 NULL）
    let snap_deleted = serde_json::json!({
        "v": 1,
        "title": "已撤回记录",
        "count": 1,
        "items": [
            { "sender_name": "A", "kind": "text", "content": "secret", "attachment": null, "record": null }
        ]
    });

    let cases: [(i64, Option<serde_json::Value>, bool); 6] = [
        (1, Some(snap_media_and_trunc), false),
        (2, Some(snap_recalled_and_nested), false),
        (3, Some(snap_empty), false),
        (4, Some(snap_malformed), false),
        (5, Some(snap_deleted), true),
        (6, None, false),
    ];

    for (seq, rec, deleted) in &cases {
        let kind = if rec.is_some() { "chat_record" } else { "text" };
        sqlx::query(
            "INSERT INTO messages (conversation_id, seq, sender_id, content, kind, record, deleted_at)
             VALUES ($1, $2, $3, 'fallback', $4, $5, CASE WHEN $6 THEN now() ELSE NULL END)",
        )
        .bind(conv)
        .bind(seq)
        .bind(u)
        .bind(kind)
        .bind(rec)
        .bind(deleted)
        .execute(&pool)
        .await
        .unwrap();
    }

    for p in &after {
        sqlx::raw_sql(&std::fs::read_to_string(p).unwrap())
            .execute(&pool)
            .await
            .unwrap();
    }

    // 列检查：messages.record_preview 为 jsonb；message_views 保留 record 兼容列并在末尾追加 record_preview
    let col_type: String = sqlx::query_scalar(
        "SELECT data_type FROM information_schema.columns
          WHERE table_name = 'messages' AND column_name = 'record_preview'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(col_type, "jsonb");

    let last_col: String = sqlx::query_scalar(
        "SELECT column_name FROM information_schema.columns
          WHERE table_name = 'message_views'
          ORDER BY ordinal_position DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(last_col, "record_preview");

    let has_record_col: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM information_schema.columns
          WHERE table_name = 'message_views' AND column_name = 'record')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        has_record_col,
        "message_views 应保留 record 列以保证 CREATE OR REPLACE VIEW 列顺序兼容"
    );

    // 0055 是纯元数据迁移：执行后不阻塞回填（messages.record_preview 仍为 NULL），
    // 但 message_views 通过兼容分支已能实时返回与 Rust domain::record_preview 完全一致的摘要，且墓碑掩 NULL。
    for (seq, rec, deleted) in &cases {
        let stored_before: Option<sqlx::types::Json<chat_server::model::RecordPreview>> =
            sqlx::query_scalar(
                "SELECT record_preview FROM messages WHERE conversation_id = $1 AND seq = $2",
            )
            .bind(conv)
            .bind(seq)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            stored_before.is_none(),
            "seq={seq} 0055 迁移不应同步全表回填 messages.record_preview"
        );

        let expected = rec.as_ref().and_then(domain::record_preview);
        let view_before: Option<sqlx::types::Json<chat_server::model::RecordPreview>> =
            sqlx::query_scalar(
                "SELECT record_preview FROM message_views WHERE conversation_id = $1 AND seq = $2",
            )
            .bind(conv)
            .bind(seq)
            .fetch_one(&pool)
            .await
            .unwrap();
        let expected_view = if *deleted { None } else { expected };
        assert_eq!(
            view_before.map(|j| j.0),
            expected_view,
            "seq={seq} 回填前 message_views 兼容计算与 Rust domain::record_preview 不一致"
        );
    }

    // 模拟后台分批回填（batch_size=2 覆盖多批分页、损坏快照跳过与幂等收敛）
    let mut last_id = None;
    let mut batches = 0usize;
    let mut total_updated = 0usize;
    loop {
        let mut conn = pool.acquire().await.unwrap();
        let batch = domain::backfill_record_previews_batch(&mut conn, last_id, 2)
            .await
            .unwrap();
        batches += 1;
        total_updated += batch.updated;
        if batch.scanned < 2 {
            break;
        }
        last_id = batch.last_id;
    }
    assert!(batches >= 3, "5 条历史 record 按 batch_size=2 应分多批回填");
    assert_eq!(
        total_updated, 4,
        "4 条合法历史 chat_record 应被回填（损坏快照 seq=4 与普通文本 seq=6 保持 NULL）"
    );

    // 逐条验证分批回填后的落库值与视图结果 100% 一致，且墓碑在视图中被掩去
    for (seq, rec, deleted) in &cases {
        let expected = rec.as_ref().and_then(domain::record_preview);
        let stored: Option<sqlx::types::Json<chat_server::model::RecordPreview>> =
            sqlx::query_scalar(
                "SELECT record_preview FROM messages WHERE conversation_id = $1 AND seq = $2",
            )
            .bind(conv)
            .bind(seq)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            stored.map(|j| j.0),
            expected,
            "seq={seq} 分批回填与 Rust domain::record_preview 不一致"
        );

        let view_preview: Option<sqlx::types::Json<chat_server::model::RecordPreview>> =
            sqlx::query_scalar(
                "SELECT record_preview FROM message_views WHERE conversation_id = $1 AND seq = $2",
            )
            .bind(conv)
            .bind(seq)
            .fetch_one(&pool)
            .await
            .unwrap();
        let expected_view = if *deleted { None } else { expected };
        assert_eq!(
            view_preview.map(|j| j.0),
            expected_view,
            "seq={seq} 回填后 message_views.record_preview 不一致"
        );
    }

    // 幂等性：再次扫描不会重复更新，也不会在损坏快照上死循环
    {
        let mut conn = pool.acquire().await.unwrap();
        let second = domain::backfill_record_previews_batch(&mut conn, None, 10)
            .await
            .unwrap();
        assert_eq!(second.scanned, 1, "仅剩 1 条损坏快照 record_preview IS NULL");
        assert_eq!(second.updated, 0, "重复回填不应产生任何更新");
    }

    pool.close().await;
}

/// 通过真实 `sqlx::migrate!` 验证空库初始化与 v0.13.0（0001..0053）数据库升级至包含 0055 的最新迁移集，
/// 断言指定版本 `55` 成功入账、无失败记录且最终读模型正常（不硬编码 `MAX(version)`，兼容后续 #62/#51 合入）；
/// 同时验证 v0.13.0（0001..0053）迁移器启动校验会在已升级库上返回 `VersionMissing(<最早的 >53 版本>)`，
/// 明确不支持仅回滚旧二进制。
#[tokio::test]
async fn sqlx_migrator_empty_and_v013_upgrade_to_0055() {
    let options = PgConnectOptions::from_str(&testdb::admin_db_url()).unwrap();
    let latest_migrator = sqlx::migrate!("./migrations");

    // 1. 空库直接运行 sqlx::migrate!("./migrations")
    let empty_db =
        testdb::TempDb::create(&format!("chat_t_mig_empty_{}", Uuid::new_v4().simple())).await;
    let empty_pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.clone().database(empty_db.name()))
        .await
        .unwrap();
    latest_migrator
        .run(&empty_pool)
        .await
        .expect("empty DB sqlx::migrate! should succeed");
    let (has_55, failed): (bool, i64) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version = 55 AND success),
                count(*) FILTER (WHERE NOT success)
           FROM _sqlx_migrations",
    )
    .fetch_one(&empty_pool)
    .await
    .unwrap();
    assert!(has_55, "migration 0055 must be recorded as succeeded");
    assert_eq!(failed, 0);
    let has_preview_col: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM information_schema.columns
          WHERE table_name = 'message_views' AND column_name = 'record_preview')",
    )
    .fetch_one(&empty_pool)
    .await
    .unwrap();
    assert!(has_preview_col, "final message_views must expose record_preview");
    empty_pool.close().await;

    // 2. 先按 v0.13.0（<= 0053）建立 _sqlx_migrations 并写入历史 chat_record，再升级到当前迁移集（含 0055）
    let v013_dir =
        std::env::temp_dir().join(format!("chat-v013-migs-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&v013_dir).unwrap();
    for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if name <= "0053_host_first_supervisor.sql" {
            std::fs::copy(&path, v013_dir.join(name)).unwrap();
        }
    }
    let v013_migrator = sqlx::migrate::Migrator::new(v013_dir.as_path())
        .await
        .unwrap();

    let upg_db =
        testdb::TempDb::create(&format!("chat_t_mig_v013_{}", Uuid::new_v4().simple())).await;
    let upg_pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.database(upg_db.name()))
        .await
        .unwrap();
    v013_migrator
        .run(&upg_pool)
        .await
        .expect("v0.13.0 migrator should succeed");
    let pre_max: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
        .fetch_one(&upg_pool)
        .await
        .unwrap();
    assert_eq!(pre_max, 53);

    // 写入一条 v0.13.0 chat_record
    let u = Uuid::new_v4();
    let conv = Uuid::new_v4();
    let rec = serde_json::json!({
        "v": 1,
        "title": "v0.13.0 升级测试",
        "count": 1,
        "items": [
            { "sender_name": "Alice", "kind": "text", "content": "hello from v0.13.0", "attachment": null, "record": null }
        ]
    });
    sqlx::query("INSERT INTO users (id,username,display_name,password_hash) VALUES ($1,'v013u','V013','x')")
        .bind(u)
        .execute(&upg_pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO conversations (id,type,name,owner_id,last_seq) VALUES ($1,'group','V013G',$2,1)")
        .bind(conv)
        .bind(u)
        .execute(&upg_pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO memberships (conversation_id,user_id,role) VALUES ($1,$2,'owner')")
        .bind(conv)
        .bind(u)
        .execute(&upg_pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO messages (conversation_id,seq,sender_id,content,kind,record) VALUES ($1,1,$2,'[聊天记录]','chat_record',$3)")
        .bind(conv)
        .bind(u)
        .bind(&rec)
        .execute(&upg_pool)
        .await
        .unwrap();

    // 使用当前迁移集升级（含 0055）
    latest_migrator
        .run(&upg_pool)
        .await
        .expect("v0.13.0 -> latest sqlx::migrate! should succeed");
    let (upg_has_55, upg_failed): (bool, i64) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version = 55 AND success),
                count(*) FILTER (WHERE NOT success)
           FROM _sqlx_migrations",
    )
    .fetch_one(&upg_pool)
    .await
    .unwrap();
    assert!(upg_has_55, "migration 0055 must be recorded as succeeded");
    assert_eq!(upg_failed, 0);

    // 验证最终读模型：message_views.record_preview、保留的 record 列以及 domain::messages_after 显式投影
    let view_preview: Option<sqlx::types::Json<chat_server::model::RecordPreview>> =
        sqlx::query_scalar(
            "SELECT record_preview FROM message_views WHERE conversation_id = $1 AND seq = 1",
        )
        .bind(conv)
        .fetch_one(&upg_pool)
        .await
        .unwrap();
    assert_eq!(view_preview.map(|j| j.0), domain::record_preview(&rec));

    let legacy_rec: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT record FROM message_views WHERE conversation_id = $1 AND seq = 1",
    )
    .bind(conv)
    .fetch_one(&upg_pool)
    .await
    .unwrap();
    assert_eq!(legacy_rec, Some(rec.clone()));

    let new_views = domain::messages_after(&upg_pool, conv, u, 0, 10)
        .await
        .unwrap();
    assert_eq!(new_views.len(), 1);
    assert_eq!(new_views[0].record_preview, domain::record_preview(&rec));

    // 分批回填收敛
    {
        let mut conn = upg_pool.acquire().await.unwrap();
        let batch = domain::backfill_record_previews_batch(&mut conn, None, 10)
            .await
            .unwrap();
        assert_eq!(batch.updated, 1);
    }

    // 3. 验证旧版 v0.13.0（0001..0053）启动迁移校验会拒绝已升级库：
    //    SQLx 按版本号升序校验，遇到第一个 > 0053 的已应用版本即返回 VersionMissing(earliest_unsupported)
    //    （单测本 PR 时为 55，与 #59 的 0054 合并后为 54）。
    //    明确不能仅回滚旧二进制，必须先恢复升级前数据库备份或手工回退迁移。
    let earliest_unsupported = latest_migrator
        .iter()
        .map(|m| m.version)
        .filter(|&v| v > pre_max)
        .min()
        .expect("latest migrator must include at least one migration newer than v0.13.0 (0053)");
    assert!(
        earliest_unsupported <= 55,
        "earliest unsupported version > {pre_max} must be <= 55, got {earliest_unsupported}"
    );
    let rollback_err = v013_migrator
        .run(&upg_pool)
        .await
        .expect_err("v0.13.0 migrator must reject DB upgraded past 0053 with VersionMissing");
    assert!(
        matches!(
            rollback_err,
            sqlx::migrate::MigrateError::VersionMissing(v) if v == earliest_unsupported
        ),
        "expected MigrateError::VersionMissing({earliest_unsupported}), got: {rollback_err:?}"
    );

    upg_pool.close().await;
    let _ = std::fs::remove_dir_all(&v013_dir);
}

/// 使用真实三份迁移脚本按真实 SQLx 顺序联合验收：
/// 0055（本 PR #60 `0055_record_preview.sql`）
/// -> 0057（#51 `0057_message_ai_context.sql`）
/// -> 0058（#62 `0058_friendships_user_b_index.sql`）。
/// 验证空库初始化与 v0.13.0（0001..0053）升级均无号段/视图列冲突，`idx_friendships_user_b` 存在，
/// 最终 `message_views` 末尾三列依次为 `record, record_preview, ai_context`，三列均满足撤回掩码，
/// 且 `domain::messages_after`、后台分批回填与 `REPEATABLE READ` 会话快照读路径均正常工作。
#[tokio::test]
async fn sqlx_migrator_combined_0055_0057_0058() {
    let options = PgConnectOptions::from_str(&testdb::admin_db_url()).unwrap();

    // #62（7a5e600）实际 0058_friendships_user_b_index.sql
    let mig_0058_friendships_idx = "\
-- Index on friendships(user_b, user_a) so lookups filtering by user_b = $1
-- can use index / index-only scans instead of sequential scans.
CREATE INDEX IF NOT EXISTS idx_friendships_user_b ON friendships(user_b, user_a);
";

    // #51（552d32d）实际 0057_message_ai_context.sql
    let mig_0057_ai_context = r#"
ALTER TABLE messages ADD COLUMN IF NOT EXISTS ai_context jsonb;

DO $mig0057$
DECLARE
    has_record_preview boolean;
    record_preview_col text := '';
BEGIN
    SELECT EXISTS (
        SELECT 1
        FROM information_schema.columns
        WHERE table_schema = current_schema()
          AND table_name = 'message_views'
          AND column_name = 'record_preview'
    ) INTO has_record_preview;

    IF has_record_preview THEN
        record_preview_col := $rp_col$,
    CASE
        WHEN m.deleted_at IS NOT NULL THEN NULL
        WHEN m.record_preview IS NOT NULL THEN m.record_preview
        WHEN m.record IS NOT NULL THEN
            CASE
                WHEN jsonb_typeof(m.record) = 'object' AND jsonb_typeof(m.record->'title') = 'string' THEN
                    jsonb_build_object(
                        'title', m.record->>'title',
                        'count', CASE
                            WHEN jsonb_typeof(m.record->'count') = 'number'
                                 AND (m.record->>'count') ~ '^-?[0-9]{1,18}$'
                            THEN (m.record->>'count')::bigint
                            ELSE 0::bigint
                        END,
                        'items', CASE
                            WHEN jsonb_typeof(m.record->'items') = 'array' THEN
                                COALESCE(
                                    (
                                        SELECT jsonb_agg(
                                            jsonb_build_object(
                                                'sender_name', CASE
                                                    WHEN jsonb_typeof(elem.it->'sender_name') = 'string'
                                                    THEN elem.it->>'sender_name'
                                                    ELSE ''
                                                END,
                                                'kind', CASE
                                                    WHEN jsonb_typeof(elem.it->'kind') = 'string'
                                                    THEN elem.it->>'kind'
                                                    ELSE ''
                                                END,
                                                'text', left(
                                                    CASE
                                                        WHEN (CASE WHEN jsonb_typeof(elem.it->'kind') = 'string' THEN elem.it->>'kind' ELSE '' END) = 'chat_record' THEN
                                                            '[聊天记录] ' || CASE
                                                                WHEN jsonb_typeof(elem.it->'record') = 'object'
                                                                     AND jsonb_typeof(elem.it->'record'->'title') = 'string'
                                                                THEN elem.it->'record'->>'title'
                                                                ELSE ''
                                                            END
                                                        WHEN (CASE WHEN jsonb_typeof(elem.it->'kind') = 'string' THEN elem.it->>'kind' ELSE '' END) = 'image'
                                                             AND elem.it->'attachment' IS NOT NULL
                                                             AND jsonb_typeof(elem.it->'attachment') <> 'null' THEN
                                                            '[图片]'
                                                        WHEN (CASE WHEN jsonb_typeof(elem.it->'kind') = 'string' THEN elem.it->>'kind' ELSE '' END) = 'audio'
                                                             AND elem.it->'attachment' IS NOT NULL
                                                             AND jsonb_typeof(elem.it->'attachment') <> 'null' THEN
                                                            '[语音]'
                                                        WHEN (CASE WHEN jsonb_typeof(elem.it->'kind') = 'string' THEN elem.it->>'kind' ELSE '' END) = 'file'
                                                             AND elem.it->'attachment' IS NOT NULL
                                                             AND jsonb_typeof(elem.it->'attachment') <> 'null' THEN
                                                            '[文件] ' || CASE
                                                                WHEN jsonb_typeof(elem.it->'attachment') = 'object'
                                                                     AND jsonb_typeof(elem.it->'attachment'->'file_name') = 'string'
                                                                THEN elem.it->'attachment'->>'file_name'
                                                                ELSE ''
                                                            END
                                                        ELSE
                                                            CASE
                                                                WHEN jsonb_typeof(elem.it->'content') = 'string'
                                                                THEN elem.it->>'content'
                                                                ELSE ''
                                                            END
                                                    END,
                                                    60
                                                )
                                            )
                                            ORDER BY elem.ord
                                        )
                                        FROM (
                                            SELECT it, ord
                                            FROM jsonb_array_elements(m.record->'items') WITH ORDINALITY AS t(it, ord)
                                            ORDER BY ord
                                            LIMIT 4
                                        ) elem
                                    ),
                                    '[]'::jsonb
                                )
                            ELSE '[]'::jsonb
                        END
                    )
                ELSE NULL
            END
        ELSE NULL
    END AS record_preview$rp_col$;
    END IF;

    EXECUTE
$view_prefix$
CREATE OR REPLACE VIEW message_views AS
SELECT
    m.id,
    m.conversation_id,
    m.seq,
    m.sender_id,
    u.username::text AS sender_username,
    u.display_name AS sender_name,
    CASE WHEN m.deleted_at IS NULL THEN m.content ELSE '消息已撤回' END AS content,
    m.kind,
    CASE WHEN m.deleted_at IS NULL THEN a.id END AS att_id,
    CASE WHEN m.deleted_at IS NULL THEN a.file_name END AS att_name,
    CASE WHEN m.deleted_at IS NULL THEN a.mime END AS att_mime,
    CASE WHEN m.deleted_at IS NULL THEN a.size END AS att_size,
    CASE WHEN m.deleted_at IS NULL THEN mmx.mentions END AS mentions,
    m.created_at,
    m.reply_to_id,
    CASE WHEN m.reply_to_id IS NULL THEN NULL ELSE jsonb_build_object(
        'message_id', rm.id,
        'seq', rm.seq,
        'sender_name', ru.display_name,
        'excerpt', CASE WHEN rm.deleted_at IS NULL THEN left(rm.content, 120) ELSE '' END,
        'kind', rm.kind,
        'deleted', rm.deleted_at IS NOT NULL,
        'recalled_by_name', rdu.display_name
    ) END AS reply_to,
    m.edited_at,
    m.edit_version,
    m.deleted_at,
    COALESCE(rx.reactions, '[]'::jsonb) AS reactions,
    CASE WHEN m.deleted_at IS NULL THEN pz.poll END AS poll,
    CASE WHEN m.deleted_at IS NULL THEN a.width END AS att_width,
    CASE WHEN m.deleted_at IS NULL THEN a.height END AS att_height,
    CASE WHEN m.deleted_at IS NULL THEN a.thumb_path IS NOT NULL END AS att_has_thumb,
    CASE WHEN m.deleted_at IS NULL THEN a.duration_ms END AS att_duration_ms,
    u.avatar_version AS sender_avatar_version,
    u.avatar_path IS NOT NULL AS sender_has_avatar,
    m.forwarded_from,
    m.deleted_by AS recalled_by,
    du.display_name AS recalled_by_name,
    CASE WHEN m.deleted_at IS NOT NULL THEN NULL ELSE m.record END AS record$view_prefix$
    || record_preview_col
    || $view_suffix$,
    CASE WHEN m.deleted_at IS NOT NULL THEN NULL ELSE m.ai_context END AS ai_context
FROM messages m
JOIN users u ON u.id = m.sender_id
LEFT JOIN attachments a ON a.id = m.attachment_id AND m.deleted_at IS NULL
LEFT JOIN users du ON du.id = m.deleted_by
LEFT JOIN messages rm ON rm.id = m.reply_to_id
LEFT JOIN users ru ON ru.id = rm.sender_id
LEFT JOIN users rdu ON rdu.id = rm.deleted_by
LEFT JOIN LATERAL (
    SELECT array_agg(user_id) AS mentions
    FROM message_mentions
    WHERE message_id = m.id
) mmx ON true
LEFT JOIN LATERAL (
    SELECT jsonb_agg(jsonb_build_object('emoji', t.emoji, 'users', t.users)) AS reactions
    FROM (
        SELECT emoji, array_agg(user_id) AS users
        FROM message_reactions
        WHERE message_id = m.id
        GROUP BY emoji
    ) t
) rx ON true
LEFT JOIN LATERAL (
    SELECT jsonb_build_object(
        'question',       p.question,
        'allow_multiple', p.allow_multiple,
        'anonymous',      p.anonymous,
        'closed_at',      p.closed_at,
        'expires_at',     p.expires_at,
        'expired',        (p.expires_at IS NOT NULL AND p.expires_at <= now()),
        'version',        p.version,
        'total_voters',   COALESCE(tv.n, 0),
        'options',        COALESCE(opts.items, '[]'::jsonb)
    ) AS poll
    FROM polls p
    LEFT JOIN LATERAL (
        SELECT count(DISTINCT v.user_id) AS n
        FROM poll_votes v
        WHERE v.poll_id = p.message_id
    ) tv ON true
    LEFT JOIN LATERAL (
        SELECT jsonb_agg(
            jsonb_build_object(
                'id',     o.id,
                'index',  o.option_index,
                'label',  o.label,
                'count',  COALESCE(oc.cnt, 0),
                'voters', COALESCE(oc.voters, '[]'::jsonb)
            ) ORDER BY o.option_index
        ) AS items
        FROM poll_options o
        LEFT JOIN LATERAL (
            SELECT count(*) AS cnt, jsonb_agg(v.user_id) AS voters
            FROM poll_votes v
            WHERE v.poll_id = o.poll_id AND v.option_id = o.id
        ) oc ON true
        WHERE o.poll_id = p.message_id
    ) opts ON true
    WHERE p.message_id = m.id
) pz ON true
$view_suffix$;
END
$mig0057$;
"#;

    let combined_dir =
        std::env::temp_dir().join(format!("chat-combined-55-57-58-{}", Uuid::new_v4().simple()));
    let v013_dir =
        std::env::temp_dir().join(format!("chat-v013-55-57-58-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&combined_dir).unwrap();
    std::fs::create_dir_all(&v013_dir).unwrap();
    for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if name <= "0055_record_preview.sql" {
            std::fs::copy(&path, combined_dir.join(name)).unwrap();
        }
        if name <= "0053_host_first_supervisor.sql" {
            std::fs::copy(&path, v013_dir.join(name)).unwrap();
        }
    }
    std::fs::write(
        combined_dir.join("0057_message_ai_context.sql"),
        mig_0057_ai_context,
    )
    .unwrap();
    std::fs::write(
        combined_dir.join("0058_friendships_user_b_index.sql"),
        mig_0058_friendships_idx,
    )
    .unwrap();

    let combined_migrator = sqlx::migrate::Migrator::new(combined_dir.as_path())
        .await
        .unwrap();
    let v013_migrator = sqlx::migrate::Migrator::new(v013_dir.as_path())
        .await
        .unwrap();

    // 1. 合并后空库初始化：0001..0053 + 0055(#60) + 0057(#51) + 0058(#62)
    let empty_db =
        testdb::TempDb::create(&format!("chat_t_comb_empty_{}", Uuid::new_v4().simple())).await;
    let empty_pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.clone().database(empty_db.name()))
        .await
        .unwrap();
    combined_migrator
        .run(&empty_pool)
        .await
        .expect("combined 0055+0057+0058 empty DB migration should succeed");

    let (ok_count, comb_failed): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE version IN (55, 57, 58) AND success),
                count(*) FILTER (WHERE NOT success)
           FROM _sqlx_migrations",
    )
    .fetch_one(&empty_pool)
    .await
    .unwrap();
    assert_eq!(ok_count, 3, "versions 55, 57, 58 must all succeed");
    assert_eq!(comb_failed, 0);

    let has_friendships_idx: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pg_indexes
          WHERE schemaname = 'public' AND tablename = 'friendships' AND indexname = 'idx_friendships_user_b')",
    )
    .fetch_one(&empty_pool)
    .await
    .unwrap();
    assert!(has_friendships_idx, "0058(#62) 应创建 idx_friendships_user_b");

    let tail_cols: Vec<String> = sqlx::query_scalar(
        "SELECT column_name FROM information_schema.columns
          WHERE table_name = 'message_views'
          ORDER BY ordinal_position DESC LIMIT 3",
    )
    .fetch_all(&empty_pool)
    .await
    .unwrap();
    assert_eq!(
        tail_cols,
        vec![
            "ai_context".to_string(),
            "record_preview".to_string(),
            "record".to_string(),
        ],
        "按 0055(#60)->0057(#51)->0058(#62) 合并后 message_views 末尾三列应依次为 record, record_preview, ai_context"
    );
    empty_pool.close().await;

    // 2. 合并后 v0.13.0（0001..0053）升级到 0055 + 0057 + 0058，验证三列、撤回掩码、后台回填与会话快照读路径
    let upg_db =
        testdb::TempDb::create(&format!("chat_t_comb_upg_{}", Uuid::new_v4().simple())).await;
    let upg_pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.database(upg_db.name()))
        .await
        .unwrap();
    v013_migrator.run(&upg_pool).await.unwrap();

    let u = Uuid::new_v4();
    let conv = Uuid::new_v4();
    let rec = serde_json::json!({
        "v": 1,
        "title": "合并升级记录",
        "count": 1,
        "items": [
            { "sender_name": "Alice", "kind": "text", "content": "combined test", "attachment": null, "record": null }
        ]
    });
    let ai_ctx = serde_json::json!({ "model_override": "gpt-5", "thinking_level": "high" });
    sqlx::query("INSERT INTO users (id,username,display_name,password_hash) VALUES ($1,'comb_u','Comb','x')")
        .bind(u).execute(&upg_pool).await.unwrap();
    sqlx::query("INSERT INTO conversations (id,type,name,owner_id,last_seq) VALUES ($1,'group','CombG',$2,2)")
        .bind(conv).bind(u).execute(&upg_pool).await.unwrap();
    sqlx::query("INSERT INTO memberships (conversation_id,user_id,role) VALUES ($1,$2,'owner')")
        .bind(conv).bind(u).execute(&upg_pool).await.unwrap();
    sqlx::query("INSERT INTO messages (conversation_id,seq,sender_id,content,kind,record) VALUES ($1,1,$2,'[聊天记录]','chat_record',$3)")
        .bind(conv).bind(u).bind(&rec).execute(&upg_pool).await.unwrap();
    sqlx::query("INSERT INTO messages (conversation_id,seq,sender_id,content,kind,record,deleted_at) VALUES ($1,2,$2,'消息已撤回','chat_record',$3,now())")
        .bind(conv).bind(u).bind(&rec).execute(&upg_pool).await.unwrap();

    combined_migrator
        .run(&upg_pool)
        .await
        .expect("v0.13.0 -> 0055+0057+0058 upgrade should succeed");

    let (upg_ok_count, upg_comb_failed): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE version IN (55, 57, 58) AND success),
                count(*) FILTER (WHERE NOT success)
           FROM _sqlx_migrations",
    )
    .fetch_one(&upg_pool)
    .await
    .unwrap();
    assert_eq!(upg_ok_count, 3, "v0.13.0 upgrade must record 55, 57, 58");
    assert_eq!(upg_comb_failed, 0);

    // 写入 ai_context，验证活跃消息保留三列、撤回消息全部掩 NULL
    sqlx::query("UPDATE messages SET ai_context = $1 WHERE conversation_id = $2")
        .bind(&ai_ctx)
        .bind(conv)
        .execute(&upg_pool)
        .await
        .unwrap();

    let (r1, rp1, ai1): (
        Option<serde_json::Value>,
        Option<sqlx::types::Json<chat_server::model::RecordPreview>>,
        Option<serde_json::Value>,
    ) = sqlx::query_as(
        "SELECT record, record_preview, ai_context FROM message_views WHERE conversation_id = $1 AND seq = 1",
    )
    .bind(conv)
    .fetch_one(&upg_pool)
    .await
    .unwrap();
    assert_eq!(r1, Some(rec.clone()));
    assert_eq!(rp1.map(|j| j.0), domain::record_preview(&rec));
    assert_eq!(ai1, Some(ai_ctx.clone()));

    let (r2, rp2, ai2): (
        Option<serde_json::Value>,
        Option<sqlx::types::Json<chat_server::model::RecordPreview>>,
        Option<serde_json::Value>,
    ) = sqlx::query_as(
        "SELECT record, record_preview, ai_context FROM message_views WHERE conversation_id = $1 AND seq = 2",
    )
    .bind(conv)
    .fetch_one(&upg_pool)
    .await
    .unwrap();
    assert!(r2.is_none(), "撤回消息的 record 必须掩 NULL");
    assert!(rp2.is_none(), "撤回消息的 record_preview 必须掩 NULL");
    assert!(ai2.is_none(), "撤回消息的 ai_context 必须掩 NULL");

    // 后台分批回填收敛后，新版显式列投影与 REPEATABLE READ 会话快照查询均保住 record_preview 与 ai_context
    {
        let mut conn = upg_pool.acquire().await.unwrap();
        let batch = domain::backfill_record_previews_batch(&mut conn, None, 10)
            .await
            .unwrap();
        assert_eq!(batch.updated, 2);
    }

    let views = domain::messages_after(&upg_pool, conv, u, 0, 10)
        .await
        .unwrap();
    assert_eq!(views.len(), 2);
    assert_eq!(views[0].record_preview, domain::record_preview(&rec));
    assert!(views[1].record_preview.is_none());

    // 在单一 REPEATABLE READ READ ONLY 事务中验证会话快照与 message_views（保住 record_preview 与 ai_context）
    let mut tx = upg_pool.begin().await.unwrap();
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await
        .unwrap();
    let (snap_last_seq, snap_msg_id): (i64, Uuid) = sqlx::query_as(
        "SELECT c.last_seq, m.id
         FROM conversations c
         JOIN messages m ON m.conversation_id = c.id AND m.seq = 1
         WHERE c.id = $1",
    )
    .bind(conv)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(snap_last_seq, 2);
    let (snap_rp, snap_ai): (
        Option<sqlx::types::Json<chat_server::model::RecordPreview>>,
        Option<serde_json::Value>,
    ) = sqlx::query_as(
        "SELECT record_preview, ai_context FROM message_views WHERE id = ANY($1)",
    )
    .bind(&[snap_msg_id][..])
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(snap_rp.map(|j| j.0), domain::record_preview(&rec));
    assert_eq!(snap_ai, Some(ai_ctx.clone()));
    tx.commit().await.unwrap();

    upg_pool.close().await;
    let _ = std::fs::remove_dir_all(&combined_dir);
    let _ = std::fs::remove_dir_all(&v013_dir);
}

/// 0058：friendships(user_b, user_a) 复合索引，避免 user_b = $1 退化为全表扫描。
/// 同时使用真实 `sqlx::migrate!` / `sqlx::migrate::Migrator` 验证空库初始化与 v0.13.0（0001..0053）旧库升级。
#[tokio::test]
async fn upgrade_0058_friendships_user_b_index() {
    // 1. 空库初始化
    let empty_db =
        testdb::TempDb::create(&format!("chat_t_mig_{}", Uuid::new_v4().simple())).await;
    let options = PgConnectOptions::from_str(&testdb::admin_db_url()).unwrap();
    let empty_pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.clone().database(empty_db.name()))
        .await
        .unwrap();
    sqlx::migrate!("./migrations").run(&empty_pool).await.unwrap();

    let applied_58: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version = 58 AND success = true)",
    )
    .fetch_one(&empty_pool)
    .await
    .unwrap();
    assert!(applied_58, "空库迁移后 _sqlx_migrations 必须记录 0058");

    let indexdef: Option<String> = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes
          WHERE schemaname = 'public'
            AND tablename = 'friendships'
            AND indexname = 'idx_friendships_user_b'",
    )
    .fetch_optional(&empty_pool)
    .await
    .unwrap();
    let def = indexdef.expect("0058 必须创建 idx_friendships_user_b");
    assert!(
        def.contains("(user_b, user_a)"),
        "索引列顺序必须为 (user_b, user_a)，实际: {def}"
    );
    empty_pool.close().await;

    // 2. v0.13.0（0001..0053）旧库带既有好友数据升级至 0058
    let mig_src = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"));
    let tmp_v013 =
        std::env::temp_dir().join(format!("chat-mig-v013-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&tmp_v013).unwrap();
    for entry in std::fs::read_dir(mig_src).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if name.ends_with(".sql") && name <= "0053_host_first_supervisor.sql" {
            std::fs::copy(&path, tmp_v013.join(name)).unwrap();
        }
    }

    let upgrade_db =
        testdb::TempDb::create(&format!("chat_t_mig_{}", Uuid::new_v4().simple())).await;
    let upgrade_pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.database(upgrade_db.name()))
        .await
        .unwrap();
    sqlx::migrate::Migrator::new(tmp_v013.as_path())
        .await
        .unwrap()
        .run(&upgrade_pool)
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&tmp_v013);

    let (u1, u2) = {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        if a < b { (a, b) } else { (b, a) }
    };
    sqlx::query("INSERT INTO users (id,username,display_name,password_hash) VALUES ($1,'f_a','A','x'),($2,'f_b','B','x')")
        .bind(u1)
        .bind(u2)
        .execute(&upgrade_pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO friendships (user_a, user_b) VALUES ($1, $2)")
        .bind(u1)
        .bind(u2)
        .execute(&upgrade_pool)
        .await
        .unwrap();

    sqlx::migrate!("./migrations").run(&upgrade_pool).await.unwrap();

    let applied_58_upgrade: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version = 58 AND success = true)",
    )
    .fetch_one(&upgrade_pool)
    .await
    .unwrap();
    assert!(
        applied_58_upgrade,
        "v0.13.0 升级后 _sqlx_migrations 必须记录 0058"
    );

    let indexdef_upgrade: Option<String> = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes
          WHERE schemaname = 'public'
            AND tablename = 'friendships'
            AND indexname = 'idx_friendships_user_b'",
    )
    .fetch_optional(&upgrade_pool)
    .await
    .unwrap();
    let def_upgrade = indexdef_upgrade.expect("v0.13.0 升级后必须创建 idx_friendships_user_b");
    assert!(
        def_upgrade.contains("(user_b, user_a)"),
        "索引列顺序必须为 (user_b, user_a)，实际: {def_upgrade}"
    );
    let friend_cnt: i64 = sqlx::query_scalar("SELECT count(*) FROM friendships WHERE user_b = $1")
        .bind(u2)
        .fetch_one(&upgrade_pool)
        .await
        .unwrap();
    assert_eq!(friend_cnt, 1, "升级后既有好友关系必须保持不变");

    upgrade_pool.close().await;
}

/// 真实脚本联合验证：验证 #60（0056_record_preview.sql）+ #51（0057_message_ai_context.sql）+
/// #62（0058_friendships_user_b_index.sql）合并后，使用真实 `sqlx::migrate::Migrator` 在
/// 「空库」与「v0.13.0（0001..0053）既有库」上均能无冲突升级，保留 `idx_friendships_user_b`
/// 与 `message_views` 末尾列 `(record, record_preview, ai_context)` 及撤回掩码。
#[tokio::test]
async fn sqlx_migrator_empty_and_v013_upgrade_combined_0056_0057_0058() {
    // 来自 PR #60 (56561e5) 的真实 0056_record_preview.sql（仅在合并前仓库尚未包含 *_record_preview.sql 时注入）
    const PR60_RECORD_PREVIEW_SQL: &str = r#"
ALTER TABLE messages ADD COLUMN IF NOT EXISTS record_preview jsonb;

DO $mig0056$
DECLARE
    has_ai_context boolean;
    ai_context_col text := '';
BEGIN
    SELECT EXISTS (
        SELECT 1
        FROM information_schema.columns
        WHERE table_schema = current_schema()
          AND table_name = 'messages'
          AND column_name = 'ai_context'
    ) INTO has_ai_context;

    IF has_ai_context THEN
        ai_context_col := E',\n    CASE WHEN m.deleted_at IS NOT NULL THEN NULL ELSE m.ai_context END AS ai_context';
    END IF;

    EXECUTE
$view_prefix$
CREATE OR REPLACE VIEW message_views AS
SELECT
    m.id,
    m.conversation_id,
    m.seq,
    m.sender_id,
    u.username::text AS sender_username,
    u.display_name AS sender_name,
    CASE WHEN m.deleted_at IS NULL THEN m.content ELSE '消息已撤回' END AS content,
    m.kind,
    CASE WHEN m.deleted_at IS NULL THEN a.id END AS att_id,
    CASE WHEN m.deleted_at IS NULL THEN a.file_name END AS att_name,
    CASE WHEN m.deleted_at IS NULL THEN a.mime END AS att_mime,
    CASE WHEN m.deleted_at IS NULL THEN a.size END AS att_size,
    CASE WHEN m.deleted_at IS NULL THEN mmx.mentions END AS mentions,
    m.created_at,
    m.reply_to_id,
    CASE WHEN m.reply_to_id IS NULL THEN NULL ELSE jsonb_build_object(
        'message_id', rm.id,
        'seq', rm.seq,
        'sender_name', ru.display_name,
        'excerpt', CASE WHEN rm.deleted_at IS NULL THEN left(rm.content, 120) ELSE '' END,
        'kind', rm.kind,
        'deleted', rm.deleted_at IS NOT NULL,
        'recalled_by_name', rdu.display_name
    ) END AS reply_to,
    m.edited_at,
    m.edit_version,
    m.deleted_at,
    COALESCE(rx.reactions, '[]'::jsonb) AS reactions,
    CASE WHEN m.deleted_at IS NULL THEN pz.poll END AS poll,
    CASE WHEN m.deleted_at IS NULL THEN a.width END AS att_width,
    CASE WHEN m.deleted_at IS NULL THEN a.height END AS att_height,
    CASE WHEN m.deleted_at IS NULL THEN a.thumb_path IS NOT NULL END AS att_has_thumb,
    CASE WHEN m.deleted_at IS NULL THEN a.duration_ms END AS att_duration_ms,
    u.avatar_version AS sender_avatar_version,
    u.avatar_path IS NOT NULL AS sender_has_avatar,
    m.forwarded_from,
    m.deleted_by AS recalled_by,
    du.display_name AS recalled_by_name,
    CASE WHEN m.deleted_at IS NOT NULL THEN NULL ELSE m.record END AS record$view_prefix$
    || ai_context_col
    || $view_suffix$,
    CASE
        WHEN m.deleted_at IS NOT NULL THEN NULL
        WHEN m.record_preview IS NOT NULL THEN m.record_preview
        WHEN m.record IS NOT NULL THEN
            CASE
                WHEN jsonb_typeof(m.record) = 'object' AND jsonb_typeof(m.record->'title') = 'string' THEN
                    jsonb_build_object(
                        'title', m.record->>'title',
                        'count', CASE
                            WHEN jsonb_typeof(m.record->'count') = 'number'
                                 AND (m.record->>'count') ~ '^-?[0-9]{1,18}$'
                            THEN (m.record->>'count')::bigint
                            ELSE 0::bigint
                        END,
                        'items', CASE
                            WHEN jsonb_typeof(m.record->'items') = 'array' THEN
                                COALESCE(
                                    (
                                        SELECT jsonb_agg(
                                            jsonb_build_object(
                                                'sender_name', CASE
                                                    WHEN jsonb_typeof(elem.it->'sender_name') = 'string'
                                                    THEN elem.it->>'sender_name'
                                                    ELSE ''
                                                END,
                                                'kind', CASE
                                                    WHEN jsonb_typeof(elem.it->'kind') = 'string'
                                                    THEN elem.it->>'kind'
                                                    ELSE ''
                                                END,
                                                'text', left(
                                                    CASE
                                                        WHEN (CASE WHEN jsonb_typeof(elem.it->'kind') = 'string' THEN elem.it->>'kind' ELSE '' END) = 'chat_record' THEN
                                                            '[聊天记录] ' || CASE
                                                                WHEN jsonb_typeof(elem.it->'record') = 'object'
                                                                     AND jsonb_typeof(elem.it->'record'->'title') = 'string'
                                                                THEN elem.it->'record'->>'title'
                                                                ELSE ''
                                                            END
                                                        WHEN (CASE WHEN jsonb_typeof(elem.it->'kind') = 'string' THEN elem.it->>'kind' ELSE '' END) = 'image'
                                                             AND elem.it->'attachment' IS NOT NULL
                                                             AND jsonb_typeof(elem.it->'attachment') <> 'null' THEN
                                                            '[图片]'
                                                        WHEN (CASE WHEN jsonb_typeof(elem.it->'kind') = 'string' THEN elem.it->>'kind' ELSE '' END) = 'audio'
                                                             AND elem.it->'attachment' IS NOT NULL
                                                             AND jsonb_typeof(elem.it->'attachment') <> 'null' THEN
                                                            '[语音]'
                                                        WHEN (CASE WHEN jsonb_typeof(elem.it->'kind') = 'string' THEN elem.it->>'kind' ELSE '' END) = 'file'
                                                             AND elem.it->'attachment' IS NOT NULL
                                                             AND jsonb_typeof(elem.it->'attachment') <> 'null' THEN
                                                            '[文件] ' || CASE
                                                                WHEN jsonb_typeof(elem.it->'attachment') = 'object'
                                                                     AND jsonb_typeof(elem.it->'attachment'->'file_name') = 'string'
                                                                THEN elem.it->'attachment'->>'file_name'
                                                                ELSE ''
                                                            END
                                                        ELSE
                                                            CASE
                                                                WHEN jsonb_typeof(elem.it->'content') = 'string'
                                                                THEN elem.it->>'content'
                                                                ELSE ''
                                                            END
                                                    END,
                                                    60
                                                )
                                            )
                                            ORDER BY elem.ord
                                        )
                                        FROM (
                                            SELECT it, ord
                                            FROM jsonb_array_elements(m.record->'items') WITH ORDINALITY AS t(it, ord)
                                            ORDER BY ord
                                            LIMIT 4
                                        ) elem
                                    ),
                                    '[]'::jsonb
                                )
                            ELSE '[]'::jsonb
                        END
                    )
                ELSE NULL
            END
        ELSE NULL
    END AS record_preview
FROM messages m
JOIN users u ON u.id = m.sender_id
LEFT JOIN attachments a ON a.id = m.attachment_id AND m.deleted_at IS NULL
LEFT JOIN users du ON du.id = m.deleted_by
LEFT JOIN messages rm ON rm.id = m.reply_to_id
LEFT JOIN users ru ON ru.id = rm.sender_id
LEFT JOIN users rdu ON rdu.id = rm.deleted_by
LEFT JOIN LATERAL (
    SELECT array_agg(user_id) AS mentions
    FROM message_mentions
    WHERE message_id = m.id
) mmx ON true
LEFT JOIN LATERAL (
    SELECT jsonb_agg(jsonb_build_object('emoji', t.emoji, 'users', t.users)) AS reactions
    FROM (
        SELECT emoji, array_agg(user_id) AS users
        FROM message_reactions
        WHERE message_id = m.id
        GROUP BY emoji
    ) t
) rx ON true
LEFT JOIN LATERAL (
    SELECT jsonb_build_object(
        'question',       p.question,
        'allow_multiple', p.allow_multiple,
        'anonymous',      p.anonymous,
        'closed_at',      p.closed_at,
        'expires_at',     p.expires_at,
        'expired',        (p.expires_at IS NOT NULL AND p.expires_at <= now()),
        'version',        p.version,
        'total_voters',   COALESCE(tv.n, 0),
        'options',        COALESCE(opts.items, '[]'::jsonb)
    ) AS poll
    FROM polls p
    LEFT JOIN LATERAL (
        SELECT count(DISTINCT v.user_id) AS n
        FROM poll_votes v
        WHERE v.poll_id = p.message_id
    ) tv ON true
    LEFT JOIN LATERAL (
        SELECT jsonb_agg(
            jsonb_build_object(
                'id',     o.id,
                'index',  o.option_index,
                'label',  o.label,
                'count',  COALESCE(oc.cnt, 0),
                'voters', COALESCE(oc.voters, '[]'::jsonb)
            ) ORDER BY o.option_index
        ) AS items
        FROM poll_options o
        LEFT JOIN LATERAL (
            SELECT count(*) AS cnt, jsonb_agg(v.user_id) AS voters
            FROM poll_votes v
            WHERE v.poll_id = o.poll_id AND v.option_id = o.id
        ) oc ON true
        WHERE o.poll_id = p.message_id
    ) opts ON true
    WHERE p.message_id = m.id
) pz ON true
$view_suffix$;
END
$mig0056$;
"#;

    // 来自 PR #51 (e507976) 的真实 0057_message_ai_context.sql（仅在合并前仓库尚未包含 *_message_ai_context.sql 时注入）
    const PR51_AI_CONTEXT_SQL: &str = r#"
ALTER TABLE messages ADD COLUMN IF NOT EXISTS ai_context jsonb;

DO $mig0057$
DECLARE
    has_record_preview boolean;
    record_preview_col text := '';
BEGIN
    SELECT EXISTS (
        SELECT 1
        FROM information_schema.columns
        WHERE table_schema = current_schema()
          AND table_name = 'message_views'
          AND column_name = 'record_preview'
    ) INTO has_record_preview;

    IF has_record_preview THEN
        record_preview_col := $rp_col$,
    CASE
        WHEN m.deleted_at IS NOT NULL THEN NULL
        WHEN m.record_preview IS NOT NULL THEN m.record_preview
        WHEN m.record IS NOT NULL THEN
            CASE
                WHEN jsonb_typeof(m.record) = 'object' AND jsonb_typeof(m.record->'title') = 'string' THEN
                    jsonb_build_object(
                        'title', m.record->>'title',
                        'count', CASE
                            WHEN jsonb_typeof(m.record->'count') = 'number'
                                 AND (m.record->>'count') ~ '^-?[0-9]{1,18}$'
                            THEN (m.record->>'count')::bigint
                            ELSE 0::bigint
                        END,
                        'items', CASE
                            WHEN jsonb_typeof(m.record->'items') = 'array' THEN
                                COALESCE(
                                    (
                                        SELECT jsonb_agg(
                                            jsonb_build_object(
                                                'sender_name', CASE
                                                    WHEN jsonb_typeof(elem.it->'sender_name') = 'string'
                                                    THEN elem.it->>'sender_name'
                                                    ELSE ''
                                                END,
                                                'kind', CASE
                                                    WHEN jsonb_typeof(elem.it->'kind') = 'string'
                                                    THEN elem.it->>'kind'
                                                    ELSE ''
                                                END,
                                                'text', left(
                                                    CASE
                                                        WHEN (CASE WHEN jsonb_typeof(elem.it->'kind') = 'string' THEN elem.it->>'kind' ELSE '' END) = 'chat_record' THEN
                                                            '[聊天记录] ' || CASE
                                                                WHEN jsonb_typeof(elem.it->'record') = 'object'
                                                                     AND jsonb_typeof(elem.it->'record'->'title') = 'string'
                                                                THEN elem.it->'record'->>'title'
                                                                ELSE ''
                                                            END
                                                        WHEN (CASE WHEN jsonb_typeof(elem.it->'kind') = 'string' THEN elem.it->>'kind' ELSE '' END) = 'image'
                                                             AND elem.it->'attachment' IS NOT NULL
                                                             AND jsonb_typeof(elem.it->'attachment') <> 'null' THEN
                                                            '[图片]'
                                                        WHEN (CASE WHEN jsonb_typeof(elem.it->'kind') = 'string' THEN elem.it->>'kind' ELSE '' END) = 'audio'
                                                             AND elem.it->'attachment' IS NOT NULL
                                                             AND jsonb_typeof(elem.it->'attachment') <> 'null' THEN
                                                            '[语音]'
                                                        WHEN (CASE WHEN jsonb_typeof(elem.it->'kind') = 'string' THEN elem.it->>'kind' ELSE '' END) = 'file'
                                                             AND elem.it->'attachment' IS NOT NULL
                                                             AND jsonb_typeof(elem.it->'attachment') <> 'null' THEN
                                                            '[文件] ' || CASE
                                                                WHEN jsonb_typeof(elem.it->'attachment') = 'object'
                                                                     AND jsonb_typeof(elem.it->'attachment'->'file_name') = 'string'
                                                                THEN elem.it->'attachment'->>'file_name'
                                                                ELSE ''
                                                            END
                                                        ELSE
                                                            CASE
                                                                WHEN jsonb_typeof(elem.it->'content') = 'string'
                                                                THEN elem.it->>'content'
                                                                ELSE ''
                                                            END
                                                    END,
                                                    60
                                                )
                                            )
                                            ORDER BY elem.ord
                                        )
                                        FROM (
                                            SELECT it, ord
                                            FROM jsonb_array_elements(m.record->'items') WITH ORDINALITY AS t(it, ord)
                                            ORDER BY ord
                                            LIMIT 4
                                        ) elem
                                    ),
                                    '[]'::jsonb
                                )
                            ELSE '[]'::jsonb
                        END
                    )
                ELSE NULL
            END
        ELSE NULL
    END AS record_preview$rp_col$;
    END IF;

    EXECUTE
$view_prefix$
CREATE OR REPLACE VIEW message_views AS
SELECT
    m.id,
    m.conversation_id,
    m.seq,
    m.sender_id,
    u.username::text AS sender_username,
    u.display_name AS sender_name,
    CASE WHEN m.deleted_at IS NULL THEN m.content ELSE '消息已撤回' END AS content,
    m.kind,
    CASE WHEN m.deleted_at IS NULL THEN a.id END AS att_id,
    CASE WHEN m.deleted_at IS NULL THEN a.file_name END AS att_name,
    CASE WHEN m.deleted_at IS NULL THEN a.mime END AS att_mime,
    CASE WHEN m.deleted_at IS NULL THEN a.size END AS att_size,
    CASE WHEN m.deleted_at IS NULL THEN mmx.mentions END AS mentions,
    m.created_at,
    m.reply_to_id,
    CASE WHEN m.reply_to_id IS NULL THEN NULL ELSE jsonb_build_object(
        'message_id', rm.id,
        'seq', rm.seq,
        'sender_name', ru.display_name,
        'excerpt', CASE WHEN rm.deleted_at IS NULL THEN left(rm.content, 120) ELSE '' END,
        'kind', rm.kind,
        'deleted', rm.deleted_at IS NOT NULL,
        'recalled_by_name', rdu.display_name
    ) END AS reply_to,
    m.edited_at,
    m.edit_version,
    m.deleted_at,
    COALESCE(rx.reactions, '[]'::jsonb) AS reactions,
    CASE WHEN m.deleted_at IS NULL THEN pz.poll END AS poll,
    CASE WHEN m.deleted_at IS NULL THEN a.width END AS att_width,
    CASE WHEN m.deleted_at IS NULL THEN a.height END AS att_height,
    CASE WHEN m.deleted_at IS NULL THEN a.thumb_path IS NOT NULL END AS att_has_thumb,
    CASE WHEN m.deleted_at IS NULL THEN a.duration_ms END AS att_duration_ms,
    u.avatar_version AS sender_avatar_version,
    u.avatar_path IS NOT NULL AS sender_has_avatar,
    m.forwarded_from,
    m.deleted_by AS recalled_by,
    du.display_name AS recalled_by_name,
    CASE WHEN m.deleted_at IS NOT NULL THEN NULL ELSE m.record END AS record$view_prefix$
    || record_preview_col
    || $view_suffix$,
    CASE WHEN m.deleted_at IS NOT NULL THEN NULL ELSE m.ai_context END AS ai_context
FROM messages m
JOIN users u ON u.id = m.sender_id
LEFT JOIN attachments a ON a.id = m.attachment_id AND m.deleted_at IS NULL
LEFT JOIN users du ON du.id = m.deleted_by
LEFT JOIN messages rm ON rm.id = m.reply_to_id
LEFT JOIN users ru ON ru.id = rm.sender_id
LEFT JOIN users rdu ON rdu.id = rm.deleted_by
LEFT JOIN LATERAL (
    SELECT array_agg(user_id) AS mentions
    FROM message_mentions
    WHERE message_id = m.id
) mmx ON true
LEFT JOIN LATERAL (
    SELECT jsonb_agg(jsonb_build_object('emoji', t.emoji, 'users', t.users)) AS reactions
    FROM (
        SELECT emoji, array_agg(user_id) AS users
        FROM message_reactions
        WHERE message_id = m.id
        GROUP BY emoji
    ) t
) rx ON true
LEFT JOIN LATERAL (
    SELECT jsonb_build_object(
        'question',       p.question,
        'allow_multiple', p.allow_multiple,
        'anonymous',      p.anonymous,
        'closed_at',      p.closed_at,
        'expires_at',     p.expires_at,
        'expired',        (p.expires_at IS NOT NULL AND p.expires_at <= now()),
        'version',        p.version,
        'total_voters',   COALESCE(tv.n, 0),
        'options',        COALESCE(opts.items, '[]'::jsonb)
    ) AS poll
    FROM polls p
    LEFT JOIN LATERAL (
        SELECT count(DISTINCT v.user_id) AS n
        FROM poll_votes v
        WHERE v.poll_id = p.message_id
    ) tv ON true
    LEFT JOIN LATERAL (
        SELECT jsonb_agg(
            jsonb_build_object(
                'id',     o.id,
                'index',  o.option_index,
                'label',  o.label,
                'count',  COALESCE(oc.cnt, 0),
                'voters', COALESCE(oc.voters, '[]'::jsonb)
            ) ORDER BY o.option_index
        ) AS items
        FROM poll_options o
        LEFT JOIN LATERAL (
            SELECT count(*) AS cnt, jsonb_agg(v.user_id) AS voters
            FROM poll_votes v
            WHERE v.poll_id = o.poll_id AND v.option_id = o.id
        ) oc ON true
        WHERE o.poll_id = p.message_id
    ) opts ON true
    WHERE p.message_id = m.id
) pz ON true
$view_suffix$;
END
$mig0057$;
"#;

    let mig_src = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"));
    let tmp_root =
        std::env::temp_dir().join(format!("chat-mig-combined-{}", Uuid::new_v4().simple()));
    let dir_v013 = tmp_root.join("v013");
    let dir_combined = tmp_root.join("combined");
    std::fs::create_dir_all(&dir_v013).unwrap();
    std::fs::create_dir_all(&dir_combined).unwrap();

    let mut has_record_preview_file = false;
    let mut has_ai_context_file = false;
    for entry in std::fs::read_dir(mig_src).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if !name.ends_with(".sql") {
            continue;
        }
        if name.contains("record_preview") {
            has_record_preview_file = true;
        }
        if name.contains("ai_context") {
            has_ai_context_file = true;
        }
        if name <= "0053_host_first_supervisor.sql" {
            std::fs::copy(&path, dir_v013.join(name)).unwrap();
        }
        std::fs::copy(&path, dir_combined.join(name)).unwrap();
    }
    if !has_record_preview_file {
        std::fs::write(
            dir_combined.join("0056_record_preview.sql"),
            PR60_RECORD_PREVIEW_SQL,
        )
        .unwrap();
    }
    if !has_ai_context_file {
        std::fs::write(
            dir_combined.join("0057_message_ai_context.sql"),
            PR51_AI_CONTEXT_SQL,
        )
        .unwrap();
    }

    let options = PgConnectOptions::from_str(&testdb::admin_db_url()).unwrap();

    // 1. 合并版空库初始化
    let empty_db =
        testdb::TempDb::create(&format!("chat_t_mig_{}", Uuid::new_v4().simple())).await;
    let empty_pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.clone().database(empty_db.name()))
        .await
        .unwrap();
    sqlx::migrate::Migrator::new(dir_combined.as_path())
        .await
        .unwrap()
        .run(&empty_pool)
        .await
        .unwrap();

    let empty_applied: Vec<i64> = sqlx::query_scalar(
        "SELECT version FROM _sqlx_migrations WHERE version IN (56, 57, 58) AND success = true ORDER BY version",
    )
    .fetch_all(&empty_pool)
    .await
    .unwrap();
    assert!(
        empty_applied.contains(&58),
        "合并版空库必须成功应用 0058，实际: {empty_applied:?}"
    );
    if !has_record_preview_file && !has_ai_context_file {
        assert_eq!(empty_applied, vec![56, 57, 58]);
    }
    let empty_tail_cols: Vec<String> = sqlx::query_scalar(
        "SELECT column_name FROM (
             SELECT column_name, ordinal_position
               FROM information_schema.columns
              WHERE table_schema = 'public' AND table_name = 'message_views'
              ORDER BY ordinal_position DESC
              LIMIT 3
         ) t
         ORDER BY ordinal_position ASC",
    )
    .fetch_all(&empty_pool)
    .await
    .unwrap();
    assert_eq!(
        empty_tail_cols,
        vec![
            "record".to_string(),
            "record_preview".to_string(),
            "ai_context".to_string()
        ],
        "合并版空库 message_views 末尾三列必须为 record, record_preview, ai_context"
    );
    let empty_idx: Option<String> = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes
          WHERE schemaname = 'public'
            AND tablename = 'friendships'
            AND indexname = 'idx_friendships_user_b'",
    )
    .fetch_optional(&empty_pool)
    .await
    .unwrap();
    assert!(
        empty_idx
            .as_deref()
            .is_some_and(|d| d.contains("(user_b, user_a)")),
        "合并版空库必须创建 idx_friendships_user_b(user_b, user_a)，实际: {empty_idx:?}"
    );
    empty_pool.close().await;

    // 2. v0.13.0（0001..0053）既有库升级至合并版（0056 + 0057 + 0058）
    let upgrade_db =
        testdb::TempDb::create(&format!("chat_t_mig_{}", Uuid::new_v4().simple())).await;
    let upgrade_pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.database(upgrade_db.name()))
        .await
        .unwrap();
    sqlx::migrate::Migrator::new(dir_v013.as_path())
        .await
        .unwrap()
        .run(&upgrade_pool)
        .await
        .unwrap();

    let (u1, u2) = {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        if a < b { (a, b) } else { (b, a) }
    };
    let conv = Uuid::new_v4();
    let live_rec_id = Uuid::new_v4();
    let dead_rec_id = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id,username,display_name,password_hash) VALUES ($1,'upg_a','UpgA','x'),($2,'upg_b','UpgB','x')")
        .bind(u1)
        .bind(u2)
        .execute(&upgrade_pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO friendships (user_a, user_b) VALUES ($1, $2)")
        .bind(u1)
        .bind(u2)
        .execute(&upgrade_pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO conversations (id,type,name,owner_id,last_seq) VALUES ($1,'group','UpgG',$2,2)")
        .bind(conv)
        .bind(u1)
        .execute(&upgrade_pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO memberships (conversation_id,user_id,role) VALUES ($1,$2,'owner')")
        .bind(conv)
        .bind(u1)
        .execute(&upgrade_pool)
        .await
        .unwrap();
    let sample_record = serde_json::json!({
        "title": "群聊的聊天记录",
        "count": 1,
        "items": [{"sender_name": "UpgA", "kind": "text", "content": "历史消息"}]
    });
    sqlx::query("INSERT INTO messages (id,conversation_id,seq,sender_id,content,kind,record) VALUES ($1,$2,1,$3,'[聊天记录]','chat_record',$4)")
        .bind(live_rec_id)
        .bind(conv)
        .bind(u1)
        .bind(&sample_record)
        .execute(&upgrade_pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO messages (id,conversation_id,seq,sender_id,content,kind,record,deleted_at,deleted_by) VALUES ($1,$2,2,$3,'消息已撤回','chat_record',$4,now(),$3)")
        .bind(dead_rec_id)
        .bind(conv)
        .bind(u1)
        .bind(&sample_record)
        .execute(&upgrade_pool)
        .await
        .unwrap();

    sqlx::migrate::Migrator::new(dir_combined.as_path())
        .await
        .unwrap()
        .run(&upgrade_pool)
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&tmp_root);

    let upg_applied: Vec<i64> = sqlx::query_scalar(
        "SELECT version FROM _sqlx_migrations WHERE version IN (56, 57, 58) AND success = true ORDER BY version",
    )
    .fetch_all(&upgrade_pool)
    .await
    .unwrap();
    assert!(
        upg_applied.contains(&58),
        "v0.13.0 合并升级必须成功应用 0058，实际: {upg_applied:?}"
    );
    if !has_record_preview_file && !has_ai_context_file {
        assert_eq!(upg_applied, vec![56, 57, 58]);
    }

    // 写入 ai_context 到已撤回与未撤回消息，验证三列顺序与撤回掩码
    sqlx::query("UPDATE messages SET ai_context = '{\"model_override\":\"gpt-5\"}'::jsonb WHERE id = ANY($1)")
        .bind(&[live_rec_id, dead_rec_id][..])
        .execute(&upgrade_pool)
        .await
        .unwrap();

    let (live_rec, live_prev, live_ai): (
        Option<serde_json::Value>,
        Option<serde_json::Value>,
        Option<serde_json::Value>,
    ) = sqlx::query_as("SELECT record, record_preview, ai_context FROM message_views WHERE id = $1")
        .bind(live_rec_id)
        .fetch_one(&upgrade_pool)
        .await
        .unwrap();
    assert!(live_rec.is_some(), "兼容列 record 对未撤回消息可见");
    assert_eq!(
        live_prev
            .as_ref()
            .and_then(|v| v.get("title"))
            .and_then(|v| v.as_str()),
        Some("群聊的聊天记录"),
        "未回填历史 chat_record 必须通过视图兼容算出 record_preview"
    );
    assert!(live_ai.is_some(), "未撤回消息必须保留 ai_context");

    let (dead_rec, dead_prev, dead_ai): (
        Option<serde_json::Value>,
        Option<serde_json::Value>,
        Option<serde_json::Value>,
    ) = sqlx::query_as("SELECT record, record_preview, ai_context FROM message_views WHERE id = $1")
        .bind(dead_rec_id)
        .fetch_one(&upgrade_pool)
        .await
        .unwrap();
    assert!(
        dead_rec.is_none() && dead_prev.is_none() && dead_ai.is_none(),
        "墓碑消息必须同时掩去 record / record_preview / ai_context"
    );

    let upg_idx: Option<String> = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes
          WHERE schemaname = 'public'
            AND tablename = 'friendships'
            AND indexname = 'idx_friendships_user_b'",
    )
    .fetch_optional(&upgrade_pool)
    .await
    .unwrap();
    assert!(
        upg_idx
            .as_deref()
            .is_some_and(|d| d.contains("(user_b, user_a)")),
        "v0.13.0 合并升级后必须创建 idx_friendships_user_b(user_b, user_a)，实际: {upg_idx:?}"
    );

    upgrade_pool.close().await;
}

/// 0057：直接用实际 `./migrations` 验证空库迁移与 `ai_context` 墓碑掩码。
/// 独立分支（尚无 0055_record_preview）断言末两列为 `record, ai_context`；
/// 合入 #60（含 0055_record_preview）后自动断言末三列为 `record, record_preview, ai_context`。
#[tokio::test]
async fn upgrade_0057_message_ai_context_empty_db() {
    let options = PgConnectOptions::from_str(&testdb::admin_db_url()).unwrap();
    let db = testdb::TempDb::create(&format!("chat_t_m57e_{}", Uuid::new_v4().simple())).await;
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.database(db.name()))
        .await
        .unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();

    let has_record_preview: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM information_schema.columns
          WHERE table_schema = current_schema() AND table_name = 'messages' AND column_name = 'record_preview')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    if has_record_preview {
        let tail_cols: Vec<String> = sqlx::query_scalar(
            "SELECT column_name FROM information_schema.columns
              WHERE table_schema = current_schema() AND table_name = 'message_views'
              ORDER BY ordinal_position DESC LIMIT 3",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            tail_cols,
            vec![
                "ai_context".to_string(),
                "record_preview".to_string(),
                "record".to_string(),
            ]
        );
    } else {
        let tail_cols: Vec<String> = sqlx::query_scalar(
            "SELECT column_name FROM information_schema.columns
              WHERE table_schema = current_schema() AND table_name = 'message_views'
              ORDER BY ordinal_position DESC LIMIT 2",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            tail_cols,
            vec!["ai_context".to_string(), "record".to_string()]
        );
    }

    // 验证未撤回消息可读出 ai_context，墓碑消息的 ai_context 被掩去为 NULL
    let u = Uuid::new_v4();
    let conv = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id,username,display_name,password_hash) VALUES ($1,'mig57e','Mig57E','x')")
        .bind(u)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO conversations (id,type,name,owner_id,last_seq) VALUES ($1,'group','G57E',$2,2)")
        .bind(conv)
        .bind(u)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO memberships (conversation_id,user_id,role) VALUES ($1,$2,'owner')")
        .bind(conv)
        .bind(u)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO messages (conversation_id,seq,sender_id,content,kind,ai_context) VALUES ($1,1,$2,'live','text','{\"project_id\":\"p1\"}'::jsonb)")
        .bind(conv)
        .bind(u)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO messages (conversation_id,seq,sender_id,content,kind,ai_context,deleted_at) VALUES ($1,2,$2,'gone','text','{\"project_id\":\"p2\"}'::jsonb,now())")
        .bind(conv)
        .bind(u)
        .execute(&pool)
        .await
        .unwrap();

    let ai_live: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT ai_context FROM message_views WHERE conversation_id = $1 AND seq = 1",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    let ai_deleted: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT ai_context FROM message_views WHERE conversation_id = $1 AND seq = 2",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(ai_live.as_ref().unwrap()["project_id"], "p1");
    assert!(ai_deleted.is_none(), "墓碑消息的 ai_context 必须掩去");

    pool.close().await;
}

const V013_MIGRATION_COUNT: usize = 51;

// v0.13.0 (77456669): SHA-256 over each version (i64 big-endian) and SQLx SHA-384.
fn assert_v013_history(migrator: &sqlx::migrate::Migrator) {
    use sha2::{Digest, Sha256};

    let mut historical = Sha256::new();
    for migration in migrator.iter().take(V013_MIGRATION_COUNT) {
        historical.update(migration.version.to_be_bytes());
        historical.update(&migration.checksum);
    }
    assert_eq!(
        hex::encode(historical.finalize()),
        "39df37c2bbe09c5226d3276bc7a9961af7b2029be381b281cb0a5b4cfa135317",
        "migration history differs from v0.13.0"
    );
}

#[test]
fn migration_files_use_lf_and_preserve_v013_checksums() {
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for entry in std::fs::read_dir(server.join("migrations")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "sql") {
            assert!(
                !std::fs::read(&path).unwrap().contains(&b'\r'),
                "{} must use LF line endings for stable SQLx checksums",
                path.display()
            );
        }
    }

    let attributes = std::fs::read_to_string(server.join("../.gitattributes"))
        .expect("missing repository .gitattributes");
    let rule = ["server/migrations/*.sql", "text", "eol=lf"];
    assert!(
        attributes
            .lines()
            .any(|line| line.split_whitespace().eq(rule)),
        ".gitattributes must pin server/migrations/*.sql to LF"
    );
    assert_v013_history(&sqlx::migrate!("./migrations"));
}

/// 验证候选版本实际迁移目录（0054 + 0055 + 0057 + 0058）的空库初始化与 v0.13.0 原地升级。
/// 旧版迁移保留至 0053；禁止使用副本替换候选版本的迁移。验证视图列序和撤回掩码。
#[tokio::test]
async fn upgrade_0057_message_ai_context_merged_0055_0057_0058() {

    async fn assert_ledger(pool: &sqlx::PgPool, expected: &[(i64, bool, Vec<u8>)]) {
        let actual: Vec<(i64, bool, Vec<u8>)> = sqlx::query_as(
            "SELECT version, success, checksum FROM _sqlx_migrations ORDER BY version",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(actual.as_slice(), expected);
    }

    let options = PgConnectOptions::from_str(&testdb::admin_db_url()).unwrap();

    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let v013_guard = TempDirGuard(
        std::env::temp_dir().join(format!("chat_mig_v013_{}", Uuid::new_v4().simple())),
    );
    std::fs::create_dir_all(&v013_guard.0).unwrap();

    let src_dir = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"));
    for entry in std::fs::read_dir(src_dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if name.ends_with(".sql") && name <= "0053_host_first_supervisor.sql" {
            std::fs::copy(&path, v013_guard.0.join(name)).unwrap();
        }
    }
    let migrator = sqlx::migrate!("./migrations");
    assert_v013_history(&migrator);
    let expected: Vec<_> = migrator
        .iter()
        .map(|m| (m.version, true, m.checksum.to_vec()))
        .collect();
    let (v013, added) = expected.split_at(V013_MIGRATION_COUNT);
    assert_eq!(
        added.iter().map(|row| row.0).collect::<Vec<_>>(),
        vec![54, 55, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69]
    );

    // 1) 空库直接使用候选版本迁移。
    {
        let db = testdb::TempDb::create(&format!("chat_t_m57me_{}", Uuid::new_v4().simple())).await;
        let pool = PgPoolOptions::new()
            .max_connections(3)
            .connect_with(options.clone().database(db.name()))
            .await
            .unwrap();
        migrator.run(&pool).await.unwrap();

        assert_ledger(&pool, &expected).await;

        let tail_cols: Vec<String> = sqlx::query_scalar(
            "SELECT column_name FROM information_schema.columns
              WHERE table_schema = current_schema() AND table_name = 'message_views'
              ORDER BY ordinal_position DESC LIMIT 3",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            tail_cols,
            vec![
                "ai_context".to_string(),
                "record_preview".to_string(),
                "record".to_string(),
            ]
        );
        pool.close().await;
    }

    // 2) 从 v0.13.0 / 0053 写入历史 chat_record 后，使用同一套候选迁移升级：
    //    保留 record, record_preview 顺序与名称并追加 ai_context，三列均保留撤回掩码。
    let db = testdb::TempDb::create(&format!("chat_t_m57mu_{}", Uuid::new_v4().simple())).await;
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.database(db.name()))
        .await
        .unwrap();

    sqlx::migrate::Migrator::new(v013_guard.0.as_path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();

    assert_ledger(&pool, v013).await;

    let u = Uuid::new_v4();
    let conv = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id,username,display_name,password_hash) VALUES ($1,'mig57','Mig57','x')")
        .bind(u)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO conversations (id,type,name,owner_id,last_seq) VALUES ($1,'group','G57',$2,2)")
        .bind(conv)
        .bind(u)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO memberships (conversation_id,user_id,role) VALUES ($1,$2,'owner')")
        .bind(conv)
        .bind(u)
        .execute(&pool)
        .await
        .unwrap();

    let host = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO acp_hosts (id, user_id, install_id, name, grants_version)
         VALUES ($1, $2, $3, 'v013-host', 7)",
    )
    .bind(host)
    .bind(u)
    .bind(Uuid::new_v4())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO acp_host_grants (host_id, user_id, role) VALUES ($1, $2, 'owner')")
        .bind(host)
        .bind(u)
        .execute(&pool)
        .await
        .unwrap();

    // 插入一条升级前的历史 chat_record 消息与一条后续将被撤回的消息
    let rec_json = serde_json::json!({
        "v": 1,
        "title": "历史记录",
        "source_kind": "group",
        "count": 1,
        "items": [
            { "sender_name": "张三", "kind": "text", "content": "旧记录内容", "attachment": null, "record": null }
        ]
    });
    sqlx::query("INSERT INTO messages (conversation_id,seq,sender_id,content,kind,record) VALUES ($1,1,$2,'[聊天记录]','chat_record',$3)")
        .bind(conv)
        .bind(u)
        .bind(&rec_json)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO messages (conversation_id,seq,sender_id,content,kind,record) VALUES ($1,2,$2,'[聊天记录]','chat_record',$3)")
        .bind(conv)
        .bind(u)
        .bind(&rec_json)
        .execute(&pool)
        .await
        .unwrap();

    // 从 0053 原地升级到候选版本。
    migrator.run(&pool).await.unwrap();
    drop(v013_guard);

    assert_ledger(&pool, &expected).await;
    let grant: (i64, i64, Uuid, String) = sqlx::query_as(
        "SELECT h.grants_version, h.grant_version, g.user_id, g.role
           FROM acp_hosts h JOIN acp_host_grants g ON g.host_id = h.id AND g.user_id = h.user_id
          WHERE h.id = $1",
    )
    .bind(host)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(grant, (7, 0, u, "owner".to_string()));

    let tail_cols: Vec<String> = sqlx::query_scalar(
        "SELECT column_name FROM information_schema.columns
          WHERE table_schema = current_schema() AND table_name = 'message_views'
          ORDER BY ordinal_position DESC LIMIT 3",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        tail_cols,
        vec![
            "ai_context".to_string(),
            "record_preview".to_string(),
            "record".to_string(),
        ]
    );

    let has_idx: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pg_indexes WHERE schemaname = current_schema() AND indexname = 'idx_friendships_user_b')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(has_idx, "0058 的 idx_friendships_user_b 必须存在");

    // 写入 ai_context 并撤回 seq=2，验证未撤回行保留 record/record_preview(含回填兼容)/ai_context，撤回行三列均掩 NULL
    sqlx::query("UPDATE messages SET ai_context = '{\"project_id\":\"p57\"}'::jsonb WHERE conversation_id = $1")
        .bind(conv)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE messages SET deleted_at = now() WHERE conversation_id = $1 AND seq = 2")
        .bind(conv)
        .execute(&pool)
        .await
        .unwrap();

    let (r1, rp1, ai1): (
        Option<serde_json::Value>,
        Option<serde_json::Value>,
        Option<serde_json::Value>,
    ) = sqlx::query_as(
        "SELECT record, record_preview, ai_context FROM message_views WHERE conversation_id = $1 AND seq = 1",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(r1.as_ref().unwrap()["title"], "历史记录");
    assert_eq!(rp1.as_ref().unwrap()["title"], "历史记录");
    assert_eq!(rp1.as_ref().unwrap()["items"][0]["text"], "旧记录内容");
    assert_eq!(ai1.as_ref().unwrap()["project_id"], "p57");

    let (r2, rp2, ai2): (
        Option<serde_json::Value>,
        Option<serde_json::Value>,
        Option<serde_json::Value>,
    ) = sqlx::query_as(
        "SELECT record, record_preview, ai_context FROM message_views WHERE conversation_id = $1 AND seq = 2",
    )
    .bind(conv)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(r2.is_none(), "墓碑消息的 record 必须掩去");
    assert!(rp2.is_none(), "墓碑消息的 record_preview 必须掩去");
    assert!(ai2.is_none(), "墓碑消息的 ai_context 必须掩去");

    // 候选版本实际读路径与 SQL 视图一致：只取物化预览与可选上下文，不返回完整记录。
    let views = domain::messages_after(&pool, conv, u, 0, 10).await.unwrap();
    assert_eq!(views.len(), 2);
    assert_eq!(views[0].record_preview, domain::record_preview(&rec_json));
    assert_eq!(
        views[0].ai_context.as_ref().and_then(|ctx| ctx.project_id.as_deref()),
        Some("p57")
    );
    assert!(views[1].record_preview.is_none());
    assert!(views[1].ai_context.is_none());

    // 0063：旧 harness_tokens 允许多个未绑定行（host_id IS NULL），同一 (user_id, host_id) 仅允许唯一有效归属。
    let tok1 = Uuid::new_v4();
    let tok2 = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO harness_tokens (id, user_id, name, token)
         VALUES ($1, $3, 'legacy-1', 'ch_harn_mig63_1'), ($2, $3, 'legacy-2', 'ch_harn_mig63_2')",
    )
    .bind(tok1)
    .bind(tok2)
    .bind(u)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE harness_tokens SET host_id = $2, host_bound_at = now() WHERE id = $1")
        .bind(tok1)
        .bind(host)
        .execute(&pool)
        .await
        .unwrap();
    let dup = sqlx::query("UPDATE harness_tokens SET host_id = $2, host_bound_at = now() WHERE id = $1")
        .bind(tok2)
        .bind(host)
        .execute(&pool)
        .await;
    assert!(dup.is_err(), "uq_harness_tokens_user_host must reject duplicate (user_id, host_id)");
    sqlx::query("INSERT INTO agent_host_snapshots (host_id, user_id) VALUES ($1, $2)")
        .bind(host)
        .bind(u)
        .execute(&pool)
        .await
        .unwrap();

    // 0067：agent_events 具备原生去重键与通知/补提醒索引。
    let mig67_indexes: Vec<String> = sqlx::query_scalar(
        "SELECT indexname FROM pg_indexes
          WHERE schemaname = current_schema()
            AND indexname IN ('uq_agent_events_task_native_dedup', 'idx_agent_events_deferred_reminder')
          ORDER BY indexname",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        mig67_indexes,
        vec![
            "idx_agent_events_deferred_reminder".to_string(),
            "uq_agent_events_task_native_dedup".to_string(),
        ]
    );

    // 0068：agent_operations 具备实发指令与附件留痕列，agent_artifacts 具备唯一与检索索引。
    let mig68_cols: Vec<String> = sqlx::query_scalar(
        "SELECT column_name FROM information_schema.columns
          WHERE table_schema = current_schema()
            AND table_name = 'agent_operations'
            AND column_name IN (
                'delivered_instruction',
                'delivered_instruction_truncated',
                'delivered_attachments_json'
            )
          ORDER BY column_name",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        mig68_cols,
        vec![
            "delivered_attachments_json".to_string(),
            "delivered_instruction".to_string(),
            "delivered_instruction_truncated".to_string(),
        ]
    );
    let mig68_indexes: Vec<String> = sqlx::query_scalar(
        "SELECT indexname FROM pg_indexes
          WHERE schemaname = current_schema()
            AND tablename = 'agent_artifacts'
            AND indexname IN (
                'uq_agent_artifacts_attachment',
                'uq_agent_artifacts_message',
                'idx_agent_artifacts_task_created',
                'idx_agent_artifacts_event_created',
                'idx_agent_artifacts_owner_pending'
            )
          ORDER BY indexname",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        mig68_indexes,
        vec![
            "idx_agent_artifacts_event_created".to_string(),
            "idx_agent_artifacts_owner_pending".to_string(),
            "idx_agent_artifacts_task_created".to_string(),
            "uq_agent_artifacts_attachment".to_string(),
            "uq_agent_artifacts_message".to_string(),
        ]
    );

    // 0069：agent_message_transcripts 主键升级为 (message_id, owner_id) 复合主键。
    let mig69_pk_cols: Vec<String> = sqlx::query_scalar(
        "SELECT a.attname
           FROM pg_index i
           JOIN pg_class c ON c.oid = i.indrelid
           JOIN pg_namespace n ON n.oid = c.relnamespace
           JOIN unnest(i.indkey) WITH ORDINALITY AS k(attnum, ord) ON true
           JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = k.attnum
          WHERE n.nspname = current_schema()
            AND c.relname = 'agent_message_transcripts'
            AND i.indisprimary
          ORDER BY k.ord",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        mig69_pk_cols,
        vec!["message_id".to_string(), "owner_id".to_string()]
    );

    pool.close().await;
}

#[tokio::test]
async fn upgrade_from_0068_isolates_transcripts_by_owner_pk() {
    let options = PgConnectOptions::from_str(&testdb::admin_db_url()).unwrap();

    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let pre69_guard = TempDirGuard(
        std::env::temp_dir().join(format!("chat_mig_pre69_{}", Uuid::new_v4().simple())),
    );
    std::fs::create_dir_all(&pre69_guard.0).unwrap();

    let src_dir = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"));
    for entry in std::fs::read_dir(src_dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if name.ends_with(".sql") && name <= "0068_personal_agent_details_and_artifacts.sql" {
            std::fs::copy(&path, pre69_guard.0.join(name)).unwrap();
        }
    }

    let db = testdb::TempDb::create(&format!("chat_t_m69u_{}", Uuid::new_v4().simple())).await;
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.database(db.name()))
        .await
        .unwrap();

    sqlx::migrate::Migrator::new(pre69_guard.0.as_path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    drop(pre69_guard);

    let owner_a = Uuid::new_v4();
    let owner_b = Uuid::new_v4();
    let agent_a = Uuid::new_v4();
    let agent_b = Uuid::new_v4();
    let dm_a = Uuid::new_v4();
    let dm_b = Uuid::new_v4();
    let grp = Uuid::new_v4();

    sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash, account_kind)
         VALUES ($1, 'u69a', 'U69A', 'x', 'human'),
                ($2, 'u69b', 'U69B', 'x', 'human'),
                ($3, 'pa_69a', 'PA69A', 'x', 'bot'),
                ($4, 'pa_69b', 'PA69B', 'x', 'bot')",
    )
    .bind(owner_a)
    .bind(owner_b)
    .bind(agent_a)
    .bind(agent_b)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO conversations (id, type, name, owner_id, last_seq)
         VALUES ($1, 'dm', 'dm69a', $4, 0),
                ($2, 'dm', 'dm69b', $5, 0),
                ($3, 'group', 'grp69', $4, 1)",
    )
    .bind(dm_a)
    .bind(dm_b)
    .bind(grp)
    .bind(owner_a)
    .bind(owner_b)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO personal_agents (owner_id, agent_user_id, dm_id, enabled)
         VALUES ($1, $3, $5, true), ($2, $4, $6, true)",
    )
    .bind(owner_a)
    .bind(owner_b)
    .bind(agent_a)
    .bind(agent_b)
    .bind(dm_a)
    .bind(dm_b)
    .execute(&pool)
    .await
    .unwrap();

    let msg_id: Uuid = sqlx::query_scalar(
        "INSERT INTO messages (conversation_id, seq, sender_id, content, kind)
         VALUES ($1, 1, $2, '[语音]', 'audio')
         RETURNING id",
    )
    .bind(grp)
    .bind(owner_a)
    .fetch_one(&pool)
    .await
    .unwrap();

    // 0068 升级前已存在 owner_a 的语音转写
    sqlx::query(
        "INSERT INTO agent_message_transcripts (message_id, owner_id, transcript)
         VALUES ($1, $2, 'owner A legacy transcript')",
    )
    .bind(msg_id)
    .bind(owner_a)
    .execute(&pool)
    .await
    .unwrap();

    // 执行包含 0069 的最新迁移
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();

    // 同一 message_id 可为 owner_b 独立写入转写，且不覆盖 owner_a
    sqlx::query(
        "INSERT INTO agent_message_transcripts (message_id, owner_id, transcript)
         VALUES ($1, $2, 'owner B independent transcript')",
    )
    .bind(msg_id)
    .bind(owner_b)
    .execute(&pool)
    .await
    .unwrap();

    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT owner_id, transcript
           FROM agent_message_transcripts
          WHERE message_id = $1
          ORDER BY transcript ASC",
    )
    .bind(msg_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            (owner_a, "owner A legacy transcript".to_string()),
            (owner_b, "owner B independent transcript".to_string()),
        ]
    );

    // 级联删除 owner_a 仅清理 owner_a 的转写，owner_b 的缓存转写完好保留
    sqlx::query("DELETE FROM personal_agents WHERE owner_id = $1")
        .bind(owner_a)
        .execute(&pool)
        .await
        .unwrap();

    let remaining: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT owner_id, transcript
           FROM agent_message_transcripts
          WHERE message_id = $1",
    )
    .bind(msg_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        remaining,
        vec![(owner_b, "owner B independent transcript".to_string())]
    );

    pool.close().await;
}
