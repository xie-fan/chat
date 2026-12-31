-- 0066: 个人 Agent 全局默认 Harness 入口（纯增量迁移，兼容旧备份）。

ALTER TABLE personal_agents
    ADD COLUMN default_harness text NOT NULL DEFAULT 'auto'
        CHECK (default_harness IN ('auto', 'antigravity', 'codex', 'pi', 'deepseek', 'claude'));
