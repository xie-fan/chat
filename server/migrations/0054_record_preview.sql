-- 0054：将聊天记录卡片预览（record_preview）在写入时物化到 messages.record_preview，
-- 并重建 message_views 投影 record_preview 而非完整 messages.record（最大 1 MiB）。
-- 避免列表、历史、WS sync、搜索、Bot 拉取等所有读路径触发 TOAST 解压与全量 JSON 解析。
--
-- 升级与锁说明：
-- 1. 本迁移仅包含元数据级 DDL（加可空列 + 重建视图），不在迁移事务内执行全表 UPDATE 回填，
--    避免 ALTER TABLE 的 ACCESS EXCLUSIVE 锁持有至回填结束，也避免服务启动阻塞在历史回填上。
-- 2. 历史 chat_record 行由服务启动后的后台分批回填任务逐步补齐 messages.record_preview；
--    回填完成前，message_views 通过 CASE 短路对未回填行从 m.record 兼容计算预览，
--    回填完成后直接返回 m.record_preview，不再触发 m.record 的 TOAST 读取。
-- 3. 因 message_views 末列由 record 切换为 record_preview（沿用 0035 模式），升级前应先停止
--    <=0053 的旧版服务实例，再启动新版服务执行瞬时元数据迁移（停机窗口仅毫秒级 DDL + 重启）。
--
-- 不变量：messages.record 仅在 write_message 写入一次且永不修改；
-- 若未来调整预览格式，必须通过新迁移/后台任务从 messages.record 回填 messages.record_preview。

ALTER TABLE messages ADD COLUMN record_preview jsonb;

-- 重建 message_views（沿用 0035 的 DROP VIEW / CREATE VIEW 模式）：
-- 末尾列由 record 改为 record_preview（墓碑消息同样掩去为 NULL）。
DROP VIEW message_views;

CREATE VIEW message_views AS
SELECT
    m.id,
    m.conversation_id,
    m.seq,
    m.sender_id,
    u.username::text AS sender_username,
    u.display_name AS sender_name,
    -- 墓碑占位文本：旧客户端没有 deleted_at 概念也能显示“消息已撤回”
    CASE WHEN m.deleted_at IS NULL THEN m.content ELSE '消息已撤回' END AS content,
    m.kind,
    CASE WHEN m.deleted_at IS NULL THEN a.id END AS att_id,
    CASE WHEN m.deleted_at IS NULL THEN a.file_name END AS att_name,
    CASE WHEN m.deleted_at IS NULL THEN a.mime END AS att_mime,
    CASE WHEN m.deleted_at IS NULL THEN a.size END AS att_size,
    CASE WHEN m.deleted_at IS NULL THEN mmx.mentions END AS mentions,
    m.created_at,
    m.reply_to_id,
    -- 回复预览只展开一层；原消息撤回后 excerpt 清空、deleted=true，仍带 id/seq 供定位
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
    -- V2 第 2 阶段（0012）：图片尺寸 / 缩略图 / 语音时长（墓碑掩去）、发送者头像、转发来源
    CASE WHEN m.deleted_at IS NULL THEN a.width END AS att_width,
    CASE WHEN m.deleted_at IS NULL THEN a.height END AS att_height,
    CASE WHEN m.deleted_at IS NULL THEN a.thumb_path IS NOT NULL END AS att_has_thumb,
    CASE WHEN m.deleted_at IS NULL THEN a.duration_ms END AS att_duration_ms,
    u.avatar_version AS sender_avatar_version,
    u.avatar_path IS NOT NULL AS sender_has_avatar,
    m.forwarded_from,
    -- 撤回（0039）：recalled = deleted_at IS NOT NULL 由读模型派生；撤回者与展示名
    m.deleted_by AS recalled_by,
    du.display_name AS recalled_by_name,
    -- 聊天记录（0054）：优先读物化的卡片预览（墓碑掩 NULL）；未完成后台回填的历史行
    -- 兼容从 m.record 现算（与 server/src/domain/record.rs 保持完全一致），回填后短路不触碰 TOAST。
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
        -- 到期态按数据库 now() 计算（读取与写入同口径；客户端时钟不可信）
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
) pz ON true;
