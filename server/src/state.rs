use crate::config::Config;
use crate::error::AppResult;
use dashmap::DashMap;
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;
use uuid::Uuid;

pub type SharedState = Arc<AppState>;

/// 连接出站事件：普通帧，或踢下线（先推 payload 帧再主动断开 socket）
pub enum ConnMsg {
    Frame(String),
    Shutdown(String),
}

/// 单连接出站队列上限。对端读不动（弱网/死连接）时队列满 → 断开，客户端重连后按 seq 补齐。
/// ponytail: 按帧数限，不按字节；大帧多的场景再改字节预算。
pub const CONN_QUEUE: usize = 1024;
pub const HOST_CONTROL_QUEUE: usize = 256;

/// 单条在线连接：出站事件发送端 + 所属登录会话（老连接可为 None）
pub struct Conn {
    pub tx: mpsc::Sender<ConnMsg>,
    pub sid: Option<Uuid>,
    /// 出站队列满（或已关）时置位，会话循环看到后断开
    pub stalled: Arc<AtomicBool>,
}

impl Conn {
    /// 非阻塞投递：广播方绝不等慢连接
    fn push(&self, m: ConnMsg) {
        if self.tx.try_send(m).is_err() {
            self.stalled.store(true, Ordering::Relaxed);
        }
    }
}

/// user_id -> (conn_id -> 连接)
pub type ConnMap = DashMap<Uuid, DashMap<Uuid, Conn>>;
pub type SubagentSubs = DashMap<(Uuid, String), HashSet<(Uuid, Uuid)>>;

/// 一次性 WS ticket 的内容：签发时的用户、凭据版本与登录会话
pub struct TicketGrant {
    pub uid: Option<Uuid>,
    pub session_version: i64,
    pub sid: Option<Uuid>,
    pub host_id: Option<Uuid>,
    pub host_token_id: Option<Uuid>,
    pub issued: Instant,
}

/// All transitions use the acp_hosts entry's write lock. Never hold it across an await.
pub(crate) struct SupervisorInbox {
    pub catchup_in_progress: bool,
    pub rescan_needed: bool,
    pub pump: Option<tokio::task::JoinHandle<()>>,
    /// Highest ordered enqueue or safely skipped prefix, scoped to this connection.
    pub max_contiguous_dispatched: HashMap<Uuid, i64>,
}

impl SupervisorInbox {
    fn new(host_first_v1: bool) -> Self {
        Self {
            catchup_in_progress: host_first_v1,
            rescan_needed: false,
            pump: None,
            max_contiguous_dispatched: HashMap::new(),
        }
    }
}

impl Drop for SupervisorInbox {
    fn drop(&mut self) {
        // A superseded socket may still be blocked on a full outbound queue.
        if let Some(pump) = &self.pump {
            pump.abort();
        }
    }
}

/// 已接入的 ACP 宿主节点 WS 连接
pub struct AcpHostConn {
    pub uid: Option<Uuid>,
    pub token_id: Option<Uuid>,
    pub conn_id: Uuid,
    pub sid: Option<Uuid>,
    pub tx: mpsc::Sender<ConnMsg>,
    pub ctrl_tx: mpsc::Sender<ConnMsg>,
    pub ctrl_close: Arc<tokio::sync::Notify>,
    pub run_ids: bool,
    pub run_survival: bool,
    pub host_first_v1: bool,
    pub personal_agent_v1: bool,
    pub desktop_account_scoped: bool,
    pub active_account_user_id: Option<Uuid>,
    pub pa_reconciled: bool,
    pub(crate) inbox: SupervisorInbox,
}

impl AcpHostConn {
    /// A lost revocation would leave a stale grant until its lease expires. Wake
    /// the socket even if it is blocked on a write or has not started polling.
    pub(crate) fn push_control(&self, msg: ConnMsg) -> bool {
        if self.ctrl_tx.try_send(msg).is_err() {
            self.ctrl_close.notify_one();
            return false;
        }
        true
    }
}

/// 待宿主响应的单个 ACP RPC 请求，绑定到具体的宿主与连接实例。
pub struct PendingHostRpc {
    pub host_id: Uuid,
    pub conn_id: Uuid,
    pub tx: tokio::sync::oneshot::Sender<Result<serde_json::Value, String>>,
}

pub struct AppState {
    pub pool: PgPool,
    pub cfg: Config,
    pub(crate) client_latest: tokio::sync::Mutex<Option<crate::client_update::CachedLatest>>,
    pub(crate) fcm: Option<crate::fcm::FcmFile>,
    pub conns: ConnMap,
    /// ACP 宿主节点在线连接：host_id -> AcpHostConn
    pub acp_hosts: DashMap<Uuid, AcpHostConn>,
    /// ACP session subscriptions per ordinary client connection.
    pub acp_subs: DashMap<Uuid, HashSet<Uuid>>,
    pub acp_sub_active: DashMap<Uuid, bool>,
    pub subagent_subs: SubagentSubs,
    acp_host_locks: [tokio::sync::Mutex<()>; 64],
    /// 待宿主响应的 ACP RPC 请求：req_id -> PendingHostRpc
    pub acp_rpc_wait: DashMap<Uuid, PendingHostRpc>,
    /// 一次性 ACP headless host 配对码：code -> (uid, issued)
    pub acp_pair_codes: DashMap<String, (Uuid, Instant)>,
    /// 一次性 WS ticket -> 授权信息
    pub tickets: DashMap<String, TicketGrant>,
    /// 简易限流：key -> 时间戳窗口
    pub rate: DashMap<String, Vec<Instant>>,
    /// 每次在线/离线翻转加一。广播前再核对，避免连上和断开交错时把状态写反。
    epochs: DashMap<Uuid, u64>,
    /// (user_id, conversation_id) -> 最近一次推送时刻。既是合并窗口，也标记「手机上还挂着这会话的通知」，
    /// 已读时据此去 ntfy 清通知并移除。
    /// ponytail: 单实例内存状态，重启即丢：重启前推的通知读了也不会被自动清，需在手机上手动划掉。
    pub push_last: DashMap<(Uuid, Uuid), Instant>,
    /// 推送合并窗口（毫秒），默认 30s；测试可调小
    pub push_coalesce_ms: AtomicU64,
    /// V2 P3-3：WS 入站静默超时（毫秒），默认 75s ≈ 2.5 个 ping 周期；测试可调小
    pub ws_idle_timeout_ms: AtomicU64,
    /// V2 P3-3：WS ping 周期（毫秒），默认 30s；与超时一起调小做心跳测试
    pub ws_ping_interval_ms: AtomicU64,
    /// V2 P4-1：维护模式。为 true 时除正在执行的恢复请求外所有 /v1 请求 503（含 WS 升级）。
    pub maintenance: AtomicBool,
    pub(crate) maintenance_started: tokio::sync::Notify,
    /// 维护开始前发出的后台任务不能影响恢复后的数据库。
    pub(crate) restore_epoch: AtomicU64,
    /// 恢复前等待已经开始的数据库和附件操作结束。
    pub(crate) storage_barrier: tokio::sync::RwLock<()>,
    /// V2 P4-1：备份/恢复互斥锁（同一时间只允许一个备份生成或一次恢复进行）。
    pub backup_busy: AtomicBool,
    /// bot id → 在 GET /bot/updates 上长轮询的请求；有发给它的新消息时 notify_waiters 叫醒。
    /// 和 conns 一样是单实例内存状态。
    pub bot_wake: DashMap<Uuid, Arc<tokio::sync::Notify>>,
    /// 同一用户的在场切换、通知判定与 WS 绑定按顺序执行。锁内不等待上传或网络推送。
    harness_locks: [tokio::sync::Mutex<()>; 64],
    pub harness_machine_conns: DashMap<Uuid, HashSet<Uuid>>,
    pub harness_conn_machine: DashMap<Uuid, (Uuid, Uuid)>,
    pub harness_disconnect_grace_ms: AtomicU64,
    /// 机器 → 最后一次下线的标记。重连后再次断开也要享有完整宽限期。
    pub(crate) harness_disconnects: DashMap<Uuid, Uuid>,
    pub(crate) harness_push_tasks: DashMap<Uuid, Option<tokio::task::JoinHandle<()>>>,
    /// 机器主管事件调度唤醒信号
    pub supervisor_wake: tokio::sync::Notify,
    /// `acp_cli` 驱动等待宿主回传 `wakeup_done` 的一次性通道：wakeup_id -> sender
    pub wakeup_waiters:
        DashMap<Uuid, tokio::sync::oneshot::Sender<crate::supervisor::WakeupOutcome>>,
    /// 单次唤醒内 `post_message` 计数（硬上限 5 条）
    pub wakeup_msg_counts: DashMap<Uuid, usize>,
    /// 宿主事件流 `host_seq` 去重高水位：(session_id, run_id) -> last_host_seq
    pub host_seq_hwm: DashMap<(Uuid, Uuid), u64>,
    /// 可选工具 API 基础 URL 覆盖（集成测试或反向代理场景注入）
    pub supervisor_tool_base_url: tokio::sync::RwLock<Option<String>>,
    /// 是否允许 `builtin_api`/`custom_http` 驱动访问 loopback/私网地址（默认 false 防 SSRF；
    /// 自托管 Ollama/vLLM 可通过 `SUPERVISOR_ALLOW_PRIVATE_URLS=true` 显式开启）。
    pub allow_private_driver_urls: AtomicBool,
    /// 是否允许个人 Agent 模型供应商配置 loopback/私网地址（默认 true 兼容本地 Ollama/vLLM；
    /// 多租户云端部署可通过 `PA_ALLOW_PRIVATE_MODEL_URLS=false` 禁用私网地址）。
    pub allow_private_model_urls: AtomicBool,
    /// 当前服务端进程实例标识（重启后变化，用于使旧个人 Agent 租约失效）。
    pub instance_id: Uuid,
    /// 个人 Agent 独立运行配置（主密钥、内网服务令牌、租约 TTL），不修改 Config 字面量。
    pub personal_agent: crate::personal_agent::PersonalAgentRuntime,
    /// 个人 Agent 后台派发队列唤醒信号。
    pub pa_dispatch_wake: tokio::sync::Notify,
    /// 防止对同一 AppState 重复启动后台任务派发器。
    pub pa_dispatcher_started: AtomicBool,
    /// 正在派发或核对中的任务集合（防止同一任务并发重复派发）。
    pub pa_dispatching_tasks: dashmap::DashSet<Uuid>,
}

impl AppState {
    pub fn new(pool: PgPool, cfg: Config) -> SharedState {
        Self::new_with_fcm(pool, cfg, None)
    }

    pub(crate) fn new_with_fcm(
        pool: PgPool,
        cfg: Config,
        fcm: Option<crate::fcm::FcmFile>,
    ) -> SharedState {
        Arc::new(Self {
            pool,
            cfg,
            client_latest: Default::default(),
            fcm,
            conns: DashMap::new(),
            acp_hosts: DashMap::new(),
            acp_subs: DashMap::new(),
            subagent_subs: DashMap::new(),
            acp_sub_active: DashMap::new(),
            acp_host_locks: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
            acp_rpc_wait: DashMap::new(),
            acp_pair_codes: DashMap::new(),
            tickets: DashMap::new(),
            rate: DashMap::new(),
            epochs: DashMap::new(),
            push_last: DashMap::new(),
            push_coalesce_ms: AtomicU64::new(30_000),
            ws_idle_timeout_ms: AtomicU64::new(75_000),
            ws_ping_interval_ms: AtomicU64::new(30_000),
            maintenance: AtomicBool::new(false),
            maintenance_started: Default::default(),
            restore_epoch: AtomicU64::new(0),
            storage_barrier: Default::default(),
            backup_busy: AtomicBool::new(false),
            bot_wake: DashMap::new(),
            harness_locks: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
            harness_machine_conns: DashMap::new(),
            harness_conn_machine: DashMap::new(),
            harness_disconnect_grace_ms: AtomicU64::new(60_000),
            harness_disconnects: DashMap::new(),
            harness_push_tasks: DashMap::new(),
            supervisor_wake: tokio::sync::Notify::new(),
            wakeup_waiters: DashMap::new(),
            wakeup_msg_counts: DashMap::new(),
            host_seq_hwm: DashMap::new(),
            supervisor_tool_base_url: tokio::sync::RwLock::new(None),
            allow_private_driver_urls: AtomicBool::new(
                std::env::var("SUPERVISOR_ALLOW_PRIVATE_URLS")
                    .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")),
            ),
            allow_private_model_urls: AtomicBool::new(parse_allow_private_model_urls(
                std::env::var("PA_ALLOW_PRIVATE_MODEL_URLS").ok().as_deref(),
            )),
            instance_id: Uuid::new_v4(),
            personal_agent: crate::personal_agent::PersonalAgentRuntime::from_env(),
            pa_dispatch_wake: tokio::sync::Notify::new(),
            pa_dispatcher_started: AtomicBool::new(false),
            pa_dispatching_tasks: dashmap::DashSet::new(),
        })
    }

    pub(crate) async fn lock_harness(&self, uid: Uuid) -> tokio::sync::MutexGuard<'_, ()> {
        self.harness_locks[usize::from(uid.as_bytes()[0]) % self.harness_locks.len()]
            .lock()
            .await
    }

    pub fn clear_host_seq_for_session(&self, session_id: Uuid) {
        self.host_seq_hwm.retain(|(sid, _), _| *sid != session_id);
    }

    pub fn clear_host_seq_for_sessions(&self, session_ids: &[Uuid]) {
        if session_ids.is_empty() {
            return;
        }
        self.host_seq_hwm
            .retain(|(sid, _), _| !session_ids.contains(sid));
    }

    /// Serializes ACP run transitions with their host's connection lifecycle.
    pub(crate) async fn lock_acp_host(&self, host_id: Uuid) -> tokio::sync::MutexGuard<'_, ()> {
        self.acp_host_locks[usize::from(host_id.as_bytes()[0]) % self.acp_host_locks.len()]
            .lock()
            .await
    }

    /// 登记 ACP 宿主 WS 连接；同一 host_id 重连时先向旧连接下发 host_superseded 并关闭。
    /// 返回是否顶替了既有的同 host_id 连接。
    pub fn register_acp_host(
        &self,
        host_id: Uuid,
        uid: Option<Uuid>,
        token_id: Option<Uuid>,
        conn_id: Uuid,
        sid: Option<Uuid>,
        tx: mpsc::Sender<ConnMsg>,
        run_ids: bool,
    ) -> bool {
        // Legacy callers provide a single receiver for all frames.
        self.register_acp_host_with_caps(
            host_id,
            uid,
            token_id,
            conn_id,
            sid,
            tx.clone(),
            tx,
            Default::default(),
            run_ids,
            false,
            false,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn register_acp_host_with_caps(
        &self,
        host_id: Uuid,
        uid: Option<Uuid>,
        token_id: Option<Uuid>,
        conn_id: Uuid,
        sid: Option<Uuid>,
        tx: mpsc::Sender<ConnMsg>,
        ctrl_tx: mpsc::Sender<ConnMsg>,
        ctrl_close: Arc<tokio::sync::Notify>,
        run_ids: bool,
        run_survival: bool,
        host_first_v1: bool,
        personal_agent_v1: bool,
    ) -> bool {
        if let Some(prev) = self.acp_hosts.insert(
            host_id,
            AcpHostConn {
                uid,
                token_id,
                conn_id,
                sid,
                tx,
                ctrl_tx,
                ctrl_close,
                run_ids,
                run_survival,
                host_first_v1,
                personal_agent_v1,
                desktop_account_scoped: false,
                active_account_user_id: None,
                pa_reconciled: false,
                inbox: SupervisorInbox::new(host_first_v1),
            },
        ) {
            let frame = serde_json::json!({ "type": "host_superseded" }).to_string();
            prev.push_control(ConnMsg::Shutdown(frame));
            self.fail_acp_host_rpcs_for_conn(host_id, prev.conn_id);
            true
        } else {
            false
        }
    }

    /// 设置当前在线宿主连接的桌面登录作用域信息（仅在对应 `conn_id` 生效）。
    pub fn set_acp_host_pa_account(
        &self,
        host_id: Uuid,
        conn_id: Uuid,
        desktop_account_scoped: bool,
        active_account_user_id: Option<Uuid>,
    ) {
        if let Some(mut conn) = self
            .acp_hosts
            .get_mut(&host_id)
            .filter(|c| c.conn_id == conn_id)
        {
            conn.desktop_account_scoped = desktop_account_scoped;
            conn.active_account_user_id = active_account_user_id;
        }
    }

    /// 仅当连接表里的 conn_id 仍等于当前连接时才摘除（避免被顶替的旧连接误删新连接）。
    pub fn unregister_acp_host(&self, host_id: Uuid, conn_id: Uuid) -> bool {
        self.acp_hosts
            .remove_if(&host_id, |_, c| c.conn_id == conn_id)
            .is_some()
    }

    pub fn subagent_subscribe(&self, host_id: Uuid, run_id: &str, user_id: Uuid, conn_id: Uuid) {
        self.subagent_subs
            .entry((host_id, run_id.to_owned()))
            .or_default()
            .insert((user_id, conn_id));
    }
    pub fn subagent_unsubscribe(&self, host_id: Uuid, run_id: &str, user_id: Uuid, conn_id: Uuid) {
        let key = (host_id, run_id.to_owned());
        if let Some(mut e) = self.subagent_subs.get_mut(&key) {
            e.remove(&(user_id, conn_id));
        }
        self.subagent_subs.remove_if(&key, |_, s| s.is_empty());
    }
    pub fn clear_subagent_subscriptions(&self, conn_id: Uuid) -> Vec<(Uuid, String)> {
        let mut emptied = Vec::new();
        for mut e in self.subagent_subs.iter_mut() {
            let before = e.value().len();
            e.value_mut().retain(|(_, cid)| *cid != conn_id);
            if before > 0 && e.value().is_empty() {
                emptied.push(e.key().clone());
            }
        }
        emptied
            .into_iter()
            .filter(|k| {
                self.subagent_subs
                    .remove_if(k, |_, s| s.is_empty())
                    .is_some()
            })
            .collect()
    }

    pub fn clear_acp_subscriptions(&self, conn_id: Uuid) {
        self.acp_subs.remove(&conn_id);
        self.acp_sub_active.remove(&conn_id);
    }

    pub fn subscribe_acp(&self, conn_id: Uuid, session_id: Uuid) {
        self.acp_sub_active.insert(conn_id, true);
        self.acp_subs.entry(conn_id).or_default().insert(session_id);
    }

    pub fn unsubscribe_acp(&self, conn_id: Uuid, session_id: Uuid) {
        if let Some(mut subs) = self.acp_subs.get_mut(&conn_id) {
            subs.remove(&session_id);
        }
    }

    pub fn acp_subscription_allows(&self, conn_id: Uuid, session_id: Uuid) -> bool {
        if !self.acp_sub_active.get(&conn_id).is_some_and(|v| *v) {
            return true;
        }
        self.acp_subs
            .get(&conn_id)
            .is_some_and(|subs| subs.contains(&session_id))
    }

    /// 让指定宿主连接上仍在等待的 RPC 立即以断连失败（不波及已接管的新连接）。
    pub fn fail_acp_host_rpcs_for_conn(&self, host_id: Uuid, conn_id: Uuid) {
        let req_ids: Vec<Uuid> = self
            .acp_rpc_wait
            .iter()
            .filter(|e| e.value().host_id == host_id && e.value().conn_id == conn_id)
            .map(|e| *e.key())
            .collect();
        for req_id in req_ids {
            // 移除并丢弃 oneshot 发送端，让 call_host_rpc 将 RecvError 映射为 503 host_offline。
            self.acp_rpc_wait.remove_if(&req_id, |_, p| {
                p.host_id == host_id && p.conn_id == conn_id
            });
        }
    }

    /// 让指定宿主上仍在等待的 RPC 立即以断连失败（避免等满 15 秒超时）。
    pub fn fail_acp_host_rpcs(&self, host_id: Uuid) {
        let req_ids: Vec<Uuid> = self
            .acp_rpc_wait
            .iter()
            .filter(|e| e.value().host_id == host_id)
            .map(|e| *e.key())
            .collect();
        for req_id in req_ids {
            self.acp_rpc_wait
                .remove_if(&req_id, |_, p| p.host_id == host_id);
        }
    }

    /// 踢掉满足条件的 ACP 宿主 WS 连接。
    /// 不在此处移除 acp_hosts 条目，保留给 host_session 退出时的 unregister_acp_host，
    /// 确保能触发 DB offline / running=false / pending 权限卡拒绝清理。
    pub fn kick_acp_hosts_for_host(
        &self,
        host_id: Uuid,
        reason: &str,
        pred: impl Fn(&AcpHostConn) -> bool,
    ) {
        let kicked_conn = self.acp_hosts.get(&host_id).and_then(|conn| {
            if pred(conn.value()) {
                let frame = serde_json::json!({"type":"force_logout","reason":reason}).to_string();
                conn.push_control(ConnMsg::Shutdown(frame));
                Some(conn.conn_id)
            } else {
                None
            }
        });
        if let Some(conn_id) = kicked_conn {
            self.fail_acp_host_rpcs_for_conn(host_id, conn_id);
        }
    }

    pub fn kick_acp_hosts(&self, reason: &str, pred: impl Fn(&AcpHostConn) -> bool) {
        let host_ids: Vec<Uuid> = self
            .acp_hosts
            .iter()
            .filter(|e| pred(e.value()))
            .map(|e| *e.key())
            .collect();
        if host_ids.is_empty() {
            return;
        }
        let frame = serde_json::json!({
            "type": "force_logout",
            "reason": reason,
        })
        .to_string();
        for hid in host_ids {
            let kicked_conn = self.acp_hosts.get(&hid).and_then(|conn| {
                if pred(conn.value()) {
                    conn.push_control(ConnMsg::Shutdown(frame.clone()));
                    Some(conn.conn_id)
                } else {
                    None
                }
            });
            if let Some(conn_id) = kicked_conn {
                self.fail_acp_host_rpcs_for_conn(hid, conn_id);
            }
        }
    }

    fn bump_epoch(&self, uid: Uuid) -> u64 {
        let mut n = self.epochs.entry(uid).or_insert(0);
        *n += 1;
        *n
    }

    pub fn epoch_is(&self, uid: Uuid, epoch: u64) -> bool {
        self.epochs.get(&uid).is_some_and(|n| *n == epoch)
    }

    /// 登记连接。返回 Some(epoch) 表示这是该用户的第一条连接（离线 → 在线）。
    pub fn register_conn(
        &self,
        uid: Uuid,
        conn_id: Uuid,
        tx: mpsc::Sender<ConnMsg>,
        sid: Option<Uuid>,
        stalled: Arc<AtomicBool>,
    ) -> Option<u64> {
        let first = {
            let bucket = self.conns.entry(uid).or_default();
            let first = bucket.is_empty();
            bucket.insert(conn_id, Conn { tx, sid, stalled });
            first
        };
        first.then(|| self.bump_epoch(uid))
    }

    /// 移除连接。返回 Some(epoch) 表示这是最后一条连接（在线 → 离线）。
    pub fn unregister_conn(&self, uid: Uuid, conn_id: Uuid) -> Option<u64> {
        self.clear_acp_subscriptions(conn_id);
        let now_empty = {
            let bucket = self.conns.get_mut(&uid)?;
            if bucket.remove(&conn_id).is_none() {
                return None;
            }
            bucket.is_empty()
        };
        if !now_empty {
            return None;
        }
        let still_empty = self.conns.get(&uid).is_some_and(|bucket| bucket.is_empty());
        if !still_empty {
            return None;
        }
        let epoch = self.bump_epoch(uid);
        self.conns.remove_if(&uid, |_, conns| conns.is_empty());
        Some(epoch)
    }

    pub fn send_to_user(&self, uid: Uuid, payload: &str) {
        if let Some(m) = self.conns.get(&uid) {
            for s in m.iter() {
                s.push(ConnMsg::Frame(payload.to_string()));
            }
        }
    }

    pub fn send_acp_to_user_session(&self, uid: Uuid, session_id: Uuid, payload: &str) {
        if let Some(m) = self.conns.get(&uid) {
            for s in m.iter() {
                if self.acp_subscription_allows(*s.key(), session_id) {
                    s.push(ConnMsg::Frame(payload.to_string()));
                }
            }
        }
    }

    pub fn send_to_users(&self, uids: &[Uuid], payload: &str) {
        for u in uids {
            self.send_to_user(*u, payload);
        }
    }

    pub fn is_online(&self, uid: Uuid) -> bool {
        self.conns.get(&uid).map(|m| !m.is_empty()).unwrap_or(false)
    }

    /// 踢下线：给该用户所有连接发 force_logout 并主动断开 socket，同时摘掉连接表。
    /// 返回 Some(epoch) 表示刚才还在线，调用方负责广播离线。
    /// 断线清理看到连接已不在表里，不会再广播一次。
    pub fn kick_user(&self, uid: Uuid, reason: &str) -> Option<u64> {
        self.kick_acp_hosts(reason, |c| c.uid == Some(uid));
        let Some((_, bucket)) = self.conns.remove(&uid) else {
            return None;
        };
        let frame = serde_json::json!({
            "type": "force_logout",
            "reason": reason,
        })
        .to_string();
        let mut had = false;
        for conn in bucket.iter() {
            self.clear_acp_subscriptions(*conn.key());
            had = true;
            conn.push(ConnMsg::Shutdown(frame.clone()));
        }
        had.then(|| self.bump_epoch(uid))
    }

    /// 踢掉满足条件的连接（先收 force_logout 帧再断开）。
    /// 返回 Some(epoch) 仅当踢完后该用户已无连接（在线 → 离线），由调用方广播离线；
    /// 仍有其他连接在线时返回 None，绝不能广播离线。
    fn kick_matching(
        &self,
        uid: Uuid,
        reason: &str,
        keep: impl Fn(Option<Uuid>) -> bool,
    ) -> Option<u64> {
        self.kick_acp_hosts(reason, |c| c.uid == Some(uid) && !keep(c.sid));
        let frame = serde_json::json!({
            "type": "force_logout",
            "reason": reason,
        })
        .to_string();
        let mut kicked = false;
        let emptied = {
            let bucket = self.conns.get_mut(&uid)?;
            let ids: Vec<Uuid> = bucket
                .iter()
                .filter(|e| !keep(e.sid))
                .map(|e| *e.key())
                .collect();
            for id in ids {
                if let Some((_, conn)) = bucket.remove(&id) {
                    kicked = true;
                    conn.push(ConnMsg::Shutdown(frame.clone()));
                }
            }
            kicked && bucket.is_empty()
        };
        if !emptied {
            return None;
        }
        // 与 unregister_conn 同样的二次确认：可能恰好有新连接注册进来
        let still_empty = self.conns.get(&uid).is_some_and(|b| b.is_empty());
        if !still_empty {
            return None;
        }
        let epoch = self.bump_epoch(uid);
        self.conns.remove_if(&uid, |_, conns| conns.is_empty());
        Some(epoch)
    }

    /// 踢掉某个登录会话的全部连接（设备被移出）。
    pub fn kick_session(&self, uid: Uuid, sid: Uuid, reason: &str) -> Option<u64> {
        self.kick_matching(uid, reason, |s| s != Some(sid))
    }

    /// 踢掉除 keep 以外登录会话的全部连接（改密/一键退出其他设备）。
    /// keep=None（老 token 发起的请求）：只踢带 sid 的连接，无 sid 的老连接保留，
    /// 由 session_version 变化在下一帧自然断开。
    pub fn kick_other_sessions(&self, uid: Uuid, keep: Option<Uuid>, reason: &str) -> Option<u64> {
        self.kick_matching(uid, reason, |s| s == keep)
    }

    /// 恢复备份时踢掉全部用户的在线连接，但保留发起恢复的登录会话：
    /// 它的恢复请求还在等结果，被踢会先看到踢下线文案，盖住恢复结果。
    /// keep=None（sid 缺失的老 token）：没有可标识的发起者连接，全踢。
    pub fn kick_all_except_session(&self, keep: Option<Uuid>, reason: &str) {
        self.kick_acp_hosts(reason, |c| !(keep.is_some() && c.sid == keep));
        let uids: Vec<Uuid> = self.conns.iter().map(|e| *e.key()).collect();
        for uid in uids {
            self.kick_matching(uid, reason, |s| keep.is_some() && s == keep);
        }
    }

    /// 某个登录会话当前是否有在线连接（设备列表的 online 点）
    pub fn session_online(&self, uid: Uuid, sid: Uuid) -> bool {
        self.conns
            .get(&uid)
            .is_some_and(|m| m.iter().any(|c| c.sid == Some(sid)))
    }

    /// 连接是否仍在连接表里（被踢后旧任务不得再受理任何帧）
    pub fn conn_alive(&self, uid: Uuid, conn_id: Uuid) -> bool {
        self.conns
            .get(&uid)
            .is_some_and(|m| m.contains_key(&conn_id))
    }

    pub fn conn_count(&self, uid: Uuid) -> usize {
        self.conns.get(&uid).map(|m| m.len()).unwrap_or(0)
    }

    fn issue_ticket_grant(&self, grant: TicketGrant) -> String {
        let mut buf = [0u8; 32];
        rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut buf);
        let ticket = hex::encode(buf);
        // 惰性清理超过 60s 未消费的 ticket
        self.tickets
            .retain(|_, t| t.issued.elapsed().as_secs() < 60);
        self.tickets.insert(ticket.clone(), grant);
        ticket
    }

    pub fn issue_ticket(&self, uid: Uuid, session_version: i64, sid: Option<Uuid>) -> String {
        self.issue_ticket_grant(TicketGrant {
            uid: Some(uid),
            session_version,
            sid,
            host_id: None,
            host_token_id: None,
            issued: Instant::now(),
        })
    }

    pub fn issue_host_ticket(&self, host_id: Uuid, token_id: Uuid) -> String {
        self.issue_ticket_grant(TicketGrant {
            uid: None,
            session_version: 0,
            sid: None,
            host_id: Some(host_id),
            host_token_id: Some(token_id),
            issued: Instant::now(),
        })
    }

    /// 好友 ∪ 共群成员 —— 即关心我 presence 的人，也是其 presence 对我可见的人。
    /// 注意排除 DM：删好友后保留的只读 DM 不构成 presence 可见性。
    pub async fn watchers(&self, uid: Uuid) -> AppResult<Vec<Uuid>> {
        let rows = sqlx::query_scalar::<_, Uuid>(
            "SELECT u FROM (
                 SELECT user_b AS u FROM friendships WHERE user_a = $1
                 UNION
                 SELECT user_a AS u FROM friendships WHERE user_b = $1
                 UNION
                 SELECT m2.user_id AS u FROM memberships m1
                   JOIN memberships m2 ON m1.conversation_id = m2.conversation_id
                   JOIN conversations c ON c.id = m1.conversation_id
                  WHERE m1.user_id = $1 AND c.type = 'group'
             ) t WHERE u <> $1",
        )
        .bind(uid)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }
}

fn parse_allow_private_model_urls(raw: Option<&str>) -> bool {
    !raw.is_some_and(|v| {
        let trimmed = v.trim();
        trimmed == "0" || trimmed.eq_ignore_ascii_case("false")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    fn dummy_state() -> SharedState {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://chat:chat@localhost:5432/postgres")
            .unwrap();
        let cfg = Config {
            database_url: String::new(),
            jwt_secret: "x".repeat(32),
            bind: "127.0.0.1".into(),
            port: 0,
            app_dist: None,
            files_dir: String::new(),
            upload_max_bytes: 0,
            trust_proxy: false,
            recall_attachment_ttl_secs: 86400,
            recall_sweep_interval_secs: 3600,
        };
        AppState::new(pool, cfg)
    }

    #[tokio::test]
    async fn register_acp_host_reports_superseded_and_guards_unregister() {
        let st = dummy_state();
        let host_id = Uuid::new_v4();
        let uid = Uuid::new_v4();
        let conn1 = Uuid::new_v4();
        let conn2 = Uuid::new_v4();

        let (tx1, mut rx1) = mpsc::channel(4);
        let (tx2, _rx2) = mpsc::channel(4);

        assert!(!st.register_acp_host(host_id, Some(uid), None, conn1, None, tx1, false));
        assert!(st.register_acp_host(host_id, Some(uid), None, conn2, None, tx2, true));

        match rx1.recv().await {
            Some(ConnMsg::Shutdown(frame)) => assert!(frame.contains("host_superseded")),
            _ => panic!("expected host_superseded shutdown message on old connection"),
        }

        // 旧连接退出时 unregister_acp_host 返回 false；只有新连接退出才返回 true
        assert!(!st.unregister_acp_host(host_id, conn1));
        assert!(st.unregister_acp_host(host_id, conn2));
    }

    #[test]
    fn allow_private_model_urls_defaults_true_and_parses_false_values() {
        assert!(parse_allow_private_model_urls(None));
        assert!(parse_allow_private_model_urls(Some("")));
        assert!(parse_allow_private_model_urls(Some("1")));
        assert!(parse_allow_private_model_urls(Some("true")));
        assert!(!parse_allow_private_model_urls(Some("0")));
        assert!(!parse_allow_private_model_urls(Some("false")));
        assert!(!parse_allow_private_model_urls(Some("FALSE")));
        assert!(!parse_allow_private_model_urls(Some(" false ")));
    }
}
