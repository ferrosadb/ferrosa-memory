//! Credentialed discovery of memory servers on a platform gateway.
//!
//! `fmem remote add <host>` asks the gateway `GET /v1/memory-servers` with the
//! credential `fmem auth login` stored, and prints the servers this account can
//! reach. The same endpoint also accepts a device signature; this is the
//! bearer-token path an account credential uses.
//!
//! # A refusal is a refusal
//!
//! The failure this module exists to prevent is a 401 — or a body that is not
//! JSON at all — being rendered as an empty server list. That reads as "you have
//! no servers" rather than "you are not authenticated", and it sends the
//! operator looking at the wrong thing. So each status maps to its own error and
//! an unparseable body is an error, never `[]`.
//!
//! # The credential stays in one header
//!
//! The token travels in `Authorization: Bearer …` and nowhere else: not in the
//! URL, not in a query string, not in any error this module builds. The gateway
//! rejects anything that is not a device with 403, so a URL that leaked the
//! token would be a leak with no compensating benefit.
//!
//! Correctness: Correct when a refusal is reported as a refusal, an unparseable
//! body is an error rather than an empty list, and the credential never leaves
//! the Authorization header.
//! Last revised: 2026-10-14
//! Last changed: Added bearer-token memory-server discovery.

use std::time::Duration;

use serde::Deserialize;

/// The gateway's `MemoryServerView`, field for field.
///
/// The names are the wire names, not a renaming: the gateway serializes this
/// struct with `serde`'s defaults, so the JSON keys are exactly these. A rename
/// here would silently deserialize to nothing and read as an empty account.
#[derive(Debug, Clone, Deserialize)]
pub struct MemoryServer {
    pub account_id: uuid::Uuid,
    pub device_id: uuid::Uuid,
    pub fingerprint: String,
    pub label: String,
    pub last_seen_at: Option<String>,
    /// Discovery only: being listed does not authorize a control session. The
    /// broker remains the authority for sessions.
    pub control_authorization: String,
}

/// Why a memory-server discovery did not produce a list.
///
/// Deliberately four cases rather than one: an operator can act on "your
/// credential is bad" differently from "this credential kind may not list
/// servers", and differently again from "the gateway is misbehaving".
#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    /// 401: the credential was rejected. Not an empty account.
    #[error(
        "authentication failed: the gateway rejected the stored credential for {host} \
         (HTTP 401 Unauthorized). Run `fmem auth login --host {host}` to store a fresh one."
    )]
    Unauthorized { host: String },

    /// 403: the caller kind is not permitted. A DIFFERENT problem from a bad
    /// token, and said so, or the operator re-authenticates against a wall.
    #[error(
        "the gateway refused this credential kind for {host} (HTTP 403 Forbidden): this \
         endpoint lists servers for a device-signed caller. Re-authenticating will not \
         change this — the credential is valid but not accepted here."
    )]
    Forbidden { host: String },

    /// The body did not parse as a catalog. An error, not an empty list.
    #[error("the gateway answered {host} but the body is not a memory-server catalog: {reason}")]
    Malformed { host: String, reason: String },

    /// Any other non-success status. The body is trimmed and quoted so an
    /// operator can read what the gateway said without a wall of HTML.
    #[error("the gateway answered {host} with HTTP {status}: {body}")]
    Unexpected {
        host: String,
        status: u16,
        body: String,
    },

    #[error("talking to {host}: {source}")]
    Http {
        host: String,
        source: reqwest::Error,
    },
}

/// Longest slice of an unexpected body kept for the message.
const MAX_BODY_IN_ERROR: usize = 200;

/// `GET /v1/memory-servers` with a bearer credential, returning the catalog.
///
/// `base` is an origin (`https://gateway.example`); the path is appended here so
/// no caller can smuggle a query string into the signed-or-bearer request.
///
/// # Errors
///
/// [`GatewayError::Unauthorized`] on 401, [`GatewayError::Forbidden`] on 403,
/// [`GatewayError::Malformed`] when the body is not a catalog, and
/// [`GatewayError::Unexpected`] on any other non-success status. None of these
/// carries the token.
pub async fn discover(base: &str, token: &str) -> Result<Vec<MemoryServer>, GatewayError> {
    let host = base.trim_end_matches('/').to_string();
    let url = format!("{host}/v1/memory-servers");
    let client = crate::http_client()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|source| GatewayError::Http {
            host: host.clone(),
            source,
        })?;

    let response = client
        .get(&url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|source| GatewayError::Http {
            host: host.clone(),
            source,
        })?;

    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if status.as_u16() == 401 {
        return Err(GatewayError::Unauthorized { host });
    }
    if status.as_u16() == 403 {
        return Err(GatewayError::Forbidden { host });
    }
    if !status.is_success() {
        return Err(GatewayError::Unexpected {
            host,
            status: status.as_u16(),
            body: truncate(body.trim()),
        });
    }
    serde_json::from_str(&body).map_err(|error| GatewayError::Malformed {
        host,
        reason: error.to_string(),
    })
}

/// Cap a body at a readable length, on a char boundary.
fn truncate(body: &str) -> String {
    if body.chars().count() <= MAX_BODY_IN_ERROR {
        return body.to_string();
    }
    let mut capped: String = body.chars().take(MAX_BODY_IN_ERROR).collect();
    capped.push('…');
    capped
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire shape the gateway serializes, pinned. A rename here would
    /// deserialize to nothing and look like an empty account.
    #[test]
    fn the_catalog_parses_from_the_gateways_field_names() {
        let body = r#"[{
            "account_id":"11111111-1111-4111-8111-111111111111",
            "device_id":"22222222-2222-4222-8222-222222222222",
            "fingerprint":"a8b5d7b0",
            "label":"studio",
            "last_seen_at":"2026-10-14T00:00:00Z",
            "control_authorization":"discovery_only"
        }]"#;
        let servers: Vec<MemoryServer> = serde_json::from_str(body).expect("parses");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].label, "studio");
        assert_eq!(servers[0].control_authorization, "discovery_only");
    }

    /// A null `last_seen_at` is a server never seen, not a parse failure.
    #[test]
    fn a_server_never_seen_still_parses() {
        let body = r#"[{
            "account_id":"11111111-1111-4111-8111-111111111111",
            "device_id":"22222222-2222-4222-8222-222222222222",
            "fingerprint":"a8b5d7b0","label":"studio",
            "last_seen_at":null,"control_authorization":"discovery_only"
        }]"#;
        let servers: Vec<MemoryServer> = serde_json::from_str(body).expect("parses");
        assert!(servers[0].last_seen_at.is_none());
    }

    /// No error carries a credential, because no error is built with one.
    #[test]
    fn no_error_message_can_carry_a_token() {
        for message in [
            GatewayError::Unauthorized {
                host: "https://g.example".into(),
            }
            .to_string(),
            GatewayError::Forbidden {
                host: "https://g.example".into(),
            }
            .to_string(),
            GatewayError::Malformed {
                host: "https://g.example".into(),
                reason: "expected value".into(),
            }
            .to_string(),
        ] {
            assert!(
                !message.contains("Bearer ") && !message.contains("secret-token"),
                "an error message must not carry the credential: {message}"
            );
        }
    }
}
