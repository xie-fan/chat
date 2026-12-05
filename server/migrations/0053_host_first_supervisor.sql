-- ADR-003 Host-First Supervisor migration.
-- Remove legacy orchestration/test state while preserving user and chat data.
DELETE FROM supervisor_events;
DELETE FROM supervisor_tasks;
DELETE FROM supervisor_schedules;
DELETE FROM acp_turns;
DELETE FROM acp_sessions;
DELETE FROM acp_attachments;
DELETE FROM acp_workspaces;
DELETE FROM acp_agents;
DELETE FROM messages WHERE kind = 'supervisor_card';

DO $$
DECLARE cname text;
BEGIN
  FOR cname IN
    SELECT c.conname FROM pg_constraint c
    JOIN pg_class t ON t.oid = c.conrelid
    WHERE t.relname = 'messages' AND c.contype = 'c'
      AND pg_get_constraintdef(c.oid) ILIKE '%kind%'
      AND pg_get_constraintdef(c.oid) NOT ILIKE '%supervisor_approval%'
  LOOP
    EXECUTE format('ALTER TABLE messages DROP CONSTRAINT %I', cname);
  END LOOP;
END $$;

ALTER TABLE messages ADD COLUMN IF NOT EXISTS subagent_refs jsonb;
ALTER TABLE messages ADD COLUMN IF NOT EXISTS approval_id uuid;
ALTER TABLE acp_hosts ADD COLUMN IF NOT EXISTS grants_version bigint NOT NULL DEFAULT 1;
ALTER TABLE acp_hosts ADD COLUMN IF NOT EXISTS protocol_version int NOT NULL DEFAULT 1;

CREATE TABLE IF NOT EXISTS supervisor_delegations (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  parent_delegation_id uuid REFERENCES supervisor_delegations(id) ON DELETE SET NULL,
  root_delegation_id uuid NOT NULL,
  hop_depth int NOT NULL DEFAULT 0,
  visited_hosts jsonb NOT NULL DEFAULT '[]'::jsonb,
  source_host_id uuid NOT NULL REFERENCES acp_hosts(id) ON DELETE CASCADE,
  target_host_id uuid NOT NULL REFERENCES acp_hosts(id) ON DELETE CASCADE,
  source_supervisor_id uuid NOT NULL REFERENCES supervisors(bot_user_id) ON DELETE CASCADE,
  target_supervisor_id uuid NOT NULL REFERENCES supervisors(bot_user_id) ON DELETE CASCADE,
  conversation_id uuid REFERENCES conversations(id) ON DELETE CASCADE,
  requester_user_id uuid REFERENCES users(id) ON DELETE SET NULL,
  title text NOT NULL,
  goal text NOT NULL,
  repo_url text,
  branch_or_commit text,
  constraints_json jsonb NOT NULL DEFAULT '{}'::jsonb,
  acceptance text,
  state text NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','running','completed','failed','cancelled')),
  result_summary text,
  error_text text,
  max_hops int NOT NULL DEFAULT 3,
  idempotency_key text UNIQUE,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS supervisor_delegations_source_idx ON supervisor_delegations(source_host_id, created_at);
CREATE INDEX IF NOT EXISTS supervisor_delegations_target_idx ON supervisor_delegations(target_host_id, state);
CREATE INDEX IF NOT EXISTS supervisor_delegations_conversation_idx ON supervisor_delegations(conversation_id, created_at);

CREATE TABLE IF NOT EXISTS supervisor_approvals (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  host_id uuid NOT NULL REFERENCES acp_hosts(id) ON DELETE CASCADE,
  supervisor_bot_id uuid NOT NULL REFERENCES supervisors(bot_user_id) ON DELETE CASCADE,
  conversation_id uuid REFERENCES conversations(id) ON DELETE CASCADE,
  message_id uuid REFERENCES messages(id) ON DELETE SET NULL,
  subagent_run_id text NOT NULL,
  identity_name text NOT NULL,
  project_name text NOT NULL DEFAULT '',
  tool_kind text NOT NULL,
  tool_title text NOT NULL,
  command_preview text NOT NULL,
  status text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending','allow_once','allow_always','reject_once','reject_always','timed_out','cancelled')),
  decided_by_user_id uuid REFERENCES users(id) ON DELETE SET NULL,
  decided_by_name text,
  expires_at timestamptz,
  created_at timestamptz NOT NULL DEFAULT now(),
  decided_at timestamptz
);
CREATE INDEX IF NOT EXISTS supervisor_approvals_host_status_idx ON supervisor_approvals(host_id, status, expires_at);
CREATE INDEX IF NOT EXISTS supervisor_approvals_conversation_idx ON supervisor_approvals(conversation_id, created_at);
CREATE INDEX IF NOT EXISTS supervisor_approvals_message_idx ON supervisor_approvals(message_id);

