CREATE TABLE acp_host_grants (
    host_id    uuid NOT NULL REFERENCES acp_hosts(id) ON DELETE CASCADE,
    user_id    uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role       text NOT NULL CHECK (role IN ('owner', 'operator', 'viewer')),
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (host_id, user_id)
);

CREATE INDEX idx_acp_host_grants_user ON acp_host_grants(user_id, host_id);

INSERT INTO acp_host_grants (host_id, user_id, role)
SELECT id, user_id, 'owner'
  FROM acp_hosts
 WHERE user_id IS NOT NULL
ON CONFLICT DO NOTHING;

ALTER TABLE acp_hosts ALTER COLUMN user_id DROP NOT NULL;

DO $$
DECLARE
    cname text;
BEGIN
    SELECT c.conname
      INTO cname
      FROM pg_constraint c
      JOIN pg_class t ON t.oid = c.conrelid
      JOIN pg_attribute a1 ON a1.attrelid = t.oid AND a1.attnum = ANY(c.conkey)
      JOIN pg_attribute a2 ON a2.attrelid = t.oid AND a2.attnum = ANY(c.conkey)
     WHERE t.relname = 'acp_hosts'
       AND c.contype = 'u'
       AND c.conkey @> ARRAY[
           (SELECT attnum FROM pg_attribute WHERE attrelid = t.oid AND attname = 'user_id'),
           (SELECT attnum FROM pg_attribute WHERE attrelid = t.oid AND attname = 'install_id')
       ]::smallint[]
       AND array_length(c.conkey, 1) = 2
     LIMIT 1;
    IF cname IS NOT NULL THEN
        EXECUTE format('ALTER TABLE acp_hosts DROP CONSTRAINT %I', cname);
    END IF;
END $$;

ALTER TABLE acp_hosts DROP CONSTRAINT IF EXISTS acp_hosts_user_id_install_id_key;
CREATE INDEX IF NOT EXISTS idx_acp_hosts_install ON acp_hosts(install_id);

DO $$
DECLARE
    cname text;
BEGIN
    SELECT c.conname
      INTO cname
      FROM pg_constraint c
      JOIN pg_class t ON t.oid = c.conrelid
     WHERE t.relname = 'acp_workspaces'
       AND c.contype = 'u'
       AND c.conkey @> ARRAY[
           (SELECT attnum FROM pg_attribute WHERE attrelid = t.oid AND attname = 'user_id'),
           (SELECT attnum FROM pg_attribute WHERE attrelid = t.oid AND attname = 'acp_host_id'),
           (SELECT attnum FROM pg_attribute WHERE attrelid = t.oid AND attname = 'cwd')
       ]::smallint[]
       AND array_length(c.conkey, 1) = 3
     LIMIT 1;
    IF cname IS NOT NULL THEN
        EXECUTE format('ALTER TABLE acp_workspaces DROP CONSTRAINT %I', cname);
    END IF;
END $$;

ALTER TABLE acp_workspaces DROP CONSTRAINT IF EXISTS acp_workspaces_user_id_acp_host_id_cwd_key;
ALTER TABLE acp_workspaces
    ADD CONSTRAINT acp_workspaces_host_cwd_key UNIQUE (acp_host_id, cwd);
