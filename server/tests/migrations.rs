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
        include_str!("../migrations/0057_message_ai_context.sql"),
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
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();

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

    // message_views 只允许在末尾追加列：0040 追加 record，0057 在其后追加 ai_context
    // （允许 #60 等前置迁移在二者之间追加 record_preview，不要求二者紧邻或永远是末两列）
    let view_cols: Vec<String> = sqlx::query_scalar(
        "SELECT column_name FROM information_schema.columns
          WHERE table_schema = current_schema() AND table_name = 'message_views'
          ORDER BY ordinal_position ASC",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let rec_pos = view_cols
        .iter()
        .position(|c| c == "record")
        .expect("message_views 必须保留 record 列");
    let ai_pos = view_cols
        .iter()
        .position(|c| c == "ai_context")
        .expect("message_views 必须包含 ai_context 列");
    assert!(
        ai_pos > rec_pos,
        "ai_context 必须追加在 record 之后，实际列顺序: {view_cols:?}"
    );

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

    // 墓碑掩 record 与 ai_context：deleted_at 非空时视图里均为 NULL
    sqlx::query(
        "UPDATE messages SET record = '{\"v\":1}'::jsonb, ai_context = '{\"project_id\":\"p1\"}'::jsonb, deleted_at = now() WHERE seq = 1",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (rec, ai_ctx): (Option<serde_json::Value>, Option<serde_json::Value>) =
        sqlx::query_as("SELECT record, ai_context FROM message_views WHERE seq = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(rec.is_none(), "墓碑消息的 record 必须掩去");
    assert!(ai_ctx.is_none(), "墓碑消息的 ai_context 必须掩去");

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

/// 0055 + 0057 + 0058 整合迁移测试：使用真实 `sqlx::migrate::Migrator` 验证
/// `#60 (0055_record_preview) -> #51 (0057_message_ai_context) -> #62 (0058_friendships_user_b_index)`
/// 在空库与 `v0.13.0 (0001..0053)` 既有库升级下均无错完成，保留 `record, record_preview, ai_context` 顺序、
/// 历史 `chat_record` 预览兼容及三列墓碑掩码。
///
/// - 当整合库已包含实际 `0055_record_preview.sql` 与 `0058_friendships_user_b_index.sql` 时，
///   直接读取实际目录中的三份脚本，绝不再写入重复版本号文件；
/// - 独立分支尚未合入 #60/#62 时，仅补充缺失的 `0055_record_preview.sql` / `0058_friendships_user_b_index.sql`。
#[tokio::test]
async fn upgrade_0057_message_ai_context_merged_0055_0057_0058() {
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
    let mut has_actual_0055_rp = false;
    let mut has_actual_0058_idx = false;
    for entry in std::fs::read_dir(src_dir).unwrap() {
        let p = entry.unwrap().path();
        let name = p.file_name().unwrap().to_str().unwrap();
        if name.ends_with(".sql") {
            if name <= "0053_host_first_supervisor.sql" {
                std::fs::copy(&p, v013_guard.0.join(name)).unwrap();
            }
            if name.starts_with("0055_") && name.contains("record_preview") {
                has_actual_0055_rp = true;
            }
            if name.starts_with("0058_") && name.contains("friendships") {
                has_actual_0058_idx = true;
            }
        }
    }

    // 整合库已具备全部三份实际脚本时，直接指向实际 migrations 目录；
    // 否则在临时目录中复制实际脚本并仅补齐缺失的 0055 / 0058，避免与已有脚本撞号。
    let mut merged_guard: Option<TempDirGuard> = None;
    let merged_path: std::path::PathBuf = if has_actual_0055_rp && has_actual_0058_idx {
        src_dir.to_path_buf()
    } else {
        let dir = std::env::temp_dir().join(format!("chat_mig_merged_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        for entry in std::fs::read_dir(src_dir).unwrap() {
            let p = entry.unwrap().path();
            let name = p.file_name().unwrap().to_str().unwrap();
            if name.ends_with(".sql") {
                std::fs::copy(&p, dir.join(name)).unwrap();
            }
        }
        if !has_actual_0055_rp {
            let mig_0055_rp = r###"
ALTER TABLE messages ADD COLUMN IF NOT EXISTS record_preview jsonb;

DO $mig0055$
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
$mig0055$;
"###;
            std::fs::write(dir.join("0055_record_preview.sql"), mig_0055_rp).unwrap();
        }
        if !has_actual_0058_idx {
            let mig_0058_idx =
                "CREATE INDEX IF NOT EXISTS idx_friendships_user_b ON friendships(user_b, user_a);";
            std::fs::write(dir.join("0058_friendships_user_b_index.sql"), mig_0058_idx).unwrap();
        }
        let p = dir.clone();
        merged_guard = Some(TempDirGuard(dir));
        p
    };

    // 1) 合并版空库直接跑 sqlx::migrate::Migrator（0001..0053 + #60 0055 + #51 0057 + #62 0058）
    {
        let db = testdb::TempDb::create(&format!("chat_t_m57me_{}", Uuid::new_v4().simple())).await;
        let pool = PgPoolOptions::new()
            .max_connections(3)
            .connect_with(options.clone().database(db.name()))
            .await
            .unwrap();
        let migrator = sqlx::migrate::Migrator::new(merged_path.as_path())
            .await
            .unwrap();
        migrator.run(&pool).await.unwrap();

        let applied: Vec<i64> = sqlx::query_scalar(
            "SELECT version FROM _sqlx_migrations WHERE version IN (55, 57, 58) AND success = true ORDER BY version",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(applied, vec![55, 57, 58]);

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

    // 2) 合并版既有库升级（先用 Migrator 跑到 v0.13.0 / 0053，写入历史 chat_record，
    //    再用合并版 Migrator 升级到 #60 0055 + #51 0057 + #62 0058）：验证不触发视图改名错误，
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

    // 使用真实 Migrator 升级既有库（0055 -> 0057 -> 0058）
    sqlx::migrate::Migrator::new(merged_path.as_path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    drop(merged_guard);
    drop(v013_guard);

    let applied: Vec<i64> = sqlx::query_scalar(
        "SELECT version FROM _sqlx_migrations WHERE version IN (55, 57, 58) AND success = true ORDER BY version",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(applied, vec![55, 57, 58]);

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

    pool.close().await;
}
