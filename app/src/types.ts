// 与 server/src/model.rs 的 serde 契约一一对应（字段保持 snake_case）
export interface UserPublic {
  id: string;
  username: string;
  display_name: string;
  role: "admin" | "user";
  last_seen_at: string | null;
  /** 头像版本（拼进 /users/{id}/avatar?v=）；旧服务端缺省 */
  avatar_version?: number;
  has_avatar?: boolean;
  /** webhook bot 账号（旧服务端缺省） */
  is_bot?: boolean;
  /** 账号种类：human | bot | supervisor（旧服务端缺省视为 human/bot） */
  account_kind?: "human" | "bot" | "supervisor";
}

/** GET /bots 单条：只有主人看得到 secret 和 tokens */
export interface BotView {
  id: string;
  username: string;
  display_name: string;
  /** 空串 = 不回调 */
  webhook_url: string;
  /** 回调请求的签名密钥 */
  secret: string;
  /** 入站令牌：POST /v1/hooks 带 Authorization: Bearer <token> */
  tokens: BotToken[];
  created_at: string;
}

export interface BotToken {
  id: string;
  name: string;
  token: string;
  created_at: string;
}

export interface AuthResponse {
  access_token: string;
  refresh_token: string;
  access_expires_in: number;
  user: UserPublic;
}

/** GET /users/me/sessions 的单条登录会话（V2 P1-5）：一次登录 = 一台设备 */
export interface SessionView {
  id: string;
  device_label: string;
  user_agent: string;
  created_at: string;
  /** 最近一次 refresh 换发时间 */
  last_used_at: string;
  /** 是否当前请求的 access token 所属会话 */
  current: boolean;
  /** 该会话是否有在线 WS 连接 */
  online: boolean;
}

export interface FriendRequestView {
  id: string;
  user: UserPublic;
  message: string;
  direction: "in" | "out";
  created_at: string;
}

export interface FriendView {
  user: UserPublic;
  since: string;
}

export interface MemberView {
  user: UserPublic;
  role: string;
  joined_at: string;
}

export interface AttachmentView {
  id: string;
  file_name: string;
  mime: string;
  size: number;
  /** 图片像素尺寸（旧附件/非图片缺省） */
  width?: number | null;
  height?: number | null;
  /** 有缩略图时可用 ?thumb=1 */
  has_thumb?: boolean;
  /** 语音时长（毫秒）；有值即语音消息 */
  duration_ms?: number | null;
  /** 仅客户端：撤回件复用的乐观附件。id 指向撤回保留原件，公共 /v1/files/{id}
   * 已 404——渲染只能用「复用附件」chip 取回的 object URL，绝不走公共 URL。 */
  recalled?: boolean;
}

/** 回复引用预览（只展开一层）；deleted=true 时 excerpt 为空，id/seq 仍可用于跳转 */
export interface ReplyPreview {
  message_id: string;
  seq: number;
  sender_name: string;
  excerpt: string;
  kind: string;
  deleted: boolean;
  /** 撤回者展示名（仅服务端 0039+ 的墓碑预览携带） */
  recalled_by_name?: string | null;
}

/** 单 emoji 聚合；reacted_by_me 是服务端按当前用户个性化输出的 */
export interface ReactionView {
  emoji: string;
  count: number;
  reacted_by_me: boolean;
}

/** 投票选项视图；voters 仅非匿名投票返回（匿名恒为空数组） */
export interface PollOptionView {
  id: string;
  index: number;
  label: string;
  count: number;
  voters: string[];
}

/** 投票卡片视图（kind='poll' 消息携带；个性化字段已按本人计算） */
export interface PollView {
  question: string;
  allow_multiple: boolean;
  anonymous: boolean;
  closed_at: string | null;
  expires_at: string | null;
  /** 服务端按库时间计算的到期态 */
  expired: boolean;
  /** 投票级单调版本；与消息 edit_version 同步递增 */
  version: number;
  total_voters: number;
  options: PollOptionView[];
  /** 本人已投选项 id（匿名投票也返回） */
  my_option_ids: string[];
}

/** POST /conversations/{id}/polls 请求体 */
export interface CreatePollReq {
  question: string;
  options: string[];
  allow_multiple: boolean;
  anonymous: boolean;
  expires_at?: string | null;
  /** 与 send_message 同一幂等键空间 */
  client_msg_id?: string;
}

/** 个人 Agent 组合发送批次元数据：多附件拆分发送时每条携带同一 id、0 起 index 与总数 count */
export interface AiBatchContext {
  id: string;
  index: number;
  count: number;
}

/** 可选结构化 AI 执行上下文：随消息落库并透传给机器主管宿主或个人 Agent */
export interface AiContext {
  project_id?: string | null;
  project_name?: string | null;
  identity_id?: string | null;
  identity_name?: string | null;
  model_override?: string | null;
  thinking_level?: string | null;
  permission_policy?: "ask" | "auto_read" | "allow_all" | null;
  referenced_message_ids?: string[];
  batch?: AiBatchContext | null;
}

export interface MessageView {
  id: string;
  conversation_id: string;
  seq: number;
  sender_id: string;
  sender_username: string;
  sender_name: string;
  content: string;
  kind: string; // "text" | "image" | "file" | "audio" | "poll" | "meeting" | "system"
  attachment: AttachmentView | null;
  mentions: string[]; // 被 @ 的用户 id（群聊）
  /** 生命周期字段（旧服务端缺省；无版本字段按 0 处理） */
  reply_to_id?: string | null;
  reply_to_preview?: ReplyPreview | null;
  edited_at?: string | null;
  /** 消息级单调变更版本：编辑/软删除/reaction 实际变更均 +1 */
  edit_version?: number;
  deleted_at?: string | null;
  reactions?: ReactionView[];
  /** kind='poll' 时的投票卡片数据（旧服务端缺省）；墓碑消息为 null */
  poll?: PollView | null;
  created_at: string;
  /** 发送者头像（消息行用）；旧服务端缺省 */
  sender_avatar_version?: number;
  sender_has_avatar?: boolean;
  /** 转发消息：原发送者展示名 */
  forwarded_from?: string | null;
  /** 是否已撤回（= deleted_at 非空；服务端 0039+ 携带） */
  recalled?: boolean;
  /** 撤回发起者 id（本人或群主）；历史墓碑无 deleted_by 时为 null */
  recalled_by?: string | null;
  /** 撤回者展示名 */
  recalled_by_name?: string | null;
  /** 仅撤回发起的 REST 响应携带、且仅附件上传者可见：用于取回/重发 */
  recalled_attachment_id?: string | null;
  /** kind='chat_record' 时的卡片摘要（前 4 条、每条 ≤60 字；撤回后为 null） */
  record_preview?: RecordPreview | null;
  /** 轻量紧凑子代理引用小标签（ADR-003，替代大卡片；服务端按观看者权限脱敏水合） */
  subagent_refs?: SubagentRefView[] | null;
  /** kind='supervisor_approval' 时的紧凑权限审批条 */
  supervisor_approval?: SupervisorApprovalView | null;
  /** 可选结构化 AI 执行上下文（项目/身份/模型/思考/权限/引用消息/组合批次） */
  ai_context?: AiContext | null;
  /** 个人 Agent 私聊消息的轻量任务/当轮状态标志（展开时按需请求详情；旧服务端/普通消息缺省） */
  personal_agent_task?: PersonalAgentMessageStatusView | null;
  /** 个人 Agent 失败提示消息对应的可重试输入 ID（仅当前主人唯一 DM 有效；非空时显示原地重试入口） */
  personal_agent_retry_input_id?: string | null;
  /** 服务端统一在场/静默判定标记：true 时入库、更新会话与已读同步照常，但所有端抑制本地提醒 */
  notify_silent?: boolean;
  /** 仅客户端：本地发送/回声绑定用 client_msg_id */
  client_msg_id?: string | null;
  /** 仅客户端：离线主管回复同步状态 */
  local_sync_status?: "waiting_echo" | "ready" | "synced" | "local_only";
  /** 仅客户端：无法同步到服务端时的「仅本机」原因 */
  local_only_reason?: string | null;
  /** 仅客户端：乐观消息被服务端永久拒绝的原因（显示失败气泡，可重试/删除） */
  send_error?: string;
  /** 仅客户端：乐观消息持久化单调排序序号（替代伪造的随机 seq） */
  localOrder?: number;
}

// ---------- MF1/MF2 聊天记录（chat_record） ----------

/** record_preview 的单条摘要（服务端已带 [图片]/[文件] 名 等前缀；永不含附件 id） */
export interface RecordPreviewItem {
  sender_name: string;
  kind: string;
  text: string;
}

/** 列表/WS 帧里的卡片摘要；完整快照走 GET /v1/messages/{id}/record */
export interface RecordPreview {
  title: string;
  count: number;
  /** 前 4 条 */
  items: RecordPreviewItem[];
}

/** 聊天记录快照条目（record jsonb items[]） */
export interface RecordItem {
  sender_id: string;
  sender_name: string;
  has_avatar: boolean;
  avatar_version: number;
  created_at: string;
  /** "text" | "image" | "file" | "audio" | "chat_record" */
  kind: string;
  /** 文字内容或附件说明（≤4000 字） */
  content: string;
  /** 快照附件：id 是目标会话克隆行 id（能力 URL 直接可用）；源已撤回/缺失为 null */
  attachment: AttachmentView | null;
  /** 嵌套聊天记录快照（最多 3 层） */
  record: ChatRecord | null;
}

/** GET /v1/messages/{id}/record 返回的完整快照（messages.record jsonb，v=1） */
export interface ChatRecord {
  v: number;
  title: string;
  source_kind: "dm" | "group" | "self" | string;
  count: number;
  items: RecordItem[];
}

/** 会话偏好（用户维度；旧服务端无此字段 → 视为全默认） */
export interface ConversationPref {
  pinned_at: string | null;
  archived_at: string | null;
  /** 定时静音截止（RFC3339）；null 只表示无定时静音 */
  muted_until: string | null;
  mute_forever: boolean;
  updated_at: string | null;
}

/** PUT /conversations/{id}/preferences 请求体：缺省字段不改（null 与缺省等价） */
export interface PrefUpdate {
  pinned?: boolean;
  archived?: boolean;
  mute?: { mode: "none" | "until" | "forever"; until?: string };
}

export interface ConversationView {
  id: string;
  kind: string; // "dm" | "group" | "self"（文件传输助手）
  name: string | null;
  owner_id: string | null;
  peer: UserPublic | null;
  member_count: number;
  last_seq: number;
  unread_count: number;
  has_mention: boolean; // 有未读的 @我
  last_message: MessageView | null;
  /** 本人偏好（置顶/静音/归档）；旧服务端缺省 */
  preference?: ConversationPref | null;
  /** 群公告；未设置 / 旧服务端缺省为 null */
  announcement?: AnnouncementView | null;
  created_at: string;
}

/** 群公告。清空时服务端三字段都为 null */
export interface AnnouncementView {
  text: string | null;
  updated_by_name: string | null;
  updated_at: string | null;
}

/** GET /conversations/{id}/pins 的一条 */
export interface PinEntry {
  message: MessageView;
  pinned_by_name: string | null;
  pinned_at: string;
}

export interface ConversationDetail {
  id: string;
  kind: string;
  name: string | null;
  owner_id: string | null;
  members: MemberView[];
  last_seq: number;
  created_at: string;
}

export interface MessagesPage {
  messages: MessageView[];
  has_more: boolean;
}

export interface RequestsView {
  incoming: FriendRequestView[];
  outgoing: FriendRequestView[];
}

// WS 出站帧
export type WsOut =
  | { type: "message"; message: MessageView; client_msg_id?: string }
  | { type: "message_ack"; client_msg_id: string | null; request_id?: string | null; message: MessageView }
  | { type: "typing"; conversation_id: string; user: UserPublic }
  | { type: "presence"; user_id: string; online: boolean; last_seen_at: string | null }
  | { type: "presence_init"; online: string[] }
  | { type: "read_sync"; conversation_id: string; seq: number }
  | {
      type: "sync_messages";
      conversation_id: string;
      request_id?: string | null;
      messages: MessageView[];
      /** 服务端分页：true 表示缺口未完，需要按新水位继续 sync（旧服务端无此字段→视为 false） */
      has_more?: boolean;
    }
  | {
      type: "message_updated";
      conversation_id: string;
      message: MessageView;
      edit_version: number;
    }
  | {
      /** 软删除广播：完整墓碑视图（正文/附件/reaction 已掩蔽，id/seq 保留） */
      type: "message_deleted";
      conversation_id: string;
      message: MessageView;
      edit_version: number;
    }
  | {
      /** reaction 变更广播：完整视图，reactions 已按本接收者个性化 */
      type: "reaction_update";
      conversation_id: string;
      message: MessageView;
      edit_version: number;
    }
  | {
      /** 会话偏好变更：服务端只发给本人全部连接 */
      type: "preference_updated";
      conversation_id: string;
      preference: ConversationPref;
    }
  | { type: "invalidate"; what: string }
  | { type: "pins_updated"; conversation_id: string }
  | { type: "force_logout"; reason: string }
  | { type: "acp_event"; event: string; data: unknown }
  | { type: "harness_event"; event: string; data: Record<string, unknown> }
  | {
      type: "supervisor_activity";
      conversation_id: string;
      supervisor_bot_id: string;
      run_id: string;
      phase: string;
      label: string;
      detail?: string | null;
      thinking_requested?: string | null;
      thinking_actual?: string | null;
      is_error?: boolean;
      ts: number;
    }
  | {
      type: "supervisor_approval_updated";
      conversation_id: string;
      message_id?: string | null;
      approval: SupervisorApprovalView;
    }
  | {
      type: "subagent_stream";
      host_id: string;
      run_id: string;
      seq: number;
      event: unknown;
    }
  | {
      type: "personal_agent_reminder";
      conversation_id: string;
      message_id: string;
      message_seq: number;
      task_id: string;
      operation_id?: string | null;
      event_id: string;
      host_id: string;
      machine_id: string;
      title: string;
      summary: string;
      reason: string;
      reminded_at: string;
    }
  | {
      type: "personal_agent_task_updated";
      conversation_id: string;
      task_id: string;
      task_status: string;
      cancel_requested: boolean;
      message_ids: string[];
      message_updates?: PersonalAgentMessageStatusUpdate[];
      operation_id?: string | null;
      operation_status?: string | null;
      approval_status?: string | null;
      artifact_count: number;
      updated_at: string;
    }
  | {
      type: "error";
      code: string;
      message: string;
      client_msg_id?: string | null;
      request_id?: string | null;
      conversation_id?: string | null;
    };

// ---------- 后台管理 ----------
export interface AdminOverview {
  user_count: number;
  admin_count: number;
  disabled_count: number;
  message_count: number;
  dm_count: number;
  group_count: number;
  attachment_count: number;
  attachment_bytes: number;
  online_users: number;
  online_conns: number;
}

export interface AdminUserView {
  id: string;
  username: string;
  display_name: string;
  role: "admin" | "user";
  disabled_at: string | null;
  last_seen_at: string | null;
  created_at: string;
  online: boolean;
  avatar_version?: number;
  has_avatar?: boolean;
  /** 该用户附件已用存储（V2 P2-1；旧服务端缺省） */
  storage_bytes?: number;
}

/** GET /users/me/storage（V2 P2-1）：quota_bytes 为 null/缺省表示不限额 */
export interface StorageView {
  used_bytes: number;
  quota_bytes: number | null;
}

// ---------- V2 P1-2 注册开关 + 邀请码 ----------
export type RegistrationMode = "open" | "invite" | "closed";

/** GET /server-info（公共，旧服务端无此接口 → 客户端按 open 处理） */
export interface ServerInfo {
  registration_mode: RegistrationMode;
  /** ntfy 推送已配置（V2 P3-3；旧服务端无此字段 → 视为未配置） */
  push_available?: boolean;
  android_fcm_available?: boolean;
  /** 视频会议地址前缀；空字符串 = 关闭按钮。旧服务端缺省 */
  meeting_base_url?: string;
}

/** GET/PUT /admin/settings */
export interface AdminSettings {
  registration_mode: RegistrationMode;
  /** 每用户附件存储上限（MB，0 = 不限；旧服务端缺省） */
  storage_quota_mb?: number;
  /** 视频会议地址；空字符串 = 关闭。旧服务端缺省 */
  meeting_base_url?: string;
  /** ntfy 服务器地址（V2 P3-3，http/https）；空 = 关闭推送 */
  push_ntfy_base?: string;
  /** ntfy 访问令牌：只写不读——PUT 提交用，GET 响应里不出现 */
  push_ntfy_token?: string;
  /** 令牌是否已设置（GET 只回这个布尔值） */
  push_ntfy_token_set?: boolean;
  /** 本服务对外地址，推送通知点击跳转用；空 = 不带 */
  public_url?: string;
  /** 在线更新的安装包仓库（owner/repo、GitHub 地址或 Gitea 地址）；off = 关闭，空 = 服务端默认 */
  update_repo_url?: string;
}

/** 一台登记了推送的手机：各自一个 ntfy 主题 */
export interface PushDevice {
  id: string;
  name: string;
  /** {push_ntfy_base}/{topic}；available=false 时为 null */
  subscribe_url: string | null;
  created_at: string;
}

/** /users/me/push 及设备增删、测试的返回（V2 P3-3） */
export interface PushState {
  /** 服务端已配置 ntfy（管理员侧） */
  available: boolean;
  enabled: boolean;
  /** 通知正文是否带消息内容 */
  preview: boolean;
  devices: PushDevice[];
}

export interface InviteView {
  id: string;
  code: string;
  note: string;
  created_by_name: string | null;
  /** null = 不限次数 */
  max_uses: number | null;
  uses: number;
  /** null = 永不过期 */
  expires_at: string | null;
  revoked_at: string | null;
  created_at: string;
  /** 服务端按「未撤销、未过期、未用完」算出 */
  usable: boolean;
}

/** POST /admin/invites 请求体：null/缺省 = 不限 */
export interface CreateInviteReq {
  max_uses?: number | null;
  expires_in_hours?: number | null;
  note?: string;
}

// ---------- V2 P2-4 转发 / 收藏 ----------

/** POST /messages/{id}/forward 的逐目标结果（与去重后请求目标一一对应） */
export interface ForwardResultItem {
  conversation_id: string;
  ok: boolean;
  /** ok=true：转发者视角的完整消息视图（forwarded_from 为来源快照） */
  message?: MessageView;
  /** ok=false：稳定错误码（forbidden / not_friends / bad_request） */
  error?: string;
  /** ok=false：面向用户的中文原因 */
  message_text?: string;
}

export interface ForwardResp {
  results: ForwardResultItem[];
}

// ---------- MF1/MF2 批量转发 / 合并转发 ----------

/** POST /messages/forward-batch 的跳过原因计数（闭集：unavailable/recalled/poll/too_deep；0 的键不出现） */
export type SkipMap = Record<string, number>;

export interface ForwardBatchError {
  code: string;
  /** 面向用户的中文原因 */
  message: string;
}

export interface ForwardBatchTarget {
  conversation_id: string;
  ok: boolean;
  /** 该目标写入的消息数（merged 恒 1） */
  forwarded: number;
  /** ok=true：写入消息 id 列表（按 seq 序） */
  message_ids?: string[];
  error?: ForwardBatchError;
  /** 与顶层 skipped 相同（每目标一份拷贝） */
  skipped: SkipMap;
}

export interface ForwardBatchResp {
  /** 与去重后请求目标顺序一一对应；逐目标独立成败 */
  results: ForwardBatchTarget[];
  /** 源侧一次计算的跳过汇总（对全部目标相同，勿按目标数乘） */
  skipped: SkipMap;
}

// ---------- V2 P4-1 备份/恢复 ----------

/** GET /admin/backups 单条成品备份 */
export interface BackupItem {
  name: string;
  size: number;
  created_at: string;
  /** 数据库引用、却没能打进包的文件数（备份期间被删）；清单在包内 manifest.json */
  missing_files?: number;
}

export interface BackupList {
  /** 有备份或恢复在进行中 */
  in_progress: boolean;
  items: BackupItem[];
}

/** POST /admin/backups → 202 */
export interface BackupCreated {
  name: string;
}

/** POST /admin/backups/{name}/download-ticket → {url} */
export interface BackupTicket {
  url: string;
}

/** POST /admin/restore → {tables, files} */
export interface RestoreResult {
  tables: string[];
  files: number;
}

// ---------- ACP Agent Workspace ----------
export type AcpPermissionPolicy = "ask" | "auto_read" | "allow_all";
export type AcpThinkingLevel =
  | "关"
  | "低"
  | "中"
  | "高"
  | "off"
  | "low"
  | "medium"
  | "high"
  | "xhigh"
  | "max"
  | "ultra"
  | (string & {});

export interface AcpSettings {
  default_permission: AcpPermissionPolicy;
}

export interface AcpHost {
  id: string;
  name: string;
  os: string;
  ip: string;
  roots: string[];
  online: boolean;
  latency_ms: number;
  last_seen: string;
  my_role?: HostRole;
  owner_count?: number;
  is_team?: boolean;
  grant_version?: number;
  supervisor?: SupervisorBrief | null;
}

export interface AcpAgent {
  id: string;
  host_id: string;
  preset: string;
  name: string;
  adapter: string;
  cmd: string;
  env: Record<string, string>;
  short_tag: string;
  badge_bg: string;
  default_model: string;
  model_options: string[];
  permission_override: "inherit" | AcpPermissionPolicy;
  capabilities: string[];
  status: string;
  created_at: string;
  updated_at: string;
}

export interface AcpWorkspace {
  id: string;
  host_id: string;
  cwd: string;
  name: string;
  branch: string;
  branches: string[];
  write_lease_task_id?: string | null;
  write_lease_until?: string | null;
  created_at: string;
  updated_at: string;
}

export interface AcpAttachment {
  id: string;
  file_name: string;
  mime: string;
  size: number;
}

export interface AcpPlanStep {
  label: string;
  state: "done" | "active" | "pending";
}

export interface AcpTurn {
  id: string;
  session_id: string;
  seq: number;
  role: "user" | "agent_thought" | "tool_call" | "agent_plan" | "permission" | "terminal_out" | "agent_text" | "system";
  status: string;
  payload: Record<string, unknown>;
  created_at: string;
  updated_at: string;
}

export interface AcpToolDiff {
  path: string;
  old_text?: string | null;
  new_text: string;
}

export interface AcpToolCallPayload {
  tool_call_id?: string;
  name?: string;
  kind?: string;
  title?: string;
  input?: string;
  output?: string;
  locations?: string[];
  diffs?: AcpToolDiff[];
  duration_ms?: number;
  is_error?: boolean;
}

export interface AcpUsageStats {
  input_tokens?: number;
  output_tokens?: number;
  cache_read?: number;
  total_tokens?: number;
  context_used?: number;
  context_size?: number;
}

export type AcpActivityPhase =
  | "connecting"
  | "thinking"
  | "tooling"
  | "responding"
  | "waiting_permission"
  | "compacting"
  | "retrying"
  | "idle";

export interface AcpActivityState {
  phase: AcpActivityPhase;
  detail: string;
  startedAt: number;
  updatedAt: number;
  usage?: AcpUsageStats;
}

export interface AcpDiffItem {
  file: string;
  added: number;
  removed: number;
  status: string;
  diff_lines?: string[];
}

export interface AcpRpcLogEntry {
  dir: "in" | "out" | string;
  method: string;
  summary: string;
  ts?: string;
}

export interface AcpSession {
  id: string;
  workspace_id: string;
  agent_id: string;
  title: string;
  selected_model: string;
  thinking_level: AcpThinkingLevel;
  permission_policy: AcpPermissionPolicy;
  acp_session_key: string | null;
  running: boolean;
  run_id?: string | null;
  origin?: "direct" | "supervisor_brain" | "supervisor_worker";
  task_id?: string | null;
  last_resume_state?: "resumed" | "new" | null;
  queued_followups?: number;
  diffs: AcpDiffItem[];
  rpc_logs: AcpRpcLogEntry[];
  created_at: string;
  updated_at: string;
  turns?: AcpTurn[];
}

export interface AcpBootstrap {
  settings: AcpSettings;
  hosts: AcpHost[];
  agents: AcpAgent[];
  workspaces: AcpWorkspace[];
  sessions: AcpSession[];
}

export interface AcpSnapshotAttachment extends AcpAttachment {
  session_id: string;
}

export interface AcpHostSnapshot {
  host: AcpHost;
  agents: AcpAgent[];
  workspaces: AcpWorkspace[];
  sessions: AcpSession[];
  attachments: AcpSnapshotAttachment[];
}

export interface AcpDirEntry {
  name: string;
  path: string;
  has_children: boolean;
}

export interface AcpDirListing {
  path: string;
  parent: string | null;
  roots: string[];
  entries: AcpDirEntry[];
}

export interface AcpHostFileContent {
  path: string;
  file_name: string;
  mime: string;
  size: number;
  encoding: "utf8" | "base64" | "none";
  content: string | null;
  truncated: boolean;
  reason?: string | null;
}

// ---------- Machine Supervisor Agent (ADR-003 Host-First) ----------
export type HostRole = "owner" | "operator" | "viewer";
export type SupervisorDriverKind = "acp_cli" | "builtin_api";
export type SupervisorTriggerPolicy = "owner_only" | "allowlist" | "group_any";
export type SubagentRunStatus =
  | "pending"
  | "running"
  | "waiting_approval"
  | "completed"
  | "failed"
  | "cancelled"
  | "timed_out";
export type ApprovalStatus =
  | "pending"
  | "allow_once"
  | "allow_always"
  | "reject_once"
  | "reject_always"
  | "timed_out"
  | "cancelled";
export type ApprovalDecision =
  | "allow_once"
  | "allow_always"
  | "reject_once"
  | "reject_always";

export interface HostTokenBundle {
  host_id: string;
  host_token: string;
  access_token: string;
  access_expires_in: number;
}

export interface HostPairStatus {
  paired: boolean;
  host_id: string | null;
  server_url: string | null;
  host_name: string;
  online: boolean;
  last_error?: string | null;
}

export interface SupervisorSummaryProfileItem {
  order: number;
  profile_id: string;
  profile_name: string;
  agent_name?: string | null;
  agent_preset?: string | null;
  supports_mcp?: boolean;
  model: string;
  thinking_level: string;
  preference?: string;
}

export interface SupervisorSummaryView {
  host_online: boolean;
  model_profiles?: Array<{
    id: string;
    name: string;
    description?: string;
    agent_id: string;
    agent_name?: string | null;
    agent_preset?: string | null;
    supports_mcp?: boolean;
    model: string;
    thinking_level: string;
    missing_agent?: boolean;
  }>;
  identities: Array<{
    id: string;
    name: string;
    description: string;
    agent_name?: string | null;
    agent_preset?: string | null;
    model: string;
    thinking_level: string;
    profiles?: SupervisorSummaryProfileItem[];
    mode: "read" | "write" | string;
    permission_policy: string;
    use_worktree: boolean;
    mcp_count: number;
  }>;
  projects: Array<{
    id: string;
    name: string;
    description: string;
    is_favorite: boolean;
  }>;
  scan_roots_count: number;
  schedules: Array<{
    id: string;
    name: string;
    schedule_kind: "cron" | "interval" | "once" | string;
    cron_expr?: string | null;
    interval_secs?: number | null;
    enabled: boolean;
    next_run_at: string;
    run_count: number;
  }>;
  permission_rules: Array<{
    id: string;
    identity_id: string;
    normalized_cmd: string;
    decision: string;
  }>;
  agent_count: number;
  agents?: Array<{
    id: string;
    name: string;
    preset: string;
    default_model?: string | null;
    supports_mcp: boolean;
  }>;
  supervisor_agent_name?: string | null;
  supervisor_agent_preset?: string | null;
  supervisor_model?: string | null;
  supervisor_thinking_level?: string | null;
}

export interface HostGrantView {
  host_id: string;
  user: UserPublic;
  role: HostRole;
  created_at: string;
}

export interface AcpSessionTurnsPage {
  session: AcpSession;
  turns: AcpTurn[];
  has_more: boolean;
}

export interface SupervisorBrief {
  bot_user_id: string;
  username: string;
  display_name: string;
  driver_kind: SupervisorDriverKind;
  disabled: boolean;
}

/** 紧贴主管消息下方的极简子代理小标签（群聊无权限成员由服务端脱敏） */
export interface SubagentRefView {
  run_id: string;
  host_id: string;
  conversation_id?: string;
  identity_name: string;
  agent_name: string;
  project_name: string;
  title: string;
  model?: string | null;
  thinking_requested?: string | null;
  thinking_actual?: string | null;
  status: SubagentRunStatus;
  summary?: string | null;
  elapsed_ms?: number | null;
  can_drill_down: boolean;
}

/** 聊天内紧凑权限审批条（在线由服务端先到先得仲裁，离线 DM 由宿主本地仲裁） */
export interface SupervisorApprovalView {
  id: string;
  /** 宿主 IPC 的本地审批 ID。配对后 host_id 也可能存在，尚未同步时 server_approval_id 为 null。 */
  local_id?: string;
  server_approval_id?: string | null;
  host_id?: string;
  supervisor_bot_id?: string;
  conversation_id: string;
  message_id?: string | null;
  subagent_run_id?: string | null;
  identity_name: string;
  project_name: string;
  /** 仅本机桌面端 IPC 事件携带完整工作目录；远端服务端保持脱敏为空 */
  cwd?: string | null;
  tool_kind: string;
  tool_title: string;
  command_preview: string;
  status: ApprovalStatus;
  decided_by_user_id?: string | null;
  decided_by_name?: string | null;
  can_operate?: boolean;
  expires_at?: string | null;
  created_at: string;
  decided_at?: string | null;
}

/** 瞬态主管实时步骤状态（不落库，完成后自动收起；出错态显式保留） */
export interface SupervisorActivityState {
  conversation_id: string;
  supervisor_bot_id?: string;
  run_id: string;
  phase: string;
  label: string;
  detail?: string | null;
  thinking_requested?: string | null;
  thinking_actual?: string | null;
  is_error?: boolean;
  ts: number;
}

export interface SupervisorView {
  bot_user_id: string;
  username: string;
  display_name: string;
  has_avatar?: boolean;
  avatar_version?: number;
  host_id: string;
  host_name: string;
  host_online: boolean;
  my_role: HostRole;
  grant_version?: number;
  created_by_user_id?: string | null;
  billing_user_id?: string | null;
  driver_kind: SupervisorDriverKind;
  driver_agent_id?: string | null;
  driver_config: Record<string, unknown>;
  trigger_policy: SupervisorTriggerPolicy;
  allowed_sender_ids: string[];
  notify_conv_ids: string[];
  profile_md: string;
  profile_version: number;
  max_parallel_workers: number;
  max_hop_depth: number;
  disabled_at: string | null;
  dm_conversation_id?: string | null;
  created_at: string;
  updated_at: string;
}

export interface SupervisorLocalConfig {
  driver_kind: SupervisorDriverKind;
  agent_id: string | null;
  model: string;
  thinking_level: string;
  profile_md: string;
  allowed_global_mcp_prefixes: string[];
  isolate_default_customizations: boolean;
  warm_ttl_secs: number;
  warm_max_turns: number;
  max_parallel_subagents: number;
  max_blocked_tool_calls: number;
  approval_timeout_secs: number;
  api_base_url?: string;
  api_key?: string;
  /** 远端只读脱敏视图：是否已在本机配置 API Key（密钥本身绝不经远端返回） */
  has_api_key?: boolean;
  api_timeout_secs?: number;
  api_max_steps?: number;
  /** 允许内置主管执行本机文件读写与命令工具（list_dir/read_file/write_file/run_command） */
  allow_local_tools?: boolean;
  /** 宿主机单调配置版本（用于远端写入乐观并发校验） */
  config_version?: number;
}

export type SupervisorConfigCasResult =
  | {
      status: "updated";
      config: SupervisorLocalConfig;
      previous: SupervisorLocalConfig;
    }
  | {
      status: "conflict";
      current: SupervisorLocalConfig;
    };

export type SupervisorLocalConfigPatch = Partial<
  Omit<SupervisorLocalConfig, "config_version" | "api_timeout_secs" | "api_max_steps">
> & {
  expected_version?: number;
  api_timeout_secs?: number | null;
  api_max_steps?: number | null;
};

export interface DirectApiModelsResult {
  models: string[];
  default_model?: string | null;
}

export interface LocalAgent {
  id: string;
  preset: string;
  name: string;
  cmd: string;
  env: Record<string, string>;
  /** 远端只写脱敏视图：已配置的环境变量键名列表（值不回传） */
  env_keys?: string[];
  /** 远端只写脱敏视图：是否已配置环境变量密钥 */
  has_env_secrets?: boolean;
  default_model?: string | null;
  model_options: string[];
  /** CLI 探测到的默认思考档位 */
  default_thinking?: string | null;
  /** CLI 探测到的可用思考档位（Agent 级默认） */
  thinking_options?: string[];
  /** CLI 探测到的按模型区分的真实思考档位映射（空数组表示该模型不支持调节思考） */
  model_thinking_options?: Record<string, string[]>;
  /** 是否已完成过思考档位探测（避免未暴露思考选项的旧 CLI 重复自动探测） */
  thinking_probed?: boolean;
  supports_mcp: boolean;
  supports_supervisor: boolean;
  created_at: string;
  updated_at: string;
}

export interface ScanRoot {
  id: string;
  path: string;
  label: string;
  created_at: string;
}

export interface LocalProject {
  id: string;
  name: string;
  path: string;
  description: string;
  is_favorite: boolean;
  created_at: string;
  updated_at: string;
}

export interface ProjectCandidate {
  project_id: string | null;
  name: string;
  path: string;
  is_registered: boolean;
  is_favorite: boolean;
  match_score: number;
}

export interface CustomMcpServer {
  name: string;
  transport: "stdio" | "http";
  command?: string | null;
  args: string[];
  env: Record<string, string>;
  /** 远端只写脱敏视图：已配置的环境变量键名列表 */
  env_keys?: string[];
  url?: string | null;
  headers: Record<string, string>;
  /** 远端只写脱敏视图：已配置的请求头键名列表 */
  header_keys?: string[];
}

export interface ModelProfile {
  id: string;
  name: string;
  description: string;
  agent_id: string;
  model: string;
  thinking_level: string;
  created_at: string;
  updated_at: string;
}

export interface IdentityProfileBinding {
  profile_id: string;
  preference: string;
}

export interface SubagentAttemptView {
  attempt_index: number;
  profile_id?: string | null;
  profile_name: string;
  agent_id?: string | null;
  agent_name: string;
  model: string;
  status: string;
  error_text?: string | null;
  started_at: string;
  finished_at?: string | null;
}

export interface SubagentIdentity {
  id: string;
  name: string;
  description: string;
  agent_id: string | null;
  model: string;
  thinking_level: string;
  profiles?: IdentityProfileBinding[];
  permission_policy: AcpPermissionPolicy;
  mode: "read" | "write";
  use_worktree: boolean;
  system_prompt: string;
  builtin_tools: string[];
  custom_mcp_servers: CustomMcpServer[];
  created_at: string;
  updated_at: string;
}

export interface SubagentRunView {
  id: string;
  conversation_id: string;
  brain_run_id?: string | null;
  source_client_msg_id?: string | null;
  source_server_msg_id?: string | null;
  identity_id?: string | null;
  identity_name: string;
  profile_id?: string | null;
  profile_name?: string;
  agent_id?: string | null;
  agent_name: string;
  preset: string;
  project_name: string;
  cwd: string;
  mode: "read" | "write" | string;
  use_worktree: boolean;
  worktree_path?: string | null;
  worktree_branch?: string | null;
  baseline_commit?: string | null;
  title: string;
  prompt: string;
  model: string;
  thinking_requested: string;
  thinking_actual: string;
  status: SubagentRunStatus;
  acp_session_key?: string | null;
  summary?: string | null;
  error_text?: string | null;
  diff?: AcpDiffItem[] | Record<string, unknown> | null;
  elapsed_ms?: number | null;
  attempts?: SubagentAttemptView[];
  started_at: string;
  finished_at?: string | null;
  updated_at: string;
  /** 宿主侧单调递增的状态修订号，用于拒绝同一次执行的过期/乱序状态事件 */
  status_rev?: number;
}

export interface SubagentDetailView {
  run: SubagentRunView;
  turns: AcpTurn[];
}

export interface BrainRunView {
  id: string;
  conversation_id: string;
  supervisor_bot_id?: string | null;
  trigger_kind: string;
  source_client_msg_id?: string | null;
  source_server_msg_id?: string | null;
  status: string;
  resumed: boolean;
  model: string;
  thinking_requested: string;
  thinking_actual: string;
  final_text?: string | null;
  error_text?: string | null;
  started_at: string;
  finished_at?: string | null;
}

export interface BrainEventView {
  id: number;
  run_id: string;
  conversation_id: string;
  seq: number;
  kind: string;
  payload: Record<string, unknown>;
  created_at: string;
}

export interface BrainRunDetailView extends BrainRunView {
  events?: BrainEventView[];
}

export interface PendingReplyView {
  id: string;
  conversation_id: string;
  source_client_msg_id: string;
  reply_to_server_msg_id?: string | null;
  reply_client_msg_id: string;
  server_msg_id?: string | null;
  content: string;
  subagent_refs: SubagentRefView[];
  status: "waiting_echo" | "ready" | "synced" | "local_only";
  error_text?: string | null;
  attempts: number;
  created_at: string;
  updated_at: string;
}

export interface LocalScheduleView {
  id: string;
  conversation_id: string;
  name: string;
  schedule_kind: "once" | "interval" | "cron";
  interval_secs?: number | null;
  cron_expr?: string | null;
  prompt: string;
  enabled: boolean;
  max_runs?: number | null;
  run_count: number;
  next_run_at: string;
  last_run_at?: string | null;
  expires_at?: string | null;
  created_at: string;
  updated_at: string;
}

export interface PermissionRuleView {
  id: string;
  identity_id: string;
  project_cwd: string;
  normalized_cmd: string;
  decision: string;
  created_at: string;
}

export interface DirectSessionView {
  id: string;
  agent_id: string;
  cwd: string;
  title: string;
  selected_model: string;
  thinking_level: string;
  permission_policy: AcpPermissionPolicy;
  acp_session_key?: string | null;
  running: boolean;
  diff?: AcpDiffItem[] | Record<string, unknown> | null;
  created_at: string;
  updated_at: string;
  turns?: AcpTurn[];
}

export interface SupervisorDelegationView {
  id: string;
  parent_delegation_id?: string | null;
  root_delegation_id: string;
  hop_depth: number;
  visited_hosts: string[];
  source_host_id: string;
  target_host_id: string;
  source_supervisor_id: string;
  target_supervisor_id: string;
  conversation_id?: string | null;
  title: string;
  goal: string;
  state: "pending" | "running" | "completed" | "failed" | "cancelled";
  result_summary?: string | null;
  error_text?: string | null;
  created_at: string;
  updated_at: string;
}

export type BootstrapOptionalSection = "supervisors" | "acp";

/** GET /v1/bootstrap 统一启动与重连响应（acp 仅桌面端带 include_acp=1 时返回；可选板块失败时省略并写入 degraded） */
export interface BootstrapResponse {
  me: UserPublic;
  conversations: ConversationView[];
  friends: FriendView[];
  requests: RequestsView;
  supervisors?: SupervisorView[];
  acp?: AcpBootstrap;
  degraded?: BootstrapOptionalSection[];
}

/** bootstrap.fetch 返回结果：统一接口或降级路径各域独立结算（仅包含成功域） */
export interface BootstrapResult {
  me?: UserPublic;
  conversations?: ConversationView[];
  friends?: FriendView[];
  requests?: RequestsView;
  supervisors?: SupervisorView[];
  acp?: AcpBootstrap;
  degraded?: BootstrapOptionalSection[];
}

// Harness 机器通知
export type HarnessPolicy = "auto" | "always" | "muted";
export type HarnessKind = "done" | "question" | "approval";

export interface HarnessHookStatus {
  id: "codex" | "claude" | "antigravity" | "pi" | "deepseek";
  name: string;
  detected: boolean;
  status: "installed" | "outdated" | "not_installed" | "error";
  config_path: string;
  events: string[];
  note: string | null;
}

export interface HarnessPresence {
  present_token_id: string | null;
  present_updated_at: string | null;
}

export interface HarnessSettingsView extends HarnessPresence {
  auto_cleanup_days: number;
}

export interface HarnessAttachmentView {
  id: string;
  file_name: string;
  mime: string;
  size: number;
}

export interface HarnessMachineView {
  id: string;
  name: string;
  send_policy: HarnessPolicy;
  online: boolean;
  is_present: boolean;
  host_id?: string | null;
  last_used_at: string | null;
  last_message_at: string | null;
  last_message_preview: string;
  last_message_kind: HarnessKind | null;
  unread_count: number;
  message_count: number;
  created_at: string;
}

export interface HarnessMessageView {
  id: string;
  machine_id: string;
  seq: number;
  kind: HarnessKind;
  harness_name: string;
  project_name: string;
  task_title: string;
  content: string;
  attachment?: HarnessAttachmentView;
  created_at: string;
}

export interface LocalBinding {
  enabled: boolean;
  machine_id: string;
  machine_name: string;
  auto_present_on_focus: boolean;
  auto_away_on_lock: boolean;
  host_id?: string | null;
}

export interface LocalMcpState {
  account: { server_url: string; user_id: string } | null;
  hostname: string;
  config_path: string;
  port: number;
  local_secret: string;
  running: boolean;
  error: string | null;
  binding: LocalBinding | null;
  is_remote_session?: boolean;
}

// ---------- Personal Agent (M1) ----------

export type PersonalAgentDefaultHarness =
  | "auto"
  | "antigravity"
  | "codex"
  | "pi"
  | "deepseek"
  | "claude";

export interface PersonalAgentView {
  enabled: boolean;
  agent_user_id: string | null;
  dm_id: string | null;
  username: string | null;
  display_name: string;
  persona: string;
  default_harness: PersonalAgentDefaultHarness | (string & {});
  has_avatar: boolean;
  avatar_version: number;
  primary_model_id: string | null;
  summary_model_id: string | null;
  summary_follows_primary: boolean;
  effective_summary_model_id: string | null;
  stt_model_id: string | null;
  updated_at: string | null;
}

export interface UpdatePersonalAgentReq {
  enabled?: boolean;
  display_name?: string;
  persona?: string;
  default_harness?: PersonalAgentDefaultHarness;
  primary_model_id?: string | null;
  summary_model_id?: string | null;
  summary_follow_primary?: boolean;
  stt_model_id?: string | null;
}

export type ModelProtocol = "openai_chat" | "openai_responses" | "gemini" | "openai_stt";
export type ModelKind = "llm" | "stt";

export interface ModelCapabilities {
  vision: boolean;
  tools: boolean;
  streaming: boolean;
  thinking: boolean;
  audio_input: boolean;
}

export interface UserModelView {
  id: string;
  provider_id: string;
  provider_name: string;
  model_id: string;
  display_name: string;
  model_kind: ModelKind;
  protocol: ModelProtocol | (string & {});
  capabilities: ModelCapabilities;
  context_limit: number;
  max_output_tokens: number;
}

export interface AdminProviderView {
  id: string;
  name: string;
  protocol: ModelProtocol | (string & {});
  base_url: string;
  has_api_key: boolean;
  enabled: boolean;
  extra_config: Record<string, unknown>;
  created_at: string;
  updated_at: string;
}

export interface CreateProviderReq {
  name: string;
  protocol: ModelProtocol;
  base_url?: string;
  api_key?: string;
  enabled?: boolean;
  extra_config?: Record<string, unknown>;
}

export interface UpdateProviderReq {
  name?: string;
  protocol?: ModelProtocol;
  base_url?: string;
  api_key?: string;
  clear_api_key?: boolean;
  enabled?: boolean;
  extra_config?: Record<string, unknown>;
}

export interface AdminModelView {
  id: string;
  provider_id: string;
  provider_name: string;
  provider_protocol: ModelProtocol | (string & {});
  provider_enabled: boolean;
  has_api_key: boolean;
  model_id: string;
  display_name: string;
  model_kind: ModelKind;
  protocol: ModelProtocol | (string & {});
  capabilities: ModelCapabilities;
  context_limit: number;
  max_output_tokens: number;
  enabled: boolean;
  created_at: string;
  updated_at: string;
}

export interface CreateModelReq {
  provider_id: string;
  model_id: string;
  display_name?: string;
  model_kind: ModelKind;
  protocol?: ModelProtocol;
  capabilities?: ModelCapabilities;
  context_limit: number;
  max_output_tokens: number;
  enabled?: boolean;
}

export interface UpdateModelReq {
  model_id?: string;
  display_name?: string;
  model_kind?: ModelKind;
  protocol?: ModelProtocol;
  capabilities?: ModelCapabilities;
  context_limit?: number;
  max_output_tokens?: number;
  enabled?: boolean;
}

export interface AdminUserGrantsView {
  user_id: string;
  model_ids: string[];
  models: AdminModelView[];
}

export type PersonalAgentHarnessId =
  | "antigravity"
  | "codex"
  | "pi"
  | "deepseek"
  | "claude";

export type PersonalAgentApprovalMode = "ask" | "auto_read" | "allow_all";
export type PersonalAgentProjectSource = "manual" | "discovered" | "hook";

export interface PersonalAgentHarnessView {
  id: PersonalAgentHarnessId | (string & {});
  enabled: boolean;
  version?: string | null;
  capabilities: string[];
  verified_at?: string | null;
  installed?: boolean;
  available?: boolean;
  supports_create?: boolean;
  unavailable_code?: string | null;
  unavailable_reason?: string | null;
}

export interface PersonalAgentProject {
  id: string;
  name: string;
  aliases: string[];
  directories: string[];
  native_harness?: PersonalAgentHarnessId | (string & {}) | null;
  native_project_id?: string | null;
  preferred_harness?: PersonalAgentDefaultHarness | (string & {}) | null;
  source: PersonalAgentProjectSource | (string & {});
}

export interface DiscoveredProjectView {
  id: string;
  name: string;
  directories: string[];
  harness: PersonalAgentHarnessId | (string & {});
  harnesses: string[];
  native_harness?: PersonalAgentHarnessId | (string & {}) | null;
  native_project_id?: string | null;
  source: PersonalAgentProjectSource | (string & {});
  last_seen_at: string;
  matched_project_id?: string | null;
}

export interface HookUpgradeResult {
  harness: string;
  action: "upgraded" | "skipped_installed" | "skipped_not_installed" | "error" | (string & {});
  status: string;
  error?: string | null;
}

export interface AntigravitySidecarSnapshot {
  sidecar_id: string;
  detected: boolean;
  install_status: "not_installed" | "installed" | "outdated" | "error" | (string & {});
  bridge_running: boolean;
  connected: boolean;
  agentapi_available: boolean;
  agentapi_error?: string | null;
  supports_continue: boolean;
  supports_create_in_existing_project: boolean;
}

export interface AntigravitySidecarStatus extends AntigravitySidecarSnapshot {
  display_name: string;
  sidecar_dir: string;
  config_path: string;
  script_path: string;
  harness_enabled: boolean | null;
  last_seen_at: string | null;
  sidecar_version: string | null;
  agentapi_mode: string | null;
  note: string;
}

export interface PersonalAgentCapabilitiesSummary {
  protocol?: string;
  direct_tools?: string[];
  authorized_root_count?: number;
  antigravity_sidecar?: AntigravitySidecarSnapshot;
  cli_harnesses?: Record<string, {
    installed: boolean;
    available: boolean;
    version?: string | null;
    mode?: string | null;
    unavailable_code?: string | null;
    unavailable_reason?: string | null;
    verified_at?: string | null;
  }>;
}

export interface PersonalAgentHostView {
  host_id: string;
  name: string;
  os: string;
  online: boolean;
  personal_agent_v1: boolean;
  my_role: "owner" | "operator" | (string & {});
  grants_version: number;
  bound_machine_id: string | null;
  bound_machine_name: string | null;
  bound_at: string | null;
  local_tools_enabled: boolean;
  approval_mode: PersonalAgentApprovalMode | (string & {});
  default_harness: PersonalAgentDefaultHarness | (string & {});
  allowed_roots: string[];
  harnesses: PersonalAgentHarnessView[];
  projects: PersonalAgentProject[];
  capabilities: PersonalAgentCapabilitiesSummary;
  snapshot_updated_at: string | null;
}

export interface HostHarnessBindingView {
  host_id: string;
  machine_id: string;
  machine_name: string;
  my_role: string;
  bound_at: string;
}

export interface PersonalAgentLocalSettingsView {
  protocol: string;
  host_id: string;
  account_user_id: string;
  local_tools_enabled: boolean;
  local_tools_explicitly_set: boolean;
  approval_mode: PersonalAgentApprovalMode | (string & {});
  allowed_roots: string[];
  default_harness: PersonalAgentDefaultHarness | (string & {});
  harnesses: PersonalAgentHarnessView[];
  projects: PersonalAgentProject[];
  capabilities: PersonalAgentCapabilitiesSummary;
  revision: number;
  updated_at: string;
  discovery_active: boolean;
  discovered_projects: DiscoveredProjectView[];
  rediscovered_at?: string;
}

export interface PersonalAgentLocalSettingsUpdateResult extends PersonalAgentLocalSettingsView {
  hook_upgrades?: HookUpgradeResult[];
}

export interface HarnessTogglePatch {
  id: PersonalAgentHarnessId | (string & {});
  enabled?: boolean;
  version?: string;
  capabilities?: string[];
  verified_at?: string;
}

export interface PersonalAgentLocalSettingsPatch {
  local_tools_enabled?: boolean;
  enable_local_tools_on_first_harness?: boolean;
  approval_mode?: PersonalAgentApprovalMode;
  allowed_roots?: string[];
  default_harness?: PersonalAgentDefaultHarness;
  harnesses?: HarnessTogglePatch[];
  projects?: PersonalAgentProject[];
}

export interface CancelBatchResp {
  batch_id: string;
  status: string;
  received_count: number;
  item_count: number;
}

export interface RetryInputResp {
  input_id: string;
  seq: number;
  status: string;
}

export interface PersonalAgentMessageStatusUpdate {
  message_id: string;
  status: string;
  approval_pending: boolean;
  can_cancel: boolean;
  can_approve: boolean;
  can_reject: boolean;
  artifact_count: number;
}

export interface PersonalAgentMessageStatusView {
  task_id: string;
  operation_id?: string | null;
  event_id?: string | null;
  link_source: string;
  task_kind: string;
  executor: string;
  status: string;
  task_status: string;
  cancel_requested: boolean;
  has_detail: boolean;
  has_instruction: boolean;
  has_result: boolean;
  artifact_count: number;
  approval_pending: boolean;
  approval_id?: string | null;
  approval_callback_supported: boolean;
  can_cancel: boolean;
  can_approve: boolean;
  can_reject: boolean;
}

export interface TaskAttachmentView {
  attachment_id: string;
  available: boolean;
  file_name?: string | null;
  mime?: string | null;
  size?: number | null;
}

export interface TaskArtifactView {
  artifact_id: string;
  attachment_id: string;
  message_id?: string | null;
  task_id: string;
  operation_id?: string | null;
  event_id?: string | null;
  source: string;
  source_path?: string | null;
  available: boolean;
  file_name?: string | null;
  mime?: string | null;
  size?: number | null;
  width?: number | null;
  height?: number | null;
  has_thumb: boolean;
  created_at: string;
}

export interface MessageDetailTargetView {
  host_id: string;
  host_name: string;
  host_online: boolean;
  host_authorized: boolean;
  project_id?: string | null;
  project_name?: string | null;
  native_project_id?: string | null;
  work_dir: string;
  native_session_id?: string | null;
  native_turn_id?: string | null;
  is_child_session?: boolean;
  child_conversation_id?: string | null;
}

export interface MessageDetailApprovalView {
  required: boolean;
  id?: string | null;
  status?: string | null;
  decided_at?: string | null;
  callback_supported: boolean;
  native_ui_required: boolean;
  advice?: string | null;
}

export interface MessageDetailOperationView {
  id: string;
  seq: number;
  kind: string;
  tool_name: string;
  status: string;
  dispatch_state: string;
  queued_while_offline: boolean;
  verbatim: boolean;
  source_message_id?: string | null;
  reply_message_id?: string | null;
  source_recalled?: boolean;
  instruction: string;
  delivered_instruction?: string | null;
  delivered_instruction_truncated?: boolean;
  delivered_attachments: unknown;
  params: Record<string, unknown>;
  attachments: TaskAttachmentView[];
  approval: MessageDetailApprovalView;
  reconcile_status?: string | null;
  reconcile_reason?: string | null;
  receipt_status?: string | null;
  receipt_at?: string | null;
  result_summary?: string | null;
  created_at: string;
  updated_at: string;
}

export interface MessageDetailEventView {
  id: string;
  external_event_id: string;
  kind: string;
  summary: string;
  content: string;
  text_status: "full" | "truncated" | "summary_only" | (string & {});
  content_truncated: boolean;
  content_chars: number;
  not_started?: boolean;
  reason_code?: string | null;
  occurred_at: string;
}

export interface MessageDetailActionsView {
  can_cancel: boolean;
  can_approve: boolean;
  can_reject: boolean;
  cancel_target_op_id?: string | null;
  approval_id?: string | null;
  approval_op_id?: string | null;
  approval_callback_supported: boolean;
  native_ui_required: boolean;
  disabled_reason?: string | null;
}

export interface MessageTaskDetailView {
  message_id: string;
  conversation_id: string;
  link_source: string;
  task_id: string;
  task_kind: string;
  executor: string;
  title: string;
  status: string;
  task_status: string;
  approval_pending: boolean;
  cancel_requested: boolean;
  target: MessageDetailTargetView;
  operation?: MessageDetailOperationView | null;
  event?: MessageDetailEventView | null;
  artifacts: TaskArtifactView[];
  task_artifact_count: number;
  actions: MessageDetailActionsView;
  created_at: string;
  updated_at: string;
}

export interface ClientTaskActionReq {
  action: "cancel" | "approve" | "reject";
  operation_id?: string;
  approval_id?: string;
  client_op_id?: string;
  reason?: string;
}

export interface OperateTaskResp {
  task: {
    id: string;
    status: string;
    cancel_requested: boolean;
    updated_at: string;
  };
  operation: {
    id: string;
    status: string;
    approval_status?: string | null;
    updated_at: string;
  };
  replayed: boolean;
}
