-- 0067: 个人 Agent 设备事件原生去重键、统一静默提醒状态与离开补提醒追踪（纯增量迁移，兼容旧备份）。

ALTER TABLE agent_events
    ADD COLUMN native_dedup_key text NULL
        CHECK (native_dedup_key IS NULL OR char_length(native_dedup_key) BETWEEN 1 AND 256),
    ADD COLUMN notify_machine_id uuid NULL REFERENCES harness_tokens(id) ON DELETE SET NULL,
    ADD COLUMN notify_silent boolean NOT NULL DEFAULT false,
    ADD COLUMN notify_reason text NULL
        CHECK (notify_reason IS NULL OR char_length(notify_reason) BETWEEN 1 AND 64),
    ADD COLUMN native_presented boolean NOT NULL DEFAULT false,
    ADD COLUMN deferred_reminder_state text NULL
        CHECK (deferred_reminder_state IS NULL OR deferred_reminder_state IN ('pending', 'sent', 'resolved')),
    ADD COLUMN deferred_reminded_at timestamptz NULL;

CREATE UNIQUE INDEX uq_agent_events_task_native_dedup
    ON agent_events(task_id, native_dedup_key)
    WHERE native_dedup_key IS NOT NULL;

CREATE INDEX idx_agent_events_deferred_reminder
    ON agent_events(owner_id, notify_machine_id, created_at ASC)
    WHERE deferred_reminder_state = 'pending';
