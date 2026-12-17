# ADR-004: 精简内置 Agent 与轻量外部 Harness 反向接入（MCP / CLI）

- **状态**: 已采纳（v0.15.0）
- **关联**: ADR-003（Host-First Supervisor）

## 背景

此前为了在多台无人值守电脑上监控和指挥外部编程 Agent（Codex / Claude Code / Gemini CLI / Pi），项目引入了一整套由 Chat 反向托管外部 Harness 进程的重型编排层（ACP / Pi RPC 客户端、ModelProfile、SubagentIdentity、Git Worktree 隔离、跨机委派、聊天内权限审批与桌面端专属直连工作区）。

实际使用中存在以下问题：
1. **耦合过重、维护成本高**：每家外部 CLI 的协议、模型探测、权限回调与进程生命周期差异巨大，由 Chat 主动拉起并托管其子进程极其脆弱。
2. **定位倒置**：用户真正的需求是——多台电脑上已有外部 Harness 自主跑任务，长期不看桌面时不知道状态，希望 Harness 能主动连回 Chat 汇报进度、在卡点发问并等待用户从手机/电脑回复。
3. **会话噪音**：如果把外部 Harness 会话塞进普通联系人或持久化 Bot 账号，不仅每台机器要建 Bot 账号，而且短期任务堆积在社交聊天列表里难以清理。

## 决策

### 1. 移除外部 Harness 托管编排，保留极简 Host-First 内置 Agent
- 删除外部 ACP/Pi 子进程客户端、MCP 反向桥接、SubagentIdentity / ModelProfile / Git Worktree / 权限审批 / 跨机委派与桌面专属 ACP Workspace。
- 保留桌面内嵌宿主与无头 `chat-host` CLI，内置 Agent 固定使用直连模型 API（`DirectApiDriver` / `builtin_api`），配备 **6 项原生宿主工具**：
  - 常开工具：`post_message`、`schedule_wakeup`
  - 本机原生工具（受 `allow_local_tools` 开关 + `owner`/`operator` 角色双重保护）：`list_dir`、`read_file`、`write_file`、`run_command`（Windows 下通过 Job Object 回收进程树）。
- 遵循备份前向兼容不变量：Postgres 历史表不 `DROP TABLE/COLUMN`，仅停止挂载旧外部编排路由。

### 2. 新增零 Bot 账号的轻量外部 Harness 反向接入点
- **身份与隔离**：新增独立表 `harness_tokens` / `harness_settings` / `harness_sessions` / `harness_attachments` / `harness_messages`（迁移 `0059`），完全不创建持久化 `users`/`bots` 记录。用户在「设置 → Harness 接入」按机器签发命名令牌（`ch_harn_`），令牌名称自动作为 `machine_name`。
- **3 工具极简契约**（远程 Streamable HTTP MCP `POST /v1/harness/mcp` 与独立本地 `crates/chat-bridge` CLI / stdio MCP 保持一致）：
  1. `chat_create_session(project, name, harness?, session_key?, initial_message?) -> session_id`
  2. `chat_send(session_id, content, file_path?, status?, name?, wait_timeout_secs?)`
  3. `chat_wait(session_id, timeout_secs?, mark_waiting?) -> replies[]`
- **同机多任务零串线**：服务端按每个 `harness_sessions` 行维护独立的单调 `last_seq` 与 `delivered_seq` 游标以及内存 `DashMap<Uuid, Arc<Notify>>` 唤醒器；同一把机器令牌下并发创建数十个会话互不干扰，且在 `chat_wait` 前提前发出的用户回复也不会丢失。
- **全端「任务」导航与平铺清理**：桌面/Web/移动端左侧导航提供独立「任务」页，不设嵌套过滤栏、不按项目折叠，严格按最近消息时间倒序平铺展示每条会话的 **机器 · Harness 名称 · 项目 · 对话名称** 与状态，并提供一键标记完成、一键「清理已完成」与按 `auto_cleanup_days`（3/7/30 天或仅手动）后台定时清理（同步删除磁盘附件）。

## 后果
- 代码库大幅瘦身，消除了外部 CLI 协议碎片化风险。
- 任意电脑上的 Codex、Claude Code、OpenCode 或 Shell 脚本均可零安装配置远程 MCP，或使用 `chat-bridge` 上传本地文件与无限等待用户回复。
- 既有 `Webhook Bot` 与社交聊天体验保持完全独立与向后兼容。
