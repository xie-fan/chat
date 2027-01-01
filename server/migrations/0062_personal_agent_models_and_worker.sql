-- 0062: 个人 Agent 服务端模型中转、用户授权、内部工作租约、历史、用量与语音转写（纯增量迁移，兼容旧备份）。

CREATE TABLE agent_providers (
    id                uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    name              text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 80),
    protocol          text NOT NULL
                          CHECK (protocol IN ('openai_chat', 'openai_responses', 'gemini', 'openai_stt')),
    base_url          text NOT NULL DEFAULT '' CHECK (char_length(base_url) <= 512),
    api_key_encrypted text NULL,
    enabled           boolean NOT NULL DEFAULT true,
    extra_config      jsonb NOT NULL DEFAULT '{}'::jsonb
                          CHECK (jsonb_typeof(extra_config) = 'object'),
    created_at        timestamptz NOT NULL DEFAULT now(),
    updated_at        timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE agent_models (
    id                uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    provider_id       uuid NOT NULL REFERENCES agent_providers(id) ON DELETE CASCADE,
    model_id          text NOT NULL CHECK (char_length(model_id) BETWEEN 1 AND 160),
    display_name      text NOT NULL CHECK (char_length(display_name) BETWEEN 1 AND 120),
    model_kind        text NOT NULL CHECK (model_kind IN ('llm', 'stt')),
    protocol          text NOT NULL
                          CHECK (protocol IN ('openai_chat', 'openai_responses', 'gemini', 'openai_stt')),
    capabilities      jsonb NOT NULL DEFAULT '{}'::jsonb
                          CHECK (jsonb_typeof(capabilities) = 'object'),
    context_limit     int NOT NULL DEFAULT 0 CHECK (context_limit >= 0),
    max_output_tokens int NOT NULL DEFAULT 0 CHECK (max_output_tokens >= 0),
    enabled           boolean NOT NULL DEFAULT true,
    created_at        timestamptz NOT NULL DEFAULT now(),
    updated_at        timestamptz NOT NULL DEFAULT now(),
    UNIQUE (provider_id, protocol, model_id),
    CHECK (
        (protocol IN ('openai_chat', 'openai_responses') AND model_kind = 'llm')
        OR (protocol = 'openai_stt' AND model_kind = 'stt')
        OR (protocol = 'gemini' AND model_kind IN ('llm', 'stt'))
    )
);
CREATE INDEX idx_agent_models_provider ON agent_models(provider_id);

CREATE TABLE agent_user_model_grants (
    user_id    uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    model_id   uuid NOT NULL REFERENCES agent_models(id) ON DELETE CASCADE,
    granted_by uuid NULL REFERENCES users(id) ON DELETE SET NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, model_id)
);
CREATE INDEX idx_agent_user_model_grants_model ON agent_user_model_grants(model_id);

ALTER TABLE personal_agents
    ADD COLUMN primary_model_id uuid NULL REFERENCES agent_models(id) ON DELETE SET NULL,
    ADD COLUMN summary_model_id uuid NULL REFERENCES agent_models(id) ON DELETE SET NULL,
    ADD COLUMN stt_model_id     uuid NULL REFERENCES agent_models(id) ON DELETE SET NULL,
    ADD COLUMN last_history_seq bigint NOT NULL DEFAULT 0 CHECK (last_history_seq >= 0);

ALTER TABLE agent_inputs
    ADD COLUMN claim_token_hash      text NULL,
    ADD COLUMN finished_token_hash   text NULL,
    ADD COLUMN claim_worker_id       text NULL,
    ADD COLUMN claim_instance_id     uuid NULL,
    ADD COLUMN claim_restore_epoch   bigint NULL,
    ADD COLUMN claim_history_version bigint NULL,
    ADD COLUMN claimed_at            timestamptz NULL,
    ADD COLUMN lease_expires_at      timestamptz NULL,
    ADD COLUMN attempt_count         int NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
    ADD COLUMN result_summary        jsonb NULL;

CREATE INDEX idx_agent_inputs_owner_active
    ON agent_inputs(owner_id, seq ASC)
    WHERE status IN ('pending', 'claimed');

CREATE TABLE agent_history (
    owner_id    uuid NOT NULL REFERENCES personal_agents(owner_id) ON DELETE CASCADE,
    seq         bigint NOT NULL CHECK (seq > 0),
    input_id    uuid NULL REFERENCES agent_inputs(id) ON DELETE SET NULL,
    message     jsonb NOT NULL CHECK (jsonb_typeof(message) = 'object'),
    recorded_at timestamptz NOT NULL DEFAULT now(),
    created_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (owner_id, seq)
);

CREATE TABLE agent_usage_records (
    id                 uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    owner_id           uuid NOT NULL REFERENCES personal_agents(owner_id) ON DELETE CASCADE,
    input_id           uuid NULL REFERENCES agent_inputs(id) ON DELETE SET NULL,
    provider_id        uuid NULL REFERENCES agent_providers(id) ON DELETE SET NULL,
    model_id           uuid NULL REFERENCES agent_models(id) ON DELETE SET NULL,
    source             text NOT NULL CHECK (source IN ('agent', 'compaction', 'stt', 'other')),
    provider_model     text NOT NULL DEFAULT '' CHECK (char_length(provider_model) <= 160),
    step               int NOT NULL DEFAULT 0 CHECK (step >= 0),
    input_tokens       int NOT NULL DEFAULT 0 CHECK (input_tokens >= 0),
    output_tokens      int NOT NULL DEFAULT 0 CHECK (output_tokens >= 0),
    cached_tokens      int NOT NULL DEFAULT 0 CHECK (cached_tokens >= 0),
    cache_write_tokens int NOT NULL DEFAULT 0 CHECK (cache_write_tokens >= 0),
    reasoning_tokens   int NOT NULL DEFAULT 0 CHECK (reasoning_tokens >= 0),
    total_tokens       int NOT NULL DEFAULT 0 CHECK (total_tokens >= 0),
    recorded_at        timestamptz NOT NULL DEFAULT now(),
    created_at         timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX idx_agent_usage_records_owner ON agent_usage_records(owner_id, created_at DESC);
CREATE INDEX idx_agent_usage_records_input ON agent_usage_records(input_id);

CREATE TABLE agent_message_transcripts (
    message_id     uuid PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    owner_id       uuid NOT NULL REFERENCES personal_agents(owner_id) ON DELETE CASCADE,
    transcript     text NOT NULL CHECK (char_length(transcript) BETWEEN 1 AND 32000),
    language       text NULL CHECK (language IS NULL OR char_length(language) <= 32),
    model_id       uuid NULL REFERENCES agent_models(id) ON DELETE SET NULL,
    provider_model text NULL CHECK (provider_model IS NULL OR char_length(provider_model) <= 160),
    created_at     timestamptz NOT NULL DEFAULT now(),
    updated_at     timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX idx_agent_message_transcripts_owner ON agent_message_transcripts(owner_id, created_at DESC);
