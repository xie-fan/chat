use crate::error::{AppError, AppResult};
use crate::state::SharedState;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use uuid::Uuid;

pub mod authz;
pub mod host_ws;
pub mod routes;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpSettingsView {
    pub default_permission: String,
}

fn default_session_origin() -> String {
    "direct".to_string()
}

fn default_host_role() -> String {
    "owner".to_string()
}

fn default_owner_count() -> i64 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpHostView {
    pub id: Uuid,
    pub name: String,
    pub os: String,
    pub ip: String,
    pub roots: Value,
    pub online: bool,
    pub latency_ms: i32,
    pub last_seen: DateTime<Utc>,
    #[serde(default = "default_host_role")]
    pub my_role: String,
    #[serde(default = "default_owner_count")]
    pub owner_count: i64,
    #[serde(default)]
    pub is_team: bool,
    #[serde(default)]
    pub grant_version: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor: Option<crate::supervisor::SupervisorBrief>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpAgentView {
    pub id: Uuid,
    pub host_id: Uuid,
    pub preset: String,
    pub name: String,
    pub adapter: String,
    pub cmd: String,
    pub env: Value,
    pub short_tag: String,
    pub badge_bg: String,
    pub default_model: String,
    pub model_options: Vec<String>,
    pub permission_override: String,
    pub capabilities: Vec<String>,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpWorkspaceView {
    pub id: Uuid,
    pub host_id: Uuid,
    pub cwd: String,
    pub name: String,
    pub branch: String,
    pub branches: Vec<String>,
    #[serde(default)]
    pub write_lease_task_id: Option<Uuid>,
    #[serde(default)]
    pub write_lease_until: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpTurnView {
    pub id: Uuid,
    pub session_id: Uuid,
    pub seq: i64,
    pub role: String,
    pub status: String,
    pub payload: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpSessionView {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub agent_id: Uuid,
    pub title: String,
    pub selected_model: String,
    pub thinking_level: String,
    pub permission_policy: String,
    pub acp_session_key: Option<String>,
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<Uuid>,
    pub diffs: Value,
    pub rpc_logs: Value,
    #[serde(default = "default_session_origin")]
    pub origin: String,
    #[serde(default)]
    pub task_id: Option<Uuid>,
    #[serde(default)]
    pub last_resume_state: Option<String>,
    #[serde(default)]
    pub queued_followups: usize,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turns: Option<Vec<AcpTurnView>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AcpBootstrapView {
    pub settings: AcpSettingsView,
    pub hosts: Vec<AcpHostView>,
    pub agents: Vec<AcpAgentView>,
    pub workspaces: Vec<AcpWorkspaceView>,
    pub sessions: Vec<AcpSessionView>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AcpAttachmentView {
    pub id: Uuid,
    pub file_name: String,
    pub mime: String,
    pub size: i64,
}

pub(crate) struct PresetDefaults {
    pub short_tag: &'static str,
    pub badge_bg: &'static str,
    pub adapter: &'static str,
    pub default_model: &'static str,
    pub model_options: Vec<String>,
    pub capabilities: Vec<String>,
}

pub(crate) fn preset_defaults(preset: &str) -> PresetDefaults {
    match preset {
        "claude" => PresetDefaults {
            short_tag: "CC",
            badge_bg: "from-orange-500 to-amber-600",
            adapter: "claude-agent-acp",
            default_model: "Default Model",
            model_options: vec!["Default Model".into()],
            capabilities: vec![
                "fs.read".into(),
                "fs.write".into(),
                "terminal.run".into(),
                "diff.stream".into(),
            ],
        },
        "gemini" => PresetDefaults {
            short_tag: "GM",
            badge_bg: "from-indigo-500 to-sky-500",
            adapter: "gemini --acp",
            default_model: "Default Model",
            model_options: vec!["Default Model".into()],
            capabilities: vec!["fs.read".into(), "fs.write".into(), "terminal.run".into()],
        },
        "codex" => PresetDefaults {
            short_tag: "CX",
            badge_bg: "from-emerald-500 to-teal-600",
            adapter: "codex-acp",
            default_model: "Default Model",
            model_options: vec!["Default Model".into()],
            capabilities: vec!["fs.read".into(), "fs.write".into(), "terminal.run".into()],
        },
        "opencode" => PresetDefaults {
            short_tag: "OC",
            badge_bg: "from-violet-500 to-purple-600",
            adapter: "opencode acp",
            default_model: "Default Model",
            model_options: vec!["Default Model".into()],
            capabilities: vec!["fs.read".into(), "fs.write".into(), "terminal.run".into()],
        },
        "pi" => PresetDefaults {
            short_tag: "PI",
            badge_bg: "from-amber-500 to-orange-600",
            adapter: "pi-rpc",
            default_model: "Default Model",
            model_options: vec!["Default Model".into()],
            capabilities: vec![
                "fs.read".into(),
                "fs.write".into(),
                "terminal.run".into(),
                "diff.stream".into(),
            ],
        },
        "antigravity" => PresetDefaults {
            short_tag: "AGY",
            badge_bg: "from-sky-500 to-blue-600",
            adapter: "agy acp",
            default_model: "Default Model",
            model_options: vec!["Default Model".into()],
            capabilities: vec!["fs.read".into(), "fs.write".into(), "terminal.run".into()],
        },
        _ => PresetDefaults {
            short_tag: "AG",
            badge_bg: "from-indigo-500 to-sky-500",
            adapter: "acp-stdio",
            default_model: "Default Model",
            model_options: vec!["Default Model".into()],
            capabilities: vec!["fs.read".into(), "fs.write".into(), "terminal.run".into()],
        },
    }
}

pub(crate) fn is_placeholder_or_legacy_model(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "" | "default model"
            | "default"
            | "默认"
            | "默认模型"
            | "gpt-5 codex"
            | "o3-pro"
            | "gpt-4.1"
            | "claude sonnet 4.5"
            | "claude opus 4.1"
            | "claude haiku 4.5"
            | "gemini 2.5 pro"
            | "gemini 2.5 flash"
    )
}

pub(crate) fn sanitize_model_list(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in raw {
        let trimmed: String = item.trim().chars().take(120).collect();
        if trimmed.is_empty() {
            continue;
        }
        if !out.iter().any(|x| x == &trimmed) {
            out.push(trimmed);
            if out.len() >= 64 {
                break;
            }
        }
    }
    out
}

pub(crate) fn resolve_probed_models(
    cur_default: &str,
    probed_default: Option<&str>,
    probed_options: &[String],
) -> Option<(String, Vec<String>)> {
    let real_options: Vec<String> = sanitize_model_list(probed_options)
        .into_iter()
        .filter(|m| !is_placeholder_or_legacy_model(m))
        .collect();
    if real_options.is_empty() {
        return None;
    }

    let cur_trimmed = cur_default.trim();
    let next_default = if !is_placeholder_or_legacy_model(cur_trimmed)
        && real_options.iter().any(|x| x == cur_trimmed)
    {
        cur_trimmed.to_string()
    } else if let Some(pd) = probed_default
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|pd| real_options.iter().find(|x| x.as_str() == pd))
    {
        pd.clone()
    } else {
        real_options[0].clone()
    };

    Some((next_default, real_options))
}

pub(crate) fn derive_workspace_name(cwd: &str, alias: Option<&str>) -> String {
    if let Some(a) = alias.map(str::trim).filter(|s| !s.is_empty()) {
        return a.chars().take(120).collect();
    }
    let trimmed = cwd.trim().trim_end_matches(&['/', '\\'][..]);
    let seg = trimmed
        .rsplit(&['/', '\\'][..])
        .find(|s| !s.is_empty())
        .unwrap_or(cwd.trim());
    let out: String = seg.chars().take(120).collect();
    if out.is_empty() {
        "workspace".to_string()
    } else {
        out
    }
}

pub(crate) fn broadcast_acp(st: &SharedState, uid: Uuid, event: &str, data: Value) {
    let payload = json!({ "type": "acp_event", "event": event, "data": data }).to_string();
    let scoped_sess = matches!(event, "turn_upserted" | "session_activity")
        .then(|| {
            data["session_id"]
                .as_str()
                .and_then(|v| Uuid::parse_str(v).ok())
        })
        .flatten();
    if let Some(session_id) = scoped_sess {
        st.send_acp_to_user_session(uid, session_id, &payload);
        // 团队共享宿主：同步给其他已授权且订阅了该会话的成员（不打乱主调用者 FIFO 顺序）
        let st2 = st.clone();
        tokio::spawn(async move {
            if let Ok(Some(host_id)) = sqlx::query_scalar::<_, Uuid>(
                "SELECT w.acp_host_id FROM acp_sessions s JOIN acp_workspaces w ON w.id = s.acp_workspace_id WHERE s.id = $1",
            )
            .bind(session_id)
            .fetch_optional(&st2.pool)
            .await
            {
                if let Ok(users) = crate::acp::authz::host_grant_users(
                    &st2.pool,
                    host_id,
                    crate::acp::authz::HostRole::Viewer,
                )
                .await
                {
                    for other in users {
                        if other != uid {
                            st2.send_acp_to_user_session(other, session_id, &payload);
                        }
                    }
                }
            }
        });
    } else {
        st.send_to_user(uid, &payload);
    }
}

mod rpc {
    use super::authz::{require_host_role, HostRole};
    use crate::error::{AppError, AppResult};
    use crate::state::{ConnMsg, PendingHostRpc, SharedState};
    use axum::http::StatusCode;
    use serde_json::{json, Value};
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use tokio::sync::oneshot;
    use uuid::Uuid;

    /// 按宿主 RPC 方法判定最低所需宿主角色；默认 fail-closed 为 Owner，避免 viewer 越权调用管理或执行方法。
    fn rpc_min_role(method: &str) -> HostRole {
        match method {
            "host_status"
            | "brain_history"
            | "supervisor_summary"
            | "subagent_list"
            | "subagent_detail" => HostRole::Viewer,
            "brain_cancel"
            | "subagent_cancel"
            | "subagent_followup"
            | "subagent_merge_worktree"
            | "subagent_cleanup_worktree"
            | "probe_workspace"
            | "git_checkout"
            | "pa_get_capabilities"
            | "pa_op_submit"
            | "pa_op_status"
            | "pa_op_cancel" => HostRole::Operator,
            _ => HostRole::Owner,
        }
    }

    fn validate_rpc_call(method: &str, params: Value) -> AppResult<(String, Value)> {
        let method = method.trim();
        if method.is_empty() || method.len() > 128 {
            return Err(AppError::bad_request("invalid rpc method"));
        }
        let params = match params {
            Value::Null => json!({}),
            Value::Object(_) => params,
            _ => return Err(AppError::bad_request("rpc params must be a JSON object")),
        };
        Ok((method.to_string(), params))
    }

    /// 已绑定到具体 `(host_id, conn_id)` 且已入队待发送的在途宿主 RPC；
    /// 发送步骤同步完成（可被 `storage_operation` 覆盖），随后释放锁在外部 `wait()` 等待回执。
    pub(crate) struct InFlightHostRpc {
        st: SharedState,
        req_id: Uuid,
        start_epoch: u64,
        rx: Option<oneshot::Receiver<Result<Value, String>>>,
    }

    impl Drop for InFlightHostRpc {
        fn drop(&mut self) {
            self.st.acp_rpc_wait.remove(&self.req_id);
        }
    }

    impl InFlightHostRpc {
        pub(crate) async fn wait(mut self, timeout: Duration) -> AppResult<Result<Value, String>> {
            let Some(rx) = self.rx.take() else {
                return Err(AppError::internal("in-flight rpc missing receiver"));
            };
            let maintenance_err = || {
                AppError::coded(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "maintenance",
                    "服务维护中，请稍后",
                )
            };
            let restoring = self.st.maintenance_started.notified();
            tokio::pin!(restoring);
            restoring.as_mut().enable();
            if self.st.maintenance.load(Ordering::Acquire)
                || self.st.restore_epoch.load(Ordering::Acquire) != self.start_epoch
            {
                return Err(maintenance_err());
            }
            tokio::select! {
                biased;
                _ = &mut restoring => Err(maintenance_err()),
                res = tokio::time::timeout(timeout, rx) => match res {
                    Ok(Ok(outcome)) => Ok(outcome),
                    Ok(Err(_)) => Err(AppError::coded(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "host_offline",
                        "机器节点已断开连接",
                    )),
                    Err(_) => Err(AppError::bad_gateway("宿主机器响应超时")),
                }
            }
        }
    }

    fn start_host_rpc_raw(
        st: &SharedState,
        host_id: Uuid,
        expected_conn_id: Option<Uuid>,
        method: &str,
        params: Value,
        require_personal_agent_v1: bool,
    ) -> AppResult<InFlightHostRpc> {
        let start_epoch = st.restore_epoch.load(Ordering::Acquire);
        if st.maintenance.load(Ordering::Acquire) {
            return Err(AppError::coded(
                StatusCode::SERVICE_UNAVAILABLE,
                "maintenance",
                "服务维护中，请稍后",
            ));
        }
        let (method, params) = validate_rpc_call(method, params)?;
        let req_id = Uuid::new_v4();
        let (wait_tx, wait_rx) = oneshot::channel();
        let payload = json!({
            "type": "rpc_call",
            "req_id": req_id,
            "method": method,
            "params": params,
        })
        .to_string();

        let sent = {
            let Some(conn) = st.acp_hosts.get(&host_id) else {
                return Err(AppError::coded(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "host_offline",
                    "机器节点当前离线",
                ));
            };
            if let Some(cid) = expected_conn_id {
                if conn.conn_id != cid {
                    return Err(AppError::coded(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "host_offline",
                        "宿主连接已切换",
                    ));
                }
            }
            if require_personal_agent_v1 && !conn.personal_agent_v1 {
                return Err(AppError::coded(
                    StatusCode::CONFLICT,
                    "host_capability_unsupported",
                    "宿主机尚未支持 personal_agent_v1 协议，请升级或重新连接桌面宿主",
                ));
            }
            st.acp_rpc_wait.insert(
                req_id,
                PendingHostRpc {
                    host_id,
                    conn_id: conn.conn_id,
                    tx: wait_tx,
                },
            );
            conn.tx.try_send(ConnMsg::Frame(payload)).is_ok()
        };
        if !sent {
            st.acp_rpc_wait.remove(&req_id);
            return Err(AppError::coded(
                StatusCode::SERVICE_UNAVAILABLE,
                "host_offline",
                "机器节点连接繁忙或已断开",
            ));
        }

        Ok(InFlightHostRpc {
            st: st.clone(),
            req_id,
            start_epoch,
            rx: Some(wait_rx),
        })
    }

    async fn send_host_rpc_raw(
        st: &SharedState,
        host_id: Uuid,
        method: &str,
        params: Value,
        timeout: Duration,
        require_personal_agent_v1: bool,
    ) -> AppResult<Result<Value, String>> {
        let inflight = start_host_rpc_raw(st, host_id, None, method, params, require_personal_agent_v1)?;
        inflight.wait(timeout).await
    }

    async fn send_host_rpc(
        st: &SharedState,
        host_id: Uuid,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> AppResult<Value> {
        match send_host_rpc_raw(st, host_id, method, params, timeout, false).await? {
            Ok(data) => Ok(data),
            Err(err_msg) => Err(AppError::bad_request(err_msg)),
        }
    }

    pub(crate) async fn call_host_rpc(
        st: &SharedState,
        uid: Uuid,
        host_id: Uuid,
        method: &str,
        params: Value,
    ) -> AppResult<Value> {
        let (method, params) = validate_rpc_call(method, params)?;
        require_host_role(&st.pool, uid, host_id, rpc_min_role(&method)).await?;
        send_host_rpc(st, host_id, &method, params, Duration::from_secs(15)).await
    }

    /// 仅向声明 `personal_agent_v1` 的当前宿主连接发送专属个人 Agent RPC。
    /// 调用方须先完成主人/operator 角色校验并注入服务端权威上下文。
    pub(crate) async fn call_personal_agent_host_rpc(
        st: &SharedState,
        host_id: Uuid,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> AppResult<Result<Value, String>> {
        send_host_rpc_raw(st, host_id, method, params, timeout, true).await
    }

    /// 绑定指定 `conn_id` 的两阶段个人 Agent RPC 发送原语：
    /// 调用方可在短时 `storage_operation` 读锁内调用此同步函数发出帧，随即释放锁再调用 `.wait(timeout)`。
    pub(crate) fn start_personal_agent_host_rpc_on_conn(
        st: &SharedState,
        host_id: Uuid,
        conn_id: Uuid,
        method: &str,
        params: Value,
    ) -> AppResult<InFlightHostRpc> {
        start_host_rpc_raw(st, host_id, Some(conn_id), method, params, true)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::config::Config;
        use crate::state::AppState;
        use sqlx::postgres::PgPoolOptions;
        use tokio::sync::mpsc;

        fn dummy_state() -> SharedState {
            let pool = PgPoolOptions::new()
                .connect_lazy("postgres://chat:chat@localhost:5432/postgres")
                .unwrap();
            AppState::new(
                pool,
                Config {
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
                },
            )
        }

        #[test]
        fn role_and_validation_prevent_viewer_escalation() {
            assert_eq!(rpc_min_role("host_status"), HostRole::Viewer);
            assert_eq!(rpc_min_role("supervisor_summary"), HostRole::Viewer);
            assert_eq!(rpc_min_role("brain_cancel"), HostRole::Operator);
            for restricted in [
                "host_get_supervisor_config",
                "host_set_supervisor_config",
                "host_upsert_schedule",
                "list_dir",
                "read_file",
                "run_command",
                "unknown_method",
            ] {
                assert_eq!(rpc_min_role(restricted), HostRole::Owner);
            }
            assert!(validate_rpc_call("  ", json!({})).is_err());
            assert!(validate_rpc_call("host_status", json!(["bad"])).is_err());
            let (m, p) = validate_rpc_call(" host_status ", Value::Null).unwrap();
            assert_eq!((m.as_str(), p), ("host_status", json!({})));
        }

        #[tokio::test]
        async fn supersede_timeout_and_drop_cleanup_are_conn_scoped() {
            let st = dummy_state();
            let (host_id, uid) = (Uuid::new_v4(), Uuid::new_v4());
            let (conn1, conn2) = (Uuid::new_v4(), Uuid::new_v4());
            let (tx1, mut rx1) = mpsc::channel(8);
            assert!(!st.register_acp_host(host_id, Some(uid), None, conn1, None, tx1, true));

            let st_old = st.clone();
            let t_old = tokio::spawn(async move {
                send_host_rpc(&st_old, host_id, "host_status", json!({}), Duration::from_secs(5))
                    .await
            });
            let _ = rx1.recv().await.unwrap();

            let (tx2, mut rx2) = mpsc::channel(8);
            assert!(st.register_acp_host(host_id, Some(uid), None, conn2, None, tx2, true));
            assert!(matches!(
                t_old.await.unwrap(),
                Err(AppError::Coded { status: StatusCode::SERVICE_UNAVAILABLE, code: "host_offline", .. })
            ));

            let st_new = st.clone();
            let t_new = tokio::spawn(async move {
                send_host_rpc(&st_new, host_id, "host_status", json!({}), Duration::from_secs(2))
                    .await
            });
            let Some(ConnMsg::Frame(raw)) = rx2.recv().await else {
                panic!("expected rpc_call on conn2");
            };
            let req_id = Uuid::parse_str(
                serde_json::from_str::<Value>(&raw).unwrap()["req_id"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
            st.fail_acp_host_rpcs_for_conn(host_id, conn1);
            let (_, pending) = st
                .acp_rpc_wait
                .remove_if(&req_id, |_, p| p.host_id == host_id && p.conn_id == conn2)
                .expect("conn2 waiter should survive conn1 cleanup");
            let _ = pending.tx.send(Ok(json!({ "conn": 2 })));
            assert_eq!(t_new.await.unwrap().unwrap(), json!({ "conn": 2 }));

            assert!(matches!(
                send_host_rpc(&st, host_id, "host_status", json!({}), Duration::from_millis(15)).await,
                Err(AppError::BadGateway(_))
            ));
            let _ = rx2.recv().await;
            assert!(st.acp_rpc_wait.is_empty());

            let st_drop = st.clone();
            let t_drop = tokio::spawn(async move {
                send_host_rpc(&st_drop, host_id, "host_status", json!({}), Duration::from_secs(5))
                    .await
            });
            let _ = rx2.recv().await.unwrap();
            t_drop.abort();
            let _ = t_drop.await;
            assert!(st.acp_rpc_wait.is_empty());

            // 维护模式开始时，长超时在途 RPC 立即唤醒并返回 503 maintenance 并清理 acp_rpc_wait
            let st_maint = st.clone();
            let t_maint = tokio::spawn(async move {
                send_host_rpc(
                    &st_maint,
                    host_id,
                    "host_status",
                    json!({}),
                    Duration::from_secs(60),
                )
                .await
            });
            let _ = rx2.recv().await.unwrap();
            st.maintenance.store(true, Ordering::SeqCst);
            st.restore_epoch.fetch_add(1, Ordering::AcqRel);
            st.maintenance_started.notify_waiters();
            let maint_res = tokio::time::timeout(Duration::from_secs(1), t_maint)
                .await
                .expect("wait should unblock immediately on maintenance_started")
                .unwrap();
            assert!(matches!(
                maint_res,
                Err(AppError::Coded {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    code: "maintenance",
                    ..
                })
            ));
            assert!(st.acp_rpc_wait.is_empty());

            // epoch 已推进（即使 maintenance 复位），在途 RPC 进入 wait 前已跨越恢复边界也必须拒绝
            let inflight_stale =
                start_host_rpc_raw(&st, host_id, Some(conn2), "host_status", json!({}), false);
            assert!(matches!(
                inflight_stale,
                Err(AppError::Coded {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    code: "maintenance",
                    ..
                })
            ));
            st.maintenance.store(false, Ordering::SeqCst);
            let inflight_epoch =
                start_host_rpc_raw(&st, host_id, Some(conn2), "host_status", json!({}), false)
                    .unwrap();
            let _ = rx2.recv().await.unwrap();
            st.restore_epoch.fetch_add(1, Ordering::AcqRel);
            let epoch_res = inflight_epoch.wait(Duration::from_secs(10)).await;
            assert!(matches!(
                epoch_res,
                Err(AppError::Coded {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    code: "maintenance",
                    ..
                })
            ));
            assert!(st.acp_rpc_wait.is_empty());
        }
    }
}

pub(crate) use rpc::{
    call_host_rpc, call_personal_agent_host_rpc, start_personal_agent_host_rpc_on_conn,
    InFlightHostRpc,
};

pub(crate) async fn load_settings(pool: &PgPool, uid: Uuid) -> AppResult<AcpSettingsView> {
    let perm = sqlx::query_scalar::<_, String>(
        "SELECT default_permission FROM acp_user_settings WHERE user_id = $1",
    )
    .bind(uid)
    .fetch_optional(pool)
    .await?
    .unwrap_or_else(|| "auto_read".to_string());
    Ok(AcpSettingsView {
        default_permission: perm,
    })
}

fn host_from_row(st: &SharedState, row: &sqlx::postgres::PgRow) -> AcpHostView {
    let id: Uuid = row.get("id");
    let db_online: bool = row.get("online");
    let owner_count: i64 = row.try_get("owner_count").unwrap_or(1);
    let has_team_grant: bool = row.try_get("is_team").unwrap_or(false);
    AcpHostView {
        id,
        name: row.get("name"),
        os: row.get("os"),
        ip: row.get("ip"),
        roots: row.get("roots_json"),
        online: db_online && st.acp_hosts.contains_key(&id),
        latency_ms: row.get("latency_ms"),
        last_seen: row.get("last_seen"),
        my_role: row
            .try_get("my_role")
            .unwrap_or_else(|_| "owner".to_string()),
        owner_count,
        is_team: has_team_grant || owner_count > 1,
        grant_version: row.try_get("grant_version").unwrap_or(0),
        supervisor: None,
    }
}

pub(crate) async fn load_host(
    st: &SharedState,
    uid: Uuid,
    host_id: Uuid,
) -> AppResult<AcpHostView> {
    let row = sqlx::query(
        "SELECT h.id, h.name, h.os, h.ip, h.roots_json, h.online, h.latency_ms, h.last_seen,
                h.grant_version,
                g.role AS my_role, (SELECT count(*) FROM acp_host_grants og WHERE og.host_id = h.id AND og.role = 'owner')::bigint AS owner_count,
                 EXISTS (SELECT 1 FROM acp_host_grants tg WHERE tg.host_id = h.id AND tg.role <> 'owner') AS is_team
           FROM acp_hosts h JOIN acp_host_grants g ON g.host_id = h.id
          WHERE h.id = $1 AND g.user_id = $2",
    )
    .bind(host_id)
    .bind(uid)
    .fetch_optional(&st.pool)
    .await?
    .ok_or_else(|| AppError::not_found("host not found"))?;
    let mut view = host_from_row(st, &row);
    view.supervisor = crate::supervisor::load_briefs_for_hosts(&st.pool, &[host_id])
        .await
        .remove(&host_id);
    Ok(view)
}

fn json_string_vec(v: Value) -> Vec<String> {
    serde_json::from_value(v).unwrap_or_default()
}

fn mask_env_secrets(raw: Value) -> Value {
    let Some(obj) = raw.as_object() else {
        return json!({});
    };
    let mut masked = serde_json::Map::with_capacity(obj.len());
    for (k, v) in obj {
        let s = v.as_str().unwrap_or("");
        masked.insert(
            k.clone(),
            json!(if s.is_empty() {
                ""
            } else {
                "••••••••"
            }),
        );
    }
    Value::Object(masked)
}

fn agent_from_row_inner(row: &sqlx::postgres::PgRow, mask_env: bool) -> AcpAgentView {
    let raw_env: Value = row.get("env_json");
    AcpAgentView {
        id: row.get("id"),
        host_id: row.get("acp_host_id"),
        preset: row.get("preset"),
        name: row.get("name"),
        adapter: row.get("adapter"),
        cmd: row.get("cmd"),
        env: if mask_env {
            mask_env_secrets(raw_env)
        } else {
            raw_env
        },
        short_tag: row.get("short_tag"),
        badge_bg: row.get("badge_bg"),
        default_model: row.get("default_model"),
        model_options: json_string_vec(row.get("model_options")),
        permission_override: row.get("permission_override"),
        capabilities: json_string_vec(row.get("capabilities")),
        status: row.get("status"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

pub(crate) fn agent_from_row(row: &sqlx::postgres::PgRow) -> AcpAgentView {
    agent_from_row_inner(row, true)
}

pub(crate) async fn apply_agent_probed_models(
    st: &SharedState,
    uid: Uuid,
    agent_id: Uuid,
    expected_host_id: Option<Uuid>,
    target_session_id: Option<Uuid>,
    probed_default: Option<&str>,
    probed_options: &[String],
) -> AppResult<AcpAgentView> {
    let cur = load_agent(&st.pool, uid, agent_id).await?;
    if let Some(hid) = expected_host_id {
        if cur.host_id != hid {
            return Err(AppError::not_found("agent not found"));
        }
    }

    let Some((next_default, next_options)) =
        resolve_probed_models(&cur.default_model, probed_default, probed_options)
    else {
        return Ok(cur);
    };

    let agent_changed = cur.default_model != next_default
        || cur.model_options != next_options
        || cur.status != "online";
    let updated_agent = if agent_changed {
        let row = sqlx::query(
            "UPDATE acp_agents
                SET default_model = $3,
                    model_options = $4,
                    status = 'online',
                    updated_at = now()
              WHERE id = $1 AND user_id = $2
              RETURNING id, acp_host_id, preset, name, adapter, cmd, env_json, short_tag, badge_bg,
                        default_model, model_options, permission_override, capabilities, status,
                        created_at, updated_at",
        )
        .bind(agent_id)
        .bind(uid)
        .bind(&next_default)
        .bind(json!(&next_options))
        .fetch_one(&st.pool)
        .await?;
        let view = agent_from_row(&row);
        broadcast_acp(st, uid, "agent_upserted", json!({ "agent": view }));
        view
    } else {
        cur.clone()
    };

    // 对尚未真正启动过对话（acp_session_key IS NULL 且非运行态）的会话，若仍处于占位/旧默认模型或不在有效列表中则同步到新默认模型
    let candidate_sessions = sqlx::query(
        "SELECT id, acp_workspace_id, acp_agent_id, title, selected_model, thinking_level,
                permission_policy, acp_session_key, running, run_id, diffs_json, rpc_logs_json,
                created_at, updated_at
           FROM acp_sessions
          WHERE user_id = $1 AND acp_agent_id = $2 AND running = false AND acp_session_key IS NULL",
    )
    .bind(uid)
    .bind(agent_id)
    .fetch_all(&st.pool)
    .await?;

    for srow in candidate_sessions {
        let sid: Uuid = srow.get("id");
        let sel: String = srow.get("selected_model");
        let should_sync = is_placeholder_or_legacy_model(&sel)
            || sel == cur.default_model
            || (target_session_id == Some(sid) && !next_options.iter().any(|x| x == &sel));
        if should_sync && sel != next_default {
            if let Ok(urow) = sqlx::query(
                "UPDATE acp_sessions
                    SET selected_model = $3, updated_at = now()
                  WHERE id = $1 AND user_id = $2 AND running = false
                  RETURNING id, acp_workspace_id, acp_agent_id, title, selected_model, thinking_level,
                            permission_policy, acp_session_key, running, run_id, diffs_json, rpc_logs_json,
                            created_at, updated_at",
            )
            .bind(sid)
            .bind(uid)
            .bind(&next_default)
            .fetch_one(&st.pool)
            .await
            {
                let sview = session_from_row(&urow, None);
                broadcast_acp(st, uid, "session_upserted", json!({ "session": sview }));
            }
        }
    }

    Ok(updated_agent)
}

pub(crate) async fn load_agent_raw(
    pool: &PgPool,
    uid: Uuid,
    agent_id: Uuid,
) -> AppResult<AcpAgentView> {
    let row = sqlx::query(
        "SELECT id, acp_host_id, preset, name, adapter, cmd, env_json, short_tag, badge_bg,
                default_model, model_options, permission_override, capabilities, status,
                created_at, updated_at
           FROM acp_agents a WHERE a.id = $1
             AND EXISTS (SELECT 1 FROM acp_host_grants g WHERE g.host_id = a.acp_host_id AND g.user_id = $2)",
    )
    .bind(agent_id)
    .bind(uid)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::not_found("agent not found"))?;
    Ok(agent_from_row_inner(&row, false))
}

pub(crate) async fn delete_acp_attachment_files(files_dir: &str, paths: &[String]) {
    for p in paths {
        if !p.starts_with("acp-") {
            continue;
        }
        let fp = crate::api::stored_file_path(files_dir, p);
        let _ = tokio::fs::remove_file(fp).await;
    }
}

pub async fn reset_stale_acp_state(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE acp_hosts SET online = false, latency_ms = 0 WHERE online = true")
        .execute(pool)
        .await?;
    sqlx::query("UPDATE acp_sessions SET running = false, run_id = NULL WHERE running OR run_id IS NOT NULL")
        .execute(pool)
        .await?;
    sqlx::query(
        "UPDATE acp_turns
            SET status = 'rejected',
                payload = jsonb_set(payload, '{chosen_option}', '\"server_restarted\"'::jsonb),
                updated_at = now()
          WHERE role = 'permission' AND status = 'pending'",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE acp_turns
            SET status = 'done',
                updated_at = now()
          WHERE role IN ('agent_text', 'agent_thought') AND status = 'streaming'",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE acp_turns
            SET status = 'failed',
                payload = jsonb_set(payload, '{is_error}', 'true'::jsonb),
                updated_at = now()
          WHERE role = 'tool_call' AND status IN ('pending', 'in_progress')",
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn sweep_orphan_acp_attachments(
    pool: &PgPool,
    files_dir: &str,
) -> Result<usize, sqlx::Error> {
    let paths: Vec<String> = sqlx::query_scalar(
        "DELETE FROM acp_attachments
          WHERE acp_session_id IS NULL
            AND created_at < now() - interval '24 hours'
          RETURNING storage_path",
    )
    .fetch_all(pool)
    .await?;
    let count = paths.len();
    delete_acp_attachment_files(files_dir, &paths).await;
    Ok(count)
}

pub(crate) async fn load_agent(
    pool: &PgPool,
    uid: Uuid,
    agent_id: Uuid,
) -> AppResult<AcpAgentView> {
    let row = sqlx::query(
        "SELECT id, acp_host_id, preset, name, adapter, cmd, env_json, short_tag, badge_bg,
                default_model, model_options, permission_override, capabilities, status,
                created_at, updated_at
           FROM acp_agents WHERE id = $1 AND user_id = $2",
    )
    .bind(agent_id)
    .bind(uid)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::not_found("agent not found"))?;
    Ok(agent_from_row(&row))
}

fn workspace_from_row(row: &sqlx::postgres::PgRow) -> AcpWorkspaceView {
    AcpWorkspaceView {
        id: row.get("id"),
        host_id: row.get("acp_host_id"),
        cwd: row.get("cwd"),
        name: row.get("name"),
        branch: row.get("branch"),
        branches: json_string_vec(row.get("branches")),
        write_lease_task_id: row.try_get("write_lease_task_id").ok().flatten(),
        write_lease_until: row.try_get("write_lease_until").ok().flatten(),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

pub(crate) async fn load_workspace(
    pool: &PgPool,
    uid: Uuid,
    ws_id: Uuid,
) -> AppResult<AcpWorkspaceView> {
    let row = sqlx::query(
        "SELECT id, acp_host_id, cwd, name, branch, branches, write_lease_task_id, write_lease_until, created_at, updated_at
           FROM acp_workspaces w WHERE w.id = $1
             AND EXISTS (SELECT 1 FROM acp_host_grants g WHERE g.host_id = w.acp_host_id AND g.user_id = $2)",
    )
    .bind(ws_id)
    .bind(uid)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::not_found("workspace not found"))?;
    Ok(workspace_from_row(&row))
}

pub(crate) fn turn_from_row(row: &sqlx::postgres::PgRow) -> AcpTurnView {
    AcpTurnView {
        id: row.get("id"),
        session_id: row.get("acp_session_id"),
        seq: row.get("seq"),
        role: row.get("role"),
        status: row.get("status"),
        payload: row.get("payload"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

pub(crate) fn session_from_row(
    row: &sqlx::postgres::PgRow,
    turns: Option<Vec<AcpTurnView>>,
) -> AcpSessionView {
    AcpSessionView {
        id: row.get("id"),
        workspace_id: row.get("acp_workspace_id"),
        agent_id: row.get("acp_agent_id"),
        title: row.get("title"),
        selected_model: row.get("selected_model"),
        thinking_level: row.get("thinking_level"),
        permission_policy: row.get("permission_policy"),
        acp_session_key: row.get("acp_session_key"),
        running: row.get("running"),
        run_id: row.get("run_id"),
        diffs: row.get("diffs_json"),
        rpc_logs: row.get("rpc_logs_json"),
        origin: row
            .try_get::<String, _>("origin")
            .unwrap_or_else(|_| "direct".to_string()),
        task_id: row.try_get("task_id").ok().flatten(),
        last_resume_state: row.try_get("last_resume_state").ok().flatten(),
        queued_followups: row
            .try_get::<Value, _>("followup_queue")
            .ok()
            .and_then(|v| v.as_array().map(Vec::len))
            .unwrap_or(0),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        turns,
    }
}

pub(crate) async fn load_session_meta(
    pool: &PgPool,
    uid: Uuid,
    sess_id: Uuid,
) -> AppResult<AcpSessionView> {
    let row = sqlx::query(
        "SELECT s.id, s.acp_workspace_id, s.acp_agent_id, s.title, s.selected_model, s.thinking_level,
                s.permission_policy, s.acp_session_key, s.running, s.run_id, s.diffs_json, s.rpc_logs_json,
                s.origin, s.task_id, s.last_resume_state, s.followup_queue,
                s.created_at, s.updated_at
           FROM acp_sessions s
           JOIN acp_workspaces w ON w.id = s.acp_workspace_id
           JOIN acp_host_grants g ON g.host_id = w.acp_host_id AND g.user_id = $2
          WHERE s.id = $1",
    )
    .bind(sess_id)
    .bind(uid)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::not_found("session not found"))?;
    Ok(session_from_row(&row, None))
}

pub(crate) async fn load_bootstrap(
    st: &SharedState,
    uid: Uuid,
    include_turns: bool,
) -> AppResult<AcpBootstrapView> {
    let settings = load_settings(&st.pool, uid).await?;

    let host_rows = sqlx::query(
        "SELECT h.id, h.name, h.os, h.ip, h.roots_json, h.online, h.latency_ms, h.last_seen,
                h.grant_version,
                g.role AS my_role, (SELECT count(*) FROM acp_host_grants og WHERE og.host_id = h.id AND og.role = 'owner')::bigint AS owner_count,
                 EXISTS (SELECT 1 FROM acp_host_grants tg WHERE tg.host_id = h.id AND tg.role <> 'owner') AS is_team
           FROM acp_hosts h JOIN acp_host_grants g ON g.host_id = h.id AND g.user_id = $1
          ORDER BY h.online DESC, h.created_at ASC",
    )
    .bind(uid)
    .fetch_all(&st.pool)
    .await?;
    let mut hosts: Vec<AcpHostView> = host_rows.iter().map(|r| host_from_row(st, r)).collect();
    let host_ids: Vec<Uuid> = hosts.iter().map(|h| h.id).collect();
    let mut briefs = crate::supervisor::load_briefs_for_hosts(&st.pool, &host_ids).await;
    for h in &mut hosts {
        h.supervisor = briefs.remove(&h.id);
    }

    let agent_rows = sqlx::query(
        "SELECT DISTINCT a.id, a.acp_host_id, a.preset, a.name, a.adapter, a.cmd, a.env_json, a.short_tag, a.badge_bg,
                a.default_model, a.model_options, a.permission_override, a.capabilities, a.status,
                a.created_at, a.updated_at
           FROM acp_agents a JOIN acp_host_grants g ON g.host_id = a.acp_host_id AND g.user_id = $1
          ORDER BY a.created_at ASC",
    )
    .bind(uid)
    .fetch_all(&st.pool)
    .await?;
    let agents = agent_rows.iter().map(agent_from_row).collect();

    let ws_rows = sqlx::query(
        "SELECT DISTINCT w.id, w.acp_host_id, w.cwd, w.name, w.branch, w.branches,
                w.write_lease_task_id, w.write_lease_until, w.created_at, w.updated_at
           FROM acp_workspaces w JOIN acp_host_grants g ON g.host_id = w.acp_host_id AND g.user_id = $1
          WHERE w.cwd <> '__supervisor_brain__'
          ORDER BY w.updated_at DESC, w.created_at ASC",
    )
    .bind(uid)
    .fetch_all(&st.pool)
    .await?;
    let workspaces = ws_rows.iter().map(workspace_from_row).collect();

    let sess_rows = sqlx::query(
        "SELECT DISTINCT s.id, s.acp_workspace_id, s.acp_agent_id, s.title, s.selected_model, s.thinking_level,
                s.permission_policy, s.acp_session_key, s.running, s.run_id, s.diffs_json, s.rpc_logs_json,
                s.origin, s.task_id, s.last_resume_state, s.followup_queue,
                s.created_at, s.updated_at
           FROM acp_sessions s JOIN acp_workspaces w ON w.id = s.acp_workspace_id
           JOIN acp_host_grants g ON g.host_id = w.acp_host_id AND g.user_id = $1
          WHERE s.origin = 'direct'
          ORDER BY s.updated_at DESC, s.created_at ASC",
    )
    .bind(uid)
    .fetch_all(&st.pool)
    .await?;

    let mut turns_by_sess: HashMap<Uuid, Vec<AcpTurnView>> = HashMap::new();
    if include_turns {
        let turn_rows = sqlx::query(
            "SELECT DISTINCT t.id, t.acp_session_id, t.seq, t.role, t.status, t.payload, t.created_at, t.updated_at
               FROM acp_turns t JOIN acp_sessions s ON s.id = t.acp_session_id
               JOIN acp_workspaces w ON w.id = s.acp_workspace_id
               JOIN acp_host_grants g ON g.host_id = w.acp_host_id AND g.user_id = $1
              WHERE s.origin = 'direct'
              ORDER BY t.acp_session_id, t.seq ASC",
        )
        .bind(uid)
        .fetch_all(&st.pool)
        .await?;
        for r in &turn_rows {
            let tv = turn_from_row(r);
            turns_by_sess.entry(tv.session_id).or_default().push(tv);
        }
    }

    let sessions = sess_rows
        .iter()
        .map(|r| {
            let sid: Uuid = r.get("id");
            let turns = turns_by_sess.remove(&sid).unwrap_or_default();
            session_from_row(r, include_turns.then_some(turns))
        })
        .collect();

    Ok(AcpBootstrapView {
        settings,
        hosts,
        agents,
        workspaces,
        sessions,
    })
}

pub(crate) fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = *chunk.get(1).unwrap_or(&0) as usize;
        let b2 = *chunk.get(2).unwrap_or(&0) as usize;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(n >> 18) & 0x3f] as char);
        out.push(TABLE[(n >> 12) & 0x3f] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) & 0x3f] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{preset_defaults, resolve_probed_models};

    #[test]
    fn preset_defaults_use_neutral_placeholder_until_probed() {
        for id in [
            "claude",
            "codex",
            "gemini",
            "opencode",
            "pi",
            "antigravity",
            "custom",
        ] {
            let p = preset_defaults(id);
            assert_eq!(p.default_model, "Default Model");
            assert_eq!(p.model_options, vec!["Default Model".to_string()]);
        }
        let pi = preset_defaults("pi");
        assert_eq!(pi.short_tag, "PI");
        assert_eq!(pi.adapter, "pi-rpc");
        assert!(pi.capabilities.contains(&"fs.read".to_string()));
        assert!(pi.capabilities.contains(&"terminal.run".to_string()));

        let agy = preset_defaults("antigravity");
        assert_eq!(agy.short_tag, "AGY");
        assert_eq!(agy.adapter, "agy acp");
        assert!(agy.capabilities.contains(&"fs.read".to_string()));
        assert!(agy.capabilities.contains(&"terminal.run".to_string()));
    }

    #[test]
    fn resolve_probed_models_replaces_legacy_placeholders_and_preserves_valid_user_choice() {
        let probed = vec![
            "xy-open/glm-5.3".to_string(),
            "xy-openai/gpt-6.2-astra".to_string(),
        ];

        // 旧预设占位名应被探测返回的默认模型替换
        let (def1, opts1) =
            resolve_probed_models("GPT-5 Codex", Some("xy-openai/gpt-6.2-astra"), &probed).unwrap();
        assert_eq!(def1, "xy-openai/gpt-6.2-astra");
        assert_eq!(opts1, probed);

        // 用户已手动选中的真实模型若仍在探测列表中，应保留用户选择
        let (def2, _) =
            resolve_probed_models("xy-open/glm-5.3", Some("xy-openai/gpt-6.2-astra"), &probed)
                .unwrap();
        assert_eq!(def2, "xy-open/glm-5.3");
    }
}
