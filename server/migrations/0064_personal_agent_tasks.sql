-- 0064: 个人 Agent 任务、操作、事件与消息关联表（纯增量迁移，兼容旧备份）。

CREATE TABLE agent_tasks (
    id                uuid PRIMARY KEY,
    owner_id          uuid NOT NULL REFERENCES personal_agents(owner_id) ON DELETE CASCADE,
    dm_id             uuid NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    host_id           uuid NOT NULL,
    host_name         text NOT NULL DEFAULT '' CHECK (char_length(host_name) <= 120),
    task_kind         text NOT NULL CHECK (task_kind IN ('harness', 'local_tool')),
    executor          text NOT NULL CHECK (executor IN (
                          'antigravity', 'codex', 'pi', 'deepseek', 'claude',
                          'list_dir', 'read_file', 'write_file', 'run_command'
                      )),
    project_id        text NULL CHECK (project_id IS NULL OR char_length(project_id) BETWEEN 1 AND 128),
    project_name      text NULL CHECK (project_name IS NULL OR char_length(project_name) BETWEEN 1 AND 120),
    native_project_id text NULL CHECK (native_project_id IS NULL OR char_length(native_project_id) BETWEEN 1 AND 256),
    work_dir          text NOT NULL DEFAULT '' CHECK (char_length(work_dir) <= 1024),
    native_session_id text NULL CHECK (native_session_id IS NULL OR char_length(native_session_id) BETWEEN 1 AND 256),
    title             text NOT NULL DEFAULT '' CHECK (char_length(title) <= 200),
    status            text NOT NULL DEFAULT 'queued'
                          CHECK (status IN ('queued', 'running', 'waiting', 'completed', 'failed', 'canceled')),
    cancel_requested  boolean NOT NULL DEFAULT false,
    approval_policy   text NOT NULL DEFAULT 'owner' CHECK (approval_policy IN ('owner')),
    source_input_id   uuid NULL REFERENCES agent_inputs(id) ON DELETE SET NULL,
    source_message_id uuid NULL REFERENCES messages(id) ON DELETE SET NULL,
    reply_message_id  uuid NULL REFERENCES messages(id) ON DELETE SET NULL,
    result_summary    text NULL CHECK (result_summary IS NULL OR char_length(result_summary) <= 8000),
    result_json       jsonb NULL,
    last_event_id     uuid NULL,
    created_at        timestamptz NOT NULL DEFAULT now(),
    updated_at        timestamptz NOT NULL DEFAULT now(),
    CHECK (
        (task_kind = 'harness' AND executor IN ('antigravity', 'codex', 'pi', 'deepseek', 'claude'))
        OR (task_kind = 'local_tool' AND executor IN ('list_dir', 'read_file', 'write_file', 'run_command'))
    )
);

CREATE INDEX idx_agent_tasks_owner_updated
    ON agent_tasks(owner_id, updated_at DESC);
CREATE INDEX idx_agent_tasks_owner_host_status
    ON agent_tasks(owner_id, host_id, status);
CREATE UNIQUE INDEX uq_agent_tasks_owner_native_session
    ON agent_tasks(owner_id, host_id, executor, native_session_id)
    WHERE native_session_id IS NOT NULL;
CREATE INDEX idx_agent_tasks_source_msg
    ON agent_tasks(source_message_id)
    WHERE source_message_id IS NOT NULL;
CREATE INDEX idx_agent_tasks_reply_msg
    ON agent_tasks(reply_message_id)
    WHERE reply_message_id IS NOT NULL;

CREATE TABLE agent_operations (
    id                uuid PRIMARY KEY,
    task_id           uuid NOT NULL REFERENCES agent_tasks(id) ON DELETE CASCADE,
    owner_id          uuid NOT NULL REFERENCES personal_agents(owner_id) ON DELETE CASCADE,
    seq               bigint NOT NULL CHECK (seq > 0),
    kind              text NOT NULL CHECK (kind IN ('create', 'append', 'cancel')),
    tool_name         text NOT NULL CHECK (tool_name IN (
                          'harness_create', 'harness_append', 'cancel',
                          'list_dir', 'read_file', 'write_file', 'run_command'
                      )),
    status            text NOT NULL DEFAULT 'queued'
                          CHECK (status IN ('queued', 'running', 'waiting', 'completed', 'failed', 'canceled')),
    approval_required boolean NOT NULL DEFAULT false,
    input_id          uuid NULL REFERENCES agent_inputs(id) ON DELETE SET NULL,
    source_message_id uuid NULL REFERENCES messages(id) ON DELETE SET NULL,
    reply_message_id  uuid NULL REFERENCES messages(id) ON DELETE SET NULL,
    target_op_id      uuid NULL REFERENCES agent_operations(id) ON DELETE SET NULL,
    instruction       text NOT NULL DEFAULT '' CHECK (char_length(instruction) <= 32000),
    params_json       jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(params_json) = 'object'),
    attachment_ids    uuid[] NOT NULL DEFAULT '{}'::uuid[] CHECK (cardinality(attachment_ids) <= 20),
    request_hash      text NOT NULL CHECK (char_length(request_hash) = 64),
    receipt_id        text NULL CHECK (receipt_id IS NULL OR char_length(receipt_id) BETWEEN 1 AND 128),
    receipt_status    text NULL CHECK (receipt_status IS NULL OR char_length(receipt_status) BETWEEN 1 AND 64),
    receipt_json      jsonb NULL,
    receipt_at        timestamptz NULL,
    result_summary    text NULL CHECK (result_summary IS NULL OR char_length(result_summary) <= 8000),
    result_json       jsonb NULL,
    has_event         boolean NOT NULL DEFAULT false,
    created_at        timestamptz NOT NULL DEFAULT now(),
    updated_at        timestamptz NOT NULL DEFAULT now(),
    UNIQUE (task_id, seq)
);

CREATE INDEX idx_agent_operations_task_seq
    ON agent_operations(task_id, seq ASC);
CREATE INDEX idx_agent_operations_owner_input
    ON agent_operations(owner_id, input_id, created_at ASC)
    WHERE input_id IS NOT NULL;
CREATE INDEX idx_agent_operations_reply_msg
    ON agent_operations(reply_message_id)
    WHERE reply_message_id IS NOT NULL;
CREATE INDEX idx_agent_operations_source_msg
    ON agent_operations(source_message_id)
    WHERE source_message_id IS NOT NULL;

CREATE TABLE agent_events (
    id                uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    owner_id          uuid NOT NULL REFERENCES personal_agents(owner_id) ON DELETE CASCADE,
    task_id           uuid NOT NULL REFERENCES agent_tasks(id) ON DELETE CASCADE,
    operation_id      uuid NULL REFERENCES agent_operations(id) ON DELETE SET NULL,
    host_id           uuid NOT NULL,
    external_event_id text NOT NULL CHECK (char_length(external_event_id) BETWEEN 1 AND 128),
    kind              text NOT NULL CHECK (kind IN (
                          'queued', 'running', 'waiting', 'progress', 'completed', 'failed', 'canceled'
                      )),
    native_session_id text NULL CHECK (native_session_id IS NULL OR char_length(native_session_id) BETWEEN 1 AND 256),
    native_turn_id    text NULL CHECK (native_turn_id IS NULL OR char_length(native_turn_id) BETWEEN 1 AND 128),
    summary           text NOT NULL DEFAULT '' CHECK (char_length(summary) <= 8000),
    content           text NOT NULL DEFAULT '' CHECK (char_length(content) <= 200000),
    artifacts_json    jsonb NOT NULL DEFAULT '[]'::jsonb CHECK (jsonb_typeof(artifacts_json) = 'array'),
    payload_json      jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(payload_json) = 'object'),
    content_hash      text NOT NULL CHECK (char_length(content_hash) = 64),
    input_id          uuid NULL REFERENCES agent_inputs(id) ON DELETE SET NULL,
    reply_message_id  uuid NULL REFERENCES messages(id) ON DELETE SET NULL,
    occurred_at       timestamptz NOT NULL DEFAULT now(),
    created_at        timestamptz NOT NULL DEFAULT now(),
    UNIQUE (host_id, external_event_id)
);

CREATE INDEX idx_agent_events_task_created
    ON agent_events(task_id, created_at ASC);
CREATE INDEX idx_agent_events_owner_created
    ON agent_events(owner_id, created_at DESC);
CREATE INDEX idx_agent_events_input
    ON agent_events(input_id)
    WHERE input_id IS NOT NULL;
CREATE INDEX idx_agent_events_reply_msg
    ON agent_events(reply_message_id)
    WHERE reply_message_id IS NOT NULL;
