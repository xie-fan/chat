//! Controlled Antigravity Desktop Sidecar adapter:
//! - Managed installation under `~/.gemini/config/sidecars/chat-personal-agent/` (never touches `config.json`)
//! - Strict loopback-only HTTP IPC bridge with independent per-runtime Bearer authentication
//! - One-to-one operation/root-session dispatch and idempotency guarantees

pub mod bridge;
pub mod install;

use serde::{Deserialize, Serialize};

pub const SIDECAR_ID: &str = "chat-personal-agent";
pub const SIDECAR_DISPLAY_NAME: &str = "Chat Personal Agent";
pub const SIDECAR_SCRIPT_NAME: &str = "chat-sidecar.mjs";
pub const SIDECAR_BRIDGE_FILE: &str = "antigravity-sidecar-bridge.json";
pub const SIDECAR_BRIDGE_PROTOCOL: &str = "chat_ag_sidecar_v1";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SidecarRuntimeSnapshot {
    pub bridge_running: bool,
    pub connected: bool,
    pub last_seen_at: Option<String>,
    pub sidecar_version: Option<String>,
    pub agentapi_available: bool,
    pub agentapi_mode: Option<String>,
    pub agentapi_error: Option<String>,
    pub supports_continue: bool,
    pub supports_create_in_existing_project: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AntigravitySidecarStatus {
    pub sidecar_id: String,
    pub display_name: String,
    pub detected: bool,
    pub install_status: String, // not_installed | installed | outdated | error
    pub sidecar_dir: String,
    pub config_path: String,
    pub script_path: String,
    pub harness_enabled: Option<bool>,
    pub bridge_running: bool,
    pub connected: bool,
    pub last_seen_at: Option<String>,
    pub sidecar_version: Option<String>,
    pub agentapi_available: bool,
    pub agentapi_mode: Option<String>,
    pub agentapi_error: Option<String>,
    pub supports_continue: bool,
    pub supports_create_in_existing_project: bool,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SidecarAttachmentSpec {
    pub attachment_id: String,
    pub file_name: String,
    pub mime: String,
    pub size: u64,
    pub local_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SidecarJob {
    pub job_id: String,
    pub task_id: String,
    pub operation_id: String,
    pub kind: String,
    pub native_session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_native_project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_work_dir: Option<String>,
    #[serde(default)]
    pub ambiguous_work_dir: bool,
    #[serde(default)]
    pub authorized_project_ids: Vec<String>,
    pub instruction: String,
    #[serde(default)]
    pub attachments: Vec<SidecarAttachmentSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SidecarJobResult {
    pub job_id: String,
    pub task_id: String,
    pub operation_id: String,
    pub native_session_id: String,
    pub status: String, // dispatched | not_started | failed
    #[serde(default)]
    pub reason_code: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub verified_project_id: Option<String>,
    #[serde(default)]
    pub verified_workspace_paths: Vec<String>,
    #[serde(default)]
    pub delivered_instruction: Option<String>,
    #[serde(default)]
    pub attachment_paths: Vec<String>,
}
