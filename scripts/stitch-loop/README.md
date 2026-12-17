# Stitch Loop 自定义数据流采集与上报

本目录提供一套零外部依赖的 Node.js（Node 20+/24）采集与上报工具，将 `xie-fan/chat` 的脱敏运维/遥测/文档/测试数据同步到已绑定的 Stitch Loop 工作区（`.stitch.json`），状态与日志统一落在已被 `.gitignore` 忽略的 `.stitch/` 下。

## 数据安全与脱敏边界

- **绝不采集或上传**：聊天消息明文（`messages.content`、`brain_runs.final_text`、`pending_replies.content`、`cached_messages`、`supervisor_context_messages`、`brain_events.payload_json`、`schedules.prompt`）、JWT / Bot Token / Harness Token（`ch_harn_*`）、`.env*`、`secrets/`、`credentials.json`、`host-auth.json`、私钥文件与 `.db` 原始数据库。
- **自动脱敏与强拦截**：所有输出在发送前都会经过 `lib/redactor.mjs` 的 ANSI 清洗、指纹归一化、密钥/IP/邮箱/本机用户路径脱敏，以及硬性泄漏检测（检测到未脱敏凭据会直接中止上传）。
- **原地滚动刷新**：结构化数据首次发送走 `stitch create context`，返回的 `contextId` 保存在 `.stitch/loop-state.json`，后续执行自动走 `stitch edit context <id>` 原地刷新；文档上传按 `sha256` 去重，未变更自动跳过，变更后重新上传并清理旧 context。

## 常用命令

### 1. 校验登录态与 CLI Schema

```powershell
node scripts/stitch-loop/cli.mjs validate
node scripts/stitch-loop/cli.mjs status
```

### 2. 一键同步全部常驻流（先加 `--dry-run` 预览）

默认包含 `server-ops,host-runtime,docs`：

```powershell
# 仅校验并预览脱敏后的 payload（不发网络请求）
node scripts/stitch-loop/cli.mjs sync --dry-run

# 正式上报并写入 .stitch/loop-state.json
node scripts/stitch-loop/cli.mjs sync
```

### 3. 单项采集与上报

```powershell
# 线上服务端 WARN/ERROR/panic 日志聚合 + 只读 Postgres 统计 + 公网探测
node scripts/stitch-loop/cli.mjs server-ops --window=24h --dry-run
node scripts/stitch-loop/cli.mjs server-ops --window=24h
# 可选：临时传入管理员 Token 以一并采集 /v1/admin/overview 实时在线数（不会落盘）
# $env:CHAT_ADMIN_TOKEN="..."; node scripts/stitch-loop/cli.mjs server-ops

# 本机 host-runtime.db 内置 Agent 失败与耗时遥测（只读打开）
node scripts/stitch-loop/cli.mjs host-runtime --dry-run
node scripts/stitch-loop/cli.mjs host-runtime

# 核心架构与评审文档同步（CONTEXT.md / GLOSSARY.md / docs/adr/*.md / docs/code-review-*.md）
node scripts/stitch-loop/cli.mjs docs --dry-run
node scripts/stitch-loop/cli.mjs docs

# 单测 / Smoke 测试摘要上报
node scripts/stitch-loop/cli.mjs tests --run=app --dry-run
node scripts/stitch-loop/cli.mjs tests --run=app,server,host-runtime
node scripts/stitch-loop/cli.mjs tests --cmd="node scripts/ui-smoke.mjs" --suite-name=ui-smoke
node scripts/stitch-loop/cli.mjs tests --from-log=path/to/test.log --suite-name=ci-run
```

### 4. 轻量通用手动上报 / 文件上传

```powershell
# 任意脱敏 JSON 结构化上报（原地滚动更新）
node scripts/stitch-loop/cli.mjs push `
  --slot=release-notes `
  --source=manual-ops `
  --description="v0.14.2 rollout checklist" `
  --data='{"version":"0.14.2","status":"verified"}' `
  --annotations=env=prod,owner=fan `
  --ttl-days=30 `
  --dry-run

# 任意安全文件上传（经敏感路径与内容拦截）
node scripts/stitch-loop/cli.mjs upload docs/code-review-v0.14.2.md --dry-run
```

### 5. 本机 Windows 定时任务（Task Scheduler）

```powershell
# 查看计划任务状态
powershell -ExecutionPolicy Bypass -File scripts/stitch-loop/schedule.ps1 -Action status

# 安装每 60 分钟静默滚动刷新（默认同步 server-ops,host-runtime,docs）
powershell -ExecutionPolicy Bypass -File scripts/stitch-loop/schedule.ps1 -Action install -IntervalMinutes 60

# 立即触发一次定时任务
powershell -ExecutionPolicy Bypass -File scripts/stitch-loop/schedule.ps1 -Action run-now

# 卸载计划任务
powershell -ExecutionPolicy Bypass -File scripts/stitch-loop/schedule.ps1 -Action uninstall
```

定时任务日志位于 `.stitch/logs/scheduled.log` 与 `.stitch/logs/sync.jsonl`。
