//! The gateway's signed per-request tenant assertion (enterprise memory
//! tenants, phase M2).
//!
//! Last revised: 2026-10-15
//! Last changed: Introduced.
//!
//! The memory gateway authenticates to this server ONCE, as itself: a static
//! auth-file principal of `kind = "gateway"`, which has no tenant of its own.
//! Every request it forwards carries `Fmem-Assertion: <compact JWS>` naming
//! the acting user and device, the tenants the request may read and the single
//! tenant it may write. The gateway signs it with an Ed25519 key that never
//! crosses the wire; this server verifies it against the public keys in the
//! auth file. A leaked gateway password alone cannot mint an assertion, and a
//! captured assertion is good for at most [`MAX_LIFETIME_SECS`] against one
//! memory cluster.
//!
//! ## Wire format (the contract the gateway must match)
//!
//! RFC 7515 compact serialization, base64url WITHOUT padding:
//! `BASE64URL(header) "." BASE64URL(payload) "." BASE64URL(signature)`. The
//! signature is Ed25519 (RFC 8032) over the ASCII bytes of
//! `BASE64URL(header) "." BASE64URL(payload)`, verified strictly.
//!
//! Header — all three required, `crit` refused:
//! `{"alg": "EdDSA", "typ": "fmem-assertion+jwt", "kid": "<configured key id>"}`
//!
//! Payload — unknown claims are ignored:
//!
//! | claim   | type            | rule |
//! |---------|-----------------|------|
//! | `iss`   | string          | equals the configured issuer |
//! | `aud`   | string          | equals the configured audience (`memory:<cluster-id>`) |
//! | `iat`   | int, unix secs  | not more than [`CLOCK_SKEW_SECS`] in the future |
//! | `exp`   | int, unix secs  | in the future (± skew); `0 < exp - iat ≤ 120` |
//! | `jti`   | string, UUID    | required |
//! | `act`   | string          | `user` · `system:indexer` · `system:registrar` |
//! | `sub`   | string          | `account:<uuid>` when `act = user`; equal to `act` otherwise |
//! | `dev`   | string or null  | the acting device, when there is one |
//! | `read`  | array of UUID   | 1 ..= [`MAX_READ_TENANTS`], no duplicates |
//! | `write` | UUID or null    | the single writable tenant; absent = null |
//! | `epoch` | int or null     | revocation epoch; recorded, not yet enforced |
//!
//! No `jti` replay cache is kept: an assertion lives ≤ 120 s, travels over TLS
//! and is pinned to one audience. That is a stated decision, not an oversight.

use std::collections::HashSet;

use base64::Engine as _;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::Deserialize;
use uuid::Uuid;

/// The request header that carries the assertion.
pub const ASSERTION_HEADER: &str = "fmem-assertion";
/// The JWS `typ` the gateway must set, so no other JWT can be replayed here.
pub const ASSERTION_TYP: &str = "fmem-assertion+jwt";
/// Longest accepted `exp - iat`.
pub const MAX_LIFETIME_SECS: i64 = 120;
/// Clock disagreement tolerated between the gateway and this server.
pub const CLOCK_SKEW_SECS: i64 = 5;
/// Bounded fan-out: the most tenants one request may read.
pub const MAX_READ_TENANTS: usize = 32;

/// One configured gateway public key.
#[derive(Debug, Clone)]
pub struct GatewayKey {
    pub kid: String,
    pub key: VerifyingKey,
}

/// What an assertion is checked against: the auth file's
/// `[gateway_assertion]` section.
#[derive(Debug, Clone)]
pub struct GatewayAssertionConfig {
    pub issuer: String,
    pub audience: String,
    /// Several keys, so the gateway can rotate without a flag day.
    pub keys: Vec<GatewayKey>,
}

impl GatewayAssertionConfig {
    /// Build from the auth-file shape, refusing anything that would make every
    /// assertion fail later or verify against the wrong key.
    pub fn from_file(
        issuer: &str,
        audience: &str,
        keys: &[(String, String)],
    ) -> Result<Self, String> {
        if issuer.trim().is_empty() {
            return Err("[gateway_assertion] issuer is empty".into());
        }
        if audience.trim().is_empty() {
            return Err("[gateway_assertion] audience is empty".into());
        }
        if keys.is_empty() {
            return Err(
                "[gateway_assertion] has no keys; a gateway principal could never be \
                        verified"
                    .into(),
            );
        }
        let mut seen = HashSet::new();
        let mut parsed = Vec::with_capacity(keys.len());
        for (kid, public_key) in keys {
            if kid.trim().is_empty() {
                return Err("[[gateway_assertion.keys]] entry with an empty kid".into());
            }
            if !seen.insert(kid.clone()) {
                return Err(format!(
                    "[[gateway_assertion.keys]] kid {kid:?} appears twice"
                ));
            }
            parsed.push(GatewayKey {
                kid: kid.clone(),
                key: parse_public_key(public_key)
                    .map_err(|error| format!("gateway key {kid:?}: {error}"))?,
            });
        }
        Ok(Self {
            issuer: issuer.to_string(),
            audience: audience.to_string(),
            keys: parsed,
        })
    }

    fn key(&self, kid: &str) -> Option<&VerifyingKey> {
        self.keys.iter().find(|k| k.kid == kid).map(|k| &k.key)
    }
}

/// A 32-byte Ed25519 public key, base64url without padding.
pub fn parse_public_key(encoded: &str) -> Result<VerifyingKey, String> {
    let bytes = b64(encoded.trim()).map_err(|e| format!("public_key is not base64url: {e}"))?;
    let raw: [u8; 32] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| format!("public_key is {} bytes, an Ed25519 key is 32", bytes.len()))?;
    VerifyingKey::from_bytes(&raw)
        .map_err(|e| format!("public_key is not a valid Ed25519 point: {e}"))
}

fn b64(segment: &str) -> Result<Vec<u8>, base64::DecodeError> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(segment)
}

/// Who is acting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Actor {
    /// A member, through a paired device or a bearer token.
    User { account_id: Uuid },
    /// The gateway's vault indexer.
    Indexer,
    /// The gateway registering a tenant (`POST /admin/tenants`).
    Registrar,
}

impl Actor {
    pub fn act(&self) -> &'static str {
        match self {
            Actor::User { .. } => "user",
            Actor::Indexer => "system:indexer",
            Actor::Registrar => "system:registrar",
        }
    }
}

/// A verified assertion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedAssertion {
    pub kid: String,
    pub iss: String,
    pub jti: Uuid,
    pub sub: String,
    pub dev: Option<String>,
    pub actor: Actor,
    pub read: Vec<Uuid>,
    pub write: Option<Uuid>,
    pub epoch: Option<i64>,
    pub iat: i64,
    pub exp: i64,
}

/// Why an assertion was refused. Each maps to one named HTTP error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AssertionError {
    /// `401 gateway_assertion_invalid`.
    #[error("gateway_assertion_invalid: {0}")]
    Invalid(String),
    /// `400 read_set_too_large`.
    #[error("read_set_too_large: {0} tenants, at most {MAX_READ_TENANTS}")]
    ReadSetTooLarge(usize),
}

fn invalid(reason: impl Into<String>) -> AssertionError {
    AssertionError::Invalid(reason.into())
}

#[derive(Deserialize)]
struct Header {
    alg: Option<String>,
    typ: Option<String>,
    kid: Option<String>,
    crit: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    aud: String,
    iat: i64,
    exp: i64,
    jti: String,
    sub: String,
    #[serde(default)]
    dev: Option<String>,
    act: String,
    read: Vec<String>,
    #[serde(default)]
    write: Option<String>,
    #[serde(default)]
    epoch: Option<i64>,
}

/// Verify a compact JWS assertion at `now` (unix seconds).
///
/// The signature is checked before any claim is believed.
pub fn verify(
    token: &str,
    config: &GatewayAssertionConfig,
    now: i64,
) -> Result<VerifiedAssertion, AssertionError> {
    let mut parts = token.trim().split('.');
    let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(invalid("not a compact JWS (three dot-separated segments)"));
    };

    let header: Header = serde_json::from_slice(
        &b64(header_b64).map_err(|e| invalid(format!("header is not base64url: {e}")))?,
    )
    .map_err(|e| invalid(format!("header is not a JSON object: {e}")))?;
    if header.alg.as_deref() != Some("EdDSA") {
        return Err(invalid(format!("alg must be EdDSA, got {:?}", header.alg)));
    }
    if header.typ.as_deref() != Some(ASSERTION_TYP) {
        return Err(invalid(format!(
            "typ must be {ASSERTION_TYP}, got {:?}",
            header.typ
        )));
    }
    if header.crit.is_some() {
        return Err(invalid("crit header parameters are not supported"));
    }
    let kid = header.kid.ok_or_else(|| invalid("kid is required"))?;
    let key = config
        .key(&kid)
        .ok_or_else(|| invalid(format!("kid {kid:?} is not a configured gateway key")))?;

    let sig_bytes =
        b64(sig_b64).map_err(|e| invalid(format!("signature is not base64url: {e}")))?;
    let signature = Signature::from_slice(&sig_bytes).map_err(|_| {
        invalid(format!(
            "signature is {} bytes, Ed25519 is 64",
            sig_bytes.len()
        ))
    })?;
    let signing_input = format!("{header_b64}.{payload_b64}");
    key.verify_strict(signing_input.as_bytes(), &signature)
        .map_err(|_| invalid(format!("signature does not verify against key {kid:?}")))?;

    let claims: Claims = serde_json::from_slice(
        &b64(payload_b64).map_err(|e| invalid(format!("payload is not base64url: {e}")))?,
    )
    .map_err(|e| invalid(format!("payload claims: {e}")))?;
    check_claims(kid, claims, config, now)
}

fn check_claims(
    kid: String,
    claims: Claims,
    config: &GatewayAssertionConfig,
    now: i64,
) -> Result<VerifiedAssertion, AssertionError> {
    if claims.iss != config.issuer {
        return Err(invalid(format!(
            "iss {:?} is not the configured issuer",
            claims.iss
        )));
    }
    if claims.aud != config.audience {
        return Err(invalid(format!(
            "aud {:?} is not this memory cluster ({:?})",
            claims.aud, config.audience
        )));
    }
    check_times(claims.iat, claims.exp, now)?;
    let jti = Uuid::parse_str(&claims.jti).map_err(|_| invalid("jti must be a UUID"))?;
    let actor = parse_actor(&claims.act, &claims.sub)?;

    if claims.read.len() > MAX_READ_TENANTS {
        return Err(AssertionError::ReadSetTooLarge(claims.read.len()));
    }
    if claims.read.is_empty() {
        return Err(invalid("read must name at least one tenant"));
    }
    let read = parse_tenants(&claims.read)?;
    let write = claims
        .write
        .as_deref()
        .map(|w| Uuid::parse_str(w).map_err(|_| invalid(format!("write {w:?} is not a UUID"))))
        .transpose()?;

    Ok(VerifiedAssertion {
        kid,
        iss: claims.iss,
        jti,
        sub: claims.sub,
        dev: claims.dev,
        actor,
        read,
        write,
        epoch: claims.epoch,
        iat: claims.iat,
        exp: claims.exp,
    })
}

fn check_times(iat: i64, exp: i64, now: i64) -> Result<(), AssertionError> {
    if exp <= iat {
        return Err(invalid("exp must be after iat"));
    }
    if exp - iat > MAX_LIFETIME_SECS {
        return Err(invalid(format!(
            "lifetime {}s exceeds {MAX_LIFETIME_SECS}s",
            exp - iat
        )));
    }
    if iat > now + CLOCK_SKEW_SECS {
        return Err(invalid("iat is in the future"));
    }
    if exp + CLOCK_SKEW_SECS <= now {
        return Err(invalid("assertion has expired"));
    }
    Ok(())
}

fn parse_actor(act: &str, sub: &str) -> Result<Actor, AssertionError> {
    match act {
        "user" => {
            let account = sub
                .strip_prefix("account:")
                .ok_or_else(|| invalid("sub must be account:<uuid> when act is user"))?;
            let account_id = Uuid::parse_str(account)
                .map_err(|_| invalid("sub must be account:<uuid> when act is user"))?;
            Ok(Actor::User { account_id })
        }
        "system:indexer" | "system:registrar" if sub != act => Err(invalid(format!(
            "sub must equal act for a system actor, got {sub:?}"
        ))),
        "system:indexer" => Ok(Actor::Indexer),
        "system:registrar" => Ok(Actor::Registrar),
        other => Err(invalid(format!("unknown act {other:?}"))),
    }
}

fn parse_tenants(raw: &[String]) -> Result<Vec<Uuid>, AssertionError> {
    let mut seen = HashSet::with_capacity(raw.len());
    let mut out = Vec::with_capacity(raw.len());
    for tenant in raw {
        let id = Uuid::parse_str(tenant)
            .map_err(|_| invalid(format!("read tenant {tenant:?} is not a UUID")))?;
        if !seen.insert(id) {
            return Err(invalid(format!("read names {id} twice")));
        }
        out.push(id);
    }
    Ok(out)
}

/// Sign an assertion the way the gateway must. Test-only, and the executable
/// form of the wire contract above.
#[cfg(any(test, feature = "mock-storage"))]
pub fn sign_for_test(
    key: &ed25519_dalek::SigningKey,
    header: &serde_json::Value,
    claims: &serde_json::Value,
) -> String {
    use ed25519_dalek::Signer as _;
    let enc = |v: &serde_json::Value| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(v).unwrap())
    };
    let input = format!("{}.{}", enc(header), enc(claims));
    let signature = key.sign(input.as_bytes());
    format!(
        "{input}.{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(signature.to_bytes())
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use serde_json::json;

    const NOW: i64 = 1_760_000_000;
    const ISS: &str = "gateway:ent-1";
    const AUD: &str = "memory:cluster-a";

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn public_b64(key: &SigningKey) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key.verifying_key().to_bytes())
    }

    fn config() -> GatewayAssertionConfig {
        GatewayAssertionConfig::from_file(
            ISS,
            AUD,
            &[
                ("k1".into(), public_b64(&key(1))),
                ("k2".into(), public_b64(&key(2))),
            ],
        )
        .unwrap()
    }

    fn header(kid: &str) -> serde_json::Value {
        json!({"alg": "EdDSA", "typ": ASSERTION_TYP, "kid": kid})
    }

    fn claims(tenant: Uuid, account: Uuid) -> serde_json::Value {
        json!({
            "iss": ISS, "aud": AUD, "iat": NOW, "exp": NOW + 60,
            "jti": Uuid::new_v4().to_string(),
            "sub": format!("account:{account}"), "dev": "device-7", "act": "user",
            "read": [tenant.to_string()], "write": tenant.to_string(), "epoch": 17
        })
    }

    fn rejected(token: &str) -> String {
        match verify(token, &config(), NOW) {
            Err(AssertionError::Invalid(reason)) => reason,
            other => panic!("expected gateway_assertion_invalid, got {other:?}"),
        }
    }

    #[test]
    fn a_well_formed_assertion_verifies_with_every_claim() {
        let tenant = Uuid::new_v4();
        let account = Uuid::new_v4();
        let token = sign_for_test(&key(2), &header("k2"), &claims(tenant, account));
        let verified = verify(&token, &config(), NOW + 30).unwrap();
        assert_eq!(verified.kid, "k2");
        assert_eq!(
            verified.actor,
            Actor::User {
                account_id: account
            }
        );
        assert_eq!(verified.sub, format!("account:{account}"));
        assert_eq!(verified.dev.as_deref(), Some("device-7"));
        assert_eq!(verified.read, vec![tenant]);
        assert_eq!(verified.write, Some(tenant));
        assert_eq!(verified.epoch, Some(17));
    }

    #[test]
    fn a_signature_by_another_key_is_refused() {
        let token = sign_for_test(
            &key(9),
            &header("k1"),
            &claims(Uuid::new_v4(), Uuid::new_v4()),
        );
        assert!(rejected(&token).contains("signature does not verify"));
    }

    #[test]
    fn a_tampered_payload_is_refused() {
        let token = sign_for_test(
            &key(1),
            &header("k1"),
            &claims(Uuid::new_v4(), Uuid::new_v4()),
        );
        let mut parts: Vec<String> = token.split('.').map(str::to_string).collect();
        let mut forged = claims(Uuid::new_v4(), Uuid::new_v4());
        forged["write"] = json!(Uuid::new_v4().to_string());
        parts[1] = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&forged).unwrap());
        assert!(rejected(&parts.join(".")).contains("signature does not verify"));
    }

    #[test]
    fn the_header_must_be_eddsa_typed_and_name_a_configured_key() {
        let c = claims(Uuid::new_v4(), Uuid::new_v4());
        let cases = [
            (
                json!({"alg": "none", "typ": ASSERTION_TYP, "kid": "k1"}),
                "alg",
            ),
            (
                json!({"alg": "HS256", "typ": ASSERTION_TYP, "kid": "k1"}),
                "alg",
            ),
            (json!({"alg": "EdDSA", "typ": "JWT", "kid": "k1"}), "typ"),
            (
                json!({"alg": "EdDSA", "typ": ASSERTION_TYP}),
                "kid is required",
            ),
            (
                json!({"alg": "EdDSA", "typ": ASSERTION_TYP, "kid": "k3"}),
                "not a configured",
            ),
            (
                json!({"alg": "EdDSA", "typ": ASSERTION_TYP, "kid": "k1", "crit": ["exp"]}),
                "crit",
            ),
        ];
        for (h, needle) in cases {
            let reason = rejected(&sign_for_test(&key(1), &h, &c));
            assert!(reason.contains(needle), "{h}: {reason}");
        }
    }

    #[test]
    fn issuer_audience_and_time_window_are_enforced() {
        let tenant = Uuid::new_v4();
        let account = Uuid::new_v4();
        let cases: Vec<(&str, serde_json::Value, &str)> = vec![
            ("iss", json!("gateway:other"), "iss"),
            ("aud", json!("memory:cluster-b"), "aud"),
            ("exp", json!(NOW - 10), "exp must be after iat"),
            ("exp", json!(NOW + 121), "lifetime"),
            ("iat", json!(NOW + 60), "iat is in the future"),
        ];
        for (claim, value, needle) in cases {
            let mut c = claims(tenant, account);
            c[claim] = value.clone();
            if claim == "iat" {
                c["exp"] = json!(NOW + 100);
            }
            let reason = rejected(&sign_for_test(&key(1), &header("k1"), &c));
            assert!(reason.contains(needle), "{claim}={value}: {reason}");
        }
        // Expired: verified 70 s after a 60 s assertion was minted.
        let token = sign_for_test(&key(1), &header("k1"), &claims(tenant, account));
        assert_eq!(
            verify(&token, &config(), NOW + 70),
            Err(invalid("assertion has expired"))
        );
        // Within the skew allowance it still verifies.
        assert!(verify(&token, &config(), NOW + 63).is_ok());
    }

    #[test]
    fn the_actor_must_be_known_and_match_the_subject() {
        let tenant = Uuid::new_v4();
        let cases: Vec<(&str, &str, &str)> = vec![
            ("user", "account:not-a-uuid", "account:<uuid>"),
            ("user", "system:indexer", "account:<uuid>"),
            (
                "system:indexer",
                "account:00000000-0000-0000-0000-000000000001",
                "sub must equal act",
            ),
            ("admin", "admin", "unknown act"),
        ];
        for (act, sub, needle) in cases {
            let mut c = claims(tenant, Uuid::new_v4());
            c["act"] = json!(act);
            c["sub"] = json!(sub);
            let reason = rejected(&sign_for_test(&key(1), &header("k1"), &c));
            assert!(reason.contains(needle), "{act}/{sub}: {reason}");
        }
        let mut c = claims(tenant, Uuid::new_v4());
        c["act"] = json!("system:indexer");
        c["sub"] = json!("system:indexer");
        c["dev"] = json!(null);
        let verified = verify(&sign_for_test(&key(1), &header("k1"), &c), &config(), NOW).unwrap();
        assert_eq!(verified.actor, Actor::Indexer);
        assert_eq!(verified.dev, None);
    }

    #[test]
    fn the_read_set_is_bounded_unique_and_non_empty() {
        let account = Uuid::new_v4();
        let mut c = claims(Uuid::new_v4(), account);
        c["read"] = json!(
            (0..33)
                .map(|_| Uuid::new_v4().to_string())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            verify(&sign_for_test(&key(1), &header("k1"), &c), &config(), NOW),
            Err(AssertionError::ReadSetTooLarge(33))
        );
        let tenant = Uuid::new_v4();
        c["read"] = json!([tenant.to_string(), tenant.to_string()]);
        assert!(rejected(&sign_for_test(&key(1), &header("k1"), &c)).contains("twice"));
        c["read"] = json!([]);
        assert!(rejected(&sign_for_test(&key(1), &header("k1"), &c)).contains("at least one"));
        c["read"] = json!(["not-a-uuid"]);
        assert!(rejected(&sign_for_test(&key(1), &header("k1"), &c)).contains("not a UUID"));
    }

    /// An absent or null `write` is a read-only request, never a default tenant.
    #[test]
    fn a_missing_write_is_read_only() {
        let mut c = claims(Uuid::new_v4(), Uuid::new_v4());
        c.as_object_mut().unwrap().remove("write");
        let v = verify(&sign_for_test(&key(1), &header("k1"), &c), &config(), NOW).unwrap();
        assert_eq!(v.write, None);
        c["write"] = json!(null);
        let v = verify(&sign_for_test(&key(1), &header("k1"), &c), &config(), NOW).unwrap();
        assert_eq!(v.write, None);
    }

    #[test]
    fn malformed_tokens_are_refused_without_panicking() {
        for token in ["", "a.b", "a.b.c.d", "!!.!!.!!", "e30.e30.AAAA"] {
            assert!(matches!(
                verify(token, &config(), NOW),
                Err(AssertionError::Invalid(_))
            ));
        }
    }

    #[test]
    fn key_configuration_is_validated_at_load() {
        let good = public_b64(&key(1));
        assert!(GatewayAssertionConfig::from_file(ISS, AUD, &[]).is_err());
        assert!(GatewayAssertionConfig::from_file("", AUD, &[("k".into(), good.clone())]).is_err());
        assert!(
            GatewayAssertionConfig::from_file(ISS, " ", &[("k".into(), good.clone())]).is_err()
        );
        let dup = [("k".into(), good.clone()), ("k".into(), good.clone())];
        assert!(
            GatewayAssertionConfig::from_file(ISS, AUD, &dup)
                .unwrap_err()
                .contains("twice")
        );
        let short = [("k".to_string(), "AAAA".to_string())];
        assert!(
            GatewayAssertionConfig::from_file(ISS, AUD, &short)
                .unwrap_err()
                .contains("32")
        );
    }
}
