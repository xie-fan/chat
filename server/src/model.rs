use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct UserRow {
    pub id: Uuid,
    pub username: String,
    pub display_name: String,
    pub password_hash: String,
    pub role: String, // "admin" | "user"（账号级，与会话内 memberships.role 无关）
    pub disabled_at: Option<DateTime<Utc>>,
    /// 凭据版本：禁用/重置密码时 +1，旧 access token 与 WS ticket 随之失效
    pub session_version: i32,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    /// 头像存储名（不对外）；NULL = 未设置
    pub avatar_path: Option<String>,
    /// 每次更换/移除 +1，客户端据此失效头像缓存
    pub avatar_version: i32,
    /// 非空 = webhook bot，值是它的主人
    pub bot_owner_id: Option<Uuid>,
    /// 账号类型：'human' | 'bot' | 'supervisor'（旧迁移库回读默认空串，在 UserPublic::from 归一化）
    #[sqlx(default)]
    pub account_kind: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct UserPublic {
    pub id: Uuid,
    pub username: String,
    pub display_name: String,
    pub role: String,
    pub last_seen_at: Option<DateTime<Utc>>,
    /// 头像版本（拼进 GET /users/{id}/avatar?v= 做缓存失效）
    pub avatar_version: i32,
    pub has_avatar: bool,
    pub is_bot: bool,
    pub account_kind: String,
}

impl From<&UserRow> for UserPublic {
    fn from(u: &UserRow) -> Self {
        let kind = if u.account_kind.is_empty() {
            if u.bot_owner_id.is_some() {
                "bot".to_string()
            } else {
                "human".to_string()
            }
        } else {
            u.account_kind.clone()
        };
        Self {
            id: u.id,
            username: u.username.clone(),
            display_name: u.display_name.clone(),
            role: u.role.clone(),
            last_seen_at: u.last_seen_at,
            avatar_version: u.avatar_version,
            has_avatar: u.avatar_path.is_some(),
            is_bot: kind != "human" || u.bot_owner_id.is_some(),
            account_kind: kind,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AuthResponse {
    pub access_token: String,
    pub refresh_token: String,
    pub access_expires_in: i64,
    pub user: UserPublic,
}

#[derive(Debug, Deserialize)]
pub struct RegisterReq {
    pub username: String,
    pub display_name: Option<String>,
    pub password: String,
    /// 设备名（V2 P1-5）：服务端去控制字符并截断 60 字符
    #[serde(default)]
    pub device_label: Option<String>,
    /// invite 模式必填；open/closed 忽略（带了也不校验、不计数）
    #[serde(default)]
    pub invite_code: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct LoginReq {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub device_label: Option<String>,
}

/// POST /users/me/password：旧密码错误返回 403（401 会触发客户端刷新 token 流程）
#[derive(Debug, Deserialize)]
pub struct ChangePasswordReq {
    pub old_password: String,
    pub new_password: String,
}

/// GET /users/me/sessions 的单条：current 按请求 token 的 sid 判定，online = 有在线 WS 连接
#[derive(Debug, Serialize)]
pub struct SessionView {
    pub id: Uuid,
    pub device_label: String,
    pub user_agent: String,
    pub created_at: DateTime<Utc>,
    pub last_used_at: DateTime<Utc>,
    pub current: bool,
    pub online: bool,
}

#[derive(Debug, Deserialize)]
pub struct RefreshReq {
    pub refresh_token: String,
}

#[derive(Debug, Deserialize)]
pub struct LogoutReq {
    pub refresh_token: String,
}

#[derive(Debug, Deserialize)]
pub struct UpdateMeReq {
    pub display_name: String,
}

#[derive(Debug, Deserialize)]
pub struct FriendReqCreate {
    pub username: String,
    #[serde(default)]
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct FriendRequestView {
    pub id: Uuid,
    pub user: UserPublic,
    pub message: String,
    pub direction: &'static str, // "in" | "out"
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct FriendRequestsView {
    pub incoming: Vec<FriendRequestView>,
    pub outgoing: Vec<FriendRequestView>,
}

#[derive(Debug, Serialize)]
pub struct FriendView {
    pub user: UserPublic,
    pub since: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct MemberView {
    pub user: UserPublic,
    pub role: String,
    pub joined_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct AttachmentView {
    pub id: Uuid,
    pub file_name: String,
    pub mime: String,
    pub size: i64,
    /// 图片像素尺寸（上传时解码得到；旧附件/非图片为 None）
    pub width: Option<i32>,
    pub height: Option<i32>,
    /// 有缩略图时可用 GET /files/{id}?thumb=1
    pub has_thumb: bool,
    /// 语音时长（毫秒）；有值即语音消息
    pub duration_ms: Option<i32>,
}

/// 聊天记录卡片预览（MF1）：列表/WS 帧里只带这个摘要，完整快照走 GET /messages/{id}/record。
/// items 最多前 4 条，每条 text 截 60 字；永不含附件 id。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordPreviewItem {
    pub sender_name: String,
    pub kind: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordPreview {
    pub title: String,
    pub count: i64,
    pub items: Vec<RecordPreviewItem>,
}

/// 回复引用预览：只展开一层。deleted=true 时 excerpt 为空，仍保留 id/seq 供跳转。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplyPreview {
    pub message_id: Uuid,
    pub seq: i64,
    pub sender_name: String,
    pub excerpt: String,
    pub kind: String,
    pub deleted: bool,
    /// 被撤回消息的撤回者展示名（渲染「X 撤回了一条消息」）；旧数据无此键 → null
    #[serde(default)]
    pub recalled_by_name: Option<String>,
}

/// 单个 emoji 的聚合视图；reacted_by_me 按观看者个性化，广播时逐成员计算。
#[derive(Debug, Clone, Serialize)]
pub struct ReactionView {
    pub emoji: String,
    pub count: i64,
    pub reacted_by_me: bool,
}

/// 投票选项读模型。voters 仅非匿名投票输出（匿名恒为空数组，不落客户端）。
#[derive(Debug, Clone, Serialize)]
pub struct PollOptionView {
    pub id: Uuid,
    pub index: i32,
    pub label: String,
    pub count: i64,
    pub voters: Vec<Uuid>,
}

/// 投票卡片读模型：挂在 kind='poll' 的消息上，墓碑消息掩去。
/// my_option_ids / voters 由读模型按观看者逐人计算（§8.4）。
#[derive(Debug, Clone, Serialize)]
pub struct PollView {
    pub question: String,
    pub allow_multiple: bool,
    pub anonymous: bool,
    pub closed_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    /// 服务端按数据库 now() 计算的到期态（客户端时钟不可信）
    pub expired: bool,
    /// 投票级单调版本；真实变更与 messages.edit_version 同步 +1
    pub version: i64,
    pub total_voters: i64,
    pub options: Vec<PollOptionView>,
    /// 当前观看者已投的选项 id（匿名投票也返回本人选择）
    pub my_option_ids: Vec<Uuid>,
}

/// 可选组合发送批次元数据：多附件拆分发送时每条携带同一 id、0-based index 与总数 count。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AiBatchContext {
    #[serde(default)]
    pub id: String,
    #[serde(default = "default_invalid_batch_num")]
    pub index: i32,
    #[serde(default = "default_invalid_batch_num")]
    pub count: i32,
}

fn default_invalid_batch_num() -> i32 {
    -1
}

pub const MAX_AI_BATCH_ID_LEN: usize = 64;
pub const MAX_AI_BATCH_COUNT: i32 = 20;

impl AiBatchContext {
    pub fn valid_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= MAX_AI_BATCH_ID_LEN
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if !Self::valid_id(&self.id) {
            return Err("invalid batch id");
        }
        if !(2..=MAX_AI_BATCH_COUNT).contains(&self.count) {
            return Err("batch count must be 2-20");
        }
        if self.index < 0 || self.index >= self.count {
            return Err("batch index out of range");
        }
        Ok(())
    }
}

/// 可选结构化 AI 执行上下文：随消息落库并透传给机器主管宿主（旧客户端/旧宿主忽略）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AiContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_policy: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub referenced_message_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<AiBatchContext>,
    /// 服务端写入的静默通知标记（复用 messages.ai_context 存储，客户端永远不可伪造；读出时提升到 MessageView.notify_silent）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub notify_silent: bool,
}

pub const MAX_AI_REFERENCED_MESSAGES: usize = 20;

impl AiContext {
    /// 清洗并规范化客户端传入的 `ai_context`：裁剪空白、限制长度与引用条数；全空时返回 None。
    pub fn sanitize(self) -> Option<Self> {
        let trim_opt = |v: Option<String>, max_len: usize| -> Option<String> {
            v.map(|s| s.trim().chars().take(max_len).collect::<String>())
                .filter(|s| !s.is_empty())
        };
        let permission_policy = trim_opt(self.permission_policy, 32).filter(|p| {
            matches!(p.as_str(), "ask" | "auto_read" | "allow_all")
        });
        let thinking_level = trim_opt(self.thinking_level, 32);
        let mut seen = std::collections::HashSet::new();
        let referenced_message_ids: Vec<String> = self
            .referenced_message_ids
            .into_iter()
            .filter_map(|id| {
                let t = id.trim().to_string();
                if t.is_empty() || t.len() > 64 || !seen.insert(t.clone()) {
                    None
                } else {
                    Some(t)
                }
            })
            .take(MAX_AI_REFERENCED_MESSAGES)
            .collect();
        let out = Self {
            project_id: trim_opt(self.project_id, 128),
            project_name: trim_opt(self.project_name, 128),
            identity_id: trim_opt(self.identity_id, 128),
            identity_name: trim_opt(self.identity_name, 128),
            model_override: trim_opt(self.model_override, 128),
            thinking_level,
            permission_policy,
            referenced_message_ids,
            // 保留原始 batch 字段，由 write_message 严格校验边界与冲突，避免静默丢弃非法批次。
            batch: self.batch,
            // 服务端专属控制标记：忽略并清零客户端传入值。
            notify_silent: false,
        };
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.project_id.is_none()
            && self.project_name.is_none()
            && self.identity_id.is_none()
            && self.identity_name.is_none()
            && self.model_override.is_none()
            && self.thinking_level.is_none()
            && self.permission_policy.is_none()
            && self.referenced_message_ids.is_empty()
            && self.batch.is_none()
            && !self.notify_silent
    }

    /// 生成紧凑的单行回退摘要，便于不支持结构化 `ai_context` 的旧宿主或日志参考。
    pub fn summary_line(&self) -> String {
        let mut parts = Vec::new();
        if let Some(p) = self.project_name.as_deref().or(self.project_id.as_deref()) {
            parts.push(format!("项目={p}"));
        }
        if let Some(i) = self.identity_name.as_deref().or(self.identity_id.as_deref()) {
            parts.push(format!("身份={i}"));
        }
        if let Some(m) = self.model_override.as_deref() {
            parts.push(format!("模型={m}"));
        }
        if let Some(t) = self.thinking_level.as_deref() {
            parts.push(format!("思考={t}"));
        }
        if let Some(p) = self.permission_policy.as_deref() {
            parts.push(format!("权限={p}"));
        }
        if !self.referenced_message_ids.is_empty() {
            parts.push(format!("引用={}条", self.referenced_message_ids.len()));
        }
        parts.join(" · ")
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageView {
    pub id: Uuid,
    pub conversation_id: Uuid,
    pub seq: i64,
    pub sender_id: Uuid,
    pub sender_username: String,
    pub sender_name: String,
    pub content: String,
    pub kind: String, // "text" | "image" | "file" | "audio" | "poll" | "chat_record" | "system"
    pub attachment: Option<AttachmentView>,
    pub mentions: Vec<Uuid>, // 被 @ 的用户 id（群聊）
    pub reply_to_id: Option<Uuid>,
    pub reply_to_preview: Option<ReplyPreview>,
    pub edited_at: Option<DateTime<Utc>>,
    /// 消息级单调变更版本：编辑/软删除/reaction 实际变更均 +1
    pub edit_version: i32,
    /// 软删除时间；墓碑消息的正文/附件/提及已被读模型掩去
    pub deleted_at: Option<DateTime<Utc>>,
    pub reactions: Vec<ReactionView>,
    /// kind='poll' 时的投票卡片数据（个性化字段按观看者计算）；旧客户端忽略，看 content 占位
    pub poll: Option<PollView>,
    /// kind='chat_record' 时的卡片摘要（前 4 条、每条 60 字）；撤回后为 null
    pub record_preview: Option<RecordPreview>,
    pub created_at: DateTime<Utc>,
    /// 发送者当前头像版本 / 是否有头像（消息行头像用，免得客户端逐人查）
    pub sender_avatar_version: i32,
    pub sender_has_avatar: bool,
    /// 转发消息：原发送者展示名快照
    pub forwarded_from: Option<String>,
    /// 是否已撤回（= deleted_at 非空）。旧客户端只看 deleted_at。
    pub recalled: bool,
    /// 撤回发起者（= deleted_by）：本人撤回或群主撤群内消息；无 deleted_by 的历史墓碑为 null
    pub recalled_by: Option<Uuid>,
    /// 撤回者展示名；deleted_by 为 NULL 时为 null
    pub recalled_by_name: Option<String>,
    /// 仅 REST 撤回响应、且发起者是该附件上传者时携带：
    /// 客户端凭它走 GET /files/{id}/recalled 取回或按 reuse_attachment_id 重发。
    /// 广播帧与普通视图永为 null（不序列化）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recalled_attachment_id: Option<Uuid>,
    /// kind='supervisor_card' 时的机器主管任务摘要卡（按观看者宿主权限脱敏）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supervisor_card: Option<crate::supervisor::SupervisorCardView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_refs: Option<Vec<crate::supervisor::SubagentRefView>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor_approval: Option<crate::supervisor::SupervisorApprovalView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_context: Option<AiContext>,
    /// 个人 Agent 受控设备消息的统一静默标记（为 true 时服务端推送与客户端本地提醒均静默，仍保留消息与已读同步）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub notify_silent: bool,
    /// 个人 Agent 私聊消息的轻量任务/当轮状态标志（展开时再按需请求 GET /v1/personal-agent/messages/{id}/detail）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_agent_task: Option<crate::personal_agent::PersonalAgentMessageStatusView>,
    /// 个人 Agent 失败提示消息对应的可重试输入 ID（仅当前主人、唯一 DM、未撤回且允许重试时水合）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_agent_retry_input_id: Option<Uuid>,
}

/// 群公告（会话列表随 ConversationView 下发；清空时整字段为 null）。
#[derive(Debug, Clone, Serialize)]
pub struct AnnouncementView {
    pub text: String,
    pub updated_by_name: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
}

/// PUT /conversations/{id}/announcement：null 或空字符串表示清空。
#[derive(Debug, Deserialize)]
pub struct AnnouncementReq {
    pub text: Option<String>,
}

/// 会话偏好（用户维度，仅本人可见、同步本人全部设备）。
/// 无偏好行时全默认；updated_at 为 NULL 表示从未写入。
#[derive(Debug, Clone, Default, Serialize, sqlx::FromRow)]
pub struct ConversationPref {
    pub pinned_at: Option<DateTime<Utc>>,
    pub archived_at: Option<DateTime<Utc>>,
    /// 定时静音截止；NULL 只表示无定时静音（永久静音看 mute_forever）
    pub muted_until: Option<DateTime<Utc>>,
    pub mute_forever: bool,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize)]
pub struct ConversationView {
    pub id: Uuid,
    pub kind: String,
    pub name: Option<String>,
    pub owner_id: Option<Uuid>,
    pub peer: Option<UserPublic>,
    pub member_count: i64,
    pub last_seq: i64,
    pub unread_count: i64,
    pub has_mention: bool, // 有未读的 @我 消息
    pub last_message: Option<MessageView>,
    /// 本人对该会话的偏好（置顶/静音/归档）；旧客户端可忽略
    pub preference: ConversationPref,
    /// 群公告；私聊 / 文件传输助手 / 未设置时为 null。旧客户端忽略
    pub announcement: Option<AnnouncementView>,
    pub created_at: DateTime<Utc>,
}

/// PUT /conversations/{id}/preferences：只更新显式字段，缺省字段保持不变；
/// JSON null 与缺省等价（null 不作为 forever）。
#[derive(Debug, Deserialize)]
pub struct PrefUpdateReq {
    pub pinned: Option<bool>,
    pub archived: Option<bool>,
    pub mute: Option<PrefMuteReq>,
}

#[derive(Debug, Deserialize)]
pub struct PrefMuteReq {
    pub mode: String, // "none" | "until" | "forever"
    pub until: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize)]
pub struct ConversationDetail {
    pub id: Uuid,
    pub kind: String,
    pub name: Option<String>,
    pub owner_id: Option<Uuid>,
    pub members: Vec<MemberView>,
    pub last_seq: i64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
pub struct GroupCreateReq {
    pub name: Option<String>,
    pub member_ids: Vec<Uuid>,
}

#[derive(Debug, Deserialize)]
pub struct AddMembersReq {
    pub user_ids: Vec<Uuid>,
}

#[derive(Debug, Deserialize)]
pub struct RenameReq {
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct MessagesPage {
    pub messages: Vec<MessageView>,
    pub has_more: bool,
}

#[derive(Debug, Serialize)]
pub struct TicketRes {
    pub ticket: String,
    pub expires_in: u64,
}

#[derive(Debug, Deserialize)]
pub struct WsTicketQuery {
    pub ticket: String,
    #[serde(default)]
    pub role: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsIn {
    Ping,
    HarnessBind {
        token_id: Uuid,
    },
    HarnessUnbind,
    AcpSubscribe {
        session_id: Uuid,
    },
    AcpUnsubscribe {
        session_id: Uuid,
    },
    SubagentSubscribe {
        host_id: Uuid,
        run_id: String,
        #[serde(default)]
        after_seq: Option<i64>,
    },
    SubagentUnsubscribe {
        host_id: Uuid,
        run_id: String,
    },
    SendMessage {
        conversation_id: Uuid,
        client_msg_id: Option<String>,
        #[serde(default)]
        request_id: Option<String>,
        content: String,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        attachment_id: Option<Uuid>,
        /// 撤回附件重发：引用自己已撤回消息上的附件（TTL 内），服务端克隆出新行
        #[serde(default)]
        reuse_attachment_id: Option<Uuid>,
        /// 回复目标：必须是同会话消息
        #[serde(default)]
        reply_to_id: Option<Uuid>,
        /// 可选结构化 AI 执行上下文（项目/身份/模型/思考/权限/引用消息）
        #[serde(default)]
        ai_context: Option<AiContext>,
    },
    Typing {
        conversation_id: Uuid,
    },
    /// 旧客户端的前台状态上报（V2 P3-3）。推送已不再看它，只为不回 bad_frame 而保留解析
    ClientState {
        #[allow(dead_code)]
        active: bool,
    },
    Read {
        conversation_id: Uuid,
        seq: i64,
    },
    Sync {
        conversation_id: Uuid,
        last_seq: i64,
        #[serde(default)]
        request_id: Option<String>,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsOut {
    Pong,
    Message {
        message: MessageView,
        #[serde(skip_serializing_if = "Option::is_none")]
        client_msg_id: Option<String>,
    },
    MessageAck {
        client_msg_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        message: MessageView,
    },
    Typing {
        conversation_id: Uuid,
        user: UserPublic,
    },
    Presence {
        user_id: Uuid,
        online: bool,
        last_seen_at: Option<DateTime<Utc>>,
    },
    PresenceInit {
        online: Vec<Uuid>,
    },
    ReadSync {
        conversation_id: Uuid,
        seq: i64,
    },
    SyncMessages {
        conversation_id: Uuid,
        #[serde(skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        messages: Vec<MessageView>,
        /// 还有更多 seq > 本页末尾 的消息待拉取（超过单页上限时逐页续拉）
        has_more: bool,
    },
    /// 编辑成功广播；reactions 已按接收者个性化，需逐成员单独成帧
    MessageUpdated {
        conversation_id: Uuid,
        message: MessageView,
        edit_version: i32,
    },
    /// 撤回广播（帧名保留 message_deleted 兼容旧客户端）：携带完整墓碑视图
    /// （id/seq 保留，正文/附件/reaction 已被读模型掩去），
    /// 与 message_updated/reaction_update 一样整视图按 (id, edit_version) 合并——
    /// 部分字段帧会因全局版本互相吞掉更新（反序交付丢正文）。
    MessageDeleted {
        conversation_id: Uuid,
        message: MessageView,
        edit_version: i32,
    },
    /// reaction 聚合变更：携带完整消息视图（reactions 按接收者个性化，逐成员成帧）
    ReactionUpdate {
        conversation_id: Uuid,
        message: MessageView,
        edit_version: i32,
    },
    /// 会话偏好变更：只发给当前 uid 的全部连接（偏好仅本人可见，不广播给其他成员）
    PreferenceUpdated {
        conversation_id: Uuid,
        preference: ConversationPref,
    },
    Invalidate {
        what: &'static str, // "friends" | "conversations" | "requests" | "me"
    },
    /// 置顶列表变更：成员收到后重新拉 GET /conversations/{id}/pins
    PinsUpdated {
        conversation_id: Uuid,
    },
    Error {
        code: &'static str,
        message: String,
        client_msg_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        conversation_id: Option<Uuid>,
    },
    SupervisorActivity {
        conversation_id: Uuid,
        supervisor_bot_id: Uuid,
        run_id: String,
        phase: String,
        label: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        thinking_requested: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        thinking_actual: Option<String>,
        #[serde(default)]
        is_error: bool,
        ts: i64,
    },
    SupervisorApprovalUpdated {
        conversation_id: Uuid,
        message_id: Option<Uuid>,
        approval: crate::supervisor::SupervisorApprovalView,
    },
    SubagentStream {
        host_id: Uuid,
        run_id: String,
        seq: i64,
        event: serde_json::Value,
    },
    /// 个人 Agent 离开机器后对仍待处理的原生审批单次补提醒（按权威 message_id 关联，不发重复聊天消息）。
    PersonalAgentReminder {
        conversation_id: Uuid,
        message_id: Uuid,
        message_seq: i64,
        task_id: Uuid,
        #[serde(skip_serializing_if = "Option::is_none")]
        operation_id: Option<Uuid>,
        event_id: Uuid,
        host_id: Uuid,
        machine_id: Uuid,
        title: String,
        summary: String,
        reason: &'static str,
        reminded_at: DateTime<Utc>,
    },
    /// 个人 Agent 任务/操作/审批/产物状态变化时的轻量同步帧（仅发给主人本人，不含长指令/原文/附件内容）。
    PersonalAgentTaskUpdated {
        conversation_id: Uuid,
        task_id: Uuid,
        task_status: String,
        cancel_requested: bool,
        message_ids: Vec<Uuid>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        message_updates: Vec<crate::personal_agent::PersonalAgentMessageStatusUpdate>,
        #[serde(skip_serializing_if = "Option::is_none")]
        operation_id: Option<Uuid>,
        #[serde(skip_serializing_if = "Option::is_none")]
        operation_status: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        approval_status: Option<String>,
        artifact_count: i64,
        updated_at: DateTime<Utc>,
    },
}

// ---------- 消息生命周期 REST ----------

#[derive(Debug, Deserialize)]
pub struct EditMessageReq {
    pub content: String,
    /// 必填：等于当前 edit_version 才允许写入，冲突返回 409
    pub expected_version: i32,
    pub client_op_id: Option<Uuid>,
}

/// DELETE /messages/{id} 与 reactions 端点的可选幂等键（query 参数携带；非 UUID 自动 400）
#[derive(Debug, Deserialize)]
pub struct ClientOpQuery {
    pub client_op_id: Option<Uuid>,
}

/// 重连后批量刷新本地缓存消息：按 id 回读正文/墓碑/reaction/回复预览（每批 ≤100）
#[derive(Debug, Deserialize)]
pub struct RefreshMessagesReq {
    pub ids: Vec<Uuid>,
}

// ---------- 轻量投票 REST ----------
// 投票 mutation 只走 REST（WS 不新增 mutation 帧）；同步复用现有广播：
// 创建 → message 帧，投票/关闭 → message_updated（完整个性化 MessageView）。

/// POST /conversations/{id}/polls：创建投票（仅群聊）。
/// 复用发消息事务的 seq 与 client_msg_id 幂等键；kind='poll'，content='[投票] question'。
#[derive(Debug, Deserialize)]
pub struct CreatePollReq {
    pub question: String,
    pub options: Vec<String>,
    #[serde(default)]
    pub allow_multiple: bool,
    #[serde(default)]
    pub anonymous: bool,
    pub expires_at: Option<DateTime<Utc>>,
    /// 与 send_message 同一幂等键空间（重试/重复提交收敛到同一条消息）
    pub client_msg_id: Option<String>,
    /// 契约参数（不持久化；创建幂等由 client_msg_id 承担）
    pub client_op_id: Option<Uuid>,
}

/// PUT /messages/{id}/poll/votes：替换本人选择集合（空数组 = 撤票）。
#[derive(Debug, Deserialize)]
pub struct VotePollReq {
    pub option_ids: Vec<Uuid>,
    /// 契约参数（投票本身是状态替换幂等，无需持久化 op_id）
    pub client_op_id: Option<Uuid>,
}

// ---------- 转发 / 收藏（V2 P2-4） ----------

/// POST /messages/{id}/forward：把一条消息复制到最多 10 个目标会话（去重后）。
/// 收藏 = 转发到本人的文件传输助手，客户端用同一端点。
#[derive(Debug, Deserialize)]
pub struct ForwardReq {
    /// 目标会话 id 列表：1..=10（服务端去重；空/超界 400）
    pub conversation_ids: Vec<Uuid>,
    /// 必填：发起者幂等键（同 op+同目标重试返回同一条消息，不重复广播）
    pub client_op_id: Uuid,
    /// 可选（MF1）：转发聊天记录内的单个附件条目。
    /// 指向一条 attachments 行（其 record_message_id 必须等于路径上的 {id}）；
    /// 命中后按快照条目的 kind/署名转发为普通附件消息。
    #[serde(default)]
    pub record_attachment_id: Option<Uuid>,
}

#[derive(Debug, Serialize)]
pub struct ForwardResultItem {
    pub conversation_id: Uuid,
    pub ok: bool,
    /// ok=true：转发者视角的完整消息视图（含 forwarded_from 快照）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<MessageView>,
    /// ok=false：稳定错误码（forbidden / not_friends / bad_request）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// ok=false：面向用户的中文原因（与 WS 错误帧口径一致）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_text: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ForwardResp {
    /// 与请求目标顺序一一对应；逐条独立成败（HTTP 恒 200，除非源侧统一被拒）
    pub results: Vec<ForwardResultItem>,
}

// ---------- 批量转发 / 合并转发（MF1） ----------

/// POST /messages/forward-batch：同一源会话选 1..=100 条消息，逐条或合并转发到 1..=10 个目标。
#[derive(Debug, Deserialize)]
pub struct ForwardBatchReq {
    /// 源会话 id：所有 message_ids 必须属于它
    pub conversation_id: Uuid,
    /// 源消息 id 列表：1..=100（服务端去重保序）；不属该会话/已撤回/投票按原因跳过
    pub message_ids: Vec<Uuid>,
    /// 目标会话 id 列表：1..=10（服务端去重保序）
    pub targets: Vec<Uuid>,
    /// "merged" = 每目标一条 chat_record；"separate" = 按 seq 逐条转发
    pub mode: String,
    /// 必填：发起者幂等键
    pub client_op_id: Uuid,
}

/// 跳过原因计数（闭集：unavailable / recalled / poll / too_deep）。
/// 请求级算一次，顶层与各 target 结果中原样拷贝；计数为 0 的键不出现。
pub type SkipMap = std::collections::BTreeMap<String, i64>;

#[derive(Debug, Serialize)]
pub struct ForwardBatchTarget {
    pub conversation_id: Uuid,
    pub ok: bool,
    /// 本会话成功写入的消息数（merged=1；separate=实际写入条数；幂等重放也算）
    pub forwarded: i64,
    /// ok=true：写入消息 id 列表（按 seq 序）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_ids: Option<Vec<Uuid>>,
    /// ok=false：稳定错误码 + 面向用户的中文原因
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ForwardBatchError>,
    /// 与顶层 skipped 相同（每目标一份拷贝）
    pub skipped: SkipMap,
}

#[derive(Debug, Serialize)]
pub struct ForwardBatchError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct ForwardBatchResp {
    /// 与请求目标顺序一一对应
    pub results: Vec<ForwardBatchTarget>,
    /// 源侧一次计算的跳过汇总（对全部目标相同）
    pub skipped: SkipMap,
}

// 软删除/reaction 的 REST 响应均为发起者视角的完整 MessageView：
// 与 WS 广播同形，客户端统一按 (id, edit_version) 整视图合并。

// ---------- 后台管理（仅 admin） ----------

#[derive(Debug, Serialize)]
pub struct AdminOverview {
    pub user_count: i64,
    pub admin_count: i64,
    pub disabled_count: i64,
    pub message_count: i64,
    pub dm_count: i64,
    pub group_count: i64,
    pub attachment_count: i64,
    pub attachment_bytes: i64,
    pub online_users: i64,
    pub online_conns: i64,
}

#[derive(Debug, Serialize)]
pub struct AdminUserView {
    pub id: Uuid,
    pub username: String,
    pub display_name: String,
    pub role: String,
    pub disabled_at: Option<DateTime<Utc>>,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub online: bool,
    pub avatar_version: i32,
    pub has_avatar: bool,
    /// 该用户附件已用存储（按 storage_path 去重）
    pub storage_bytes: i64,
}

/// GET /users/me/storage（V2 P2-1）：quota_bytes 为 null 表示不限额
#[derive(Debug, Serialize)]
pub struct StorageView {
    pub used_bytes: i64,
    pub quota_bytes: Option<i64>,
}

fn deserialize_query_bool<'de, D>(d: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match Option::<String>::deserialize(d)?.as_deref() {
        Some("1") | Some("true") | Some("TRUE") => Ok(true),
        Some("0") | Some("false") | Some("FALSE") | Some("") | None => Ok(false),
        Some(other) => Err(serde::de::Error::custom(format!(
            "invalid boolean query value: {other}"
        ))),
    }
}

#[derive(Debug, Deserialize)]
pub struct AdminUsersQuery {
    pub q: Option<String>,
    #[serde(default)]
    pub offset: i64,
    #[serde(default, deserialize_with = "deserialize_query_bool")]
    pub human_only: bool,
}

#[derive(Debug, Deserialize)]
pub struct SetRoleReq {
    pub role: String, // "admin" | "user"
}

#[derive(Debug, Deserialize)]
pub struct ResetPasswordReq {
    pub password: String,
}

#[cfg(test)]
mod tests {
    use super::{AiBatchContext, AiContext};

    #[test]
    fn ai_context_sanitize_trims_dedupes_caps_and_validates_policy() {
        assert_eq!(AiContext::default().sanitize(), None);

        let raw = AiContext {
            project_id: Some("  proj-1  ".into()),
            project_name: Some("  chat-app ".into()),
            identity_id: Some("   ".into()),
            identity_name: Some(" Reviewer ".into()),
            model_override: Some(" claude-3.7-sonnet ".into()),
            thinking_level: Some(" high ".into()),
            permission_policy: Some("invalid_policy".into()),
            referenced_message_ids: (0..30)
                .map(|i| if i == 5 { "m-1".into() } else { format!(" m-{i} ") })
                .collect(),
            batch: None,
            notify_silent: true,
        };
        let cleaned = raw.sanitize().expect("non-empty context");
        assert!(!cleaned.notify_silent);
        assert_eq!(cleaned.project_id.as_deref(), Some("proj-1"));
        assert_eq!(cleaned.project_name.as_deref(), Some("chat-app"));
        assert_eq!(cleaned.identity_id, None);
        assert_eq!(cleaned.identity_name.as_deref(), Some("Reviewer"));
        assert_eq!(cleaned.model_override.as_deref(), Some("claude-3.7-sonnet"));
        assert_eq!(cleaned.thinking_level.as_deref(), Some("high"));
        assert_eq!(cleaned.permission_policy, None);
        assert_eq!(cleaned.referenced_message_ids.len(), 20);
        assert_eq!(cleaned.referenced_message_ids[0], "m-0");
        assert_eq!(cleaned.referenced_message_ids[1], "m-1");
        assert_eq!(
            cleaned
                .referenced_message_ids
                .iter()
                .filter(|id| id.as_str() == "m-1")
                .count(),
            1
        );

        let valid_policy = AiContext {
            permission_policy: Some("auto_read".into()),
            ..Default::default()
        }
        .sanitize()
        .expect("valid policy");
        assert_eq!(valid_policy.permission_policy.as_deref(), Some("auto_read"));
    }

    #[test]
    fn ai_context_summary_line_formats_present_fields() {
        let ctx = AiContext {
            project_name: Some("chat-app".into()),
            identity_name: Some("Reviewer".into()),
            model_override: Some("gpt-5".into()),
            thinking_level: Some("medium".into()),
            permission_policy: Some("auto_read".into()),
            referenced_message_ids: vec!["m1".into(), "m2".into()],
            ..Default::default()
        };
        let summary = ctx.summary_line();
        assert!(summary.contains("项目=chat-app"));
        assert!(summary.contains("身份=Reviewer"));
        assert!(summary.contains("模型=gpt-5"));
        assert!(summary.contains("思考=medium"));
        assert!(summary.contains("权限=auto_read"));
        assert!(summary.contains("引用=2条"));
        assert_eq!(AiContext::default().summary_line(), "");
    }

    #[test]
    fn ai_batch_context_validates_bounds_and_preserves_in_sanitize() {
        let valid = AiBatchContext {
            id: "batch_01-aZ".into(),
            index: 1,
            count: 3,
        };
        assert!(valid.validate().is_ok());

        let only_batch = AiContext {
            batch: Some(valid.clone()),
            ..Default::default()
        };
        assert_eq!(only_batch.sanitize().and_then(|c| c.batch), Some(valid));

        for bad in [
            AiBatchContext { id: "".into(), index: 0, count: 2 },
            AiBatchContext { id: "bad space".into(), index: 0, count: 2 },
            AiBatchContext { id: "a".repeat(65), index: 0, count: 2 },
            AiBatchContext { id: "b1".into(), index: 0, count: 1 },
            AiBatchContext { id: "b1".into(), index: 0, count: 21 },
            AiBatchContext { id: "b1".into(), index: -1, count: 2 },
            AiBatchContext { id: "b1".into(), index: 2, count: 2 },
        ] {
            assert!(bad.validate().is_err(), "expected invalid: {bad:?}");
        }

        // 缺省字段反序列化后应由 validate 明确拒绝而非被静默忽略
        let partial: AiContext =
            serde_json::from_str(r#"{"batch":{"id":"b1","index":0}}"#).unwrap();
        let batch = partial.sanitize().and_then(|c| c.batch).unwrap();
        assert!(batch.validate().is_err());
    }
}
