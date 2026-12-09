-- Persistent per-host monotonic grant version for client-side WS/HTTP reconciliation.
ALTER TABLE acp_hosts ADD COLUMN IF NOT EXISTS grant_version BIGINT NOT NULL DEFAULT 0;
