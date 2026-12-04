//! 可插拔主管驱动层（ADR-002）：`acp_cli` / `builtin_api` / `custom_http`。
//! 所有驱动遵守同一不变量：`final_text` 仅写入内部 `supervisor_brain` 推理抽屉，绝不直接写入聊天 `messages`。

use super::*;
use crate::auth::WakeupClaims;
use crate::state::{ConnMsg, SharedState};
use serde_json::{json, Value};
use sqlx::Row;
use std::time::Duration;
use tokio::sync::oneshot;
use uuid::Uuid;

pub async fn execute_wakeup(
    st: &SharedState,
    sup: &SupervisorRow,
    packet: &WakeupPacket,
    wakeup_token: &str,
    claims: &WakeupClaims,
) -> Result<WakeupOutcome, String> {
    let outcome = match sup.driver_kind.as_str() {
        "acp_cli" => run_acp_cli(st, sup, packet, wakeup_token, claims.brain_session_id).await?,
        "builtin_api" => run_builtin_api(st, sup, packet, claims).await?,
        "custom_http" => run_custom_http(st, sup, packet, wakeup_token, claims.brain_session_id).await?,
        other => return Err(format!("unsupported driver_kind: {other}")),
    };

    if let Some(brain_id) = outcome.brain_session_id.or(claims.brain_session_id) {
        let owner_uid = primary_host_owner(&st.pool, sup.host_id, sup.bot_user_id).await;
        let text = if !outcome.final_text.trim().is_empty() {
            context::truncate_chars(outcome.final_text.trim(), 8000)
        } else if let Some(ref err) = outcome.error {
            format!("[{}] {}", outcome.status, context::truncate_chars(err, 1000))
        } else {
            format!("[{}] (silent wakeup)", outcome.status)
        };
        let turn_status = if outcome.status == "ok" { "done" } else { "error" };
        record_brain_turn(
            st,
            brain_id,
            owner_uid,
            "agent_text",
            turn_status,
            json!({
                "wakeup_id": packet.wakeup_id,
                "input_hash": packet.input_hash,
                "status": outcome.status,
                "text": text,
            }),
        )
        .await;
    }

    Ok(outcome)
}

async fn run_acp_cli(
    st: &SharedState,
    sup: &SupervisorRow,
    packet: &WakeupPacket,
    wakeup_token: &str,
    brain_session_id: Option<Uuid>,
) -> Result<WakeupOutcome, String> {
    let host_tx = st
        .acp_hosts
        .get(&sup.host_id)
        .map(|c| c.tx.clone())
        .ok_or_else(|| "host_offline".to_string())?;

    let agent_row = if let Some(aid) = sup.driver_agent_id {
        sqlx::query(
            "SELECT id, preset, name, cmd, env_json, default_model
               FROM acp_agents WHERE id = $1 AND acp_host_id = $2",
        )
        .bind(aid)
        .bind(sup.host_id)
        .fetch_optional(&st.pool)
        .await
        .map_err(|e| e.to_string())?
    } else {
        sqlx::query(
            "SELECT id, preset, name, cmd, env_json, default_model
               FROM acp_agents WHERE acp_host_id = $1 ORDER BY created_at ASC LIMIT 1",
        )
        .bind(sup.host_id)
        .fetch_optional(&st.pool)
        .await
        .map_err(|e| e.to_string())?
    }
    .ok_or_else(|| "no acp agent configured on host".to_string())?;

    let agent_id: Uuid = agent_row.get("id");
    let model = sup.driver_config["model"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| agent_row.get("default_model"));
    let timeout_secs = sup.driver_config["timeout_secs"]
        .as_u64()
        .unwrap_or(180)
        .clamp(10, 600);
    let brain_id = match brain_session_id {
        Some(id) => Some(id),
        None => ensure_brain_session(st, sup, Some(agent_id))
            .await
            .map_err(|e| format!("{e:?}"))?,
    };
    let tool_base_url = resolve_tool_base_url(st).await;

    let (tx, rx) = oneshot::channel();
    st.wakeup_waiters.insert(packet.wakeup_id, tx);

    let frame = json!({
        "type": "wakeup_start",
        "wakeup_id": packet.wakeup_id,
        "supervisor_bot_id": sup.bot_user_id,
        "host_id": sup.host_id,
        "conversation_id": packet.conversation_id,
        "wakeup_token": wakeup_token,
        "tool_base_url": tool_base_url,
        "brain_session_id": brain_id.unwrap_or_else(Uuid::new_v4),
        "agent": {
            "id": agent_id,
            "preset": agent_row.get::<String, _>("preset"),
            "cmd": agent_row.get::<String, _>("cmd"),
            "env": agent_row.get::<Value, _>("env_json"),
        },
        "model": model,
        "prompt": packet.prompt,
        "allowed_mcp_prefix": "chat-supervisor",
    })
    .to_string();

    if host_tx.try_send(ConnMsg::Frame(frame)).is_err() {
        st.wakeup_waiters.remove(&packet.wakeup_id);
        return Err("host_offline".to_string());
    }

    match tokio::time::timeout(Duration::from_secs(timeout_secs), rx).await {
        Ok(Ok(mut outcome)) => {
            if outcome.brain_session_id.is_none() {
                outcome.brain_session_id = brain_id;
            }
            Ok(outcome)
        }
        Ok(Err(_)) => Err("host disconnected during wakeup".to_string()),
        Err(_) => {
            st.wakeup_waiters.remove(&packet.wakeup_id);
            Err(format!("acp_cli wakeup timed out after {timeout_secs}s"))
        }
    }
}

async fn validate_and_build_client(
    raw_url: &str,
    timeout_secs: u64,
    allow_private: bool,
) -> Result<(String, reqwest::Client), String> {
    let clean = validate_http_url(raw_url, allow_private)
        .map_err(|e| format!("blocked driver url: {e:?}"))?;
    let parsed = reqwest::Url::parse(&clean).map_err(|_| "invalid driver url".to_string())?;
    let host = parsed
        .host_str()
        .ok_or_else(|| "driver url missing host".to_string())?;
    let port = parsed.port_or_known_default().unwrap_or(443);

    // 禁用自动重定向（防止 302 将 Authorization / wakeup_token 转发到内网或 metadata）
    let mut b = reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .redirect(reqwest::redirect::Policy::none());

    if !allow_private {
        let unbracketed = host.trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = unbracketed.parse::<std::net::IpAddr>() {
            if is_private_or_reserved_ip(ip) {
                return Err("driver url resolved to private or metadata IP".to_string());
            }
        } else {
            let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
                .await
                .map_err(|e| format!("driver dns lookup failed: {e}"))?
                .collect();
            if addrs.is_empty() || addrs.iter().any(|a| is_private_or_reserved_ip(a.ip())) {
                return Err("driver url resolved to private or metadata IP".to_string());
            }
            // 将首次校验通过的公网 IP 固定到 reqwest，避免 DNS rebinding TOCTOU
            b = b.resolve_to_addrs(host, &addrs);
        }
    } else if clean.starts_with("http://127.0.0.1")
        || clean.starts_with("http://localhost")
        || clean.starts_with("http://[::1]")
    {
        b = b.no_proxy();
    }

    let client = b
        .build()
        .map_err(|e| format!("http client init failed: {e}"))?;
    Ok((clean, client))
}

async fn run_builtin_api(
    st: &SharedState,
    sup: &SupervisorRow,
    packet: &WakeupPacket,
    claims: &WakeupClaims,
) -> Result<WakeupOutcome, String> {
    let raw_base_url = sup.driver_config["base_url"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "builtin_api missing valid base_url".to_string())?;
    let model = sup.driver_config["model"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("gpt-4o-mini");
    let api_key = sup.driver_config["api_key"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let timeout_secs = sup.driver_config["timeout_secs"]
        .as_u64()
        .unwrap_or(120)
        .clamp(10, 600);
    let system_prompt = sup.driver_config["system_prompt"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(
            "You are a Machine Supervisor Agent. Your final assistant text is internal only. \
             Call `post_message` explicitly whenever you want humans in chat to see a message.",
        );

    let allow_private = st
        .allow_private_driver_urls
        .load(std::sync::atomic::Ordering::Relaxed);
    let (base_url, client) =
        validate_and_build_client(raw_base_url, timeout_secs, allow_private).await?;
    let endpoint = if base_url.ends_with("/chat/completions") {
        base_url
    } else {
        format!("{base_url}/chat/completions")
    };
    let tool_schemas = tools::openai_tool_schemas();
    let mut messages = vec![
        json!({ "role": "system", "content": system_prompt }),
        json!({ "role": "user", "content": packet.prompt }),
    ];

    let mut final_text = String::new();
    for _round in 0..8 {
        let mut req = client.post(&endpoint).json(&json!({
            "model": model,
            "messages": messages,
            "tools": tool_schemas,
            "tool_choice": "auto",
        }));
        if let Some(key) = api_key {
            req = req.bearer_auth(key);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("builtin_api request failed: {}", e.without_url()))?;
        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .map_err(|e| format!("builtin_api bad json ({status}): {e}"))?;
        if !status.is_success() {
            let err_msg = body["error"]["message"]
                .as_str()
                .unwrap_or("upstream error");
            return Err(format!("builtin_api status {status}: {err_msg}"));
        }
        let msg = body["choices"][0]["message"].clone();
        if let Some(txt) = msg["content"].as_str().filter(|s| !s.trim().is_empty()) {
            final_text = txt.to_string();
        }
        let tool_calls = msg["tool_calls"].as_array().cloned().unwrap_or_default();
        if tool_calls.is_empty() {
            return Ok(WakeupOutcome {
                status: "ok".to_string(),
                final_text,
                error: None,
                brain_session_id: claims.brain_session_id,
            });
        }
        messages.push(msg);

        for tc in tool_calls.into_iter().take(12) {
            let tc_id = tc["id"].as_str().unwrap_or("call").to_string();
            let fname = tc["function"]["name"].as_str().unwrap_or("");
            let raw_args = &tc["function"]["arguments"];
            let parsed_args = match raw_args {
                Value::String(s) if s.trim().is_empty() => json!({}),
                Value::String(s) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({})),
                Value::Object(_) => raw_args.clone(),
                _ => json!({}),
            };
            let result_str = match tools::execute_tool_call(st, claims, fname, parsed_args).await {
                Ok(v) => serde_json::to_string(&v).unwrap_or_else(|_| "{}".into()),
                Err(e) => json!({ "error": format!("{e:?}") }).to_string(),
            };
            messages.push(json!({
                "role": "tool",
                "tool_call_id": tc_id,
                "content": context::truncate_chars(&result_str, 8000),
            }));
        }
    }

    Ok(WakeupOutcome {
        status: "ok".to_string(),
        final_text,
        error: None,
        brain_session_id: claims.brain_session_id,
    })
}

async fn run_custom_http(
    st: &SharedState,
    sup: &SupervisorRow,
    packet: &WakeupPacket,
    wakeup_token: &str,
    brain_session_id: Option<Uuid>,
) -> Result<WakeupOutcome, String> {
    let raw_endpoint_url = sup.driver_config["endpoint_url"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "custom_http missing valid endpoint_url".to_string())?;
    let auth_token = sup.driver_config["auth_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let timeout_secs = sup.driver_config["timeout_secs"]
        .as_u64()
        .unwrap_or(120)
        .clamp(10, 600);
    let tool_base_url = resolve_tool_base_url(st).await;

    let allow_private = st
        .allow_private_driver_urls
        .load(std::sync::atomic::Ordering::Relaxed);
    let (endpoint_url, client) =
        validate_and_build_client(raw_endpoint_url, timeout_secs, allow_private).await?;
    let mut req = client.post(&endpoint_url).json(&json!({
        "packet": packet,
        "wakeup_token": wakeup_token,
        "tool_base_url": tool_base_url,
    }));
    if let Some(tok) = auth_token {
        req = req.bearer_auth(tok);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("custom_http request failed: {}", e.without_url()))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("custom_http returned status {status}"));
    }
    let body: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let out_status = match body["status"].as_str() {
        Some("policy_violation") => "policy_violation",
        Some("error") => "error",
        _ => "ok",
    }
    .to_string();
    let final_text = body["final_text"]
        .as_str()
        .or_else(|| body["summary"].as_str())
        .unwrap_or("")
        .to_string();
    let error = body["error"].as_str().map(str::to_string);
    Ok(WakeupOutcome {
        status: out_status,
        final_text,
        error,
        brain_session_id,
    })
}
