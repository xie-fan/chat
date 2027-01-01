-- 0061: 个人 Agent 身份、输入队列与组合发送批次表（纯增量迁移，兼容旧备份）。

CREATE TABLE personal_agents (
    owner_id              uuid PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    agent_user_id         uuid NOT NULL UNIQUE REFERENCES users(id),
    dm_id                 uuid NOT NULL UNIQUE REFERENCES conversations(id),
    enabled               boolean NOT NULL DEFAULT true,
    persona               text NOT NULL DEFAULT '' CHECK (char_length(persona) <= 8000),
    last_input_seq        bigint NOT NULL DEFAULT 0 CHECK (last_input_seq >= 0),
    history_version       bigint NOT NULL DEFAULT 0 CHECK (history_version >= 0),
    compacted_through_seq bigint NOT NULL DEFAULT 0 CHECK (compacted_through_seq >= 0),
    compaction_checkpoint jsonb NULL,
    created_at            timestamptz NOT NULL DEFAULT now(),
    updated_at            timestamptz NOT NULL DEFAULT now(),
    CHECK (owner_id <> agent_user_id)
);

CREATE TABLE agent_input_batches (
    id         uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    owner_id   uuid NOT NULL REFERENCES personal_agents(owner_id) ON DELETE CASCADE,
    dm_id      uuid NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    batch_key  text NOT NULL CHECK (char_length(batch_key) BETWEEN 1 AND 64),
    item_count int NOT NULL CHECK (item_count BETWEEN 2 AND 20),
    status     text NOT NULL DEFAULT 'collecting'
                   CHECK (status IN ('collecting', 'completed', 'cancelled')),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (owner_id, batch_key)
);
CREATE INDEX idx_agent_input_batches_owner_status
    ON agent_input_batches(owner_id, status, updated_at DESC);

CREATE TABLE agent_input_batch_items (
    batch_id   uuid NOT NULL REFERENCES agent_input_batches(id) ON DELETE CASCADE,
    item_index int NOT NULL CHECK (item_index >= 0 AND item_index < 20),
    message_id uuid NOT NULL UNIQUE REFERENCES messages(id) ON DELETE CASCADE,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (batch_id, item_index)
);

CREATE TABLE agent_inputs (
    id               uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    owner_id         uuid NOT NULL REFERENCES personal_agents(owner_id) ON DELETE CASCADE,
    dm_id            uuid NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    seq              bigint NOT NULL CHECK (seq > 0),
    source_kind      text NOT NULL CHECK (source_kind IN ('message', 'batch', 'device_event')),
    source_key       text NOT NULL CHECK (char_length(source_key) BETWEEN 1 AND 128),
    message_id       uuid NULL REFERENCES messages(id) ON DELETE CASCADE,
    batch_id         uuid NULL REFERENCES agent_input_batches(id) ON DELETE CASCADE,
    status           text NOT NULL DEFAULT 'pending'
                         CHECK (status IN ('pending', 'claimed', 'done', 'failed')),
    reply_message_id uuid NULL REFERENCES messages(id) ON DELETE SET NULL,
    last_error       text NULL,
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now(),
    UNIQUE (owner_id, seq),
    UNIQUE (owner_id, source_kind, source_key),
    CHECK (
        (source_kind = 'message' AND message_id IS NOT NULL AND batch_id IS NULL)
        OR (source_kind = 'batch' AND batch_id IS NOT NULL AND message_id IS NOT NULL)
        OR (source_kind = 'device_event' AND batch_id IS NULL)
    )
);
CREATE INDEX idx_agent_inputs_owner_pending
    ON agent_inputs(owner_id, seq ASC)
    WHERE status = 'pending';
CREATE INDEX idx_agent_inputs_owner_seq
    ON agent_inputs(owner_id, seq DESC);
