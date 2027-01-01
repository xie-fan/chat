-- 0068: 个人 Agent 实际投递指令留痕与受控产物关联表（纯增量迁移，兼容旧备份）。

ALTER TABLE agent_operations
    ADD COLUMN delivered_instruction text NULL
        CHECK (delivered_instruction IS NULL OR char_length(delivered_instruction) <= 200000),
    ADD COLUMN delivered_instruction_truncated boolean NOT NULL DEFAULT false,
    ADD COLUMN delivered_attachments_json jsonb NOT NULL DEFAULT '[]'::jsonb
        CHECK (jsonb_typeof(delivered_attachments_json) = 'array');

CREATE TABLE agent_artifacts (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    owner_id uuid NOT NULL REFERENCES personal_agents(owner_id) ON DELETE CASCADE,
    dm_id uuid NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    task_id uuid NOT NULL REFERENCES agent_tasks(id) ON DELETE CASCADE,
    operation_id uuid NULL REFERENCES agent_operations(id) ON DELETE SET NULL,
    event_id uuid NULL REFERENCES agent_events(id) ON DELETE SET NULL,
    attachment_id uuid NOT NULL REFERENCES attachments(id) ON DELETE CASCADE,
    message_id uuid NULL REFERENCES messages(id) ON DELETE SET NULL,
    source text NOT NULL CHECK (source IN ('hook', 'host_upload', 'on_demand')),
    source_path text NULL CHECK (source_path IS NULL OR char_length(source_path) <= 1024),
    sha256 text NULL CHECK (sha256 IS NULL OR char_length(sha256) = 64),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX uq_agent_artifacts_attachment
    ON agent_artifacts(attachment_id);

CREATE UNIQUE INDEX uq_agent_artifacts_message
    ON agent_artifacts(message_id)
    WHERE message_id IS NOT NULL;

CREATE INDEX idx_agent_artifacts_task_created
    ON agent_artifacts(task_id, created_at ASC);

CREATE INDEX idx_agent_artifacts_event_created
    ON agent_artifacts(event_id, created_at ASC)
    WHERE event_id IS NOT NULL;

CREATE INDEX idx_agent_artifacts_owner_pending
    ON agent_artifacts(owner_id, event_id, created_at ASC)
    WHERE message_id IS NULL;
