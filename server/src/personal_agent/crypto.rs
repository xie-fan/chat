//! 个人 Agent 密钥管理（AES-256-GCM AEAD）与内网服务运行配置。
//!
//! 密钥格式：`v1:<12-byte-nonce-hex>:<ciphertext-with-tag-hex>`，
//! AAD 绑定到 `provider_id`，防跨供应商密文替换；随机 nonce 由 OsRng 生成。

use crate::error::{AppError, AppResult};
use axum::http::StatusCode;
use base64::Engine as _;
use rand_core::{OsRng, RngCore};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use ring::hmac;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;
use uuid::Uuid;

pub const DEFAULT_LEASE_TTL_SECS: u64 = 60;
pub const MIN_LEASE_TTL_SECS: u64 = 1;
pub const MAX_LEASE_TTL_SECS: u64 = 600;
pub const MIN_SERVICE_TOKEN_LEN: usize = 32;

#[derive(Clone)]
pub struct MasterKey([u8; 32]);

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MasterKey([REDACTED])")
    }
}

impl MasterKey {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// 解析 32 字节主密钥：支持 64 位十六进制或标准/URL-safe Base64。
    pub fn parse(raw: &str) -> Result<Self, String> {
        let s = raw.trim();
        if s.is_empty() {
            return Err("master key is empty".into());
        }
        if s.len() == 64 {
            if let Ok(bytes) = hex::decode(s) {
                if let Ok(arr) = <[u8; 32]>::try_from(bytes.as_slice()) {
                    return Ok(Self(arr));
                }
            }
        }
        let engines = [
            &base64::engine::general_purpose::STANDARD,
            &base64::engine::general_purpose::STANDARD_NO_PAD,
            &base64::engine::general_purpose::URL_SAFE,
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        ];
        for engine in engines {
            if let Ok(bytes) = engine.decode(s) {
                if let Ok(arr) = <[u8; 32]>::try_from(bytes.as_slice()) {
                    return Ok(Self(arr));
                }
            }
        }
        Err("AGENT_MASTER_KEY must decode to 32 bytes (64 hex chars or base64)".into())
    }

    fn aad(provider_id: Uuid) -> String {
        format!("personal_agent_provider:v1:{provider_id}")
    }

    fn aead_key(&self) -> Result<LessSafeKey, ()> {
        UnboundKey::new(&AES_256_GCM, &self.0)
            .map(LessSafeKey::new)
            .map_err(|_| ())
    }

    pub fn encrypt(&self, provider_id: Uuid, plaintext: &str) -> AppResult<String> {
        let key = self
            .aead_key()
            .map_err(|_| AppError::internal("failed to initialize AEAD key"))?;
        let mut nonce_bytes = [0u8; NONCE_LEN];
        OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let aad_str = Self::aad(provider_id);
        let mut in_out = plaintext.as_bytes().to_vec();
        key.seal_in_place_append_tag(nonce, Aad::from(aad_str.as_bytes()), &mut in_out)
            .map_err(|_| AppError::internal("failed to encrypt provider secret"))?;
        Ok(format!(
            "v1:{}:{}",
            hex::encode(nonce_bytes),
            hex::encode(in_out)
        ))
    }

    pub fn decrypt(&self, provider_id: Uuid, encoded: &str) -> Result<String, DecryptError> {
        let mut parts = encoded.split(':');
        let (Some("v1"), Some(nonce_hex), Some(ct_hex), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(DecryptError::Failed);
        };
        let nonce_vec = hex::decode(nonce_hex).map_err(|_| DecryptError::Failed)?;
        let nonce_arr: [u8; NONCE_LEN] = nonce_vec
            .try_into()
            .map_err(|_| DecryptError::Failed)?;
        let mut in_out = hex::decode(ct_hex).map_err(|_| DecryptError::Failed)?;
        let key = self.aead_key().map_err(|_| DecryptError::Failed)?;
        let aad_str = Self::aad(provider_id);
        let plain = key
            .open_in_place(
                Nonce::assume_unique_for_key(nonce_arr),
                Aad::from(aad_str.as_bytes()),
                &mut in_out,
            )
            .map_err(|_| DecryptError::Failed)?;
        String::from_utf8(plain.to_vec()).map_err(|_| DecryptError::Failed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecryptError {
    KeyUnconfigured,
    KeyInvalid,
    Failed,
}

#[derive(Clone)]
enum MasterKeyState {
    Unconfigured,
    Configured(MasterKey),
    Invalid,
}

/// 挂在 AppState 上的个人 Agent 独立运行配置，不修改 Config 结构体字面量。
pub struct PersonalAgentRuntime {
    master_key: RwLock<MasterKeyState>,
    service_token: RwLock<Option<String>>,
    internal_bind: Option<String>,
    lease_ttl_secs: AtomicU64,
}

impl PersonalAgentRuntime {
    pub fn from_env() -> Self {
        let master_key = match std::env::var("AGENT_MASTER_KEY") {
            Ok(raw) if !raw.trim().is_empty() => match MasterKey::parse(&raw) {
                Ok(key) => MasterKeyState::Configured(key),
                Err(msg) => {
                    tracing::error!(error = %msg, "invalid AGENT_MASTER_KEY; provider secret operations disabled");
                    MasterKeyState::Invalid
                }
            },
            _ => MasterKeyState::Unconfigured,
        };
        let service_token = match std::env::var("AGENT_SERVICE_TOKEN") {
            Ok(raw) => {
                let trimmed = raw.trim().to_string();
                if trimmed.is_empty() {
                    None
                } else if trimmed.len() < MIN_SERVICE_TOKEN_LEN {
                    tracing::warn!(
                        min_len = MIN_SERVICE_TOKEN_LEN,
                        "AGENT_SERVICE_TOKEN is too short; internal agent listener disabled"
                    );
                    None
                } else {
                    Some(trimmed)
                }
            }
            Err(_) => None,
        };
        let internal_bind = std::env::var("AGENT_INTERNAL_BIND")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let lease_ttl_secs = std::env::var("AGENT_LEASE_TTL_SECS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|v| v.clamp(MIN_LEASE_TTL_SECS, MAX_LEASE_TTL_SECS))
            .unwrap_or(DEFAULT_LEASE_TTL_SECS);
        Self {
            master_key: RwLock::new(master_key),
            service_token: RwLock::new(service_token),
            internal_bind,
            lease_ttl_secs: AtomicU64::new(lease_ttl_secs),
        }
    }

    pub fn internal_bind(&self) -> Option<&str> {
        self.internal_bind.as_deref()
    }

    pub fn has_service_token(&self) -> bool {
        self.service_token
            .read()
            .expect("service_token lock poisoned")
            .is_some()
    }

    pub fn lease_ttl_secs(&self) -> u64 {
        self.lease_ttl_secs
            .load(Ordering::Relaxed)
            .clamp(MIN_LEASE_TTL_SECS, MAX_LEASE_TTL_SECS)
    }

    pub fn set_master_key(&self, key: Option<MasterKey>) {
        let mut guard = self.master_key.write().expect("master_key lock poisoned");
        *guard = match key {
            Some(k) => MasterKeyState::Configured(k),
            None => MasterKeyState::Unconfigured,
        };
    }

    pub fn set_service_token(&self, token: Option<String>) {
        let mut guard = self
            .service_token
            .write()
            .expect("service_token lock poisoned");
        *guard = token.filter(|s| s.trim().len() >= MIN_SERVICE_TOKEN_LEN);
    }

    pub fn set_lease_ttl_secs(&self, secs: u64) {
        self.lease_ttl_secs.store(
            secs.clamp(MIN_LEASE_TTL_SECS, MAX_LEASE_TTL_SECS),
            Ordering::Relaxed,
        );
    }

    pub fn encrypt_provider_key(&self, provider_id: Uuid, plaintext: &str) -> AppResult<String> {
        let guard = self.master_key.read().expect("master_key lock poisoned");
        match &*guard {
            MasterKeyState::Configured(key) => key.encrypt(provider_id, plaintext),
            MasterKeyState::Unconfigured => Err(AppError::coded(
                StatusCode::SERVICE_UNAVAILABLE,
                "master_key_unconfigured",
                "AGENT_MASTER_KEY is not configured",
            )),
            MasterKeyState::Invalid => Err(AppError::coded(
                StatusCode::SERVICE_UNAVAILABLE,
                "master_key_invalid",
                "AGENT_MASTER_KEY is invalid",
            )),
        }
    }

    pub fn decrypt_provider_key(
        &self,
        provider_id: Uuid,
        encoded: &str,
    ) -> Result<String, DecryptError> {
        let guard = self.master_key.read().expect("master_key lock poisoned");
        match &*guard {
            MasterKeyState::Configured(key) => key.decrypt(provider_id, encoded),
            MasterKeyState::Unconfigured => Err(DecryptError::KeyUnconfigured),
            MasterKeyState::Invalid => Err(DecryptError::KeyInvalid),
        }
    }

    pub fn verify_service_token(&self, candidate: &str) -> AppResult<()> {
        let guard = self
            .service_token
            .read()
            .expect("service_token lock poisoned");
        let Some(expected) = guard.as_deref() else {
            return Err(AppError::coded(
                StatusCode::SERVICE_UNAVAILABLE,
                "service_token_unconfigured",
                "AGENT_SERVICE_TOKEN is not configured",
            ));
        };
        let key = hmac::Key::new(hmac::HMAC_SHA256, b"personal-agent-service-token-v1");
        let expected_tag = hmac::sign(&key, expected.as_bytes());
        if hmac::verify(&key, candidate.as_bytes(), expected_tag.as_ref()).is_ok() {
            Ok(())
        } else {
            Err(AppError::unauthorized("invalid service token"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_key_parses_hex_and_base64_and_redacts_debug() {
        let raw = [0x5Au8; 32];
        let hex_key = hex::encode(raw);
        let b64_key = base64::engine::general_purpose::STANDARD.encode(raw);
        let k1 = MasterKey::parse(&hex_key).unwrap();
        let k2 = MasterKey::parse(&b64_key).unwrap();
        assert_eq!(format!("{k1:?}"), "MasterKey([REDACTED])");

        let pid = Uuid::new_v4();
        let ct = k1.encrypt(pid, "sk-live-secret").unwrap();
        assert!(!ct.contains("sk-live-secret"));
        assert_eq!(k2.decrypt(pid, &ct).unwrap(), "sk-live-secret");

        assert!(MasterKey::parse("").is_err());
        assert!(MasterKey::parse("too-short").is_err());
    }

    #[test]
    fn aead_uses_random_nonce_and_binds_provider_aad() {
        let key = MasterKey::from_bytes([0x11u8; 32]);
        let p1 = Uuid::new_v4();
        let p2 = Uuid::new_v4();

        let ct1 = key.encrypt(p1, "sk-same").unwrap();
        let ct2 = key.encrypt(p1, "sk-same").unwrap();
        assert_ne!(ct1, ct2, "each encryption must use a fresh random nonce");
        assert_eq!(key.decrypt(p1, &ct1).unwrap(), "sk-same");
        assert_eq!(key.decrypt(p1, &ct2).unwrap(), "sk-same");

        // Swapping ciphertext to another provider_id must fail AAD check.
        assert_eq!(key.decrypt(p2, &ct1), Err(DecryptError::Failed));

        // Tampering ciphertext fails authentication tag check.
        let mut tampered = ct1.clone();
        let replacement = if tampered.ends_with('0') { '1' } else { '0' };
        tampered.pop();
        tampered.push(replacement);
        assert_eq!(key.decrypt(p1, &tampered), Err(DecryptError::Failed));
    }

    #[test]
    fn unconfigured_runtime_rejects_secret_ops_and_verifies_service_token() {
        let rt = PersonalAgentRuntime {
            master_key: RwLock::new(MasterKeyState::Unconfigured),
            service_token: RwLock::new(None),
            internal_bind: None,
            lease_ttl_secs: AtomicU64::new(DEFAULT_LEASE_TTL_SECS),
        };
        let pid = Uuid::new_v4();
        assert!(rt.encrypt_provider_key(pid, "sk-test").is_err());
        assert_eq!(
            rt.decrypt_provider_key(pid, "v1:00:00"),
            Err(DecryptError::KeyUnconfigured)
        );
        assert!(rt.verify_service_token("any").is_err());

        let tok = "s".repeat(40);
        rt.set_service_token(Some(tok.clone()));
        assert!(rt.verify_service_token(&tok).is_ok());
        assert!(rt.verify_service_token(&"x".repeat(40)).is_err());
    }
}
