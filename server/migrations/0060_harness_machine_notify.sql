ALTER TABLE harness_tokens
    ADD COLUMN IF NOT EXISTS send_policy text NOT NULL DEFAULT 'auto'
        CHECK (send_policy IN ('auto', 'always', 'muted'));

ALTER TABLE harness_settings
    ADD COLUMN IF NOT EXISTS present_token_id uuid NULL REFERENCES harness_tokens(id) ON DELETE SET NULL,
    ADD COLUMN IF NOT EXISTS present_updated_at timestamptz NULL;

-- Old tasks can share a token. Only newly created machine channels are unique.
ALTER TABLE harness_sessions
    ADD COLUMN IF NOT EXISTS is_machine_channel boolean NOT NULL DEFAULT false;
CREATE UNIQUE INDEX IF NOT EXISTS uq_harness_machine_channel
    ON harness_sessions(user_id, token_id)
    WHERE is_machine_channel = true AND token_id IS NOT NULL;

ALTER TABLE harness_messages
    ADD COLUMN IF NOT EXISTS kind text NOT NULL DEFAULT 'done'
        CHECK (kind IN ('done', 'question', 'approval')),
    ADD COLUMN IF NOT EXISTS harness_name text NOT NULL DEFAULT '',
    ADD COLUMN IF NOT EXISTS project_name text NOT NULL DEFAULT '',
    ADD COLUMN IF NOT EXISTS task_title text NOT NULL DEFAULT '';
