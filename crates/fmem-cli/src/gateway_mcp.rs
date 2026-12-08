//! An enrolled console's memory gateway, used as an MCP endpoint.
//!
//! A memory system enrolled with a console (`console.ent.ferrosa.ai@43971`)
//! has a recorded memory gateway, and the gateway serves MCP at `/mcp` to a
//! device-signed caller. This module is the ONE way fmem and the local memory
//! server's fan-out mux reach it:
//!
//! - [`resolve`] turns an enrollment id into the gateway's `/mcp` URL and the
//!   system's device key. Only an enrollment recorded on this host resolves, so
//!   nothing can point the signer at an arbitrary URL.
//! - [`EnrolledGateway::request`] signs one POST exactly as the gateway's
//!   device verifier checks it: `maas-device-request:v1` over method, the PATH
//!   actually sent (a gateway mounted under a prefix is signed over the prefix),
//!   the SHA-256 of the exact body bytes, a timestamp and a fresh nonce. `/mcp`
//!   is not on the gateway's v2-only memory plane, so v1 is what it verifies.
//! - The tenant travels as `Fmem-Tenant: <full tenant UUID>`, never as a name
//!   or a short id, because the gateway cannot resolve those.
//! - [`refusal`] turns each refusal the gateway gives into what it means and
//!   who can fix it. `503 engine_principal_unresolved` in particular is the
//!   gateway saying the device authenticated but its tenant has no engine
//!   principal yet: a gateway-side gap, said so, rather than a vague 503.
//!
//! Correctness: Correct when only recorded gateways are reachable, every
//! request verifies at the gateway, and every refusal is reported as itself.
//! Last revised: 2026-10-16
//! Last changed: Created (t_628ba07f, t_d8fc7421).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ferrosa_memory_core::remote_identity::InstanceSigningIdentity;

use crate::{enrollment, servers};

/// The header the default tenant travels in. Its value is a full tenant UUID.
pub const TENANT_HEADER: &str = "Fmem-Tenant";

/// How long one gateway call may take before it is reported as timed out.
pub const REQUEST_TIMEOUT: jiff::SignedDuration = Duration::from_secs(30);

/// Largest gateway response read into memory.
pub const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Longest slice of a refusal body kept for a message.
const MAX_BODY_IN_ERROR: usize = 200;

/// Why an enrolled gateway could not be reached, or what it refused.
#[derive(Debug, thiserror::Error)]
pub enum GatewayMcpError {
    /// The id is not an enrollment recorded on this host.
    #[error(
        "{id} is not an enrollment on this host, so it has no gateway to call. Enrollments: {}. \
         See `fmem list`.",
        known_list(.known)
    )]
    NotEnrolled { id: String, known: Vec<String> },
    /// The enrollment exists but cannot sign (no key, a diverged key, a bad record).
    #[error("{id} cannot sign requests: {reason}")]
    Unusable { id: String, reason: String },
    /// The enrollment has no recorded gateway URL.
    #[error(
        "{id} has no recorded memory gateway URL. Set it with `fmem set gateway {id} <url>`, \
         or run `fmem list` to ask its console."
    )]
    NoGateway { id: String },
    /// The configured tenant is not a full UUID.
    #[error(
        "tenant {value:?} is not a full tenant UUID; the {TENANT_HEADER} header takes one. \
         Set it with `fmem set default <server> --tenant <uuid>`."
    )]
    Tenant { value: String },
    /// The enrollment records under the Ferrosa root could not be read.
    #[error("reading the enrollments under {root}: {reason}")]
    Inventory { root: String, reason: String },
    /// The gateway did not answer in time.
    #[error("{id}: the memory gateway {url} did not answer within {secs}s")]
    TimedOut { id: String, url: String, secs: u64 },
    /// The gateway could not be connected to.
    #[error("{id}: cannot reach the memory gateway {url}: {detail}")]
    Unreachable {
        id: String,
        url: String,
        detail: String,
    },
    /// The gateway answered with a refusal.
    #[error(
        "{id}: the memory gateway {url} refused the request (HTTP {status} {code}): {explanation}"
    )]
    Refused {
        id: String,
        url: String,
        status: u16,
        code: String,
        explanation: String,
    },
    /// Anything else on the way: a clock before 1970, a broken body stream,
    /// an oversized answer.
    #[error("{id}: {detail}")]
    Transport { id: String, detail: String },
}

fn known_list(known: &[String]) -> String {
    if known.is_empty() {
        "none".to_string()
    } else {
        known.join(", ")
    }
}

/// An enrollment's gateway `/mcp`, with the key that signs for it.
#[derive(Clone)]
pub struct EnrolledGateway {
    server_id: String,
    mcp_url: String,
    mcp_path: String,
    identity: Arc<InstanceSigningIdentity>,
}

impl std::fmt::Debug for EnrolledGateway {
    // The identity holds a secret key; it is never formatted.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnrolledGateway")
            .field("server_id", &self.server_id)
            .field("mcp_url", &self.mcp_url)
            .finish_non_exhaustive()
    }
}

impl EnrolledGateway {
    /// The enrollment id, e.g. `console.ent.ferrosa.ai@43971`.
    #[must_use]
    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    /// The gateway's MCP endpoint: the recorded gateway URL plus `/mcp`.
    #[must_use]
    pub fn mcp_url(&self) -> &str {
        &self.mcp_url
    }

    /// One device-signed POST of `body` to the gateway's `/mcp`.
    ///
    /// `body` is the exact bytes sent: they are hashed into the signature
    /// here and handed to the request unchanged, so the two cannot differ.
    ///
    /// # Errors
    ///
    /// [`GatewayMcpError::Transport`] when the clock is before 1970 or out of
    /// range, since a signature with that timestamp would be refused anyway.
    pub fn request(
        &self,
        client: &reqwest::Client,
        body: Vec<u8>,
        tenant: Option<uuid::Uuid>,
    ) -> Result<reqwest::RequestBuilder, GatewayMcpError> {
        let transport = |detail: String| GatewayMcpError::Transport {
            id: self.server_id.clone(),
            detail,
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| transport("the system clock is before 1970".to_string()))?
            .as_secs();
        let timestamp = i64::try_from(now)
            .map_err(|_| transport("the system clock is out of range".to_string()))?;
        let nonce = uuid::Uuid::new_v4().to_string();
        let signed = ferrosa_memory_core::device_request::sign_request(
            &self.identity,
            "POST",
            &self.mcp_path,
            &body,
            timestamp,
            &nonce,
        );
        let mut request = client
            .post(&self.mcp_url)
            .timeout(REQUEST_TIMEOUT)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            );
        for (name, value) in signed.pairs() {
            request = request.header(name, value);
        }
        if let Some(tenant) = tenant {
            request = request.header(TENANT_HEADER, tenant.to_string());
        }
        Ok(request.body(body))
    }

    /// Classify a failed send: timed out, unreachable, or anything else.
    #[must_use]
    pub fn send_error(&self, error: &reqwest::Error) -> GatewayMcpError {
        if error.is_timeout() {
            return GatewayMcpError::TimedOut {
                id: self.server_id.clone(),
                url: self.mcp_url.clone(),
                secs: REQUEST_TIMEOUT.as_secs(),
            };
        }
        if error.is_connect() {
            return GatewayMcpError::Unreachable {
                id: self.server_id.clone(),
                url: self.mcp_url.clone(),
                detail: error.to_string(),
            };
        }
        GatewayMcpError::Transport {
            id: self.server_id.clone(),
            detail: format!("POST {}: {error}", self.mcp_url),
        }
    }

    /// The error for a non-success answer; see [`refusal`].
    #[must_use]
    pub fn refusal(&self, status: u16, body: &[u8]) -> GatewayMcpError {
        refusal(&self.server_id, &self.mcp_url, status, body)
    }
}

/// Build the error for a gateway's non-success answer, naming what it means.
///
/// The gateway answers each refusal with `{"error": "<code>"}`; the code is
/// kept verbatim and explained, because the explanation says WHO can fix it —
/// this machine, the console, or the gateway's operators.
#[must_use]
pub fn refusal(id: &str, url: &str, status: u16, body: &[u8]) -> GatewayMcpError {
    let text = String::from_utf8_lossy(body);
    let code = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
        .unwrap_or_else(|| "-".to_string());
    let explanation = match code.as_str() {
        "engine_principal_unresolved" => {
            "the gateway authenticated this device, but no engine principal is bound for its \
             tenant. This is gateway-side: the gateway cannot serve this tenant over /mcp until \
             its per-user tenants are provisioned there (dbaas D2). Nothing on this machine \
             fixes it."
                .to_string()
        }
        "device_authentication_failed" => {
            "the gateway did not accept this device signature: the device is unknown or revoked \
             there, its key changed since enrollment, or this clock is more than 120s off. \
             Check `fmem devices`."
                .to_string()
        }
        "device_not_approved" => {
            "the device signature verified, but the device is still pending approval in the \
             console."
                .to_string()
        }
        "device_signature_v2_required" => {
            "the gateway requires v2 device signatures on this route and this fmem signs v1; \
             upgrade fmem."
                .to_string()
        }
        "device_audience_unconfigured" => {
            "the gateway has no engine audience configured to verify signatures against. This \
             is gateway-side."
                .to_string()
        }
        _ => truncate(text.trim()),
    };
    GatewayMcpError::Refused {
        id: id.to_string(),
        url: url.to_string(),
        status,
        code,
        explanation,
    }
}

fn truncate(body: &str) -> String {
    if body.chars().count() <= MAX_BODY_IN_ERROR {
        return body.to_string();
    }
    let mut capped: String = body.chars().take(MAX_BODY_IN_ERROR).collect();
    capped.push('…');
    capped
}

/// The tenant as the header takes it: `None` stays `None`, anything else must
/// be a full UUID.
///
/// # Errors
///
/// [`GatewayMcpError::Tenant`] for a name, a short id, or an empty value.
/// Sending one would be refused or, worse, ignored by the gateway.
pub fn tenant_uuid(raw: Option<&str>) -> Result<Option<uuid::Uuid>, GatewayMcpError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    uuid::Uuid::parse_str(raw.trim())
        .map(Some)
        .map_err(|_| GatewayMcpError::Tenant {
            value: raw.to_string(),
        })
}

/// Resolve enrollment `id` to its gateway `/mcp` and the key that signs for it.
///
/// # Errors
///
/// [`GatewayMcpError::NotEnrolled`] when no record on this host has that id;
/// [`GatewayMcpError::Unusable`] when it has no key, a diverged key, or a
/// gateway URL that does not parse; [`GatewayMcpError::NoGateway`] when it has
/// no gateway recorded. None of these falls back to another host.
pub fn resolve(root: &Path, id: &str) -> Result<EnrolledGateway, GatewayMcpError> {
    let inventory = |reason: String| GatewayMcpError::Inventory {
        root: root.display().to_string(),
        reason,
    };
    let mut known = Vec::new();
    for system in servers::known_systems(root).map_err(|e| inventory(format!("{e:#}")))? {
        let located =
            enrollment::load_all(root, &system, None).map_err(|e| inventory(e.to_string()))?;
        for found in located {
            let Some(record) = found.record else { continue };
            let server_id = record.server_id();
            if !server_id.eq_ignore_ascii_case(id.trim()) {
                known.push(server_id);
                continue;
            }
            return gateway_for(root, &system, &found.path, record);
        }
    }
    Err(GatewayMcpError::NotEnrolled {
        id: id.trim().to_string(),
        known,
    })
}

fn gateway_for(
    root: &Path,
    system: &crate::system::MemorySystem,
    path: &Path,
    record: enrollment::EnrollmentRecord,
) -> Result<EnrolledGateway, GatewayMcpError> {
    let server_id = record.server_id();
    let unusable = |reason: String| GatewayMcpError::Unusable {
        id: server_id.clone(),
        reason,
    };
    let key_path = system.key_path(root);
    if !key_path.exists() {
        return Err(unusable(format!(
            "there is no device key at {}",
            key_path.display()
        )));
    }
    let identity = ferrosa_memory_core::device_key::load_identity(&key_path)
        .map_err(|e| unusable(format!("reading {}: {e}", key_path.display())))?;
    let fingerprint = identity.public_identity().public_key_fingerprint.0;
    enrollment::verify(path, &record.enrollment, &fingerprint)
        .map_err(|e| unusable(e.to_string()))?;
    let Some(gateway) = record.gateway_url.as_deref() else {
        return Err(GatewayMcpError::NoGateway { id: server_id });
    };
    let mcp_url = format!("{}/mcp", gateway.trim_end_matches('/'));
    let mcp_path = reqwest::Url::parse(&mcp_url)
        .map_err(|e| unusable(format!("its gateway URL {gateway:?} does not parse: {e}")))?
        .path()
        .to_string();
    Ok(EnrolledGateway {
        server_id,
        mcp_url,
        mcp_path,
        identity: Arc::new(identity),
    })
}

/// POST `body` to the gateway's `/mcp`, device-signed, returning the raw
/// answer body when the gateway accepted the request.
///
/// # Errors
///
/// Timed out, unreachable, refused (each refusal explained; see [`refusal`]),
/// or an answer larger than [`MAX_RESPONSE_BYTES`]. A refusal is never an
/// empty answer.
pub async fn post(
    client: &reqwest::Client,
    gateway: &EnrolledGateway,
    body: Vec<u8>,
    tenant: Option<uuid::Uuid>,
) -> Result<Vec<u8>, GatewayMcpError> {
    let mut response = gateway
        .request(client, body, tenant)?
        .send()
        .await
        .map_err(|e| gateway.send_error(&e))?;
    let status = response.status();
    let mut answer = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| gateway.send_error(&e))? {
        if answer.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(GatewayMcpError::Transport {
                id: gateway.server_id.clone(),
                detail: format!("the answer exceeded {MAX_RESPONSE_BYTES} bytes"),
            });
        }
        answer.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        return Err(gateway.refusal(status.as_u16(), &answer));
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_refusals_keep_the_body_trimmed_and_capped() {
        let long = "x".repeat(500);
        let GatewayMcpError::Refused {
            code, explanation, ..
        } = refusal("a@1", "https://g/mcp", 502, long.as_bytes())
        else {
            panic!("not a refusal");
        };
        assert_eq!(code, "-");
        assert_eq!(explanation.chars().count(), MAX_BODY_IN_ERROR + 1);
    }
}
