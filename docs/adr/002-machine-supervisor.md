# ADR-002：每台机器的主管 Agent（Machine Supervisor Agent）

- **Status**: `accepted`（2026-12-04，P0 实机 ACP MCP 探针通过，详见第 5 节实测记录）
- **Scope**: 服务端（`server/`）、客户端桌面壳（`app/src-tauri/`）、共享宿主运行时（`crates/host-runtime/`）与未来无头二进制（`crates/host-cli/`）
- **前提说明**：本项目处于新功能开发阶段，实现前下列既有代码、表结构与协议细节仍可随 P0 探针结果调整。

> _部分取代 ADR-001 §13（去掉 Agent，改用 webhook bot）：值得重开是因为 `0042_acp_workspace.sql` 已重新引入 ACP Agent Workspace 作为本地执行层，但聊天系统与 ACP 工作区完全割裂；本次不废弃现有 Bot / OpenAPI 体系，且以“最小 4 张表 + 严格分期 + 闸门验收”防止重演 v1 代码量过半而被整体删除的教训。_

---

## 1. 背景与决策动因

当前存在两套割裂的能力：
1. **聊天域（DM / Group / Bot）**：具备联系人身份、`@` 提及、多人协同、推送通知与单调 `seq` 同步，但感知不到 ACP 工作区。
2. **ACP Agent Workspace（`@Host → Working Directory (cwd) → Session`）**：具备流式过程、Git Diff、四态工具审批与多 CLI 驱动，但每个 `Session` 强绑单一 `cwd`、按单个 `user_id` 强隔离，且 `mcpServers` 硬编码为空 `[]`。

目标是在**每台受控机器（`@Host`）**上设立一个**主管（Supervisor）身份的 Agent**：
- 用户在 `DirectConversation (DM)` 或 `GroupConversation (Group)` 中与主管对话，主管在后台将具体任务派发给本机 ACP Worker；
- 有权限的用户可在客户端侧栏/抽屉中实时查看派发过程，并钻取进入 Worker 的完整 ACP 对话、流式输出、Diff 与审批；
- 支持未来出现**无单一主人、归团队/组织所有**的机器；
- 一期先复用 ACP CLI 驱动主管，同时为后期接入**自研 Agent / 轻量 LLM API 编排器**预留稳定接缝；
- 主管运行时**内嵌在桌面客户端内一起运行**，同时未来支持**无 GUI 依赖的服务器无头运行**；
- 现阶段仅按**服务端在线模式**设计（不要求 `Local-Only` 离线兼容）。

### 依赖核实的既有代码事实（基线 `v0.10.2`）
1. `acp_hosts` 等 ACP 表与 `/v1/acp/*` 鉴权全部按单一 `user_id` 过滤（`server/migrations/0042_acp_workspace.sql`、`server/src/acp/routes.rs`）。
2. 无头 `--acp-host` 配对接口当前签发主人完整 `access_token` / `refresh_token`（无 scope 限制，`server/src/acp/routes.rs:205-212`）。
3. 桌面端宿主身份跟随 UI 当前登录账号，Multi-Account Switcher 切号会先停宿主再重连（`app/src/App.tsx:48-75`）。
4. ACP 子进程每轮 `session/prompt` 结束后即执行 `kill_child_tree`；下轮尝试 `session/resume` / `session/load`，失败时静默回退 `session/new`；三处 `mcpServers` 均硬编码 `[]`（`app/src-tauri/src/acp_host/acp_client.rs:242-250, 857-903`）。
5. Run 寿命绑定在宿主 WS 上，断连即取消全部运行中 prompt 并结算为未运行（`app/src-tauri/src/acp_host/mod.rs:1075-1078`、`server/src/acp/host_ws.rs:249-265`）。
6. `bots.rs` 的 `dispatch()` 写死 `s.bot_owner_id IS NULL`，Bot 发出的消息永不触发任何 Bot（`server/src/api/bots.rs:590`）。
7. `bootstrap` 一次返回全部 turns 且事件向用户全部连接全量广播（`server/src/acp/mod.rs:763-768`）。
8. `chat-app` 二进制在 Linux 链接 `libwebkit2gtk-4.1` 等桌面库，在 Windows release 启用 `#![windows_subsystem = "windows"]`（`app/src-tauri/src/main.rs:1`）。
9. 历史 v1 Agent 的 A13（MCP 注入与调用凭据）、A14（互调与级联取消）及假 ACP agent 测试接缝保留在删除提交 `9ef1c9b` 之前的 git 历史中，可按需参考回收。

---

## 2. 核心架构决策

### 决策 1：身份与凭据——有主的受管账号 + 宿主专用 Scoped Token
- **聊天身份**：每台机器的主管是 `users` 表中的一行受管账号（新增 `account_kind`：`human | bot | supervisor`），拥有全局唯一 `@username`、头像、好友/群成员关系、主管徽章以及跟随宿主连接状态的 `Presence`。
- **禁止密码登录**：`supervisor` 不能以普通用户身份密码登录、不开放完整用户 API。
- **凭据最小化**：机器上只存放**宿主专用 scoped token**（仅允许建立指定 `host_id` 的 `role=host` WS、上报该主机运行事件、以该机主管身份调用工具接口），**无法读取任何真人用户的私聊或操作其他主机**。现存无头宿主持有的完整用户 JWT 一并替换。
- **桌面端凭据解耦**：桌面端宿主凭据独立保存在 Rust 侧本地存储，不再绑定 WebView 当前登录账号；UI 切换账号不会停止或断开本机宿主。

### 决策 2：团队级数据归属与授权——以 `acp_hosts` 为根聚合 + `acp_host_grants`
按未来会出现**无单一主人、归团队/组织所有的机器**设计，但不新建平行的 `principals` 表去重写聊天外键：
- `acp_hosts` 以自身 `host_id` 为唯一根标识（不再依赖 `UNIQUE(user_id, install_id)`）。
- 新增 **`acp_host_grants(host_id, user_id, role, created_at)`**，`role ∈ {'owner', 'operator', 'viewer'}`：
  - **个人主机**：创建/配对时自动插入 1 条 `(host_id, creator, 'owner')`；存量 `acp_hosts.user_id` 通过单条 SQL 迁移回填为 `owner`。
  - **团队主机**：可挂多个 `owner`、`operator`、`viewer`，支持**末位 `owner` 保护**（不可移出最后一个 `owner`，管理员 `admin` 仅作极端恢复兜底）。
- **角色权限矩阵**：
  - `viewer`：只读任务、ACP `turns`、Diff、附件。
  - `operator`：派活、追问、取消、回复权限审批。
  - `owner`：增删改 Agent（含 `env_json`）、修改 `HOST.md` 与 `trigger_policy`、管理 `acp_host_grants`、轮换宿主凭据、解绑主机。`acp_agents.env_json` 对 `viewer` / `operator` 始终脱敏。
- **鉴权收敛**：散落的 `user_id` 过滤统一收敛到 `server/src/acp/authz.rs` 三个 helper（`require_host_role`、`require_session_role`、`host_grant_users`）；WS 事件按授权且**已订阅该 `session_id`** 定向推送。
- **配额与禁用联动**：`supervisors` 记录 `created_by_user_id`（审计）与可空 `billing_user_id`（个人机计入主人 `StorageQuota`，团队机置 `NULL` 走主机/全局配额）。仅当主机**所有 `owner` 均处于 `Disabled` 状态**时自动暂停派活。

### 决策 3：桌面内嵌 + 无头共享运行时——Rust Workspace 拆出 `host-runtime`
- **`crates/host-runtime`**（零 `tauri` / GUI 依赖）：承载 Host WS 循环、scoped token 续期、ACP / Pi 驱动、本机权限规则引擎、短命回环代理与 MCP stdio bridge 逻辑；桌面 UI 回调抽象为 `HostCallbacks` trait。
- **`app/src-tauri`（桌面端内嵌）**：直接依赖并内嵌 `host-runtime`，随客户端启动、关窗驻留托盘、支持开机自启。
- **`crates/host-cli`（未来无头 `chat-host`）**：薄 `main.rs` 包装同一个 `host-runtime`，无 WebKitGTK / WinRT / Cocoa 依赖，日志直出 `stdout`/`stderr`，便于 `systemd` / Docker / GPU 节点运行。
- **附带收益**：纯 Rust 单元测试 `cargo test -p host-runtime` 在 Windows 下不再受 Tauri/ComCtl32 manifest（`0xc0000139`）阻塞。

### 决策 4：驱动无关接缝——`SupervisorDriver` + `/v1/supervisor-tools/*`
为后期无缝接入自研 Agent 或轻量 LLM API 编排器，控制面不感知主管底层实现，契约仅包含：
1. **输入 `WakeupPacket`**：`wakeup_id`、短时唤醒凭据、`context_pack`（结构化 JSON）、预算与截止时间。
2. **工具接口 `/v1/supervisor-tools/*`（HTTP JSON）**：
   - `list_capabilities`（列出工作区、Agent、活跃写租约）
   - `dispatch_worker` / `followup_worker` / `cancel_task`
   - `get_task` / `read_worker_turns`（分页与字节上限） / `read_worker_diff`（按文件截断）
   - `update_plan`（将下一步计划写回 L1 账本）
   - `post_message`（显式向聊天发消息，见决策 6）
   - `schedule_wakeup`（P4：预约定时/延迟唤醒）
   - `delegate_supervisor`（P6：跨机异步委托）
3. **输出 `WakeupResult`**：`acked | failed | policy_violation` 与可选用量统计。

**一期 ACP CLI 驱动的隔离与安全实现**：
- **仅使用 MCP stdio**：主管工具通道通过内置 `--mcp-bridge` 暴露 MCP stdio；**禁止把 `supctl` CLI 暴露给主管**（调 CLI 需放开终端，与禁终端直接矛盾；`supctl` 仅作人工调试与测试入口）。
- **短命回环代理**：宿主每次唤醒开设单次有效的本机回环代理（`127.0.0.1` / 命名管道 / Unix socket），唤醒结束即销毁；`--mcp-bridge` 仅连该代理，**长期宿主 token 绝不进入 Agent 可见环境变量或 Prompt**。
- **三层叠加禁用自带工具**（防主管绕过 Worker 亲自动手改代码）：
  1. 宿主对主管会话不暴露 `fs` / `terminal` 能力，除调度工具外的权限请求一律拒绝；
  2. 设为驱动最严会话模式，`cwd` 固定为主管专用空目录；
  3. 服务端一旦收到非调度工具的 `tool_call`，立即终止本轮并记 `policy_violation`（事后绊线）。
- **ACP CLI 准入三闸门**（全过才作一期默认驱动，否则直接切换轻量 API 循环）：
  1. `session/new` 传入 stdio MCP 时工具可见、可调用；
  2. 自带读写与终端工具可关闭或限制为只读；
  3. 外部原型中稳定派活，不自己修改代码。
- **后期自研 Agent 接入方式**：直接调用 `/v1/supervisor-tools/*`（可运行在服务端进程内或宿主机本地），通过 `supervisors.driver_kind` 与 `driver_config` 切换，**DB 表、上下文拼包、侧栏 UI、Worker 调度与权限逻辑零改动**。

### 决策 5：最小控制面与 L0–L3 无状态冷唤醒
控制面仅维护 **4 张新表**（P4 增定时表 `supervisor_schedules`），不建独立的 `task_projection` 或通用事件总线表：

| 表 | 关键字段 | 职责 |
|---|---|---|
| `acp_host_grants` | `host_id`、`user_id`、`role`（`owner`/`operator`/`viewer`）、`created_at` | 主机多用户/团队授权（含末位 `owner` 保护） |
| `supervisors` | `bot_user_id`、`host_id`、`created_by_user_id`、`billing_user_id`（nullable）、`driver_kind`、`driver_config`、`trigger_policy`（默认 `owner_only`）、`notify_conv_ids`、`profile_md`、`profile_version`、`disabled_at` | 主管本体配置、驱动选择与 L0 档案 |
| `supervisor_tasks` | `id`、`parent_task_id`、`root_task_id`、`hop_depth`、`supervisor_bot_id`、`conversation_id`、`source_msg_seq`、**`origin_prompt`（逐字原话）**、`plan_json`、`state`、3 个期限（硬超时 / 无活动 / 审批等待）、`budget_json`、`cancel_reason`、`acp_session_id`、`run_id`、`handover_json`、`correlation_id`、`visited_hosts`、`idempotency_key` | **L1 权威任务账本** |
| `supervisor_events` | `id`、`supervisor_bot_id`、`seq`（单调）、`conversation_id`、`root_task_id`、`event_type`、`payload`、`dedupe_key`（唯一）、`wake_required`、`lease_owner`、`lease_until`、`attempts`、`acked_at` | 只追加事件表，兼作至少一次投递的唤醒 Outbox |

存量轻量扩展：`users.account_kind`、`acp_sessions(origin, task_id)`、`acp_workspaces` 写租约（Workspace Lease）。

**L0–L3 上下文分层**：
- **L0（机器档案）**：服务端版本化存储主人维护的 `profile_md`（`HOST.md`，有大小上限）；工作区与 Agent 清单由 `acp_workspaces` / `acp_agents` 实时生成。**一期禁止 Agent 自动写入 `MEMORY.md`**（防群聊或代码内容造成持久化提示词注入；后续若开放须走“主管提议、主人确认”）。
- **L1（任务账本）**：唯一真相源；主管每轮结束必须更新 `plan_json`。换模型、换驱动或重启天然不失忆。
- **L2（主管对话域——一期纯无状态冷唤醒）**：不建独立存储，按 `(supervisor_bot_id, conversation_id)`（可选 `root_task_id` 作取数范围）隔离。由于当前 ACP 每轮本就新建子进程，冷唤醒不多付进程冷启动成本，只增加上下文包 token。五步唤醒协议：
  1. 状态迁移与 `supervisor_events` 在**同一 DB 事务**写入；
  2. 按 `(supervisor_bot_id, conversation_id)` 经行级租约串行领取（不用内存锁），短窗口内合并多条未确认事件；
  3. 服务端按固定预算纯函数拼包：`L0 档案 + 来源会话最近 N 条消息 + 该会话账本视图 + 本批事件`（记录覆盖 seq、模型、时间、输入哈希）；
  4. 启动新会话执行主管并写回计划；
  5. `ack` 本批事件；未确认则重投，**派活幂等键由服务端按事件批次与参数哈希生成**。
  *(若后续需要滚动摘要，仅作可丢弃的派生缓存，始终从原始记录重算，禁止“摘要的摘要”。)*
- **L3（Worker 原始上下文）**：保留在 `acp_turns`；Worker 保留热续聊，但宿主**必须显式回报 `resumed` 或 `new`**，若新开由控制面自动注入上次交接包。交接包**事实字段由宿主/服务端确定性抽取**（状态、分支、commit、diffstat、命令退出码、测试结果、耗时），叙述字段由 Worker 按模板补充。

### 决策 6：ACP 主动发消息契约
因 ACP 协议不存在脱离 `session/prompt` 的反向推送，主动发消息由 **MCP 工具 + `supervisor_events` 唤醒源** 协同完成：
- **主管主动发信（`post_message`）**：
  - **显式唯一通道（防双重刷屏）**：**只有显式调用 `post_message` 才写入聊天 `messages`**；主管的最终 `agent_message_chunk` 仅保存在内部推理/审计抽屉。巡检正常时不调用 `post_message` 即静默结束。
  - **目标会话白名单**：聊天消息触发的唤醒，默认锁定 `target = source_conversation_id`（防提示词注入跨群泄密）；后台/定时/巡检触发的唤醒，仅允许发往 `supervisors.notify_conv_ids` 中由 `owner` 显式授权的会话。
  - **限流与幂等**：单次唤醒限制 `max_messages_per_wakeup`（默认 5），服务端按 `(wakeup_id, call_seq/content_hash)` 去重；发附件时宿主校验路径位于允许的 `cwd`/worktree 内，拦截 `.env` 等敏感文件。
- **无人说话时唤醒（P4 `schedule_wakeup` + 外部事件）**：
  - 定时任务存 `supervisor_schedules`，到点写入 `timer_fired` 事件唤醒主管；强制限制单主管活跃数上限（如 20）、最小间隔（≥ 1 分钟）与 TTL，支持 `owner` 在侧栏查看/暂停/删除。
  - `host-runtime` 预留本地 `emit_event` 入口，供本机 CI/监控脚本触发告警唤醒。
- **Worker 侧范围（已确认）**：
  - **主管派出的 Worker 不得直发群聊/聊天**，仅暴露受限工具 **`report_progress(kind: milestone | question | blocker, summary)`**：`milestone` 静默更新任务卡片进度，`question` / `blocker` 立即写 `supervisor_events` 唤醒主管汇总转达。

### 决策 7：监控、权限代批与跨机协作红线
- **监控**：纯服务端 DB 状态机 + 定时扫描（硬超时、无活动超时、审批等待超时），不做常驻空等 LLM 进程；每个 `root_task_id` 设最大唤醒次数与最大 Worker 数防自激。
- **权限代批**：**模型不做放行决定**。
  - 规则层在宿主本机执行（远程只能收紧），按完整 `argv` 匹配白名单（收紧 `permission.rs` 仅取首 token 缓存），排除管道/重定向/子 shell 及 `.git/`、`.env`、CI、`AGENTS.md`、hooks。
  - 模型层仅基于工具调用的结构化字段生成风险摘要，且**只能升级为人审、不能降级放行**。
  - 审批令牌绑定主管、任务、Session、`run_id`、工具参数哈希与过期时间；超时默认拒绝。
  - 承认权限请求通道并非真正安全边界（部分 CLI 默认自批），真正隔离依赖 `git worktree`、OS 用户或容器。
- **跨机协作**：**结构化异步 `delegate_task` RPC 是唯一因果通道**；保留「Bot 发的消息永不触发 Bot」SQL 硬防环；群内委托卡片只是服务端投影。任务单自包含（目标、远端 git URL + branch/commit、约束、预算、`hop_depth`），**不传聊天历史与本机绝对路径**。服务端强制 `hop_depth` 上限、同根任务主管不重复入链、预算递减、取消沿父任务递归。

---

## 3. 备选方案与否决理由

| 备选方案 | 否决原因 |
|---|---|
| **纯扩展现有 Bot（单 `user_id` 归属）** | 无法表达无单一主人的团队/组织机器；原样继承无头宿主完整 JWT 与桌面切号断连问题。 |
| **每台机器手动注册普通 `User` 账号 + 独立 daemon** | ACP 表按单 `user_id` 隔离导致主人侧栏与审批断裂（前端单活 WS）；桌面端双号冲突；拆除了防互 `@` 死循环刹车；本地 SQLite 丧失服务端统一急停与超时。 |
| **新建平行 `principals` 表重写全部聊天外键** | 改造面波及 `messages` / `memberships` / `friends`，收益不高于 `users.account_kind` + `acp_host_grants`。 |
| **主管用热/冷双轨 L2 + Agent 自写 `MEMORY.md`** | `session/resume` 静默回退导致热路径难测易腐烂；未经人审的模型文本进入机器级档案构成持久化提示词注入。 |
| **用 `supctl` CLI 作为主管工具兜底通道** | 调用 CLI 必须开放终端工具，与“禁用主管终端”直接矛盾。 |

---

## 4. 非目标与防膨胀硬护栏

- **MVP（P3）明确不做**：群聊多成员触发、同机并行 Worker、跨机委托、定时巡检、断线后 Run 续传、滚动摘要缓存、Agent 自写记忆、主管热续聊、`Local-Only` 离线主管。
- **体量护栏**：MVP 仅引入上述 4 张新表；主管会话与任务派生会话**不得**进入全量 `bootstrap`，打开抽屉时按 `session_id` 懒加载。
- **测试接缝**：延续 v1 经验，以「真 `host-runtime` + 假 ACP agent + 剧本化假主管」完成自动化端到端测试。

---

## 5. 分期路线图与 P0 探针

| 阶段 | 核心交付 | 验收门槛 |
|---|---|---|
| **P0 · 探针** | ① 实机 `codex-acp` / `agy acp` 的 MCP stdio 注入与能力矩阵；② 冷唤醒首包延迟；③ `mode` 严格权限档位核查 | **已通过**（见下方实测表）；`builtin_api` / `custom_http` 接缝同步落地 |
| **P1 · 共享库与凭据** | 抽出 `crates/host-runtime`（桌面端内嵌，含 `--mcp-bridge`）；签发宿主专用 scoped token；桌面端宿主凭据与 UI 登录解耦 | Windows `cargo test -p host-runtime` 全绿；切 UI 账号不断宿主；scoped token 调私聊 API 返回 401/403 |
| **P2 · 团队授权底座** | `acp_host_grants` 迁移（回填存量 `owner`）；`server/src/acp/authz.rs` 收敛鉴权与末位 `owner` 保护；WS 按授权+订阅推送 | 集成测试覆盖双 `owner`、末位保护、`viewer`/`operator` 脱敏与越权 403 |
| **P3 · 私聊单 Worker MVP** | `supervisors` / `supervisor_tasks` / `supervisor_events`；`/v1/supervisor-tools/*`（含 `post_message`）；首个 `SupervisorDriver` + 短命回环代理；显式续聊回报；抽屉懒加载 | 桌面端私聊 `@主管` → 派 1 个 Worker → 返回任务卡片汇总 → 点卡片看流式过程/Diff/审批 → 支持取消 |
| **P4 · 并发、主动定时与断线存活** | Run 与宿主 WS 断线解耦；`git worktree` + Workspace Lease；并行 Worker；3 个确定性超时；`supervisor_schedules` + `schedule_wakeup`；Worker `report_progress` | 断网 30s 重连续传无丢帧/重复帧；同仓双写自动隔离；Worker `blocker` 唤醒主管汇报且不直发群聊 |
| **P5 · 群聊与无头独立包** | 群内人工 `@` 主管、`trigger_policy`、脱敏卡片、回复锁定来源会话；发布 `crates/host-cli`（`chat-host`）无头产物 | 无权成员 `@` 被拒；非 `viewer` 读 session 返回 403；精简 Linux 容器（无 WebKitGTK）可运行 `chat-host` |
| **P6 · 跨机委托与双驱动** | 异步 `delegate_task` RPC（`hop_depth`/去重/预算递减/递归取消）；第二个 `SupervisorDriver`（自研 Agent / 轻量 API 循环）；记忆人审提议 | 跨机任务单不含聊天历史/本机路径；环路委托被拦截；切换驱动后任务账本与历史不断档 |

### P0 实机探针记录（2026-12-04，Windows 本机）

测试条件：`clientCapabilities = { fs: { readTextFile: false, writeTextFile: false }, terminal: false }`，`session/new` 传入单工具 stdio MCP Server（`probe_ping`），空临时目录 `cwd`。

| 驱动 | `initialize` | `session/new`（含 stdio MCP） | `resume` / `loadSession` | `systemPrompt` | 默认 `mode` | 可切换最严 `mode` | 结论 |
|---|---:|---:|---|---|---|---|---|
| **`codex-acp`** | 1121 ms | 6954 ms（`ok: true`） | 支持 / 支持 | 支持 | `agent`（自动审查，部分自批） | **`read-only`**（编辑与联网均需审批） | 通过；主管会话必须显式 `session/set_config_option(mode="read-only")` |
| **`agy acp`** | 339 ms | 2939 ms（`ok: true`） | 支持 / 支持 | `append: true` | `default`（编辑与命令均询问） | `default` / `plan` | 通过；冷启动比 `codex-acp` 快约 2.4 倍 |

> 另注：Windows 下退出子进程后须走 `kill_child_tree`（`taskkill /T /F`）等待句柄释放再清理临时目录，避免 `EPERM`。`claude-agent-acp` / `gemini` / `opencode` 未在本机预装，仍由统一 ACP 协议与三层禁用策略覆盖。

---

## 6. 待同步的领域词汇（实现落地时补入 `CONTEXT.md`）

待对应阶段合入代码时，再将以下术语（不含实现细节）补入根目录 `CONTEXT.md`：
- **Machine Supervisor（机器主管）**：绑定到某台 `@Host` 的受管聊天账号（不可密码登录），代表该主机在私聊/群聊中接收目标、调度本机 ACP Worker 并主动汇报。
- **HostGrant（主机授权）**：`User` 对某台 `@Host` 及其下 ACP 资源的访问角色（`owner` / `operator` / `viewer`），支持多人共享与末位 `owner` 保护。
- **SupervisorTask（主管任务）**：由主管创建、追踪并持久化在服务端的任务记录（含原话、计划、关联 ACP `Session`、交接包与预算/期限）。
- **HandoverBrief（交接包）**：Worker 结束一轮执行后沉淀给主管的精简结果，事实字段由系统抽取、叙述字段由 Worker 补充。
