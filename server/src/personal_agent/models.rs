//! 个人 Agent 服务端模型配置：供应商/加密密钥、模型清单、用户授权与服务端解密解析。

use super::crypto::DecryptError;
use crate::api;
use crate::auth;
use crate::error::{is_unique_violation, AppError, AppResult};
use crate::state::SharedState;
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{PgExecutor, Postgres, Transaction};
use std::collections::HashSet;
use std::fmt;
use std::sync::atomic::Ordering;
use uuid::Uuid;

pub const PROTOCOL_OPENAI_CHAT: &str = "openai_chat";
pub const PROTOCOL_OPENAI_RESPONSES: &str = "openai_responses";
pub const PROTOCOL_GEMINI: &str = "gemini";
pub const PROTOCOL_OPENAI_STT: &str = "openai_stt";

pub const KIND_LLM: &str = "llm";
pub const KIND_STT: &str = "stt";

const MAX_PROVIDER_NAME_CHARS: usize = 80;
const MAX_BASE_URL_LEN: usize = 512;
const MAX_MODEL_ID_CHARS: usize = 160;
const MAX_MODEL_DISPLAY_CHARS: usize = 120;
const MAX_API_KEY_LEN: usize = 4096;
const MAX_EXTRA_CONFIG_BYTES: usize = 16 * 1024;
const MAX_EXTRA_CONFIG_DEPTH: usize = 8;

pub fn admin_router() -> Router<SharedState> {
    Router::new()
        .route("/providers", get(list_providers).post(create_provider))
        .route(
            "/providers/{id}",
            axum::routing::put(update_provider)
                .patch(update_provider)
                .delete(delete_provider),
        )
        .route("/models", get(list_models).post(create_model))
        .route(
            "/models/{id}",
            axum::routing::put(update_model)
                .patch(update_model)
                .delete(delete_model),
        )
        .route(
            "/users/{user_id}/models",
            get(get_user_grants).put(replace_user_grants),
        )
        .route(
            "/users/{user_id}/models/{model_id}",
            post(grant_user_model).delete(revoke_user_model),
        )
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelCapabilities {
    #[serde(default)]
    pub vision: bool,
    #[serde(default)]
    pub tools: bool,
    #[serde(default)]
    pub streaming: bool,
    #[serde(default)]
    pub thinking: bool,
    #[serde(default)]
    pub audio_input: bool,
}

impl ModelCapabilities {
    pub fn default_for_kind(kind: &str) -> Self {
        if kind == KIND_STT {
            Self {
                vision: false,
                tools: false,
                streaming: false,
                thinking: false,
                audio_input: true,
            }
        } else {
            Self {
                vision: false,
                tools: true,
                streaming: true,
                thinking: false,
                audio_input: false,
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AdminProviderView {
    pub id: Uuid,
    pub name: String,
    pub protocol: String,
    pub base_url: String,
    pub has_api_key: bool,
    pub enabled: bool,
    pub extra_config: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct ProviderRow {
    id: Uuid,
    name: String,
    protocol: String,
    base_url: String,
    api_key_encrypted: Option<String>,
    enabled: bool,
    extra_config: Value,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl From<ProviderRow> for AdminProviderView {
    fn from(r: ProviderRow) -> Self {
        Self {
            id: r.id,
            name: r.name,
            protocol: r.protocol,
            base_url: r.base_url,
            has_api_key: r.api_key_encrypted.is_some(),
            enabled: r.enabled,
            extra_config: r.extra_config,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct CreateProviderReq {
    pub name: String,
    pub protocol: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub extra_config: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateProviderReq {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: Option<bool>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub extra_config: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdminModelView {
    pub id: Uuid,
    pub provider_id: Uuid,
    pub provider_name: String,
    pub provider_protocol: String,
    pub provider_enabled: bool,
    pub has_api_key: bool,
    pub model_id: String,
    pub display_name: String,
    pub model_kind: String,
    pub protocol: String,
    pub capabilities: ModelCapabilities,
    pub context_limit: i32,
    pub max_output_tokens: i32,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct AdminModelRow {
    id: Uuid,
    provider_id: Uuid,
    provider_name: String,
    provider_protocol: String,
    provider_enabled: bool,
    has_api_key: bool,
    model_id: String,
    display_name: String,
    model_kind: String,
    protocol: String,
    capabilities: sqlx::types::Json<ModelCapabilities>,
    context_limit: i32,
    max_output_tokens: i32,
    enabled: bool,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl From<AdminModelRow> for AdminModelView {
    fn from(r: AdminModelRow) -> Self {
        Self {
            id: r.id,
            provider_id: r.provider_id,
            provider_name: r.provider_name,
            provider_protocol: r.provider_protocol,
            provider_enabled: r.provider_enabled,
            has_api_key: r.has_api_key,
            model_id: r.model_id,
            display_name: r.display_name,
            model_kind: r.model_kind,
            protocol: r.protocol,
            capabilities: r.capabilities.0,
            context_limit: r.context_limit,
            max_output_tokens: r.max_output_tokens,
            enabled: r.enabled,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

/// 普通用户可见的已授权可用模型清单：绝不含 base_url、extra_config、密钥或加密态。
#[derive(Debug, Clone, Serialize)]
pub struct UserModelView {
    pub id: Uuid,
    pub provider_id: Uuid,
    pub provider_name: String,
    pub model_id: String,
    pub display_name: String,
    pub model_kind: String,
    pub protocol: String,
    pub capabilities: ModelCapabilities,
    pub context_limit: i32,
    pub max_output_tokens: i32,
}

#[derive(sqlx::FromRow)]
struct UserModelRow {
    id: Uuid,
    provider_id: Uuid,
    provider_name: String,
    model_id: String,
    display_name: String,
    model_kind: String,
    protocol: String,
    capabilities: sqlx::types::Json<ModelCapabilities>,
    context_limit: i32,
    max_output_tokens: i32,
}

impl From<UserModelRow> for UserModelView {
    fn from(r: UserModelRow) -> Self {
        Self {
            id: r.id,
            provider_id: r.provider_id,
            provider_name: r.provider_name,
            model_id: r.model_id,
            display_name: r.display_name,
            model_kind: r.model_kind,
            protocol: r.protocol,
            capabilities: r.capabilities.0,
            context_limit: r.context_limit,
            max_output_tokens: r.max_output_tokens,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ListModelsQuery {
    pub provider_id: Option<Uuid>,
    pub model_kind: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateModelReq {
    pub provider_id: Uuid,
    pub model_id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    pub model_kind: String,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub capabilities: Option<ModelCapabilities>,
    #[serde(default)]
    pub context_limit: i32,
    #[serde(default)]
    pub max_output_tokens: i32,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateModelReq {
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub model_kind: Option<String>,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub capabilities: Option<ModelCapabilities>,
    #[serde(default)]
    pub context_limit: Option<i32>,
    #[serde(default)]
    pub max_output_tokens: Option<i32>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct ReplaceUserGrantsReq {
    pub model_ids: Vec<Uuid>,
}

#[derive(Debug, Serialize)]
pub struct AdminUserGrantsView {
    pub user_id: Uuid,
    pub model_ids: Vec<Uuid>,
    pub models: Vec<AdminModelView>,
}

/// 仅供服务端内部 claim 使用的已解密模型配置（不挂载在任何 /v1 路由）。
#[derive(Clone, Serialize)]
pub struct ResolvedModelConfig {
    pub id: Uuid,
    pub provider_id: Uuid,
    pub provider_name: String,
    pub provider_protocol: String,
    pub protocol: String,
    pub model_id: String,
    pub display_name: String,
    pub model_kind: String,
    pub base_url: String,
    pub api_key: String,
    pub extra_config: Value,
    pub capabilities: ModelCapabilities,
    pub context_limit: i32,
    pub max_output_tokens: i32,
}

impl fmt::Debug for ResolvedModelConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedModelConfig")
            .field("id", &self.id)
            .field("provider_id", &self.provider_id)
            .field("protocol", &self.protocol)
            .field("model_id", &self.model_id)
            .field("api_key", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelResolveError {
    NotConfigured,
    NotAuthorized,
    Disabled,
    KindMismatch,
    MasterKeyUnavailable,
    DecryptFailed,
}

impl ModelResolveError {
    pub fn code(self) -> &'static str {
        match self {
            Self::NotConfigured => "primary_model_not_configured",
            Self::NotAuthorized => "model_not_authorized",
            Self::Disabled => "model_disabled",
            Self::KindMismatch => "model_kind_mismatch",
            Self::MasterKeyUnavailable => "master_key_unavailable",
            Self::DecryptFailed => "model_secret_decrypt_failed",
        }
    }

    pub fn user_hint(self) -> &'static str {
        match self {
            Self::NotConfigured => {
                "尚未配置个人 Agent 主模型，请在个人 Agent 设置中选择已授权的模型后重试。"
            }
            Self::NotAuthorized => {
                "当前选择的个人 Agent 主模型未被授权或已被撤销，请在设置中切换可用模型后重试。"
            }
            Self::Disabled => {
                "当前选择的个人 Agent 主模型或供应商已停用，请在设置中切换可用模型后重试。"
            }
            Self::KindMismatch => {
                "当前选择的个人 Agent 主模型类型不兼容，请在设置中重新选择对话模型后重试。"
            }
            Self::MasterKeyUnavailable | Self::DecryptFailed => {
                "服务端模型凭据未就绪，请联系管理员检查配置后重试。"
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedOwnerModels {
    pub primary: Result<ResolvedModelConfig, ModelResolveError>,
    pub summary: Result<ResolvedModelConfig, ModelResolveError>,
    pub summary_follows_primary: bool,
    pub stt: Option<Result<ResolvedModelConfig, ModelResolveError>>,
}

// ---------- Validation helpers ----------

fn valid_protocol(p: &str) -> bool {
    matches!(
        p,
        PROTOCOL_OPENAI_CHAT | PROTOCOL_OPENAI_RESPONSES | PROTOCOL_GEMINI | PROTOCOL_OPENAI_STT
    )
}

fn protocol_family(p: &str) -> &'static str {
    if p == PROTOCOL_GEMINI {
        "gemini"
    } else {
        "openai"
    }
}

fn validate_protocol_and_kind(
    provider_protocol: &str,
    model_protocol: &str,
    model_kind: &str,
) -> AppResult<()> {
    if !valid_protocol(model_protocol) {
        return Err(AppError::bad_request(
            "protocol must be openai_chat, openai_responses, gemini, or openai_stt",
        ));
    }
    if protocol_family(provider_protocol) != protocol_family(model_protocol) {
        return Err(AppError::bad_request(
            "model protocol is incompatible with provider protocol",
        ));
    }
    match (model_protocol, model_kind) {
        (PROTOCOL_OPENAI_CHAT | PROTOCOL_OPENAI_RESPONSES, KIND_LLM) => Ok(()),
        (PROTOCOL_OPENAI_STT, KIND_STT) => Ok(()),
        (PROTOCOL_GEMINI, KIND_LLM | KIND_STT) => Ok(()),
        _ => Err(AppError::bad_request(
            "model_kind does not match model protocol",
        )),
    }
}

fn normalize_provider_name(raw: &str) -> AppResult<String> {
    let s = raw.trim();
    let len = s.chars().count();
    if len == 0 || len > MAX_PROVIDER_NAME_CHARS {
        return Err(AppError::bad_request("provider name must be 1-80 chars"));
    }
    Ok(s.to_string())
}

fn is_always_unsafe_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            v4.is_link_local()
                || (a == 169 && b == 254)
                || v4.is_unspecified()
                || a == 0
                || v4.is_broadcast()
                || v4.is_multicast()
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_always_unsafe_ip(std::net::IpAddr::V4(mapped));
            }
            let seg0 = v6.segments()[0];
            v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xffc0) == 0xfe80
                || v6 == std::net::Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254)
        }
    }
}

fn normalize_base_url(raw: &str, allow_private: bool) -> AppResult<String> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(String::new());
    }
    if s.len() > MAX_BASE_URL_LEN || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(AppError::bad_request("invalid base_url"));
    }
    if s.contains('?') || s.contains('#') {
        return Err(AppError::bad_request(
            "base_url must not contain query string or fragment",
        ));
    }
    let parsed = reqwest::Url::parse(s).map_err(|_| AppError::bad_request("invalid base_url"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AppError::bad_request("base_url must use http or https"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::bad_request(
            "base_url must not contain embedded credentials",
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(AppError::bad_request(
            "base_url must not contain query string or fragment",
        ));
    }
    let Some(host) = parsed.host_str() else {
        return Err(AppError::bad_request("base_url missing host"));
    };
    let host_lc = host.trim_end_matches('.').to_ascii_lowercase();
    if host_lc.is_empty() {
        return Err(AppError::bad_request("base_url missing host"));
    }
    if matches!(
        host_lc.as_str(),
        "metadata.google.internal" | "metadata.goog" | "instance-data"
    ) || host_lc.ends_with(".metadata.google.internal")
        || host_lc.ends_with(".metadata.goog")
    {
        return Err(AppError::bad_request(
            "base_url cannot target cloud metadata host",
        ));
    }

    let unbracketed = host_lc.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = unbracketed.parse::<std::net::IpAddr>() {
        if is_always_unsafe_ip(ip) {
            return Err(AppError::bad_request(
                "base_url cannot target reserved, link-local, or metadata IP",
            ));
        }
        if !allow_private && crate::supervisor::is_private_or_reserved_ip(ip) {
            return Err(AppError::bad_request(
                "base_url cannot target loopback or private IP",
            ));
        }
    } else if !allow_private
        && (host_lc == "localhost"
            || host_lc.ends_with(".localhost")
            || host_lc.ends_with(".local")
            || host_lc.ends_with(".internal"))
    {
        return Err(AppError::bad_request(
            "base_url cannot target local/private host",
        ));
    }

    Ok(s.trim_end_matches('/').to_string())
}

fn is_secret_extra_config_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "api_key"
            | "apikey"
            | "secret"
            | "token"
            | "authorization"
            | "proxy-authorization"
            | "cookie"
            | "x-api-key"
            | "x-goog-api-key"
            | "x-agent-lease-token"
    )
}

fn validate_extra_config_headers(val: &Value) -> AppResult<()> {
    let Some(obj) = val.as_object() else {
        return Err(AppError::bad_request(
            "extra_config headers must be a JSON object",
        ));
    };
    for (k, v) in obj {
        if k.trim().is_empty() || k.chars().any(|c| c == '\r' || c == '\n' || c.is_control()) {
            return Err(AppError::bad_request(
                "extra_config header name contains invalid control characters",
            ));
        }
        if is_secret_extra_config_key(k) {
            return Err(AppError::bad_request(
                "extra_config must not contain secret credentials",
            ));
        }
        let Some(s) = v.as_str() else {
            return Err(AppError::bad_request(
                "extra_config header values must be strings",
            ));
        };
        if s.chars().any(|c| c == '\r' || c == '\n' || c.is_control()) {
            return Err(AppError::bad_request(
                "extra_config header value contains invalid control characters",
            ));
        }
    }
    Ok(())
}

fn validate_extra_config_node(val: &Value, depth: usize) -> AppResult<()> {
    match val {
        Value::Object(obj) => {
            if depth > MAX_EXTRA_CONFIG_DEPTH {
                return Err(AppError::bad_request(
                    "extra_config exceeds maximum nesting depth",
                ));
            }
            for (k, v) in obj {
                if is_secret_extra_config_key(k) {
                    return Err(AppError::bad_request(
                        "extra_config must not contain secret credentials",
                    ));
                }
                if k.eq_ignore_ascii_case("headers") {
                    validate_extra_config_headers(v)?;
                }
                validate_extra_config_node(v, depth + 1)?;
            }
        }
        Value::Array(arr) => {
            if depth > MAX_EXTRA_CONFIG_DEPTH {
                return Err(AppError::bad_request(
                    "extra_config exceeds maximum nesting depth",
                ));
            }
            for item in arr {
                validate_extra_config_node(item, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_extra_config(val: Value) -> AppResult<Value> {
    if !val.is_object() {
        return Err(AppError::bad_request("extra_config must be a JSON object"));
    }
    let encoded_len = serde_json::to_vec(&val)
        .map_err(|_| AppError::bad_request("invalid extra_config"))?
        .len();
    if encoded_len > MAX_EXTRA_CONFIG_BYTES {
        return Err(AppError::bad_request(
            "extra_config exceeds maximum size of 16 KiB",
        ));
    }
    validate_extra_config_node(&val, 1)?;
    Ok(val)
}

fn normalize_api_key(raw: Option<&str>) -> AppResult<Option<&str>> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if s.len() > MAX_API_KEY_LEN || s.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request("invalid api_key"));
    }
    Ok(Some(s))
}

fn normalize_model_id(raw: &str) -> AppResult<String> {
    let s = raw.trim();
    let len = s.chars().count();
    if len == 0 || len > MAX_MODEL_ID_CHARS || s.chars().any(char::is_whitespace) {
        return Err(AppError::bad_request(
            "model_id must be 1-160 non-whitespace chars",
        ));
    }
    Ok(s.to_string())
}

fn normalize_model_display_name(raw: Option<&str>, fallback: &str) -> AppResult<String> {
    let s = raw.map(str::trim).filter(|v| !v.is_empty()).unwrap_or(fallback);
    let len = s.chars().count();
    if len == 0 || len > MAX_MODEL_DISPLAY_CHARS {
        return Err(AppError::bad_request("display_name must be 1-120 chars"));
    }
    Ok(s.to_string())
}

fn validate_limits(model_kind: &str, context_limit: i32, max_output_tokens: i32) -> AppResult<()> {
    if context_limit < 0 || max_output_tokens < 0 {
        return Err(AppError::bad_request("token limits must be non-negative"));
    }
    if model_kind == KIND_LLM && context_limit == 0 {
        return Err(AppError::bad_request(
            "llm model requires context_limit > 0",
        ));
    }
    Ok(())
}

// ---------- Admin Provider Handlers ----------

async fn list_providers(
    State(st): State<SharedState>,
    headers: HeaderMap,
) -> AppResult<Json<Vec<AdminProviderView>>> {
    auth::require_admin(&st, &headers).await?;
    let rows = sqlx::query_as::<_, ProviderRow>(
        "SELECT id, name, protocol, base_url, api_key_encrypted, enabled, extra_config,
                created_at, updated_at
           FROM agent_providers
          ORDER BY created_at ASC, id ASC",
    )
    .fetch_all(&st.pool)
    .await?;
    Ok(Json(rows.into_iter().map(AdminProviderView::from).collect()))
}

async fn create_provider(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<CreateProviderReq>,
) -> AppResult<(StatusCode, Json<AdminProviderView>)> {
    auth::require_admin(&st, &headers).await?;
    let name = normalize_provider_name(&req.name)?;
    let protocol = req.protocol.trim().to_string();
    if !valid_protocol(&protocol) {
        return Err(AppError::bad_request(
            "protocol must be openai_chat, openai_responses, gemini, or openai_stt",
        ));
    }
    let allow_private = st.allow_private_model_urls.load(Ordering::Relaxed);
    let base_url = normalize_base_url(&req.base_url, allow_private)?;
    let extra_config = validate_extra_config(req.extra_config.unwrap_or_else(|| json!({})))?;
    let enabled = req.enabled.unwrap_or(true);

    let id = Uuid::new_v4();
    let api_key_encrypted = match normalize_api_key(req.api_key.as_deref())? {
        Some(secret) => Some(st.personal_agent.encrypt_provider_key(id, secret)?),
        None => None,
    };

    let row = sqlx::query_as::<_, ProviderRow>(
        "INSERT INTO agent_providers
             (id, name, protocol, base_url, api_key_encrypted, enabled, extra_config)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         RETURNING id, name, protocol, base_url, api_key_encrypted, enabled, extra_config,
                   created_at, updated_at",
    )
    .bind(id)
    .bind(&name)
    .bind(&protocol)
    .bind(&base_url)
    .bind(&api_key_encrypted)
    .bind(enabled)
    .bind(&extra_config)
    .fetch_one(&st.pool)
    .await?;
    Ok((StatusCode::CREATED, Json(AdminProviderView::from(row))))
}

async fn collect_affected_users_for_provider_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    provider_id: Uuid,
) -> AppResult<Vec<Uuid>> {
    let uids = sqlx::query_scalar::<_, Uuid>(
        "SELECT DISTINCT uid
           FROM (
               SELECT g.user_id AS uid
                 FROM agent_user_model_grants g
                 JOIN agent_models m ON m.id = g.model_id
                WHERE m.provider_id = $1
               UNION
               SELECT pa.owner_id AS uid
                 FROM personal_agents pa
                 JOIN agent_models m
                   ON m.id IN (pa.primary_model_id, pa.summary_model_id, pa.stt_model_id)
                WHERE m.provider_id = $1
           ) t",
    )
    .bind(provider_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(uids)
}

async fn collect_affected_users_for_model_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    model_id: Uuid,
) -> AppResult<Vec<Uuid>> {
    let uids = sqlx::query_scalar::<_, Uuid>(
        "SELECT DISTINCT uid
           FROM (
               SELECT g.user_id AS uid
                 FROM agent_user_model_grants g
                 JOIN agent_models m ON m.id = g.model_id
                WHERE m.id = $1
               UNION
               SELECT pa.owner_id AS uid
                 FROM personal_agents pa
                 JOIN agent_models m
                   ON m.id IN (pa.primary_model_id, pa.summary_model_id, pa.stt_model_id)
                WHERE m.id = $1
           ) t",
    )
    .bind(model_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(uids)
}

async fn update_provider(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateProviderReq>,
) -> AppResult<Json<AdminProviderView>> {
    auth::require_admin(&st, &headers).await?;
    let clear_key = req.clear_api_key.unwrap_or(false);
    let new_secret = normalize_api_key(req.api_key.as_deref())?;
    if clear_key && new_secret.is_some() {
        return Err(AppError::bad_request(
            "api_key and clear_api_key cannot both be set",
        ));
    }

    let mut tx = st.pool.begin().await?;
    let cur = sqlx::query_as::<_, ProviderRow>(
        "SELECT id, name, protocol, base_url, api_key_encrypted, enabled, extra_config,
                created_at, updated_at
           FROM agent_providers
          WHERE id = $1
          FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("provider not found"))?;

    let name = match req.name.as_deref() {
        Some(n) => normalize_provider_name(n)?,
        None => cur.name,
    };
    let protocol = match req.protocol.as_deref() {
        Some(p) => {
            let p = p.trim().to_string();
            if !valid_protocol(&p) {
                return Err(AppError::bad_request(
                    "protocol must be openai_chat, openai_responses, gemini, or openai_stt",
                ));
            }
            if protocol_family(&p) != protocol_family(&cur.protocol) {
                let model_count = sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM agent_models WHERE provider_id = $1",
                )
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
                if model_count > 0 {
                    return Err(AppError::conflict(
                        "cannot switch provider protocol family while models exist",
                    ));
                }
            }
            p
        }
        None => cur.protocol,
    };
    let allow_private = st.allow_private_model_urls.load(Ordering::Relaxed);
    let base_url = match req.base_url.as_deref() {
        Some(u) => normalize_base_url(u, allow_private)?,
        None => cur.base_url,
    };
    let extra_config = match req.extra_config {
        Some(v) => validate_extra_config(v)?,
        None => cur.extra_config,
    };
    let enabled = req.enabled.unwrap_or(cur.enabled);
    // 空更新（None 或空串）沿用旧密钥，仅在传入非空新密钥时加密覆盖，或显式 clear_api_key 清空。
    let api_key_encrypted = if clear_key {
        None
    } else if let Some(secret) = new_secret {
        Some(st.personal_agent.encrypt_provider_key(id, secret)?)
    } else {
        cur.api_key_encrypted
    };

    let updated = sqlx::query_as::<_, ProviderRow>(
        "UPDATE agent_providers
            SET name = $2, protocol = $3, base_url = $4, api_key_encrypted = $5,
                enabled = $6, extra_config = $7, updated_at = now()
          WHERE id = $1
         RETURNING id, name, protocol, base_url, api_key_encrypted, enabled, extra_config,
                   created_at, updated_at",
    )
    .bind(id)
    .bind(&name)
    .bind(&protocol)
    .bind(&base_url)
    .bind(&api_key_encrypted)
    .bind(enabled)
    .bind(&extra_config)
    .fetch_one(&mut *tx)
    .await?;
    let affected_users = collect_affected_users_for_provider_in_tx(&mut tx, id).await?;
    tx.commit().await?;
    if !affected_users.is_empty() {
        api::notify(&st, &affected_users, "personal_agent");
    }
    Ok(Json(AdminProviderView::from(updated)))
}

async fn delete_provider(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> AppResult<StatusCode> {
    auth::require_admin(&st, &headers).await?;
    let mut tx = st.pool.begin().await?;
    let exists = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM agent_providers WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if exists.is_none() {
        return Err(AppError::not_found("provider not found"));
    }
    let affected_users = collect_affected_users_for_provider_in_tx(&mut tx, id).await?;
    sqlx::query("DELETE FROM agent_providers WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if !affected_users.is_empty() {
        api::notify(&st, &affected_users, "personal_agent");
    }
    Ok(StatusCode::NO_CONTENT)
}

// ---------- Admin Model Handlers ----------

const ADMIN_MODEL_SELECT: &str = "\
    SELECT m.id, m.provider_id, p.name AS provider_name, p.protocol AS provider_protocol,
           p.enabled AS provider_enabled, (p.api_key_encrypted IS NOT NULL) AS has_api_key,
           m.model_id, m.display_name, m.model_kind, m.protocol, m.capabilities,
           m.context_limit, m.max_output_tokens, m.enabled, m.created_at, m.updated_at
      FROM agent_models m
      JOIN agent_providers p ON p.id = m.provider_id";

async fn fetch_admin_model<'e, E>(executor: E, id: Uuid) -> AppResult<AdminModelView>
where
    E: PgExecutor<'e>,
{
    let sql = format!("{ADMIN_MODEL_SELECT} WHERE m.id = $1");
    let row = sqlx::query_as::<_, AdminModelRow>(&sql)
        .bind(id)
        .fetch_optional(executor)
        .await?
        .ok_or_else(|| AppError::not_found("model not found"))?;
    Ok(AdminModelView::from(row))
}

async fn list_models(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<ListModelsQuery>,
) -> AppResult<Json<Vec<AdminModelView>>> {
    auth::require_admin(&st, &headers).await?;
    if let Some(k) = q.model_kind.as_deref() {
        if k != KIND_LLM && k != KIND_STT {
            return Err(AppError::bad_request("model_kind must be llm or stt"));
        }
    }
    let sql = format!(
        "{ADMIN_MODEL_SELECT}
         WHERE ($1::uuid IS NULL OR m.provider_id = $1)
           AND ($2::text IS NULL OR m.model_kind = $2)
         ORDER BY m.created_at ASC, m.id ASC"
    );
    let rows = sqlx::query_as::<_, AdminModelRow>(&sql)
        .bind(q.provider_id)
        .bind(q.model_kind.as_deref())
        .fetch_all(&st.pool)
        .await?;
    Ok(Json(rows.into_iter().map(AdminModelView::from).collect()))
}

async fn create_model(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<CreateModelReq>,
) -> AppResult<(StatusCode, Json<AdminModelView>)> {
    auth::require_admin(&st, &headers).await?;
    let model_id = normalize_model_id(&req.model_id)?;
    let display_name = normalize_model_display_name(req.display_name.as_deref(), &model_id)?;
    let model_kind = req.model_kind.trim().to_string();
    if model_kind != KIND_LLM && model_kind != KIND_STT {
        return Err(AppError::bad_request("model_kind must be llm or stt"));
    }
    validate_limits(&model_kind, req.context_limit, req.max_output_tokens)?;

    let provider_protocol =
        sqlx::query_scalar::<_, String>("SELECT protocol FROM agent_providers WHERE id = $1")
            .bind(req.provider_id)
            .fetch_optional(&st.pool)
            .await?
            .ok_or_else(|| AppError::not_found("provider not found"))?;
    let protocol = req
        .protocol
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| provider_protocol.clone());
    validate_protocol_and_kind(&provider_protocol, &protocol, &model_kind)?;

    let capabilities = req
        .capabilities
        .unwrap_or_else(|| ModelCapabilities::default_for_kind(&model_kind));
    let enabled = req.enabled.unwrap_or(true);

    let id = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO agent_models
             (provider_id, model_id, display_name, model_kind, protocol, capabilities,
              context_limit, max_output_tokens, enabled)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         RETURNING id",
    )
    .bind(req.provider_id)
    .bind(&model_id)
    .bind(&display_name)
    .bind(&model_kind)
    .bind(&protocol)
    .bind(sqlx::types::Json(capabilities))
    .bind(req.context_limit)
    .bind(req.max_output_tokens)
    .bind(enabled)
    .fetch_one(&st.pool)
    .await
    .map_err(|e| {
        if is_unique_violation(&e) {
            AppError::conflict("model already exists for this provider and protocol")
        } else {
            e.into()
        }
    })?;

    Ok((StatusCode::CREATED, Json(fetch_admin_model(&st.pool, id).await?)))
}

async fn update_model(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateModelReq>,
) -> AppResult<Json<AdminModelView>> {
    auth::require_admin(&st, &headers).await?;
    let mut tx = st.pool.begin().await?;
    let sql = format!("{ADMIN_MODEL_SELECT} WHERE m.id = $1 FOR UPDATE OF m");
    let cur = sqlx::query_as::<_, AdminModelRow>(&sql)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::not_found("model not found"))?;

    let model_id = match req.model_id.as_deref() {
        Some(v) => normalize_model_id(v)?,
        None => cur.model_id,
    };
    let display_name = match req.display_name.as_deref() {
        Some(v) => normalize_model_display_name(Some(v), &model_id)?,
        None => cur.display_name,
    };
    let model_kind = match req.model_kind.as_deref() {
        Some(k) => {
            let k = k.trim().to_string();
            if k != KIND_LLM && k != KIND_STT {
                return Err(AppError::bad_request("model_kind must be llm or stt"));
            }
            k
        }
        None => cur.model_kind,
    };
    let protocol = match req.protocol.as_deref() {
        Some(p) => p.trim().to_string(),
        None => cur.protocol,
    };
    validate_protocol_and_kind(&cur.provider_protocol, &protocol, &model_kind)?;

    let context_limit = req.context_limit.unwrap_or(cur.context_limit);
    let max_output_tokens = req.max_output_tokens.unwrap_or(cur.max_output_tokens);
    validate_limits(&model_kind, context_limit, max_output_tokens)?;
    let capabilities = req.capabilities.unwrap_or(cur.capabilities.0);
    let enabled = req.enabled.unwrap_or(cur.enabled);

    sqlx::query(
        "UPDATE agent_models
            SET model_id = $2, display_name = $3, model_kind = $4, protocol = $5,
                capabilities = $6, context_limit = $7, max_output_tokens = $8,
                enabled = $9, updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .bind(&model_id)
    .bind(&display_name)
    .bind(&model_kind)
    .bind(&protocol)
    .bind(sqlx::types::Json(capabilities))
    .bind(context_limit)
    .bind(max_output_tokens)
    .bind(enabled)
    .execute(&mut *tx)
    .await
    .map_err(|e| {
        if is_unique_violation(&e) {
            AppError::conflict("model already exists for this provider and protocol")
        } else {
            e.into()
        }
    })?;

    let view = fetch_admin_model(&mut *tx, id).await?;
    let affected_users = collect_affected_users_for_model_in_tx(&mut tx, id).await?;
    tx.commit().await?;
    if !affected_users.is_empty() {
        api::notify(&st, &affected_users, "personal_agent");
    }
    Ok(Json(view))
}

async fn delete_model(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> AppResult<StatusCode> {
    auth::require_admin(&st, &headers).await?;
    let mut tx = st.pool.begin().await?;
    let exists = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM agent_models WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if exists.is_none() {
        return Err(AppError::not_found("model not found"));
    }
    let affected_users = collect_affected_users_for_model_in_tx(&mut tx, id).await?;
    sqlx::query("DELETE FROM agent_models WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if !affected_users.is_empty() {
        api::notify(&st, &affected_users, "personal_agent");
    }
    Ok(StatusCode::NO_CONTENT)
}

// ---------- Admin User Grant Handlers ----------

async fn require_human_target<'e, E>(executor: E, user_id: Uuid) -> AppResult<()>
where
    E: PgExecutor<'e>,
{
    let kind = sqlx::query_scalar::<_, String>("SELECT account_kind FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_optional(executor)
        .await?
        .ok_or_else(|| AppError::not_found("user not found"))?;
    if kind != "human" {
        return Err(AppError::bad_request(
            "model grants can only be assigned to human users",
        ));
    }
    Ok(())
}

async fn load_user_grants<'e, E>(executor: E, user_id: Uuid) -> AppResult<AdminUserGrantsView>
where
    E: PgExecutor<'e>,
{
    let sql = format!(
        "{ADMIN_MODEL_SELECT}
         JOIN agent_user_model_grants g ON g.model_id = m.id
        WHERE g.user_id = $1
        ORDER BY g.created_at ASC, m.id ASC"
    );
    let rows = sqlx::query_as::<_, AdminModelRow>(&sql)
        .bind(user_id)
        .fetch_all(executor)
        .await?;
    let models: Vec<AdminModelView> = rows.into_iter().map(AdminModelView::from).collect();
    let model_ids = models.iter().map(|m| m.id).collect();
    Ok(AdminUserGrantsView {
        user_id,
        model_ids,
        models,
    })
}

async fn get_user_grants(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(user_id): Path<Uuid>,
) -> AppResult<Json<AdminUserGrantsView>> {
    auth::require_admin(&st, &headers).await?;
    require_human_target(&st.pool, user_id).await?;
    Ok(Json(load_user_grants(&st.pool, user_id).await?))
}

async fn replace_user_grants(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path(user_id): Path<Uuid>,
    Json(req): Json<ReplaceUserGrantsReq>,
) -> AppResult<Json<AdminUserGrantsView>> {
    let admin = auth::require_admin(&st, &headers).await?;
    let mut seen = HashSet::new();
    let model_ids: Vec<Uuid> = req
        .model_ids
        .into_iter()
        .filter(|id| seen.insert(*id))
        .collect();

    let mut tx = st.pool.begin().await?;
    require_human_target(&mut *tx, user_id).await?;

    if !model_ids.is_empty() {
        let existing = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM agent_models WHERE id = ANY($1)",
        )
        .bind(&model_ids)
        .fetch_one(&mut *tx)
        .await?;
        if existing != model_ids.len() as i64 {
            return Err(AppError::not_found("one or more models not found"));
        }
    }

    sqlx::query("DELETE FROM agent_user_model_grants WHERE user_id = $1 AND NOT (model_id = ANY($2))")
        .bind(user_id)
        .bind(&model_ids)
        .execute(&mut *tx)
        .await?;

    for mid in &model_ids {
        sqlx::query(
            "INSERT INTO agent_user_model_grants (user_id, model_id, granted_by)
             VALUES ($1, $2, $3)
             ON CONFLICT (user_id, model_id) DO NOTHING",
        )
        .bind(user_id)
        .bind(mid)
        .bind(admin.id)
        .execute(&mut *tx)
        .await?;
    }

    let view = load_user_grants(&mut *tx, user_id).await?;
    tx.commit().await?;
    api::notify(&st, &[user_id], "personal_agent");
    Ok(Json(view))
}

async fn grant_user_model(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((user_id, model_id)): Path<(Uuid, Uuid)>,
) -> AppResult<StatusCode> {
    let admin = auth::require_admin(&st, &headers).await?;
    require_human_target(&st.pool, user_id).await?;
    let model_exists =
        sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM agent_models WHERE id = $1)")
            .bind(model_id)
            .fetch_one(&st.pool)
            .await?;
    if !model_exists {
        return Err(AppError::not_found("model not found"));
    }
    sqlx::query(
        "INSERT INTO agent_user_model_grants (user_id, model_id, granted_by)
         VALUES ($1, $2, $3)
         ON CONFLICT (user_id, model_id) DO NOTHING",
    )
    .bind(user_id)
    .bind(model_id)
    .bind(admin.id)
    .execute(&st.pool)
    .await?;
    api::notify(&st, &[user_id], "personal_agent");
    Ok(StatusCode::NO_CONTENT)
}

async fn revoke_user_model(
    State(st): State<SharedState>,
    headers: HeaderMap,
    Path((user_id, model_id)): Path<(Uuid, Uuid)>,
) -> AppResult<StatusCode> {
    auth::require_admin(&st, &headers).await?;
    require_human_target(&st.pool, user_id).await?;
    sqlx::query("DELETE FROM agent_user_model_grants WHERE user_id = $1 AND model_id = $2")
        .bind(user_id)
        .bind(model_id)
        .execute(&st.pool)
        .await?;
    api::notify(&st, &[user_id], "personal_agent");
    Ok(StatusCode::NO_CONTENT)
}

// ---------- User-facing Queries & Validation ----------

pub(crate) async fn list_authorized_models_for_user<'e, E>(
    executor: E,
    user_id: Uuid,
) -> AppResult<Vec<UserModelView>>
where
    E: PgExecutor<'e>,
{
    let rows = sqlx::query_as::<_, UserModelRow>(
        "SELECT m.id, m.provider_id, p.name AS provider_name,
                m.model_id, m.display_name, m.model_kind, m.protocol,
                m.capabilities, m.context_limit, m.max_output_tokens
           FROM agent_user_model_grants g
           JOIN agent_models m ON m.id = g.model_id
           JOIN agent_providers p ON p.id = m.provider_id
          WHERE g.user_id = $1 AND m.enabled = true AND p.enabled = true
          ORDER BY m.model_kind ASC, p.name ASC, m.display_name ASC, m.id ASC",
    )
    .bind(user_id)
    .fetch_all(executor)
    .await?;
    Ok(rows.into_iter().map(UserModelView::from).collect())
}

/// 个人设置切换模型时校验归属、启用状态与类型。未授权一律 403，不暴露未授权模型是否存在。
pub(crate) async fn validate_owner_model_selection(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    model_id: Uuid,
    expected_kind: &str,
) -> AppResult<()> {
    let row = sqlx::query_as::<_, (bool, bool, String)>(
        "SELECT m.enabled, p.enabled, m.model_kind
           FROM agent_user_model_grants g
           JOIN agent_models m ON m.id = g.model_id
           JOIN agent_providers p ON p.id = m.provider_id
          WHERE g.user_id = $1 AND g.model_id = $2",
    )
    .bind(owner_id)
    .bind(model_id)
    .fetch_optional(&mut **tx)
    .await?;

    let Some((model_enabled, provider_enabled, kind)) = row else {
        return Err(AppError::coded(
            StatusCode::FORBIDDEN,
            "model_not_authorized",
            "该模型未授权给当前账号",
        ));
    };
    if !model_enabled || !provider_enabled {
        return Err(AppError::coded(
            StatusCode::CONFLICT,
            "model_disabled",
            "该模型或所属供应商已停用",
        ));
    }
    if kind != expected_kind {
        return Err(AppError::coded(
            StatusCode::BAD_REQUEST,
            "model_kind_mismatch",
            format!("所选模型类型不匹配，需要 {expected_kind}"),
        ));
    }
    Ok(())
}

// ---------- Server-side Resolution & Decryption (for internal claim only) ----------

#[derive(sqlx::FromRow)]
struct ResolveModelRow {
    id: Uuid,
    provider_id: Uuid,
    provider_name: String,
    provider_protocol: String,
    base_url: String,
    api_key_encrypted: Option<String>,
    provider_enabled: bool,
    extra_config: Value,
    model_id: String,
    display_name: String,
    model_kind: String,
    protocol: String,
    capabilities: sqlx::types::Json<ModelCapabilities>,
    context_limit: i32,
    max_output_tokens: i32,
    model_enabled: bool,
    granted: bool,
}

async fn resolve_single_model<'e, E>(
    st: &SharedState,
    executor: E,
    owner_id: Uuid,
    model_id: Uuid,
    expected_kind: &str,
) -> AppResult<Result<ResolvedModelConfig, ModelResolveError>>
where
    E: PgExecutor<'e>,
{
    let row = sqlx::query_as::<_, ResolveModelRow>(
        "SELECT m.id, m.provider_id, p.name AS provider_name, p.protocol AS provider_protocol,
                p.base_url, p.api_key_encrypted, p.enabled AS provider_enabled, p.extra_config,
                m.model_id, m.display_name, m.model_kind, m.protocol, m.capabilities,
                m.context_limit, m.max_output_tokens, m.enabled AS model_enabled,
                EXISTS(
                    SELECT 1 FROM agent_user_model_grants g
                     WHERE g.user_id = $1 AND g.model_id = m.id
                ) AS granted
           FROM agent_models m
           JOIN agent_providers p ON p.id = m.provider_id
          WHERE m.id = $2",
    )
    .bind(owner_id)
    .bind(model_id)
    .fetch_optional(executor)
    .await?;

    let Some(r) = row else {
        return Ok(Err(ModelResolveError::NotAuthorized));
    };
    if !r.granted {
        return Ok(Err(ModelResolveError::NotAuthorized));
    }
    if !r.model_enabled || !r.provider_enabled {
        return Ok(Err(ModelResolveError::Disabled));
    }
    if r.model_kind != expected_kind {
        return Ok(Err(ModelResolveError::KindMismatch));
    }
    let api_key = match r.api_key_encrypted.as_deref() {
        Some(ct) => match st.personal_agent.decrypt_provider_key(r.provider_id, ct) {
            Ok(plain) => plain,
            Err(DecryptError::KeyUnconfigured | DecryptError::KeyInvalid) => {
                return Ok(Err(ModelResolveError::MasterKeyUnavailable));
            }
            Err(DecryptError::Failed) => return Ok(Err(ModelResolveError::DecryptFailed)),
        },
        None => String::new(),
    };
    Ok(Ok(ResolvedModelConfig {
        id: r.id,
        provider_id: r.provider_id,
        provider_name: r.provider_name,
        provider_protocol: r.provider_protocol,
        protocol: r.protocol,
        model_id: r.model_id,
        display_name: r.display_name,
        model_kind: r.model_kind,
        base_url: r.base_url,
        api_key,
        extra_config: r.extra_config,
        capabilities: r.capabilities.0,
        context_limit: r.context_limit,
        max_output_tokens: r.max_output_tokens,
    }))
}

/// 仅在服务端解析当前主人获准且启用的主模型、摘要模型（默认跟随主模型）与转写模型，并按需解密密钥。
pub(crate) async fn resolve_owner_models_in_tx(
    st: &SharedState,
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    primary_id: Option<Uuid>,
    summary_id: Option<Uuid>,
    stt_id: Option<Uuid>,
) -> AppResult<ResolvedOwnerModels> {
    let primary = match primary_id {
        Some(id) => resolve_single_model(st, &mut **tx, owner_id, id, KIND_LLM).await?,
        None => Err(ModelResolveError::NotConfigured),
    };
    let summary_follows_primary = summary_id.is_none();
    let summary = match summary_id {
        None => primary.clone(),
        Some(id) if Some(id) == primary_id => primary.clone(),
        Some(id) => resolve_single_model(st, &mut **tx, owner_id, id, KIND_LLM).await?,
    };
    let stt = match stt_id {
        Some(id) => Some(resolve_single_model(st, &mut **tx, owner_id, id, KIND_STT).await?),
        None => None,
    };
    Ok(ResolvedOwnerModels {
        primary,
        summary,
        summary_follows_primary,
        stt,
    })
}

/// 供服务端或测试按 owner_id 一次性解析当前获准模型配置。
pub async fn resolve_owner_models(
    st: &SharedState,
    owner_id: Uuid,
) -> AppResult<ResolvedOwnerModels> {
    let mut tx = st.pool.begin().await?;
    let row = sqlx::query_as::<_, (Option<Uuid>, Option<Uuid>, Option<Uuid>)>(
        "SELECT primary_model_id, summary_model_id, stt_model_id
           FROM personal_agents
          WHERE owner_id = $1",
    )
    .bind(owner_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::not_found("personal agent not found"))?;
    let resolved =
        resolve_owner_models_in_tx(st, &mut tx, owner_id, row.0, row.1, row.2).await?;
    tx.commit().await?;
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_protocols_urls_and_extra_config() {
        assert!(validate_protocol_and_kind(PROTOCOL_OPENAI_CHAT, PROTOCOL_OPENAI_CHAT, KIND_LLM).is_ok());
        assert!(validate_protocol_and_kind(PROTOCOL_OPENAI_CHAT, PROTOCOL_OPENAI_RESPONSES, KIND_LLM).is_ok());
        assert!(validate_protocol_and_kind(PROTOCOL_OPENAI_CHAT, PROTOCOL_OPENAI_STT, KIND_STT).is_ok());
        assert!(validate_protocol_and_kind(PROTOCOL_OPENAI_STT, PROTOCOL_OPENAI_STT, KIND_LLM).is_err());
        assert!(validate_protocol_and_kind(PROTOCOL_OPENAI_CHAT, PROTOCOL_GEMINI, KIND_LLM).is_err());
        assert!(validate_protocol_and_kind(PROTOCOL_GEMINI, PROTOCOL_GEMINI, KIND_LLM).is_ok());
        assert!(validate_protocol_and_kind(PROTOCOL_GEMINI, PROTOCOL_GEMINI, KIND_STT).is_ok());

        assert_eq!(
            normalize_base_url("https://api.example.com/v1/", false).unwrap(),
            "https://api.example.com/v1"
        );
        assert_eq!(normalize_base_url("  ", false).unwrap(), "");
        assert!(normalize_base_url("ftp://example.com", true).is_err());
        assert!(normalize_base_url("https://user:pass@example.com", true).is_err());
        assert!(normalize_base_url("https://api.example.com/v1?k=1", true).is_err());
        assert!(normalize_base_url("https://api.example.com/v1#frag", true).is_err());
        assert!(normalize_base_url("http://metadata.google.internal/computeMetadata/v1", true).is_err());
        assert!(normalize_base_url("http://metadata.google.internal./computeMetadata/v1", true).is_err());
        assert!(normalize_base_url("http://metadata.goog/v1", true).is_err());
        assert!(normalize_base_url("http://instance-data./v1", true).is_err());
        assert!(normalize_base_url("http://169.254.169.254/latest", true).is_err());
        assert!(normalize_base_url("http://[::ffff:169.254.169.254]/latest", true).is_err());
        assert!(normalize_base_url("http://[::ffff:0.0.0.0]/v1", true).is_err());
        assert!(normalize_base_url("http://0.0.0.0/v1", true).is_err());
        assert!(normalize_base_url("http://[::]/v1", true).is_err());
        assert!(normalize_base_url("http://[fe80::1]/v1", true).is_err());
        assert!(normalize_base_url("http://[fd00:ec2::254]/v1", true).is_err());

        // allow_private toggle: local/RFC1918 allowed when true, blocked when false
        assert_eq!(
            normalize_base_url("http://127.0.0.1:11434/v1/", true).unwrap(),
            "http://127.0.0.1:11434/v1"
        );
        assert!(normalize_base_url("http://127.0.0.1:11434/v1", false).is_err());
        assert!(normalize_base_url("http://[::ffff:127.0.0.1]:11434/v1", false).is_err());
        assert!(normalize_base_url("http://10.0.0.8:8000/v1", false).is_err());
        assert!(normalize_base_url("http://ollama.local/v1", false).is_err());
        assert!(normalize_base_url("http://llm.internal/v1", false).is_err());
        assert!(normalize_base_url("http://localhost:11434/v1", false).is_err());

        assert!(validate_extra_config(json!({
            "thinking_style": "standard",
            "headers": {"X-Custom-Tenant": "t1"}
        }))
        .is_ok());
        assert!(validate_extra_config(json!({"api_key": "sk-leak"})).is_err());
        assert!(validate_extra_config(json!({"headers": {"X-Api-Key": "leak"}})).is_err());
        assert!(validate_extra_config(json!({"headers": {"X-Goog-Api-Key": "leak"}})).is_err());
        assert!(validate_extra_config(json!({"headers": {"X-Agent-Lease-Token": "leak"}})).is_err());
        assert!(validate_extra_config(json!({"headers": {"Proxy-Authorization": "leak"}})).is_err());
        assert!(validate_extra_config(json!({"headers": {"Cookie": "a=b"}})).is_err());
        assert!(validate_extra_config(json!({"nested": {"Authorization": "Bearer x"}})).is_err());
        assert!(validate_extra_config(json!({"arr": [{"token": "x"}]})).is_err());
        assert!(validate_extra_config(json!({"headers": {"X-Bad": "a\r\nb"}})).is_err());
        assert!(validate_extra_config(json!({"headers": {"X-Bad\n": "ok"}})).is_err());
        assert!(validate_extra_config(json!({"headers": {"X-Bad": "a\u{0000}b"}})).is_err());
        assert!(validate_extra_config(json!({"headers": "not-an-object"})).is_err());
        assert!(validate_extra_config(json!(["bad"])).is_err());

        // 16 KiB limit
        assert!(validate_extra_config(json!({"big": "a".repeat(17 * 1024)})).is_err());

        // Depth <= 8 allowed, > 8 rejected
        let depth8 = json!({"1":{"2":{"3":{"4":{"5":{"6":{"7":{"8":"ok"}}}}}}}});
        assert!(validate_extra_config(depth8).is_ok());
        let depth9 = json!({"1":{"2":{"3":{"4":{"5":{"6":{"7":{"8":{"9":"too-deep"}}}}}}}}});
        assert!(validate_extra_config(depth9).is_err());
    }
}
