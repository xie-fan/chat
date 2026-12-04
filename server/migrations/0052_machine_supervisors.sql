-- ADR-002: Machine Supervisor Agent (P3-P6)

ALTER TABLE users
    ADD COLUMN IF NOT EXISTS account_kind text NOT NULL DEFAULT 'human'
        CHECK (account_kind IN ('human', 'bot', 'supervisor'));

UPDATE users
   SET account_kind = 'bot'
 WHERE bot_owner_id IS NOT NULL
   AND account_kind = 'human';

-- 若历史迁移给 messages.kind 加过 CHECK 约束，安全放宽以纳入 'supervisor_card'
DO $$
DECLARE
    cname text;
BEGIN
    FOR cname IN
        SELECT c.conname
          FROM pg_constraint c
          JOIN pg_class t ON t.oid = c.conrelid
         WHERE t.relname = 'messages'
           AND c.contype = 'c'
           AND pg_get_constraintdef(c.oid) ILIKE '%kind%'
           AND pg_get_constraintdef(c.oid) NOT ILIKE '%supervisor_card%'
    LOOP
        EXECUTE format('ALTER TABLE messages DROP CONSTRAINT %I', cname);
    END LOOP;
END $$;

CREATE TABLE supervisors (
    bot_user_id          uuid PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    host_id              uuid NOT NULL UNIQUE REFERENCES acp_hosts(id) ON DELETE CASCADE,
    created_by_user_id   uuid REFERENCES users(id) ON DELETE SET NULL,
    billing_user_id      uuid REFERENCES users(id) ON DELETE SET NULL,
    driver_kind          text NOT NULL DEFAULT 'acp_cli'
                             CHECK (driver_kind IN ('acp_cli', 'builtin_api', 'custom_http')),
    driver_agent_id      uuid REFERENCES acp_agents(id) ON DELETE SET NULL,
    driver_config        jsonb NOT NULL DEFAULT '{}'::jsonb,
    trigger_policy       text NOT NULL DEFAULT 'owner_only'
                             CHECK (trigger_policy IN ('owner_only', 'allowlist', 'group_any')),
    allowed_sender_ids   jsonb NOT NULL DEFAULT '[]'::jsonb,
    notify_conv_ids      jsonb NOT NULL DEFAULT '[]'::jsonb,
    profile_md           text NOT NULL DEFAULT ''
                             CHECK (char_length(profile_md) <= 16000),
    profile_version      int NOT NULL DEFAULT 1,
    max_parallel_workers int NOT NULL DEFAULT 2
                             CHECK (max_parallel_workers BETWEEN 1 AND 8),
    max_hop_depth        int NOT NULL DEFAULT 3
                             CHECK (max_hop_depth BETWEEN 1 AND 8),
    disabled_at          timestamptz,
    created_at           timestamptz NOT NULL DEFAULT now(),
    updated_at           timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE supervisor_tasks (
    id                    uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    parent_task_id        uuid REFERENCES supervisor_tasks(id) ON DELETE SET NULL,
    root_task_id          uuid NOT NULL,
    hop_depth             int NOT NULL DEFAULT 0,
    supervisor_bot_id     uuid NOT NULL REFERENCES supervisors(bot_user_id) ON DELETE CASCADE,
    host_id               uuid NOT NULL REFERENCES acp_hosts(id) ON DELETE CASCADE,
    conversation_id       uuid NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    source_msg_id         uuid,
    source_msg_seq        bigint,
    requester_user_id     uuid REFERENCES users(id) ON DELETE SET NULL,
    title                 text NOT NULL CHECK (char_length(title) BETWEEN 1 AND 160),
    origin_prompt         text NOT NULL,
    plan_json             jsonb NOT NULL DEFAULT '[]'::jsonb,
    state                 text NOT NULL DEFAULT 'pending'
                              CHECK (state IN (
                                  'pending', 'planning', 'running',
                                  'waiting_permission', 'waiting_delegation',
                                  'completed', 'failed', 'cancelled', 'timed_out'
                              )),
    hard_deadline_at      timestamptz,
    idle_timeout_secs     int NOT NULL DEFAULT 300,
    last_activity_at      timestamptz NOT NULL DEFAULT now(),
    approval_timeout_secs int NOT NULL DEFAULT 600,
    approval_waiting_since timestamptz,
    budget_json           jsonb NOT NULL DEFAULT '{"max_wakeups":12,"used_wakeups":0,"max_workers":4,"used_workers":0}'::jsonb,
    cancel_reason         text,
    acp_workspace_id      uuid REFERENCES acp_workspaces(id) ON DELETE SET NULL,
    acp_agent_id          uuid REFERENCES acp_agents(id) ON DELETE SET NULL,
    acp_session_id        uuid REFERENCES acp_sessions(id) ON DELETE SET NULL,
    brain_session_id      uuid REFERENCES acp_sessions(id) ON DELETE SET NULL,
    worktree_path         text,
    worktree_branch       text,
    run_id                uuid,
    resumed_state         text,
    handover_json         jsonb,
    progress_json         jsonb NOT NULL DEFAULT '[]'::jsonb,
    correlation_id        uuid NOT NULL DEFAULT gen_random_uuid(),
    visited_hosts         jsonb NOT NULL DEFAULT '[]'::jsonb,
    idempotency_key       text UNIQUE,
    card_message_id       uuid REFERENCES messages(id) ON DELETE SET NULL,
    created_at            timestamptz NOT NULL DEFAULT now(),
    updated_at            timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX idx_sup_tasks_sup_state
    ON supervisor_tasks(supervisor_bot_id, state, updated_at DESC);
CREATE INDEX idx_sup_tasks_conv
    ON supervisor_tasks(conversation_id, updated_at DESC);
CREATE INDEX idx_sup_tasks_root
    ON supervisor_tasks(root_task_id);
CREATE INDEX idx_sup_tasks_session
    ON supervisor_tasks(acp_session_id) WHERE acp_session_id IS NOT NULL;
CREATE INDEX idx_sup_tasks_card_msg
    ON supervisor_tasks(card_message_id) WHERE card_message_id IS NOT NULL;
CREATE INDEX idx_sup_tasks_parent
    ON supervisor_tasks(parent_task_id) WHERE parent_task_id IS NOT NULL;

CREATE TABLE supervisor_events (
    id                uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    supervisor_bot_id uuid NOT NULL REFERENCES supervisors(bot_user_id) ON DELETE CASCADE,
    seq               bigint NOT NULL,
    conversation_id   uuid NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    root_task_id      uuid,
    task_id           uuid REFERENCES supervisor_tasks(id) ON DELETE SET NULL,
    event_type        text NOT NULL,
    payload           jsonb NOT NULL DEFAULT '{}'::jsonb,
    dedupe_key        text NOT NULL UNIQUE,
    wake_required     boolean NOT NULL DEFAULT true,
    lease_owner       text,
    lease_until       timestamptz,
    attempts          int NOT NULL DEFAULT 0,
    next_retry_at     timestamptz NOT NULL DEFAULT now(),
    last_error        text,
    acked_at          timestamptz,
    created_at        timestamptz NOT NULL DEFAULT now(),
    UNIQUE (supervisor_bot_id, seq)
);

CREATE INDEX idx_sup_events_pending
    ON supervisor_events(supervisor_bot_id, conversation_id, seq)
    WHERE acked_at IS NULL AND wake_required = true;
CREATE INDEX idx_sup_events_retry
    ON supervisor_events(next_retry_at)
    WHERE acked_at IS NULL AND wake_required = true;
CREATE INDEX idx_sup_events_mem_prop
    ON supervisor_events(supervisor_bot_id, created_at DESC)
    WHERE event_type = 'memory_proposal';

CREATE TABLE supervisor_schedules (
    id                 uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    supervisor_bot_id  uuid NOT NULL REFERENCES supervisors(bot_user_id) ON DELETE CASCADE,
    conversation_id    uuid NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    name               text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 80),
    schedule_kind      text NOT NULL CHECK (schedule_kind IN ('once', 'interval', 'cron')),
    interval_secs      int CHECK (interval_secs IS NULL OR interval_secs >= 60),
    cron_expr          text,
    prompt             text NOT NULL CHECK (char_length(prompt) BETWEEN 1 AND 2000),
    enabled            boolean NOT NULL DEFAULT true,
    max_runs           int CHECK (max_runs IS NULL OR max_runs >= 1),
    run_count          int NOT NULL DEFAULT 0,
    next_run_at        timestamptz NOT NULL,
    last_run_at        timestamptz,
    expires_at         timestamptz,
    created_by_user_id uuid REFERENCES users(id) ON DELETE SET NULL,
    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX idx_sup_schedules_due
    ON supervisor_schedules(next_run_at)
    WHERE enabled = true;
CREATE INDEX idx_sup_schedules_sup
    ON supervisor_schedules(supervisor_bot_id, created_at DESC);

ALTER TABLE acp_sessions
    ADD COLUMN IF NOT EXISTS origin text NOT NULL DEFAULT 'direct'
        CHECK (origin IN ('direct', 'supervisor_brain', 'supervisor_worker')),
    ADD COLUMN IF NOT EXISTS task_id uuid REFERENCES supervisor_tasks(id) ON DELETE SET NULL,
    ADD COLUMN IF NOT EXISTS last_resume_state text,
    ADD COLUMN IF NOT EXISTS followup_queue jsonb NOT NULL DEFAULT '[]'::jsonb,
    ADD COLUMN IF NOT EXISTS disconnect_grace_until timestamptz;

CREATE INDEX idx_acp_sessions_grace
    ON acp_sessions(disconnect_grace_until)
    WHERE running = true AND disconnect_grace_until IS NOT NULL;

ALTER TABLE acp_workspaces
    ADD COLUMN IF NOT EXISTS write_lease_task_id uuid REFERENCES supervisor_tasks(id) ON DELETE SET NULL,
    ADD COLUMN IF NOT EXISTS write_lease_until timestamptz;
