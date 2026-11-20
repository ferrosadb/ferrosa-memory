//! Who may register which capabilities, and which callers may call them.
//!
//! Both decisions are made here and nowhere else, from one file,
//! `<prefix>/config/broker.toml`:
//!
//! ```toml
//! [[provider]]
//! id = "listener"
//! public_key = "<32-byte Ed25519 key, base64url>"
//! may_offer = ["observe"]
//!
//! [callers]
//! local = ["observe"]              # every local harness
//!
//! [callers.harness.claude-code]
//! grants = ["observe", "operate"]  # this harness additionally
//! ```
//!
//! Every failure denies. A file that is missing, unreadable, unparseable,
//! names an unknown grant, or can be written by another user is the empty
//! policy: nothing registers and nothing is called. The caller logs which.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::wire::{
    CallerInfo, MAX_TOOLS_PER_PROVIDER, Registration, ToolDescriptor, b64_decode, check_descriptor,
    signed_bytes, valid_provider_id,
};

/// The closed, public grant vocabulary. A descriptor names exactly one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Grant {
    /// Reads state; no side effect.
    Observe,
    /// Changes something on this machine.
    Operate,
}

impl Grant {
    /// The word in a descriptor or the policy file; `None` for any other word.
    #[must_use]
    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "observe" => Some(Self::Observe),
            "operate" => Some(Self::Operate),
            _ => None,
        }
    }

    /// The wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Operate => "operate",
        }
    }
}

/// The principal of the MCP endpoint, derived by the server, never by the
/// client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    /// The stdio endpoint: the process owner, under `auth`'s local trust
    /// model, qualified by the harness profile id.
    Local {
        /// `FERROSA_MEMORY_HARNESS_ID`, when the endpoint has one.
        harness_id: Option<String>,
    },
}

impl Caller {
    /// What the provider is told about who asked.
    #[must_use]
    pub fn info(&self) -> CallerInfo {
        match self {
            Self::Local { harness_id } => CallerInfo {
                kind: "local".to_owned(),
                harness_id: harness_id.clone(),
            },
        }
    }
}

/// Why the policy could not be used. Every variant denies everything.
#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    /// No policy file: no provider is enrolled.
    #[error("{0} does not exist, so no capability provider is enrolled")]
    Missing(String),
    /// The file is open to other users or owned by one.
    #[error("{path} {why}; refusing every capability provider until it is fixed")]
    Unsafe { path: String, why: String },
    /// The file could not be read.
    #[error("reading {path}: {error}")]
    Unreadable { path: String, error: std::io::Error },
    /// The file does not parse, or names something outside the vocabulary.
    #[error("{0}")]
    Invalid(String),
}

/// `broker.toml` as written: the shape an editor reads, changes and writes
/// back. [`Policy::from_document`] is the one place it is judged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyDocument {
    /// Enrolled providers, one `[[provider]]` each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider: Vec<ProviderEntry>,
    /// Which callers hold which grants.
    #[serde(default)]
    pub callers: CallersEntry,
}

/// One `[[provider]]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderEntry {
    /// The provider id; its socket's name.
    pub id: String,
    /// Its Ed25519 public key, base64url without padding.
    pub public_key: String,
    /// The grants its capabilities may require.
    #[serde(default)]
    pub may_offer: Vec<String>,
}

/// `[callers]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CallersEntry {
    /// Grants every local harness holds.
    #[serde(default)]
    pub local: Vec<String>,
    /// Grants one harness holds in addition.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub harness: BTreeMap<String, HarnessEntry>,
}

/// `[callers.harness.<id>]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessEntry {
    /// The grants it holds.
    #[serde(default)]
    pub grants: Vec<String>,
}

#[derive(Debug, Clone)]
struct EnrolledProvider {
    key: VerifyingKey,
    may_offer: BTreeSet<Grant>,
}

/// A parsed policy. Immutable; a reload builds a new one.
#[derive(Debug, Clone, Default)]
pub struct Policy {
    providers: BTreeMap<String, EnrolledProvider>,
    local: BTreeSet<Grant>,
    harness: BTreeMap<String, BTreeSet<Grant>>,
}

fn grants(words: &[String], whose: &str) -> Result<BTreeSet<Grant>, PolicyError> {
    words
        .iter()
        .map(|word| {
            Grant::parse(word).ok_or_else(|| {
                PolicyError::Invalid(format!(
                    "{whose}: {word:?} is not a grant (observe, operate)"
                ))
            })
        })
        .collect()
}

fn enrolled(stanza: &ProviderEntry) -> Result<EnrolledProvider, PolicyError> {
    if !valid_provider_id(&stanza.id) {
        return Err(PolicyError::Invalid(format!(
            "provider id {:?} is not [a-z][a-z0-9]{{0,23}}",
            stanza.id
        )));
    }
    let raw = b64_decode(&stanza.public_key)
        .map_err(|error| PolicyError::Invalid(format!("provider {}: {error}", stanza.id)))?;
    let bytes: [u8; 32] = raw.as_slice().try_into().map_err(|_| {
        PolicyError::Invalid(format!(
            "provider {}: public_key is {} bytes, not 32",
            stanza.id,
            raw.len()
        ))
    })?;
    let key = VerifyingKey::from_bytes(&bytes)
        .map_err(|error| PolicyError::Invalid(format!("provider {}: {error}", stanza.id)))?;
    Ok(EnrolledProvider {
        key,
        may_offer: grants(&stanza.may_offer, &format!("provider {}", stanza.id))?,
    })
}

impl Policy {
    /// Parse a policy file's text.
    pub fn parse(text: &str) -> Result<Self, PolicyError> {
        let file: PolicyDocument =
            toml::from_str(text).map_err(|error| PolicyError::Invalid(error.to_string()))?;
        Self::from_document(&file)
    }

    /// Judge a document: every id, key and grant word, and no id twice.
    pub fn from_document(file: &PolicyDocument) -> Result<Self, PolicyError> {
        let mut providers = BTreeMap::new();
        for stanza in &file.provider {
            if providers
                .insert(stanza.id.clone(), enrolled(stanza)?)
                .is_some()
            {
                return Err(PolicyError::Invalid(format!(
                    "provider {} is enrolled twice",
                    stanza.id
                )));
            }
        }
        let harness = file
            .callers
            .harness
            .iter()
            .map(|(id, stanza)| {
                Ok((
                    id.clone(),
                    grants(&stanza.grants, &format!("harness {id}"))?,
                ))
            })
            .collect::<Result<_, PolicyError>>()?;
        Ok(Self {
            providers,
            local: grants(&file.callers.local, "callers.local")?,
            harness,
        })
    }

    /// Read and parse the policy file, refusing one another user can write.
    pub fn load(path: &Path, uid: u32) -> Result<Self, PolicyError> {
        let shown = path.display().to_string();
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(PolicyError::Missing(shown));
            }
            Err(error) => return Err(PolicyError::Unreadable { path: shown, error }),
        };
        if meta.uid() != uid {
            return Err(PolicyError::Unsafe {
                path: shown,
                why: format!("is owned by uid {}, not {uid}", meta.uid()),
            });
        }
        if meta.mode() & 0o022 != 0 {
            return Err(PolicyError::Unsafe {
                path: shown,
                why: format!(
                    "has mode {:o}; another user can write it",
                    meta.mode() & 0o777
                ),
            });
        }
        let text = std::fs::read_to_string(path)
            .map_err(|error| PolicyError::Unreadable { path: shown, error })?;
        Self::parse(&text)
    }

    /// Decide a registration (design B4, checks 4–6). `stem` is the socket's
    /// file stem; `challenge` the bytes this broker sent.
    ///
    /// Returns the parsed registration, or the first check that refused.
    pub fn admit(
        &self,
        stem: &str,
        provider: &str,
        challenge: &[u8],
        registration: &str,
        signature: &str,
    ) -> Result<Registration, String> {
        if !valid_provider_id(provider) || provider != stem {
            return Err(format!(
                "registered as {provider:?} on the socket for {stem:?}; the id must equal the socket's name"
            ));
        }
        let enrolled = self.providers.get(provider).ok_or_else(|| {
            format!("provider {provider} is not enrolled in the broker policy (config/broker.toml)")
        })?;
        verify(enrolled, provider, challenge, registration, signature)?;
        let parsed: Registration = serde_json::from_str(registration)
            .map_err(|error| format!("registration does not parse: {error}"))?;
        if parsed.provider != provider {
            return Err(format!(
                "registration names provider {:?}, not {provider}",
                parsed.provider
            ));
        }
        check_tools(enrolled, provider, &parsed.tools)?;
        Ok(parsed)
    }

    /// Whether `provider` is enrolled under exactly `key`. For a provider's
    /// startup preflight; admission itself is [`Self::admit`].
    #[must_use]
    pub fn is_enrolled(&self, provider: &str, key: &VerifyingKey) -> bool {
        self.providers
            .get(provider)
            .is_some_and(|enrolled| enrolled.key == *key)
    }

    /// The key `provider` is enrolled under, if it is.
    #[must_use]
    pub fn enrolled_key(&self, provider: &str) -> Option<VerifyingKey> {
        self.providers.get(provider).map(|enrolled| enrolled.key)
    }

    /// Whether a connection admitted earlier under `key` may still serve
    /// `tool`: the provider is still enrolled under that same key, and may
    /// still offer the tool's grant. Checked on every call and listing, so a
    /// revocation reaches connections already established, not only the
    /// next registration.
    pub fn still_admits(
        &self,
        provider: &str,
        key: &VerifyingKey,
        tool: &ToolDescriptor,
    ) -> Result<(), String> {
        let enrolled = self
            .providers
            .get(provider)
            .filter(|enrolled| enrolled.key == *key)
            .ok_or_else(|| {
                format!(
                    "provider {provider} is no longer enrolled under the key it registered with"
                )
            })?;
        let grant = Grant::parse(&tool.grant)
            .ok_or_else(|| format!("{}: {:?} is not a grant", tool.name, tool.grant))?;
        if enrolled.may_offer.contains(&grant) {
            Ok(())
        } else {
            Err(format!(
                "provider {provider} may no longer offer `{}` capabilities such as {}",
                grant.as_str(),
                tool.name
            ))
        }
    }

    /// Whether `caller` holds `grant`.
    #[must_use]
    pub fn holds(&self, caller: &Caller, grant: Grant) -> bool {
        match caller {
            Caller::Local { harness_id } => {
                self.local.contains(&grant)
                    || harness_id
                        .as_ref()
                        .and_then(|id| self.harness.get(id))
                        .is_some_and(|held| held.contains(&grant))
            }
        }
    }

    /// Decide one call (design B5). The descriptor was admitted, so its grant
    /// parses; a word that somehow does not is refused, not permitted.
    pub fn authorize(&self, caller: &Caller, tool: &ToolDescriptor) -> Result<(), String> {
        let grant = Grant::parse(&tool.grant)
            .ok_or_else(|| format!("{}: {:?} is not a grant", tool.name, tool.grant))?;
        if self.holds(caller, grant) {
            Ok(())
        } else {
            Err(format!(
                "this harness does not hold the `{}` grant that {} requires; \
                 grant it under [callers] in config/broker.toml",
                grant.as_str(),
                tool.name
            ))
        }
    }
}

fn verify(
    enrolled: &EnrolledProvider,
    provider: &str,
    challenge: &[u8],
    registration: &str,
    signature: &str,
) -> Result<(), String> {
    let raw = b64_decode(signature).map_err(|error| format!("signature: {error}"))?;
    let signature = Signature::from_slice(&raw).map_err(|error| format!("signature: {error}"))?;
    enrolled
        .key
        .verify(&signed_bytes(challenge, registration), &signature)
        .map_err(|_| {
            format!("signature does not verify against provider {provider}'s enrolled key")
        })
}

fn check_tools(
    enrolled: &EnrolledProvider,
    provider: &str,
    tools: &[ToolDescriptor],
) -> Result<(), String> {
    if tools.len() > MAX_TOOLS_PER_PROVIDER {
        return Err(format!(
            "{} tools exceeds the {MAX_TOOLS_PER_PROVIDER} a provider may register",
            tools.len()
        ));
    }
    let mut seen = BTreeSet::new();
    for tool in tools {
        check_descriptor(tool)?;
        if !seen.insert(tool.name.as_str()) {
            return Err(format!("tool {} is registered twice", tool.name));
        }
        let grant = Grant::parse(&tool.grant).ok_or_else(|| {
            format!(
                "{}: {:?} is not a grant (observe, operate)",
                tool.name, tool.grant
            )
        })?;
        if !enrolled.may_offer.contains(&grant) {
            return Err(format!(
                "{}: provider {provider} may not offer a capability that requires `{}`",
                tool.name,
                grant.as_str()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use ed25519_dalek::{Signer, SigningKey};

    use super::*;
    use crate::wire::b64_encode;

    fn key() -> SigningKey {
        SigningKey::from_bytes(&[9; 32])
    }

    fn policy_text(may_offer: &str) -> String {
        format!(
            "[[provider]]\nid = \"listener\"\npublic_key = \"{}\"\nmay_offer = [{may_offer}]\n\n\
             [callers]\nlocal = [\"observe\"]\n\n[callers.harness.codex]\ngrants = [\"operate\"]\n",
            b64_encode(key().verifying_key().as_bytes())
        )
    }

    fn registration(grant: &str) -> String {
        serde_json::json!({
            "provider": "listener",
            "tools": [{"name": "status", "description": "d",
                       "input_schema": {"type": "object"}, "grant": grant}]
        })
        .to_string()
    }

    fn sign(challenge: &[u8], text: &str) -> String {
        b64_encode(&key().sign(&signed_bytes(challenge, text)).to_bytes())
    }

    #[test]
    fn an_enrolled_provider_with_a_valid_signature_is_admitted() {
        let policy = Policy::parse(&policy_text("\"observe\"")).expect("policy");
        let text = registration("observe");
        let admitted = policy
            .admit(
                "listener",
                "listener",
                &[1; 32],
                &text,
                &sign(&[1; 32], &text),
            )
            .expect("admitted");
        assert_eq!(admitted.tools[0].name, "status");
    }

    #[test]
    fn each_registration_check_refuses_by_name() {
        let policy = Policy::parse(&policy_text("\"observe\"")).expect("policy");
        let text = registration("observe");
        let good = sign(&[1; 32], &text);
        let cases = [
            policy.admit("other", "listener", &[1; 32], &text, &good),
            policy.admit("pool", "pool", &[1; 32], &text, &good),
            // Signed for another challenge: a replayed registration.
            policy.admit("listener", "listener", &[2; 32], &text, &good),
            policy.admit(
                "listener",
                "listener",
                &[1; 32],
                &registration("operate"),
                &good,
            ),
        ];
        let expected = [
            "socket's name",
            "not enrolled",
            "does not verify",
            "does not verify",
        ];
        for (outcome, says) in cases.into_iter().zip(expected) {
            let error = outcome.expect_err("refused");
            assert!(error.contains(says), "{error} should say {says}");
        }
    }

    #[test]
    fn a_grant_the_provider_may_not_offer_refuses_the_registration() {
        let policy = Policy::parse(&policy_text("\"observe\"")).expect("policy");
        for (grant, says) in [("operate", "may not offer"), ("root", "is not a grant")] {
            let text = registration(grant);
            let error = policy
                .admit(
                    "listener",
                    "listener",
                    &[1; 32],
                    &text,
                    &sign(&[1; 32], &text),
                )
                .expect_err("refused");
            assert!(error.contains(says), "{error} should say {says}");
        }
    }

    #[test]
    fn enrolment_is_by_id_and_exact_key() {
        let policy = Policy::parse(&policy_text("\"observe\"")).expect("policy");
        assert!(policy.is_enrolled("listener", &key().verifying_key()));
        let other = SigningKey::from_bytes(&[8; 32]).verifying_key();
        assert!(!policy.is_enrolled("listener", &other));
        assert!(!policy.is_enrolled("pool", &key().verifying_key()));
    }

    #[test]
    fn callers_hold_the_union_of_local_and_their_harness_grants() {
        let policy = Policy::parse(&policy_text("\"observe\"")).expect("policy");
        let anon = Caller::Local { harness_id: None };
        let codex = Caller::Local {
            harness_id: Some("codex".into()),
        };
        assert!(policy.holds(&anon, Grant::Observe));
        assert!(!policy.holds(&anon, Grant::Operate));
        assert!(policy.holds(&codex, Grant::Observe));
        assert!(policy.holds(&codex, Grant::Operate));
        assert!(
            !Policy::default().holds(&anon, Grant::Observe),
            "empty denies"
        );
    }

    #[test]
    fn an_unknown_word_or_a_bad_key_makes_the_file_invalid() {
        for text in [
            policy_text("\"root\""),
            "[callers]\nlocal = [\"all\"]\n".to_owned(),
            "[[provider]]\nid = \"listener\"\npublic_key = \"AAAA\"\n".to_owned(),
            "[[provider]]\nid = \"bad_id\"\npublic_key = \"AAAA\"\n".to_owned(),
            "unknown = 1\n".to_owned(),
            format!(
                "{}{}",
                policy_text("\"observe\""),
                policy_text("\"observe\"")
            ),
        ] {
            assert!(Policy::parse(&text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_policy_file_others_can_write_is_refused_and_a_missing_one_is_named() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("broker.toml");
        let uid = crate::socket::effective_uid();
        assert!(matches!(
            Policy::load(&path, uid),
            Err(PolicyError::Missing(_))
        ));
        std::fs::write(&path, policy_text("\"observe\"")).expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).expect("chmod");
        assert!(matches!(
            Policy::load(&path, uid),
            Err(PolicyError::Unsafe { .. })
        ));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        Policy::load(&path, uid).expect("loads");
        assert!(matches!(
            Policy::load(&path, uid.wrapping_add(1)),
            Err(PolicyError::Unsafe { .. })
        ));
    }
}
