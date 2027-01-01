-- 0063: 个人 Agent 设备归属绑定（acp_hosts ↔ harness_tokens）与宿主能力快照（纯增量迁移，兼容旧备份）。

ALTER TABLE harness_tokens
    ADD COLUMN IF NOT EXISTS host_id uuid NULL REFERENCES acp_hosts(id) ON DELETE SET NULL,
    ADD COLUMN IF NOT EXISTS host_bound_at timestamptz NULL;

CREATE UNIQUE INDEX IF NOT EXISTS uq_harness_tokens_user_host
    ON harness_tokens(user_id, host_id)
    WHERE host_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_harness_tokens_host
    ON harness_tokens(host_id)
    WHERE host_id IS NOT NULL;

CREATE TABLE agent_host_snapshots (
    host_id             uuid NOT NULL REFERENCES acp_hosts(id) ON DELETE CASCADE,
    user_id             uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    local_tools_enabled boolean NOT NULL DEFAULT false,
    approval_mode       text NOT NULL DEFAULT 'auto_read'
                            CHECK (approval_mode IN ('ask', 'auto_read', 'allow_all')),
    default_harness     text NOT NULL DEFAULT 'auto'
                            CHECK (default_harness IN ('auto', 'antigravity', 'codex', 'pi', 'deepseek', 'claude')),
    harnesses_json      jsonb NOT NULL DEFAULT '[]'::jsonb
                            CHECK (jsonb_typeof(harnesses_json) = 'array'),
    projects_json       jsonb NOT NULL DEFAULT '[]'::jsonb
                            CHECK (jsonb_typeof(projects_json) = 'array'),
    capabilities_json   jsonb NOT NULL DEFAULT '{}'::jsonb
                            CHECK (jsonb_typeof(capabilities_json) = 'object'),
    updated_at          timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (host_id, user_id)
);
CREATE INDEX idx_agent_host_snapshots_user ON agent_host_snapshots(user_id, updated_at DESC);
