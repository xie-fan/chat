CREATE TABLE acp_host_tokens (
    id                 uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    host_id            uuid NOT NULL REFERENCES acp_hosts(id) ON DELETE CASCADE,
    created_by_user_id uuid REFERENCES users(id) ON DELETE SET NULL,
    label              text NOT NULL DEFAULT '',
    token_hash         text NOT NULL UNIQUE,
    revoked_at         timestamptz,
    last_used_at       timestamptz,
    expires_at         timestamptz,
    created_at         timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX idx_acp_host_tokens_host ON acp_host_tokens(host_id);
