# ADR-003：Host-First 宿主自治机器主管架构

- **Status**: `accepted`（2026-12-05，经 Codex `gpt-6.2-astra` 与 Devin CLI `claude-fable-5-2-max` 双独立审阅修订）
- **Supersedes (partial)**: 取代 ADR-002 决策 4（短命回环代理仅打服务端）、决策 5（服务端 `supervisor_events` 轮询调度与纯无状态冷唤醒）、决策 6（仅 `post_message` 发言、静默丢弃最终文本）及第 3 节「否决热双轨」；保留决策 1（受管账号与 Scoped Token）、决策 2（`acp_host_grants` 团队授权与末位 Owner 保护）、决策 3（`crates/host-runtime` 共享库）。
- **Scope**: `crates/host-runtime/`、`crates/host-cli/`、`app/src-tauri/`、`server/`、`app/src/`

---

## 1. 背景与目标

`v0.11.1` 实机暴露出三个根本问题：
1. **本机 ↔ 本机多跳绕远**：桌面端与同进程内嵌宿主通信仍经服务端 WS + `LoopbackProxy` HTTP 回打，叠加跨国 FRP 隧道放大抖动，且断连时本机私聊不可用。
2. **过程黑盒与过激硬杀**：主管唤醒无实时步骤反馈；`brain_session` 未置 `running=true/run_id` 导致服务端 `matching_run` 丢弃全部流式帧；`agy acp` 继承本机全局 MCP（如 `mcp_magpie-memory_memory_search`）后触发 `policy_violation` 直接杀掉整轮唤醒并静默 `ack_events`；0 任务时无「主管推理」入口。
3. **代码膨胀与双份分叉**：Agent + 主管代码占全仓 48.6%，`app/src-tauri/src/acp_host/` 与 `crates/host-runtime/src/` 存在 7 个同名文件整份复制并已分叉，`host-runtime` 缺失 Tauri 侧执行安全闸与 RPC 处理。

**核心体验目标**：
- 日常尽量只在聊天窗与机器主管对话；左侧旧 `Agent` 页降级为**仅桌面本机、直读宿主 SQLite**（手机/Web 隐藏）。
- 预设**常用项目 / 扫描根目录**与**子代理身份（Subagent Identity）**（含 `Agent + Model + Thinking(off/low/medium/high/xhigh/max/raw) + 权限 + 读写模式 + 角色提示词 + 内置协作工具 + 自定义 MCP`）。
- 聊天内实时显示主管步骤条（含实际生效档位与明确报错），完成后收起，只留**主管最终回复 + 极简紧凑小标签**（移除大卡片）。
- 子代理后台运行时发新消息**主管立刻响应**，并行汇报自动引用原消息；权限审批以**紧凑审批条**直接呈现在主管聊天窗（不阻塞主管回合）。
- 右侧**「子代理」侧边栏**顶层直达主管当前状态与推理流，并可查看全部运行中/历史子代理的提示词、生效参数、实时输出、基线 Diff、追问与取消。
- **本机私聊零服务端往返且断网可用**（纯文本），联网后**回声驱动补传**；跨设备历史**仅同步主管聊天记录 + `subagent_refs` 摘要**，远程在线按需拉取/订阅子代理实时流，离线仅见摘要。
- 保留**群聊 `@主管`（按读者脱敏）**、**跨机异步委派**与**本地定时巡检**。
- 主管驱动演进路径 **`B → A`**：本期实现 **B（按 `conversation_id` 隔离的 ACP 常驻热进程池 + 冷启拼包底座）** 并保留极简 `SupervisorDriver` trait，后续补 **A（本机强模型直连 API 循环）**。

---

## 2. 实机 CLI 探针记录（2026-12-05，Windows 本机）

测试条件：`clientCapabilities = { fs: { readTextFile: false, writeTextFile: false }, terminal: false }`，`mcpServers = []`，空临时目录 `cwd`。

| 驱动 | 启动参数 | `initialize` | `session/new` | 思考档位 `configOption` | `mode` 选项 | 关键结论 |
| --- | --- | ---: | ---: | --- | --- | --- |
| **`agy acp`** | `--include-default-customizations=false` | 261 ms | 5,254 ms（`ok: true`） | `id=thought_level`, `cat=thought_level`, `["low","medium","high","xhigh"]` | `["default","accept-edits","auto","plan"]` | **保留 Google 登录态**且剥离默认全局插件/MCP；主管模式默认开启该参数 |
| **`codex-acp`** | 默认（位于 `%LOCALAPPDATA%\chat-acp-host\adapters\codex-acp`） | 545 ms | 4,930 ms（`ok: true`） | `id=reasoning_effort`, `cat=thought_level`, `["low","medium","high","xhigh","max","ultra"]` | `["read-only","workspace-write","agent","agent-full-access"]` | 原生支持 `max` / `ultra`；注意 `read-only` 仍可读盘，分级策略不是 OS 沙箱 |
| **`pi --mode rpc`** | `pi --mode rpc` | — | — | — | — | **不支持 MCP 注入与主管模式**；UI 按协议禁用 |

---

## 3. 三张冻结决策表

### 3.1 真相源归属表

| 数据/能力域 | 权威真相源 | 远程能否修改 | 同步/读取方式 |
| --- | --- | --- | --- |
| 普通聊天消息 / 主管消息 / `seq` / `subagent_refs` | **Server Postgres (`messages`)** | 成员按聊天权限 | WS 实时广播 + 断线按 `seq` 补齐；本机 SQLite 缓存待补传主管回复与最近 N 条上下文 |
| 主机身份、团队授权、Scoped Token | **Server Postgres (`acp_hosts`, `acp_host_grants`, `acp_host_tokens`)** | Owner 通过 REST | 连上 WS 与变更时推 `host_grants_sync`；宿主本地缓存（24h 短租约 + `grants_version`） |
| 主管路由/防环策略（`trigger_policy`, `allowed_sender_ids`, `notify_conv_ids`, `disabled_at`, `max_hop_depth`） | **Server Postgres (`supervisors`)** | Owner 通过 REST | 服务端 SQL 强校验；变更时推 `supervisor_config_sync` |
| 跨机委派账本（`hop_depth`, `visited_hosts`, 预算, 级联取消, 状态） | **Server Postgres (`supervisor_delegations`)** | 经服务端校验 | 宿主不可自报 `hop_depth`；服务端权威仲裁并下发目标宿主 |
| 审批多端仲裁与持久化消息（`supervisor_approvals` + `kind='supervisor_approval'`） | **在线：Server Postgres；纯离线 DM：本地 SQLite** | Owner / Operator | 先到先得条件更新 `WHERE status = 'pending'`；落败方收到明确 `already_resolved` |
| 常用项目、扫描根目录、本地 Agent、**子代理身份**、自定义 MCP | **Local Host SQLite** | **否**（含可执行 `cmd/env` 仅本机可改且走原生确认） | 桌面端 Tauri IPC 直读写；远程只读脱敏摘要 |
| 主管本地配置（`driver_kind`, `agent_id`, `model`, `thinking_level`, `profile_md`, `allowed_global_mcp_prefixes`, `isolate_default_customizations`, `warm_ttl_secs`, `warm_max_turns`, `max_parallel_subagents`, `max_blocked_tool_calls`, `approval_timeout_secs`） | **Local Host SQLite** | 只读查看（Owner 可本机改） | Tauri IPC 直读写 |
| 主管脑内推理（`brain_runs`, `brain_events`）与子代理完整输出（`subagent_runs`, `subagent_turns`, `subagent_events`） | **Local Host SQLite** | 仅追问/取消/审批 | 本机先落库再直推 IPC；远程在线时按 `acp_host_grants >= viewer` 经服务端 RPC + 限频流透传；离线仅见 `subagent_refs` 摘要 |
| 持久化「始终允许」规则（`permission_rules`） | **Local Host SQLite** | 否（审批时本机/Operator 可写入） | 键：`(identity_id, project_cwd, normalized_cmd)` |
| 定时巡检（`schedules`） | **Local Host SQLite** | 本机管理 | 宿主本机时钟驱动 `cron.rs`；离线时仅执行私聊/本地排队，错过触发执行一次补跑策略（`skip` 默认） |
| 旧 `Agent` 独立页（直连会话 `direct_sessions` / `direct_turns`） | **Local Host SQLite（仅桌面端）** | 否（手机/Web 隐藏 Tab） | Tauri IPC 直读写 |

### 3.2 新旧协议兼容矩阵

| 服务端 \ 宿主 | 旧宿主（无 `host_first_v1` 能力位） | 新宿主（`host_hello.capabilities` 含 `host_first_v1`） |
| --- | --- | --- |
| **旧服务端（v0.11.x）** | 旧行为 | 暂不保证混合使用；回声同步零新字段不会触发未知字段双执行 |
| **新服务端（v0.12.0+）** | 允许连上 WS，收到发给其主管的人类消息时**不静默**，每个会话冷却期内发一条可见提示「宿主版本过低，请升级至 v0.12.0+」 | 完整 Host-First 协议 |

### 3.3 显式移除功能清单

- `custom_http` 主管驱动
- `propose_memory` 与记忆人审提议路由/UI
- 外部事件入口 `POST /v1/supervisors/{id}/events`
- `update_plan`、`complete_task` 主管工具
- `followup_queue`
- 服务端 `run_survival` 重放缓冲与 `host_seq` 逐帧去重
- 服务端 `acp_turns` 逐帧持久化与云端/本地互斥快照转移（`server/src/acp/transfer.rs`、`app/src/acpLocalVault.ts`、`app/src/acpOverlay.ts`）
- 聊天内大卡片 `SupervisorTaskCard.tsx`（替换为普通消息上的紧凑 `subagent_refs` 小标签）
- 服务端旧主管轮询调度器（`server/src/supervisor/{dispatcher,drivers,context,cron,tools}.rs` 本机编排主体）
- `app/src-tauri/src/acp_host/` 重复的 7 个文件（在完成安全闸/RPC/门面/回调移植并通过安全对等测试后删除）

---

## 4. 数据库与迁移 `0053_host_first_supervisor.sql`

> **关键约束**：`server/src/backup.rs` 恢复校验要求 `备份表集合 ⊆ 当前表集合`，且 `storage_used` 与 `REFERENCED_FILES_SQL` 引用 `acp_attachments`。因此 **`0053` 只清测试数据、硬删 `supervisor_card` 消息，绝不 DROP TABLE 或 DROP COLUMN**。

- 清空测试表行：`DELETE FROM supervisor_events; DELETE FROM supervisor_tasks; DELETE FROM supervisor_schedules; DELETE FROM acp_turns; DELETE FROM acp_sessions; DELETE FROM acp_attachments; DELETE FROM acp_workspaces; DELETE FROM acp_agents;`（保留 `users`、普通会话/消息/附件、好友、`bots`、`acp_hosts`、`acp_host_grants`、`acp_host_tokens`、`supervisors` 结构完整；物理 `acp_attachments` 文件启动/迁移安全清理）。
- 硬删旧大卡片消息：`DELETE FROM messages WHERE kind = 'supervisor_card';`（沿用 `0035_drop_agents.sql` 先例）。
- 放宽 `messages.kind` 约束以纳入 `'supervisor_approval'`。
- 新增列与表（全部加入 `backup.rs` 的 `ADDITIVE_RESTORE_TABLES` 版本 `53`）：
  - `messages.subagent_refs jsonb`（可空，数组元素为 `SubagentRef`）
  - `messages.approval_id uuid`（可空，关联 `supervisor_approvals.id`）
  - `acp_hosts.grants_version bigint NOT NULL DEFAULT 1`
  - `acp_hosts.protocol_version int NOT NULL DEFAULT 1`
  - `supervisor_delegations`：服务端权威跨机委派账本（`id`, `parent_delegation_id`, `root_delegation_id`, `hop_depth`, `visited_hosts`, `source_host_id`, `target_host_id`, `source_supervisor_id`, `target_supervisor_id`, `conversation_id`, `requester_user_id`, `title`, `goal`, `repo_url`, `branch_or_commit`, `constraints_json`, `acceptance`, `state`, `result_summary`, `error_text`, `max_hops`, `idempotency_key UNIQUE`, `created_at`, `updated_at`）。
  - `supervisor_approvals`：服务端权威审批仲裁表（`id`, `host_id`, `supervisor_bot_id`, `conversation_id`, `message_id`, `subagent_run_id`, `identity_name`, `project_name`, `tool_kind`, `tool_title`, `command_preview`, `status CHECK IN ('pending','allow_once','allow_always','reject_once','reject_always','timed_out','cancelled')`, `decided_by_user_id`, `decided_by_name`, `expires_at`, `created_at`, `decided_at`）。
- 同步修复 `server/src/acp/routes.rs:325` `rotate_host_token` 谓词漏 `host_id` 的现网 Bug。
- 补 `v52 → v53` 备份恢复集成测试（`server/tests/it/backup.rs`）。

---

## 5. 本地 SQLite 存储（`crates/host-runtime/src/store.rs`）

- 路径：`host_data_dir()/host-runtime.db`，建库前先获取同目录文件独占锁 `host-runtime.lock`（防止桌面端双开或与 `chat-host` 并发抢库）。
- 建库 `PRAGMA`：`auto_vacuum = INCREMENTAL`（建库首条）、`journal_mode = WAL`、`foreign_keys = ON`、`busy_timeout = 5000`。
- 前向 schema 版本表 `schema_migrations(version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)`。
- 核心表：
  - `kv_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL)`（含 `supervisor_config`、`local_policy`、`trust_fingerprints`）
  - `grant_cache(user_id TEXT PRIMARY KEY, role TEXT NOT NULL, grants_version INTEGER NOT NULL, refreshed_at INTEGER NOT NULL, expires_at INTEGER NOT NULL)`（24h 短租约；注：本机物理接触同一 OS 用户 ≠ 远程沙箱，此缓存用于防同机换号与配合重连强验）
  - `local_agents(id TEXT PRIMARY KEY, preset TEXT, name TEXT, cmd TEXT, env_json TEXT, default_model TEXT, model_options_json TEXT, supports_mcp INTEGER, supports_supervisor INTEGER, created_at TEXT, updated_at TEXT)`
  - `scan_roots(id TEXT PRIMARY KEY, path TEXT UNIQUE, label TEXT, created_at TEXT)`
  - `projects(id TEXT PRIMARY KEY, name TEXT, path TEXT UNIQUE, description TEXT, is_favorite INTEGER, created_at TEXT, updated_at TEXT)`
  - `model_profiles`（存于 `entity_json(kind='model_profile')`：`id, name, description, agent_id, model, thinking_level, created_at, updated_at`；可被多个子代理共享复用，删除前事务校验无引用）
  - `subagent_identities(id TEXT PRIMARY KEY, name TEXT, description TEXT, agent_id TEXT, model TEXT, thinking_level TEXT, permission_policy TEXT, mode TEXT, use_worktree INTEGER, system_prompt TEXT, builtin_tools_json TEXT, custom_mcp_json TEXT, created_at TEXT, updated_at TEXT)`（权威数据存于 `entity_json(kind='identity')`，schema v2 扩展有序绑定 `profiles: [{ profile_id, preference }]` 并将主档镜像到旧单值列以兼容旧读端）
  - `brain_runs(id TEXT PRIMARY KEY, conversation_id TEXT, trigger_kind TEXT, source_client_msg_id TEXT, source_server_msg_id TEXT, status TEXT, resumed INTEGER, model TEXT, thinking_requested TEXT, thinking_actual TEXT, final_text TEXT, error_text TEXT, started_at TEXT, finished_at TEXT)`
  - `brain_events(id INTEGER PRIMARY KEY AUTOINCREMENT, run_id TEXT, conversation_id TEXT, seq INTEGER, kind TEXT, payload_json TEXT, created_at TEXT)`
  - `subagent_runs(id TEXT PRIMARY KEY, conversation_id TEXT, brain_run_id TEXT, source_client_msg_id TEXT, source_server_msg_id TEXT, identity_id TEXT, identity_name TEXT, agent_id TEXT, agent_name TEXT, preset TEXT, project_name TEXT, cwd TEXT, mode TEXT, use_worktree INTEGER, worktree_path TEXT, worktree_branch TEXT, baseline_commit TEXT, baseline_dirty_files_json TEXT, title TEXT, prompt TEXT, model TEXT, thinking_requested TEXT, thinking_actual TEXT, status TEXT, acp_session_key TEXT, summary TEXT, error_text TEXT, diff_json TEXT, elapsed_ms INTEGER, started_at TEXT, finished_at TEXT, updated_at TEXT)`
  - `subagent_turns(id TEXT PRIMARY KEY, run_id TEXT, seq INTEGER, role TEXT, status TEXT, payload_json TEXT, created_at TEXT, updated_at TEXT)`（由移植进 `host-runtime` 的事件→turn 归并器维护，供 `AcpTurnView` 直接渲染）
  - `approval_requests(id TEXT PRIMARY KEY, server_approval_id TEXT, conversation_id TEXT, subagent_run_id TEXT, identity_id TEXT, identity_name TEXT, project_name TEXT, cwd TEXT, tool_kind TEXT, tool_title TEXT, normalized_cmd TEXT, command_preview TEXT, status TEXT, decided_by TEXT, expires_at INTEGER, created_at TEXT, decided_at TEXT)`
  - `permission_rules(id TEXT PRIMARY KEY, identity_id TEXT, project_cwd TEXT, normalized_cmd TEXT, decision TEXT, created_at TEXT, UNIQUE(identity_id, project_cwd, normalized_cmd))`
  - `processed_messages(dedupe_key TEXT PRIMARY KEY, conversation_id TEXT, client_msg_id TEXT, server_msg_id TEXT, server_seq INTEGER, created_at TEXT)`
  - `pending_replies(id TEXT PRIMARY KEY, conversation_id TEXT, source_client_msg_id TEXT, reply_to_server_msg_id TEXT, reply_client_msg_id TEXT UNIQUE, content TEXT, subagent_refs_json TEXT, status TEXT, error_text TEXT, attempts INTEGER, created_at TEXT, updated_at TEXT)`（`status`: `waiting_echo | ready | synced | local_only`）
  - `tool_idempotency(key TEXT PRIMARY KEY, brain_run_id TEXT, tool_name TEXT, response_json TEXT, created_at TEXT)`
  - `schedules(id TEXT PRIMARY KEY, conversation_id TEXT, name TEXT, schedule_kind TEXT, interval_secs INTEGER, cron_expr TEXT, prompt TEXT, enabled INTEGER, max_runs INTEGER, run_count INTEGER, next_run_at TEXT, last_run_at TEXT, expires_at TEXT, created_at TEXT, updated_at TEXT)`
  - `direct_sessions` / `direct_turns`（供桌面端旧 `Agent` 页直连使用）
- **清理策略**：每会话保留最近 50 次 `subagent_runs` + 50 次 `brain_runs`，总量超 500 MB 时按最旧淘汰并执行 `PRAGMA incremental_vacuum`；**硬保护**运行中任务、未同步 `pending_replies`、待决 `approval_requests`。

---

## 6. 回声驱动同步协议（零新发信字段）

1. **桌面端发本机主管私聊（在线或离线，离线仅纯文本）**：
   - WebView 生成 UUIDv4 `client_msg_id`，复用现有 `ws.ts` localStorage outbox 发送（离线暂存，在线立即发）。
   - 同时调用 Tauri IPC `host_supervisor_send_local`。宿主校验 `grant_cache` 24h 短租约（`owner`/`operator`），写入 `processed_messages` 并立即唤醒本机主管，通过 `HostCallbacks` → Tauri event `host:event` 直推步骤条。
   - 主管产出的回复写入 `pending_replies(status = 'waiting_echo' | 'ready')`，并立刻发 `host:event` `supervisor_local_reply` 渲染到聊天窗。
2. **服务端持久转发（复用 `memberships.delivered_seq` 游标）**：
   - 人类发送给主管的消息（DM 任意非系统消息；群聊 `@主管` 且满足 `trigger_policy`；硬防环 `sender.account_kind = 'human'`）落库后，若宿主在线且含 `host_first_v1` 能力位，推送 `supervisor_inbox_msg`：
     `{ type, conversation_id, conv_type, message_id, seq, client_msg_id, sender_id, sender_username, sender_name, sender_host_role, content, reply_to_id, created_at }`
   - 宿主重连 `host_ready` 后，服务端自动补推所有 `seq > memberships.delivered_seq` 的未交付消息。
   - 宿主收到后：
     - **若 `client_msg_id` 已在 `processed_messages`**：**不重复唤醒**！绑定 `client_msg_id → message_id`，发 `supervisor_inbox_ack(conversation_id, seq)`，通知本地 WebView `message_id_bound` 消除重复气泡，并将所有等待该 `client_msg_id` 的 `pending_replies` 置 `ready` 经 **`POST /v1/host-runtime/messages`** 幂等发出（使用现有 `client_msg_id` + `reply_to_id`）。
     - **若未处理过**（手机/Web 远程或群聊 `@主管`）：写入 `processed_messages`，唤醒本机主管（期间经 `host_ws` 发瞬态 `supervisor_activity` 帧供远程端显示步骤条），发信后 ACK `delivered_seq`。
3. **永久失败 / 丢弃**：若 `POST /v1/host-runtime/messages` 返回 `403`/`404`（禁用、非好友、踢群）或用户丢弃本地待发消息（`host_supervisor_discard_local`），将依赖的 `pending_replies` 标 `local_only` 并通过 `host:event` 提示。
4. **宿主发信端点**（`Authorization: Bearer <host_token>`，严格限定只能以本机 `supervisor.bot_user_id` 发言，成员校验 + 每分钟 60 条限流）：
   - `POST /v1/host-runtime/messages`：`{ conversation_id, client_msg_id, content, reply_to_id?, subagent_refs? }`
   - `POST /v1/host-runtime/approvals`：创建 `supervisor_approvals` 与 `kind='supervisor_approval'` 紧凑消息
   - `POST /v1/host-runtime/approvals/{id}/resolve`：宿主侧超时/本地决策同步回写（先到先得）
   - `POST /v1/host-runtime/delegations` / `POST /v1/host-runtime/delegations/{id}/complete` / `cancel`：跨机委派权威接口

---

## 7. `post_message`、工具能力切分、安全与热进程池（B）

- **`post_message` 自动回复兜底（修订 ADR-002 决策 6）**：
  - 聊天触发的回合正常结束且本轮未向来源会话调用 `post_message` → 引擎自动将最终文本发出（>4000 字按段落拆分最多 5 条）并附本轮关联的 `subagent_refs`。
  - 本轮已调用过 `post_message` → 最终文本仅入 `brain_runs`。
  - 定时/后台回合未调用 → 静默完成。
  - 异常/超时/连续策略拦截中止 → 一律发出可见错误行。
- **`LocalToolExecutor` 三能力切片**：
  - `ReadOnlyCapability`：`list_capabilities`（兼容 `get_capabilities`；非 `viewer` 对 `agents`/`profiles`/`identities` 脱敏）、`list_identities`（兼容 `get_identities`；实时返回子代理身份、有序 `ModelProfile` 列表与 `preference`，非 `viewer` 返回 403）、`find_projects`（仅检索预建索引 + 扫描根，规范化路径校验、跳点目录与 `.chat-worktrees`、阻断敏感目录；群聊无主机授权者按脱敏裁剪）、`get_subagent`、`read_subagent_output`（兼容 `get_task_turns`；运行中返回 `"still_running: 请结束本轮等待完成唤醒"` 并限频防原地轮询）、`read_subagent_diff`（兼容 `get_task_diff`）。
  - `ExecutionCapability`：`dispatch_subagent`（兼容 `dispatch_worker`；支持 `identity_id / identity_name / profile_id / profile_name / no_fallback / project_id / cwd / mode / use_worktree / title / prompt`，传入身份时禁止裸 `agent_id / model / thinking_level` 覆写，查不到身份返回 400；**立即异步返回**；单 `run_id` 内多 attempt 自动回退且 `write` 模式仅无副作用前回退；扫描根新发现目录首次用于 `write` 身份需审批确认）、`followup_subagent`（兼容 `followup_worker`；已有 `acp_session_key` 按 `run.agent_id` 快照续聊，不跨 Harness 回退）、`cancel_subagent`（兼容 `cancel_task`）、`schedule_wakeup`、`delegate_supervisor`。
  - `MessagingCapability`：`post_message`、`request_approval`（**非阻塞**，立即返回 `{ approval_id, status: "pending" }`）。
- **工具幂等账本**：热池崩溃降级冷启重试 1 次时，按 `(brain_run_id, tool_name, canonical_args_hash)` 直接回放已执行副作用（`dispatch_subagent` / `post_message` / `delegate_supervisor`），不重复派活或刷屏。
- **分级策略与隔离**：
  - `agy` 主管模式默认追加 `--include-default-customizations=false`；
  - `fs/*` / `terminal/*` 硬拒绝并立即输出可见步骤错误；
  - 第三方 MCP 按 `allowed_global_mcp_prefixes` 放行，未放行返回 `reject_once`（ACP 权限应答无文本通道，引导语写入 prompt）并在步骤条显式提示「已拦截工具 XXX」，连续拦截达 `max_blocked_tool_calls`（默认 5）才中止并输出可见错误。
- **B：ACP 常驻热进程池（`Connection / Session / Turn` 三层）**：
  - 按 `conversation_id` 隔离进程（私聊独立、每个群独立）；
  - 空闲 TTL 默认 15 分钟回收、每 20 轮滚动重建；冷启拼包器包含「L0 `profile_md` + 常用项目摘要 + 最近 16 条来源会话消息 + 活跃/最近子代理账本 + 本轮触发事件」，子代理身份与档位偏好改由主管调用 `list_identities` 实时查询（配置变更后通过内存 `config_version` 在热会话提示刷新）；
  - Windows 使用 **Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`)** 托管全部常驻与子代理进程树 + `host-pids.json` 启动清扫，杜绝托盘退出或自动更新遗留孤儿进程；
  - 极简 `SupervisorDriver` trait（`execute_turn` / `invalidate_session`），本期实现 `AcpWarmDriver`（B），后续直接挂 `DirectApiDriver`（A）。
- **写隔离**：`read` 身份同目录自由并发；`write` 身份默认**同目录串行写锁 + 运行前 Git/文件基线快照**（Diff 仅展示本轮新增变更，不混入用户未提交改动）；`use_worktree = true` 作为显式选项（带进程内锁、跳扫描、支持清理与合回）。
- **IPC 安全**：桌面端配置 Agent `cmd/env` 或身份 `custom_mcp_servers` 走原生确认弹窗（`ExecGate`）；触发运行时 IPC 仅传 `identity_id` / `agent_id` / `project_id`，不接受 WebView 裸传可执行命令。

---

## 8. `SubagentRef` 轻量小标签与前端/远程契约

```ts
export interface SubagentRef {
  run_id: string;
  host_id: string;
  identity_name: string;   // 群聊无权限者脱敏为 "子代理"
  agent_name: string;      // 脱敏为 ""
  project_name: string;    // 脱敏为 ""
  title: string;           // 脱敏为 "子代理任务"
  model?: string;          // 脱敏省略
  thinking_requested?: string;
  thinking_actual?: string;
  status: "pending" | "running" | "waiting_approval" | "completed" | "failed" | "cancelled" | "timed_out";
  elapsed_ms?: number | null;
  can_drill_down: boolean; // 服务端按 viewer >= Viewer 动态水合
}
```

- **瞬态活动帧 `WsOut::SupervisorActivity`**（不落库，约 10s 心跳续期/自动过期）：
  `{ type: "supervisor_activity", conversation_id, supervisor_bot_id, run_id, phase, label, detail?, is_error?, ts }`
- **远程按需查看 & 限频流透传**：
  - `GET /v1/supervisors/{id}/subagents?conversation_id=...` → 服务端校验 `HostRole::Viewer` → `call_host_rpc("subagent_list", ...)`（宿主离线返回 `host_online: false`）
  - `GET /v1/supervisors/{id}/subagents/{run_id}` → `call_host_rpc("subagent_detail", ...)`
  - `GET /v1/supervisors/{id}/brain?conversation_id=...` → `call_host_rpc("brain_history", ...)`
  - `POST /v1/supervisors/{id}/subagents/{run_id}/cancel` / `followup` → 校验 `HostRole::Operator` → `call_host_rpc`
  - `POST /v1/supervisor-approvals/{id}/resolve` → 校验 `HostRole::Operator` → 服务端条件更新 `WHERE status = 'pending'`（先到先得，落败返回 `409` + 已处理者信息）→ 广播 `approval_updated` + 转发宿主
  - WS 订阅 `WsIn::SubagentSubscribe { host_id, run_id, after_seq? }` / `SubagentUnsubscribe { host_id, run_id }` → 宿主侧**先落 SQLite，再按 100ms 合并限频向订阅者扇出**，永不反压执行协程。

---

## 9. 纵切片交付顺序（分支 `feat/host-first-supervisor`）

1. **Slice 1**：安全移植（`ExecGate` / `TrustStore` / RPC / `HostCallbacks` / 事件→turn 归并器）→ 删 Tauri 7 重复文件 → SQLite WAL + 独占锁 → 迁移 `0053`（清数据不删表）+ 修 `rotate_host_token` → 本地控制面（`LocalToolExecutor`、`find_projects`、子代理身份、`thinking_level` 含 `max/xhigh` 与实际生效档位、自定义 MCP 注入、冷启拼包器、`post_message` 自动兜底、同目录写锁+基线快照）。
2. **Slice 2**：`acp_client` 三层重构（`Connection / Session / Turn`）+ 按 `conversation_id` 隔离的热进程池（B）+ `SupervisorDriver` trait + Windows Job Object + 工具幂等账本 + `agy --include-default-customizations=false` 与分级策略。
3. **Slice 3**：服务端瘦身 + `host_token` 发信/审批/委派端点 + `subagent_refs` 按读者脱敏水合 + 远程按需 RPC & 限频流透传 + 瞬态 `supervisor_activity` 帧 + `host_grants_sync` + `host_first_v1` 能力位门控。
4. **Slice 4**：离线私聊 + 回声驱动同步（`delivered_seq` + `processed_messages` + `pending_replies`）+ `local_only` 降级 + Outbox 保护型自动清理。
5. **Slice 5**：群聊 `@主管` + 服务端权威 `supervisor_delegations` + 本地 `cron.rs` + 前端完整 UI（步骤条、极简小标签、紧凑审批条、右侧「子代理」栏含顶层主管推理、常用项目与「子代理身份」配置、仅桌面本地 `Agent` 页）+ `ci.yml` 增加 `windows-latest` + `CONTEXT.md` + `v0.12.0` + WSL 实机测试 + Devin `claude-fable-5-2-max` 终审。
