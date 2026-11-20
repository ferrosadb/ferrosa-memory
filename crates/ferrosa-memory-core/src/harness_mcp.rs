//! Signed, target-bound request proofs for MCP calls carried over a remote
//! harness session. This proves possession of a harness key; the target must
//! still check that key's local operation grants before dispatching the request.

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;
use thiserror::Error;
use uuid::Uuid;

/// Keep the complete signed request below the existing WebRTC control frame
/// limit, leaving room for its envelope and response metadata.
pub const MAX_HARNESS_MCP_REQUEST_BYTES: usize = 48 * 1024;
const MAX_HARNESS_ID_BYTES: usize = 64;
const MAX_MCP_METHOD_BYTES: usize = 64;
const MAX_REQUEST_AGE_MS: u64 = 60_000;
const MAX_FUTURE_SKEW_MS: u64 = 5_000;
const MAX_REPLAY_ENTRIES: usize = 16_384;
const REQUEST_VERSION: u8 = 1;

/// A request signed by one harness key and bound to one target memory device.
///
/// `harness_id` is a display/profile name, not the authority. The signing key
/// fingerprint is the stable principal used by the target's grant check.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HarnessMcpRequest {
    version: u8,
    pub request_id: Uuid,
    pub target_device_id: Uuid,
    pub harness_id: String,
    public_key_hex: String,
    pub nonce: Uuid,
    pub issued_at_ms: u64,
    pub method: String,
    pub params: Value,
    signature_hex: String,
}

/// Authenticated identity and request fields returned after signature checks.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedHarnessMcpRequest {
    pub request_id: Uuid,
    pub target_device_id: Uuid,
    pub harness_id: String,
    pub key_fingerprint: String,
    pub nonce: Uuid,
    pub issued_at_ms: u64,
    pub method: String,
    pub params: Value,
}

/// Process-local replay protection for verified requests.
///
/// Call after signature, target, freshness, and grant checks. This guard does
/// not survive a restart; transports should also bind requests to the
/// authenticated session and use a persistent grant/revocation source.
#[derive(Debug, Default)]
pub struct HarnessMcpReplayGuard {
    seen: Mutex<HashMap<(String, Uuid), u64>>,
}

impl HarnessMcpReplayGuard {
    pub fn claim(
        &self,
        request: &VerifiedHarnessMcpRequest,
        now_ms: u64,
    ) -> Result<(), HarnessMcpAuthError> {
        let mut seen = self
            .seen
            .lock()
            .map_err(|_| HarnessMcpAuthError::ReplayGuard)?;
        let oldest = now_ms.saturating_sub(MAX_REQUEST_AGE_MS);
        seen.retain(|_, issued_at_ms| *issued_at_ms >= oldest);

        let nonce_key = (request.key_fingerprint.clone(), request.nonce);
        if seen.contains_key(&nonce_key) {
            return Err(HarnessMcpAuthError::Replay);
        }
        if seen.len() >= MAX_REPLAY_ENTRIES {
            return Err(HarnessMcpAuthError::ReplayGuardCapacity);
        }
        seen.insert(nonce_key, request.issued_at_ms);
        Ok(())
    }
}

/// Fields that a client signs for one target MCP call.
#[derive(Debug, Clone, PartialEq)]
pub struct HarnessMcpRequestDraft {
    pub request_id: Uuid,
    pub target_device_id: Uuid,
    pub harness_id: String,
    pub nonce: Uuid,
    pub issued_at_ms: u64,
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Error)]
pub enum HarnessMcpAuthError {
    #[error("unsupported harness MCP request version")]
    UnsupportedVersion,
    #[error("invalid harness MCP request identifier")]
    InvalidIdentifier,
    #[error("invalid harness identity")]
    InvalidHarnessId,
    #[error("unsupported MCP method")]
    UnsupportedMethod,
    #[error("request is outside the accepted time window")]
    Expired,
    #[error("request names a different target device")]
    WrongTarget,
    #[error("invalid harness public key")]
    InvalidPublicKey,
    #[error("invalid harness signature")]
    InvalidSignature,
    #[error("harness MCP request nonce was already used")]
    Replay,
    #[error("harness MCP replay guard is unavailable")]
    ReplayGuard,
    #[error("harness MCP replay guard is full")]
    ReplayGuardCapacity,
    #[error("signed request exceeds the frame limit")]
    TooLarge,
    #[error("request serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
}

#[derive(Serialize)]
struct UnsignedHarnessMcpRequest<'a> {
    version: u8,
    request_id: Uuid,
    target_device_id: Uuid,
    harness_id: &'a str,
    public_key_hex: &'a str,
    nonce: Uuid,
    issued_at_ms: u64,
    method: &'a str,
    params: &'a Value,
}

impl HarnessMcpRequest {
    /// Create a signed request. The signature covers target, method, params,
    /// request id, nonce, and issue time, so the proof cannot be moved to a
    /// different server or operation.
    pub fn sign(
        draft: HarnessMcpRequestDraft,
        key: &SigningKey,
    ) -> Result<Self, HarnessMcpAuthError> {
        validate_request_fields(
            &draft.harness_id,
            draft.request_id,
            draft.target_device_id,
            draft.nonce,
            &draft.method,
        )?;
        let public_key_hex = hex_encode(&key.verifying_key().to_bytes());
        let unsigned = UnsignedHarnessMcpRequest {
            version: REQUEST_VERSION,
            request_id: draft.request_id,
            target_device_id: draft.target_device_id,
            harness_id: &draft.harness_id,
            public_key_hex: &public_key_hex,
            nonce: draft.nonce,
            issued_at_ms: draft.issued_at_ms,
            method: &draft.method,
            params: &draft.params,
        };
        let bytes = serde_json::to_vec(&unsigned)?;
        let signature_hex = hex_encode(&key.sign(&bytes).to_bytes());
        let request = Self {
            version: REQUEST_VERSION,
            request_id: draft.request_id,
            target_device_id: draft.target_device_id,
            harness_id: draft.harness_id,
            public_key_hex,
            nonce: draft.nonce,
            issued_at_ms: draft.issued_at_ms,
            method: draft.method,
            params: draft.params,
            signature_hex,
        };
        if serde_json::to_vec(&request)?.len() > MAX_HARNESS_MCP_REQUEST_BYTES {
            return Err(HarnessMcpAuthError::TooLarge);
        }
        Ok(request)
    }

    /// Verify target binding, freshness, supported MCP method, frame size and
    /// signature. The caller must also enforce replay protection for `nonce`
    /// and authorize `key_fingerprint` for the requested operation.
    pub fn verify(
        &self,
        expected_target_device_id: Uuid,
        now_ms: u64,
    ) -> Result<VerifiedHarnessMcpRequest, HarnessMcpAuthError> {
        if self.version != REQUEST_VERSION {
            return Err(HarnessMcpAuthError::UnsupportedVersion);
        }
        validate_request_fields(
            &self.harness_id,
            self.request_id,
            self.target_device_id,
            self.nonce,
            &self.method,
        )?;
        if self.target_device_id != expected_target_device_id {
            return Err(HarnessMcpAuthError::WrongTarget);
        }
        if self.issued_at_ms > now_ms.saturating_add(MAX_FUTURE_SKEW_MS)
            || now_ms.saturating_sub(self.issued_at_ms) > MAX_REQUEST_AGE_MS
        {
            return Err(HarnessMcpAuthError::Expired);
        }
        if serde_json::to_vec(self)?.len() > MAX_HARNESS_MCP_REQUEST_BYTES {
            return Err(HarnessMcpAuthError::TooLarge);
        }
        let public_key =
            hex_decode::<32>(&self.public_key_hex).ok_or(HarnessMcpAuthError::InvalidPublicKey)?;
        let verifying_key = VerifyingKey::from_bytes(&public_key)
            .map_err(|_| HarnessMcpAuthError::InvalidPublicKey)?;
        let signature = hex_decode::<64>(&self.signature_hex)
            .map(|bytes| Signature::from_bytes(&bytes))
            .ok_or(HarnessMcpAuthError::InvalidSignature)?;
        let unsigned = UnsignedHarnessMcpRequest {
            version: self.version,
            request_id: self.request_id,
            target_device_id: self.target_device_id,
            harness_id: &self.harness_id,
            public_key_hex: &self.public_key_hex,
            nonce: self.nonce,
            issued_at_ms: self.issued_at_ms,
            method: &self.method,
            params: &self.params,
        };
        let bytes = serde_json::to_vec(&unsigned)?;
        verifying_key
            .verify(&bytes, &signature)
            .map_err(|_| HarnessMcpAuthError::InvalidSignature)?;
        let fingerprint = Sha256::digest(public_key);
        Ok(VerifiedHarnessMcpRequest {
            request_id: self.request_id,
            target_device_id: self.target_device_id,
            harness_id: self.harness_id.clone(),
            key_fingerprint: hex_encode(&fingerprint),
            nonce: self.nonce,
            issued_at_ms: self.issued_at_ms,
            method: self.method.clone(),
            params: self.params.clone(),
        })
    }
}

fn validate_request_fields(
    harness_id: &str,
    request_id: Uuid,
    target_device_id: Uuid,
    nonce: Uuid,
    method: &str,
) -> Result<(), HarnessMcpAuthError> {
    if request_id.is_nil() || target_device_id.is_nil() || nonce.is_nil() {
        return Err(HarnessMcpAuthError::InvalidIdentifier);
    }
    if harness_id.is_empty()
        || harness_id.len() > MAX_HARNESS_ID_BYTES
        || !harness_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return Err(HarnessMcpAuthError::InvalidHarnessId);
    }
    if method.is_empty()
        || method.len() > MAX_MCP_METHOD_BYTES
        || !matches!(
            method,
            "server/discover"
                | "prompts/list"
                | "prompts/get"
                | "resources/list"
                | "resources/read"
                | "tools/list"
                | "tools/call"
        )
    {
        return Err(HarnessMcpAuthError::UnsupportedMethod);
    }
    Ok(())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        result.push(char::from(HEX[usize::from(byte >> 4)]));
        result.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    result
}

fn hex_decode<const N: usize>(hex: &str) -> Option<[u8; N]> {
    if hex.len() != N * 2 {
        return None;
    }
    let mut bytes = [0_u8; N];
    for (index, pair) in hex.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let high = hex_value(pair[0])?;
        let low = hex_value(pair[1])?;
        bytes[index] = (high << 4) | low;
    }
    Some(bytes)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use serde_json::json;
    use uuid::Uuid;

    fn signed_request(target: Uuid, issued_at_ms: u64) -> HarnessMcpRequest {
        let key = SigningKey::from_bytes(&[7; 32]);
        HarnessMcpRequest::sign(
            HarnessMcpRequestDraft {
                harness_id: "codex".to_owned(),
                target_device_id: target,
                request_id: Uuid::from_u128(1),
                nonce: Uuid::from_u128(2),
                method: "tools/call".to_owned(),
                params: json!({"name":"memory_search","arguments":{"query":"remember this"}}),
                issued_at_ms,
            },
            &key,
        )
        .unwrap()
    }

    #[test]
    fn signed_request_binds_harness_target_and_method() {
        let target = Uuid::from_u128(3);
        let request = signed_request(target, 10_000);

        let verified = request.verify(target, 10_100).unwrap();

        assert_eq!(verified.harness_id, "codex");
        assert_eq!(verified.method, "tools/call");
        assert_eq!(verified.target_device_id, target);
        assert!(!verified.key_fingerprint.is_empty());
    }

    #[test]
    fn signed_request_rejects_tampering_wrong_target_and_expiry() {
        let target = Uuid::from_u128(3);
        let mut tampered = signed_request(target, 10_000);
        tampered.params = json!({"name":"memory_delete","arguments":{"id":"x"}});
        assert!(tampered.verify(target, 10_100).is_err());

        let request = signed_request(target, 10_000);
        assert!(request.verify(Uuid::from_u128(4), 10_100).is_err());
        assert!(request.verify(target, 70_001).is_err());
    }

    #[test]
    fn signed_request_rejects_unbounded_or_unrecognized_mcp_input() {
        let target = Uuid::from_u128(3);
        let key = SigningKey::from_bytes(&[7; 32]);
        let unknown = HarnessMcpRequest::sign(
            HarnessMcpRequestDraft {
                harness_id: "codex".to_owned(),
                target_device_id: target,
                request_id: Uuid::from_u128(1),
                nonce: Uuid::from_u128(2),
                method: "admin/exec".to_owned(),
                params: json!({}),
                issued_at_ms: 10_000,
            },
            &key,
        );
        assert!(matches!(
            unknown,
            Err(HarnessMcpAuthError::UnsupportedMethod)
        ));

        let oversized = HarnessMcpRequest::sign(
            HarnessMcpRequestDraft {
                harness_id: "codex".to_owned(),
                target_device_id: target,
                request_id: Uuid::from_u128(5),
                nonce: Uuid::from_u128(6),
                method: "tools/call".to_owned(),
                params: json!({"blob":"x".repeat(MAX_HARNESS_MCP_REQUEST_BYTES)}),
                issued_at_ms: 10_000,
            },
            &key,
        );
        assert!(matches!(oversized, Err(HarnessMcpAuthError::TooLarge)));
    }

    #[test]
    fn replay_guard_claims_each_key_nonce_once() {
        let target = Uuid::from_u128(3);
        let request = signed_request(target, 10_000);
        let verified = request.verify(target, 10_100).unwrap();
        let guard = HarnessMcpReplayGuard::default();

        assert!(guard.claim(&verified, 10_100).is_ok());
        assert!(matches!(
            guard.claim(&verified, 10_101),
            Err(HarnessMcpAuthError::Replay)
        ));
    }
}
