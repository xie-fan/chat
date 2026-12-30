-- 0065: 个人 Agent 异步派发状态、主人审批绑定与离线重连核对字段（纯增量迁移，兼容旧备份）。

ALTER TABLE agent_operations
    ADD COLUMN dispatch_state text NOT NULL DEFAULT 'idle'
        CHECK (dispatch_state IN ('idle', 'dispatching', 'accepted', 'uncertain', 'awaiting_reconcile')),
    ADD COLUMN dispatch_conn_id uuid NULL,
    ADD COLUMN dispatch_instance_id uuid NULL,
    ADD COLUMN dispatch_restore_epoch bigint NULL,
    ADD COLUMN dispatch_started_at timestamptz NULL,
    ADD COLUMN queued_while_offline boolean NOT NULL DEFAULT false,
    ADD COLUMN approval_id uuid NULL,
    ADD COLUMN approval_status text NULL
        CHECK (approval_status IS NULL OR approval_status IN ('pending', 'approved', 'rejected')),
    ADD COLUMN approval_decided_by uuid NULL REFERENCES users(id) ON DELETE SET NULL,
    ADD COLUMN approval_decided_at timestamptz NULL,
    ADD COLUMN reconcile_status text NULL
        CHECK (reconcile_status IS NULL OR reconcile_status IN ('pending', 'continued', 'adjusted', 'completed')),
    ADD COLUMN reconcile_reason text NULL
        CHECK (reconcile_reason IS NULL OR char_length(reconcile_reason) BETWEEN 1 AND 64),
    ADD COLUMN reconcile_event_id uuid NULL;

CREATE UNIQUE INDEX uq_agent_operations_approval_id
    ON agent_operations(approval_id)
    WHERE approval_id IS NOT NULL;

CREATE INDEX idx_agent_operations_dispatchable
    ON agent_operations(status, dispatch_state, task_id, seq)
    WHERE status IN ('queued', 'running', 'waiting');

CREATE INDEX idx_agent_operations_dispatch_conn
    ON agent_operations(dispatch_conn_id)
    WHERE dispatch_state = 'dispatching';

CREATE INDEX idx_agent_operations_reconcile_event
    ON agent_operations(reconcile_event_id)
    WHERE reconcile_event_id IS NOT NULL;
