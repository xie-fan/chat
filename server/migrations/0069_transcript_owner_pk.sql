-- 0069: 语音转写按 (message_id, owner_id) 隔离主键（兼容共群多主人独立转写与各自级联删除）。

ALTER TABLE agent_message_transcripts
    DROP CONSTRAINT agent_message_transcripts_pkey,
    ADD PRIMARY KEY (message_id, owner_id);
