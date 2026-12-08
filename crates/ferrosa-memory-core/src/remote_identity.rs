//! Module: Remote memory instance identity and signed payload envelopes.
//! Correctness: Correct when content hashes are deterministic, signatures verify only
//! for the original payload, a decoded envelope verifies over the payload it received
//! rather than this build's re-serialisation of it, and no private key material is
//! serialized by envelope types.
//! Last revised: 2026-10-23
//! Last changed: Verify a decoded envelope over its received payload, so builds of
//! different ages verify each other's signatures.

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::RngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fmt;
use uuid::Uuid;

/// Stable identifier for a ferrosa-memory instance participating as teacher or learner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InstanceId(pub Uuid);

impl InstanceId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for InstanceId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Hex SHA-256 digest over canonical JSON bytes or explicit byte payloads.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ContentHash(pub String);

impl ContentHash {
    pub fn sha256_bytes(bytes: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        Self(hex_encode(&hasher.finalize()))
    }

    pub fn sha256_json<T: Serialize>(payload: &T) -> Result<Self, RemoteIdentityError> {
        let value = serde_json::to_value(payload)?;
        let canonical = canonicalize_json(value);
        let bytes = serde_json::to_vec(&canonical)?;
        Ok(Self::sha256_bytes(&bytes))
    }
}

impl fmt::Display for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Stable lowercase SHA-256 fingerprint for a device public signing key.
///
/// The full 64-character digest deliberately matches the gateway device-key
/// registry. Truncating it would make a locally generated identity impossible
/// to vouch through the live signaling service.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PublicKeyFingerprint(pub String);

impl PublicKeyFingerprint {
    pub fn from_verifying_key(key: &VerifyingKey) -> Self {
        let digest = ContentHash::sha256_bytes(key.as_bytes());
        Self(digest.0)
    }
}

/// Ed25519 signature bytes. Serialized as an integer byte array, never as key material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SignatureBytes(pub Vec<u8>);

/// Public signing identity for a ferrosa-memory instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstancePublicIdentity {
    pub instance_id: InstanceId,
    pub public_key: Vec<u8>,
    pub public_key_fingerprint: PublicKeyFingerprint,
}

impl InstancePublicIdentity {
    pub fn verifying_key(&self) -> Result<VerifyingKey, RemoteIdentityError> {
        let bytes: [u8; 32] = self
            .public_key
            .as_slice()
            .try_into()
            .map_err(|_| RemoteIdentityError::InvalidPublicKeyLength(self.public_key.len()))?;
        VerifyingKey::from_bytes(&bytes).map_err(RemoteIdentityError::PublicKey)
    }
}

/// In-memory signing identity. This type intentionally does not implement Serialize.
pub struct InstanceSigningIdentity {
    pub instance_id: InstanceId,
    signing_key: SigningKey,
}

impl InstanceSigningIdentity {
    pub fn generate(instance_id: InstanceId) -> Self {
        let mut secret = [0u8; 32];
        OsRng.fill_bytes(&mut secret);
        let signing_key = SigningKey::from_bytes(&secret);
        Self {
            instance_id,
            signing_key,
        }
    }

    /// Rebuild an identity from its 32-byte Ed25519 secret (MAAS-T-36 device
    /// key files). The caller owns secret-material hygiene; this type still
    /// never serializes the secret itself.
    pub fn from_secret_bytes(instance_id: InstanceId, secret: [u8; 32]) -> Self {
        Self {
            instance_id,
            signing_key: SigningKey::from_bytes(&secret),
        }
    }

    /// Export the 32-byte Ed25519 secret (for writing a device key file at
    /// keygen time ONLY — never log or transmit this).
    pub fn secret_bytes(&self) -> [u8; 32] {
        self.signing_key.to_bytes()
    }

    pub fn public_identity(&self) -> InstancePublicIdentity {
        let verifying_key = self.signing_key.verifying_key();
        InstancePublicIdentity {
            instance_id: self.instance_id,
            public_key: verifying_key.as_bytes().to_vec(),
            public_key_fingerprint: PublicKeyFingerprint::from_verifying_key(&verifying_key),
        }
    }

    pub fn sign<T>(&self, payload: T) -> Result<SignedEnvelope<T>, RemoteIdentityError>
    where
        T: Serialize,
    {
        let canonical_payload = canonical_payload_bytes(&payload)?;
        let content_hash = ContentHash::sha256_bytes(&canonical_payload);
        let signature = self.signing_key.sign(&canonical_payload);
        let public_identity = self.public_identity();

        Ok(SignedEnvelope {
            payload,
            content_hash,
            signer: self.instance_id,
            public_key_fingerprint: public_identity.public_key_fingerprint,
            signature: SignatureBytes(signature.to_bytes().to_vec()),
            received: None,
        })
    }

    /// Sign an externally specified byte contract without serializing it.
    ///
    /// Enrollment approval uses a gateway-owned, versioned UTF-8 message
    /// rather than the canonical-JSON envelope used by memory payloads.
    pub fn sign_bytes(&self, payload: &[u8]) -> SignatureBytes {
        SignatureBytes(self.signing_key.sign(payload).to_bytes().to_vec())
    }
}

/// Signed payload envelope used for teacher packets and learner import decisions.
///
/// # Version skew
///
/// The signer and the verifier are routinely different builds, so the
/// verifier's payload type can know more or fewer fields than the signer's.
/// Re-serialising the TYPED payload to check the signature hashes bytes the
/// signer never signed in both directions: serde drops a field this build does
/// not know, and adds a defaulted field the signer never sent. That took down
/// every control bind on 2026-10-23, when the listener gained three defaulted
/// hello fields the shipped app does not send.
///
/// So an envelope decoded from the wire keeps its payload exactly as received,
/// and [`Self::verify`] checks the canonical form of THAT, which is what every
/// shipped signer signs: `canonical(to_value(payload))` in Rust, and the
/// canonical form of the transmitted object in the apps. The typed
/// re-serialisation stays as the second candidate, because for an `f32` field
/// it is the only one that matches what a shipped Rust signer hashed (the wire
/// carries `0.9`, the signer hashed the widened `0.8999999761581421`).
///
/// Re-encoding a decoded envelope emits the received payload verbatim, so a
/// relay never strips a field a newer build downstream still needs to verify.
#[derive(Debug, Clone)]
pub struct SignedEnvelope<T> {
    pub payload: T,
    pub content_hash: ContentHash,
    pub signer: InstanceId,
    pub public_key_fingerprint: PublicKeyFingerprint,
    pub signature: SignatureBytes,
    /// The payload as it arrived, when this envelope was decoded rather than
    /// signed here. Private so it can only ever come from a decode.
    received: Option<ReceivedPayload>,
}

/// A decoded envelope's payload, as received and as this build read it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReceivedPayload {
    /// The payload object exactly as received, unknown fields included.
    raw: Value,
    /// `to_value` of the typed payload at decode time. If the caller has since
    /// changed `payload`, the two differ and `raw` no longer describes what
    /// would be acted on, so it is not used.
    decoded: Value,
}

impl<T: PartialEq> PartialEq for SignedEnvelope<T> {
    /// Equality is over the signed content. Whether an envelope was decoded or
    /// signed here is not part of what it says.
    fn eq(&self, other: &Self) -> bool {
        self.payload == other.payload
            && self.content_hash == other.content_hash
            && self.signer == other.signer
            && self.public_key_fingerprint == other.public_key_fingerprint
            && self.signature == other.signature
    }
}

impl<T: Eq> Eq for SignedEnvelope<T> {}

/// The wire shape, borrowed for encoding. Field order matches the shipped
/// derive so encoded envelopes are byte-for-byte what they were.
#[derive(Serialize)]
struct EnvelopeWire<'a, P: Serialize> {
    payload: &'a P,
    content_hash: &'a ContentHash,
    signer: &'a InstanceId,
    public_key_fingerprint: &'a PublicKeyFingerprint,
    signature: &'a SignatureBytes,
}

/// The wire shape, owned for decoding, with the payload left untyped.
#[derive(Deserialize)]
struct ReceivedEnvelope {
    payload: Value,
    content_hash: ContentHash,
    signer: InstanceId,
    public_key_fingerprint: PublicKeyFingerprint,
    signature: SignatureBytes,
}

impl<T: Serialize> Serialize for SignedEnvelope<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::Error;

        let received = self.unchanged_received().map_err(S::Error::custom)?;
        match received {
            Some(raw) => self.wire(raw).serialize(serializer),
            None => self.wire(&self.payload).serialize(serializer),
        }
    }
}

impl<'de, T> Deserialize<'de> for SignedEnvelope<T>
where
    T: Serialize + DeserializeOwned,
{
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;

        let wire = ReceivedEnvelope::deserialize(deserializer)?;
        let payload: T = serde_json::from_value(wire.payload.clone()).map_err(D::Error::custom)?;
        let decoded = serde_json::to_value(&payload).map_err(D::Error::custom)?;
        Ok(Self {
            payload,
            content_hash: wire.content_hash,
            signer: wire.signer,
            public_key_fingerprint: wire.public_key_fingerprint,
            signature: wire.signature,
            received: Some(ReceivedPayload {
                raw: wire.payload,
                decoded,
            }),
        })
    }
}

impl<T> SignedEnvelope<T>
where
    T: Serialize,
{
    pub fn verify(
        &self,
        public_identity: &InstancePublicIdentity,
    ) -> Result<(), RemoteIdentityError> {
        if self.signer != public_identity.instance_id {
            return Err(RemoteIdentityError::SignerMismatch {
                envelope_signer: self.signer,
                public_identity: public_identity.instance_id,
            });
        }

        if self.public_key_fingerprint != public_identity.public_key_fingerprint {
            return Err(RemoteIdentityError::FingerprintMismatch);
        }

        let signed_payload = self.signed_payload_bytes()?;
        let signature = Signature::try_from(self.signature.0.as_slice())
            .map_err(|_| RemoteIdentityError::InvalidSignatureLength(self.signature.0.len()))?;
        public_identity
            .verifying_key()?
            .verify(&signed_payload, &signature)
            .map_err(RemoteIdentityError::Signature)
    }

    /// The bytes the content hash covers: the received payload's canonical
    /// form first, then the typed re-serialisation. Each candidate describes
    /// exactly the payload the caller acts on, so accepting either one never
    /// authenticates anything but `self.payload`.
    fn signed_payload_bytes(&self) -> Result<Vec<u8>, RemoteIdentityError> {
        let received = self
            .unchanged_received()?
            .map(|raw| canonical_value_bytes(raw.clone()))
            .transpose()?;
        let typed = canonical_payload_bytes(&self.payload)?;
        // Report the received form's hash: that is what arrived on the wire.
        let reported = ContentHash::sha256_bytes(received.as_deref().unwrap_or(&typed));
        received
            .into_iter()
            .chain(std::iter::once(typed))
            .find(|bytes| ContentHash::sha256_bytes(bytes) == self.content_hash)
            .ok_or_else(|| RemoteIdentityError::ContentHashMismatch {
                expected: self.content_hash.clone(),
                actual: reported,
            })
    }

    /// The received payload, if this envelope was decoded and its payload has
    /// not been changed since.
    fn unchanged_received(&self) -> Result<Option<&Value>, serde_json::Error> {
        let Some(received) = &self.received else {
            return Ok(None);
        };
        Ok((serde_json::to_value(&self.payload)? == received.decoded).then_some(&received.raw))
    }

    fn wire<'a, P: Serialize>(&'a self, payload: &'a P) -> EnvelopeWire<'a, P> {
        EnvelopeWire {
            payload,
            content_hash: &self.content_hash,
            signer: &self.signer,
            public_key_fingerprint: &self.public_key_fingerprint,
            signature: &self.signature,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RemoteIdentityError {
    #[error("failed to serialize signed payload: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("invalid public key length {0}; expected 32 bytes")]
    InvalidPublicKeyLength(usize),
    #[error("invalid Ed25519 public key: {0}")]
    PublicKey(ed25519_dalek::SignatureError),
    #[error("invalid signature length {0}; expected 64 bytes")]
    InvalidSignatureLength(usize),
    #[error("signature verification failed: {0}")]
    Signature(ed25519_dalek::SignatureError),
    #[error("envelope signer {envelope_signer} does not match public identity {public_identity}")]
    SignerMismatch {
        envelope_signer: InstanceId,
        public_identity: InstanceId,
    },
    #[error("public key fingerprint does not match envelope")]
    FingerprintMismatch,
    #[error("content hash mismatch: expected {expected}, actual {actual}")]
    ContentHashMismatch {
        expected: ContentHash,
        actual: ContentHash,
    },
}

fn canonical_payload_bytes<T: Serialize>(payload: &T) -> Result<Vec<u8>, RemoteIdentityError> {
    canonical_value_bytes(serde_json::to_value(payload)?)
}

fn canonical_value_bytes(value: Value) -> Result<Vec<u8>, RemoteIdentityError> {
    Ok(serde_json::to_vec(&canonicalize_json(value))?)
}

fn canonicalize_json(value: Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(values.into_iter().map(canonicalize_json).collect()),
        Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|(left, _), (right, _)| left.cmp(right));
            let mut sorted = Map::new();
            for (key, value) in entries {
                sorted.insert(key, canonicalize_json(value));
            }
            Value::Object(sorted)
        }
        scalar => scalar,
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Verify an envelope after deserializing it from JSON.
pub fn verify_json_envelope<T>(
    json: &[u8],
    public_identity: &InstancePublicIdentity,
) -> Result<SignedEnvelope<T>, RemoteIdentityError>
where
    T: Serialize + DeserializeOwned,
{
    let envelope: SignedEnvelope<T> = serde_json::from_slice(json)?;
    envelope.verify(public_identity)?;
    Ok(envelope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn raw_byte_signature_verifies_against_public_identity() {
        let identity = InstanceSigningIdentity::generate(InstanceId::new());
        let message = b"maas-device-approval:v1:account:fingerprint";
        let signature = identity.sign_bytes(message);
        let public = identity.public_identity();
        let verifying_key = VerifyingKey::from_bytes(
            public
                .public_key
                .as_slice()
                .try_into()
                .expect("32-byte key"),
        )
        .expect("valid key");
        let signature = Signature::from_slice(&signature.0).expect("64-byte signature");
        assert!(verifying_key.verify(message, &signature).is_ok());
    }

    #[test]
    fn instance_id_serializes_and_deserializes() {
        let id = InstanceId::new();
        let encoded = serde_json::to_string(&id).unwrap();
        let decoded: InstanceId = serde_json::from_str(&encoded).unwrap();
        assert_eq!(id, decoded);
    }

    #[test]
    fn content_hash_is_stable_for_same_json_payload() {
        let left = json!({"b": [2, {"d": 4, "c": 3}], "a": 1});
        let right = json!({"a": 1, "b": [2, {"c": 3, "d": 4}]});

        assert_eq!(
            ContentHash::sha256_json(&left).unwrap(),
            ContentHash::sha256_json(&right).unwrap()
        );
    }

    #[test]
    fn device_fingerprint_matches_gateway_registry_shape() {
        let signer = InstanceSigningIdentity::generate(InstanceId::new());
        let public = signer.public_identity();
        let expected = ContentHash::sha256_bytes(&public.public_key);

        assert_eq!(public.public_key_fingerprint.0.len(), 64);
        assert_eq!(public.public_key_fingerprint.0, expected.0);
    }

    #[test]
    fn signature_verification_fails_after_payload_mutation() {
        let signer = InstanceSigningIdentity::generate(InstanceId::new());
        let public_identity = signer.public_identity();
        let mut envelope = signer
            .sign(json!({"kind": "teaching_packet", "query": "CUDA OOM"}))
            .unwrap();

        envelope.verify(&public_identity).unwrap();
        envelope.payload = json!({"kind": "teaching_packet", "query": "mutated"});

        let err = envelope.verify(&public_identity).unwrap_err();
        assert!(matches!(
            err,
            RemoteIdentityError::ContentHashMismatch { .. }
        ));
    }

    // --- version skew: verify over what was received -----------------------
    //
    // A signer signs the canonical bytes of ITS OWN payload shape. A verifier
    // that re-serialises the payload through ITS typed struct hashes a
    // different byte string whenever the two builds disagree on the field set:
    // serde drops a field the verifier does not know, and adds a defaulted one
    // the signer never sent. Both directions are pinned here.

    /// The shape an older build knows.
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct OldShape {
        session: String,
        count: u32,
    }

    /// The shape a newer build knows: one optional field the older lacks.
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct NewShape {
        session: String,
        count: u32,
        #[serde(default)]
        added: Option<String>,
    }

    /// What one build puts on the wire, decoded by another build's types.
    fn transmit<T: Serialize, U: DeserializeOwned>(envelope: &SignedEnvelope<T>) -> U {
        let wire = serde_json::to_vec(envelope).expect("encode envelope");
        serde_json::from_slice(&wire).expect("decode envelope")
    }

    /// A NEWER peer's payload carries a field this build does not know. Before
    /// the fix this failed exactly as the 2026-10-23 listener log did:
    /// `content hash mismatch: expected …, actual …`.
    #[test]
    fn an_older_verifier_accepts_a_newer_payload_with_an_unknown_field() {
        let signer = InstanceSigningIdentity::generate(InstanceId::new());
        let sent = signer
            .sign(NewShape {
                session: "s1".to_owned(),
                count: 3,
                added: Some("from a newer build".to_owned()),
            })
            .unwrap();

        let received: SignedEnvelope<OldShape> = transmit(&sent);

        received
            .verify(&signer.public_identity())
            .expect("an unknown field must not break the signature");
        assert_eq!(
            received.payload,
            OldShape {
                session: "s1".to_owned(),
                count: 3
            }
        );
    }

    /// An OLDER peer's payload lacks a field this build defaults. Re-serialising
    /// through the typed struct would add `"added": null`, which the signer
    /// never signed.
    #[test]
    fn a_newer_verifier_accepts_an_older_payload_missing_an_optional_field() {
        let signer = InstanceSigningIdentity::generate(InstanceId::new());
        let sent = signer
            .sign(OldShape {
                session: "s1".to_owned(),
                count: 3,
            })
            .unwrap();

        let received: SignedEnvelope<NewShape> = transmit(&sent);

        received
            .verify(&signer.public_identity())
            .expect("a missing optional field must not break the signature");
        assert_eq!(received.payload.added, None);
    }

    /// A build that forwards an envelope it received must forward the bytes it
    /// was given, not its own narrower re-serialisation: a newer build further
    /// down the line still has to verify it and still has to see the field.
    #[test]
    fn a_relayed_envelope_keeps_the_fields_the_relay_did_not_know() {
        let signer = InstanceSigningIdentity::generate(InstanceId::new());
        let sent = signer
            .sign(NewShape {
                session: "s1".to_owned(),
                count: 3,
                added: Some("kept".to_owned()),
            })
            .unwrap();

        let relayed: SignedEnvelope<OldShape> = transmit(&sent);
        let delivered: SignedEnvelope<NewShape> = transmit(&relayed);

        delivered
            .verify(&signer.public_identity())
            .expect("the relayed envelope still verifies");
        assert_eq!(delivered.payload.added.as_deref(), Some("kept"));
    }

    /// Verifying the received bytes must not become verifying something other
    /// than the payload the caller acts on. A payload changed after it was
    /// decoded is not covered by the signature over what arrived.
    #[test]
    fn a_received_payload_mutated_after_decoding_fails_verification() {
        let signer = InstanceSigningIdentity::generate(InstanceId::new());
        let sent = signer
            .sign(OldShape {
                session: "s1".to_owned(),
                count: 3,
            })
            .unwrap();
        let mut received: SignedEnvelope<OldShape> = transmit(&sent);
        received.verify(&signer.public_identity()).unwrap();

        received.payload.count = 4;

        let err = received.verify(&signer.public_identity()).unwrap_err();
        assert!(matches!(
            err,
            RemoteIdentityError::ContentHashMismatch { .. }
        ));
    }

    /// A shipped signer hashes `to_value` of its typed payload, and an `f32`
    /// widens there to its exact `f64` (`0.8999999761581421`) while the wire
    /// carries the short `f32` text (`0.9`). Those envelopes have always
    /// verified through the typed re-serialisation, and must keep verifying.
    #[test]
    fn a_shipped_signer_with_an_f32_field_still_verifies() {
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        struct Scored {
            score: f32,
        }
        let signer = InstanceSigningIdentity::generate(InstanceId::new());
        let sent = signer.sign(Scored { score: 0.9 }).unwrap();

        let received: SignedEnvelope<Scored> = transmit(&sent);

        received
            .verify(&signer.public_identity())
            .expect("an f32 payload verifies as it always has");
    }

    #[test]
    fn signature_verification_fails_with_wrong_identity() {
        let signer = InstanceSigningIdentity::generate(InstanceId::new());
        let wrong_signer = InstanceSigningIdentity::generate(InstanceId::new());
        let envelope = signer.sign(json!({"packet_id": "p1"})).unwrap();

        let err = envelope
            .verify(&wrong_signer.public_identity())
            .unwrap_err();
        assert!(matches!(err, RemoteIdentityError::SignerMismatch { .. }));
    }
}
