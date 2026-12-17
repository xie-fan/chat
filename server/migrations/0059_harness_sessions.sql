-- First-class ephemeral Harness sessions (zero persistent Bot user accounts).
-- Purely additive migration: preserves full backward compatibility with server/src/backup.rs.

CREATE TABLE harness_tokens (
    id           uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id      uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name         text NOT NULL,
    token        text NOT NULL UNIQUE,
    created_at   timestamptz NOT NULL DEFAULT now(),
    last_used_at timestamptz NULL
);
CREATE INDEX idx_harness_tokens_user ON harness_tokens(user_id, created_at DESC);

CREATE TABLE harness_settings (
    user_id           uuid PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    auto_cleanup_days int NOT NULL DEFAULT 7 CHECK (auto_cleanup_days IN (0, 3, 7, 30)),
    updated_at        timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE harness_sessions (
    id                   uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id              uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    token_id             uuid NULL REFERENCES harness_tokens(id) ON DELETE SET NULL,
    machine_name         text NOT NULL,
    harness_name         text NOT NULL DEFAULT '',
    project_name         text NOT NULL,
    session_name         text NOT NULL,
    session_key          text NULL,
    status               text NOT NULL DEFAULT 'running' CHECK (status IN ('running', 'waiting', 'done')),
    last_seq             bigint NOT NULL DEFAULT 0,
    delivered_seq        bigint NOT NULL DEFAULT 0,
    user_read_seq        bigint NOT NULL DEFAULT 0,
    last_message_preview text NOT NULL DEFAULT '',
    last_message_at      timestamptz NOT NULL DEFAULT now(),
    completed_at         timestamptz NULL,
    created_at           timestamptz NOT NULL DEFAULT now(),
    updated_at           timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX idx_harness_sessions_user_time ON harness_sessions(user_id, last_message_at DESC, created_at DESC);
CREATE UNIQUE INDEX uq_harness_session_key
    ON harness_sessions(user_id, project_name, session_key)
    WHERE session_key IS NOT NULL;
CREATE INDEX idx_harness_sessions_cleanup
    ON harness_sessions(status, completed_at)
    WHERE status = 'done' AND completed_at IS NOT NULL;

CREATE TABLE harness_attachments (
    id           uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id      uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    session_id   uuid NOT NULL REFERENCES harness_sessions(id) ON DELETE CASCADE,
    file_name    text NOT NULL,
    mime         text NOT NULL,
    size         bigint NOT NULL,
    storage_path text NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX idx_harness_attachments_session ON harness_attachments(session_id);
CREATE INDEX idx_harness_attachments_user ON harness_attachments(user_id);

CREATE TABLE harness_messages (
    id            uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    session_id    uuid NOT NULL REFERENCES harness_sessions(id) ON DELETE CASCADE,
    seq           bigint NOT NULL,
    sender        text NOT NULL CHECK (sender IN ('harness', 'user')),
    content       text NOT NULL DEFAULT '',
    attachment_id uuid NULL REFERENCES harness_attachments(id) ON DELETE SET NULL,
    created_at    timestamptz NOT NULL DEFAULT now(),
    UNIQUE (session_id, seq)
);
CREATE INDEX idx_harness_messages_session_seq ON harness_messages(session_id, seq);
