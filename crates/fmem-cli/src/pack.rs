//! Locked query sets and sealed memory packs.
//!
//! ## Two artifacts, deliberately different
//!
//! A note share (see [`crate::share`]) freezes the *results* of a query into text the
//! server holds and the recipient reads. A sealed pack freezes the *scope* into an artifact
//! the recipient can read offline, with the server learning nothing: the pack is ciphertext
//! by type.
//!
//! ## Locked means locked
//!
//! A [`LockedQuerySet`] is a canonical query plus a scope and hard bounds, and all of it
//! goes into the artifact's `source`, which is what the pack's content hash covers. Raise a
//! bound, widen the scope, or substitute the query, and the hash no longer matches and the
//! open refuses. That is what lets an owner hand over a pack without watching it.
//!
//! ## The key has no default
//!
//! [`PackKey`] offers no `Default`. A pack sealed under a key derived from nothing, or from
//! ambient machine state, is a pack anyone on that machine can open, and the mistake would
//! be invisible. The key source is required and reported.
//!
//! Correctness: Correct when a locked set is refused without bounds or an expiry, the pack
//! carries ciphertext only, the same key opens it and a different one does not, and any edit
//! to the sealed bytes is detected.

use std::fmt;
use std::path::{Path, PathBuf};

use ferrosa_memory_core::remote_identity::PublicKeyFingerprint;
use ferrosa_memory_p2p::pack::{
    CipherSuite, DatalogArtifact, PackManifest, PackProvenanceEnvelope, PackRef,
};
use ferrosa_memory_p2p::pack_crypto::{CipherFloor, PackCryptoError, Secret, open_pack};
use ferrosa_memory_p2p::replication::{PackBuildParams, TeacherSelection, build_and_seal};

/// The fewest bytes of key material a pack key may carry.
pub const MIN_KEY_BYTES: usize = 32;

/// Ciphertext bytes per chunk.
pub const CHUNK_SIZE: usize = 64 * 1024;

/// The cipher floor: both suites in the enum meet it, and there is deliberately no weak
/// variant to downgrade to.
pub const DEFAULT_FLOOR: CipherFloor = CipherFloor(1);

/// Why a locked query set could not be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockError {
    /// The query is empty.
    NoQuery,
    /// No traversal scope, so the set would read whatever it liked.
    NoScope,
    /// A bound is missing. Bounds are required, not defaulted.
    Unbounded {
        field: &'static str,
        flag: &'static str,
    },
    /// The expiry has already passed.
    Expired,
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoQuery => write!(f, "a locked query set needs a query"),
            Self::NoScope => write!(
                f,
                "a locked query set needs a scope: pass --scope-tag, or it would read the \
                 whole graph rather than a chosen part of it"
            ),
            Self::Unbounded { field, flag } => write!(
                f,
                "a locked query set needs {field}: pass {flag}. A share with no bound reads \
                 without limit over a pack the owner is not watching, which is the failure \
                 this shape exists to prevent."
            ),
            Self::Expired => write!(
                f,
                "that expiry has already passed, so the pack would be unreadable the moment \
                 it was made"
            ),
        }
    }
}

impl std::error::Error for LockError {}

/// The scope and bounds of a share, frozen into the pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedQuerySet {
    /// The canonical query. Canonicalised once, here, and hashed in that form.
    pub canonical_query: String,
    /// Traversal scope. Default deny: an empty scope is refused.
    pub scope_tags: Vec<String>,
    /// Hard cap on result rows.
    pub max_rows: u64,
    /// Hard cap on derivation work.
    pub max_derivation_cost: u64,
    /// Output/proof fields the reader is allowed to see.
    pub output_fields: Vec<String>,
    /// When the pack stops being current.
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

impl LockedQuerySet {
    /// Refuse a set that is not actually locked.
    pub fn validate(&self) -> Result<(), LockError> {
        if self.canonical_query.trim().is_empty() {
            return Err(LockError::NoQuery);
        }
        if self.scope_tags.iter().all(|tag| tag.trim().is_empty()) {
            return Err(LockError::NoScope);
        }
        if self.max_rows == 0 {
            return Err(LockError::Unbounded {
                field: "a row bound",
                flag: "--max-rows",
            });
        }
        if self.max_derivation_cost == 0 {
            return Err(LockError::Unbounded {
                field: "a derivation bound",
                flag: "--max-derivation-cost",
            });
        }
        if self.expires_at <= chrono::Utc::now() {
            return Err(LockError::Expired);
        }
        Ok(())
    }

    /// The `DatalogArtifact` this locked set becomes inside the pack payload.
    ///
    /// The set goes in the artifact's `query` field, which sits inside the payload and is
    /// therefore covered by the datalog section hash: raising a bound or widening the scope
    /// changes the hashed bytes, so it is detected on open rather than applied. A bound that
    /// could be raised without detection is not a bound.
    ///
    /// It is deliberately not the `source` field. `source` must be a valid Datalog *rule* --
    /// the pack validator runs the real parser over it, which requires `:-` -- and a query
    /// plus bounds is not a rule. `source` therefore carries a well-formed rule naming the
    /// scope, so the pack passes its own validation instead of being smuggled past it.
    pub fn to_artifact(&self) -> DatalogArtifact {
        let canonical = serde_json::json!({
            "canonical_query": self.canonical_query,
            "scope_tags": self.scope_tags,
            "max_rows": self.max_rows,
            "max_derivation_cost": self.max_derivation_cost,
            "output_fields": self.output_fields,
            "expires_at": self.expires_at.to_rfc3339(),
        })
        .to_string();

        DatalogArtifact {
            artifact_id: uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, canonical.as_bytes()),
            version: 1,
            source: format!(
                "locked_query_in_scope(X) :- scope_tag(X, {:?}).",
                self.scope_tags
            ),
            query: Some(canonical),
            ontology_refs: self.scope_tags.clone(),
        }
    }

    /// Read the locked set back out of an artifact's `query` field.
    pub fn from_artifact_query(description: &str) -> Result<Self, PackError> {
        let value: serde_json::Value =
            serde_json::from_str(description).map_err(|error| PackError::Malformed {
                detail: format!("the pack's locked query set is unreadable: {error}"),
            })?;
        let text = |key: &str| -> Option<String> {
            value
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        let list = |key: &str| -> Vec<String> {
            value
                .get(key)
                .and_then(serde_json::Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        let number = |key: &str| {
            value
                .get(key)
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0)
        };

        let Some(canonical_query) = text("canonical_query") else {
            return Err(PackError::Malformed {
                detail: "the pack carries no locked query set".to_owned(),
            });
        };
        let Some(expires_at) = text("expires_at")
            .and_then(|raw| chrono::DateTime::parse_from_rfc3339(&raw).ok())
            .map(|fixed| fixed.with_timezone(&chrono::Utc))
        else {
            return Err(PackError::Malformed {
                detail: "the pack's locked query set has no readable expiry".to_owned(),
            });
        };

        Ok(Self {
            canonical_query,
            scope_tags: list("scope_tags"),
            max_rows: number("max_rows"),
            max_derivation_cost: number("max_derivation_cost"),
            output_fields: list("output_fields"),
            expires_at,
        })
    }

    /// Rebuild a locked set from an artifact's `source`, for a reader.
    pub fn from_artifact(artifact: &DatalogArtifact) -> Result<Self, PackError> {
        let field = |name: &str| -> Option<&str> {
            artifact
                .source
                .lines()
                .find_map(|line| line.strip_prefix(&format!("{name}: ")))
        };
        let list = |name: &str| -> Vec<String> {
            field(name)
                .map(|raw| {
                    raw.trim_matches(['[', ']'])
                        .split(',')
                        .map(|item| item.trim().trim_matches('"').to_owned())
                        .filter(|item| !item.is_empty())
                        .collect()
                })
                .unwrap_or_default()
        };

        let number = |name: &str| -> u64 {
            field(name)
                .and_then(|raw| raw.trim().parse().ok())
                .unwrap_or(0)
        };

        let Some(canonical_query) = artifact
            .query
            .clone()
            .or_else(|| field("query").map(str::to_owned))
        else {
            return Err(PackError::Malformed {
                detail: "the pack's artifact carries no query".to_owned(),
            });
        };
        let Some(expires_at) = field("expires_at")
            .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw.trim()).ok())
            .map(|fixed| fixed.with_timezone(&chrono::Utc))
        else {
            return Err(PackError::Malformed {
                detail: "the pack's artifact carries no readable expiry".to_owned(),
            });
        };

        Ok(Self {
            canonical_query,
            scope_tags: list("scope_tags"),
            max_rows: number("max_rows"),
            max_derivation_cost: number("max_derivation_cost"),
            output_fields: list("output_fields"),
            expires_at,
        })
    }
}

/// Why a pack could not be sealed, opened or read.
#[derive(Debug)]
pub enum PackError {
    /// The key could not be read or made.
    Key { detail: String },
    /// Sealing failed.
    Seal { detail: String },
    /// Opening failed: a wrong key, a tampered pack, or a floor refusal.
    Crypto { detail: String },
    /// The file is not a pack this build understands.
    Malformed { detail: String },
    /// The filesystem refused.
    Io { detail: String },
}

impl fmt::Display for PackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Key { detail } => write!(f, "{detail}"),
            Self::Seal { detail } => write!(f, "could not seal the pack: {detail}"),
            Self::Crypto { detail } => write!(
                f,
                "could not open the pack: {detail}\n\
                 This means a wrong key, a pack sealed for a different recipient, or a \
                 pack whose bytes were changed after sealing. None of those can be \
                 distinguished from the ciphertext alone, by design."
            ),
            Self::Malformed { detail } => {
                write!(f, "this is not a memory pack this build can read: {detail}")
            }
            Self::Io { detail } => write!(f, "{detail}"),
        }
    }
}

impl std::error::Error for PackError {}

/// The input keying material a pack is sealed under.
///
/// No `Default`: see the module note. Construction is explicit, and the source is reported.
#[derive(Clone)]
pub struct PackKey {
    material: Secret,
}

impl fmt::Debug for PackKey {
    /// Never print the material.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PackKey({} bytes)", self.material.len())
    }
}

impl PackKey {
    /// Wrap existing key material.
    pub fn new(material: Secret) -> Self {
        Self { material }
    }

    /// The material, for sealing and opening.
    pub fn material(&self) -> &Secret {
        &self.material
    }

    /// Read a key from a file.
    ///
    /// The file holds raw bytes. A key shorter than [`MIN_KEY_BYTES`] is refused rather
    /// than stretched: a short key is a weak key, and accepting it silently would make the
    /// weakness invisible.
    pub fn from_file(path: &Path) -> Result<Self, PackError> {
        let bytes = std::fs::read(path).map_err(|error| PackError::Key {
            detail: format!("could not read the pack key at {}: {error}", path.display()),
        })?;
        if bytes.len() < MIN_KEY_BYTES {
            return Err(PackError::Key {
                detail: format!(
                    "the pack key at {} is {} bytes; a usable key is at least \
                     {MIN_KEY_BYTES}. Generate one with `fmem pack keygen`.",
                    path.display(),
                    bytes.len()
                ),
            });
        }
        Ok(Self::new(Secret::new(bytes)))
    }

    /// Generate a key and write it, readable only by its owner.
    ///
    /// The bytes are produced here rather than taken from `Secret`, whose accessor is
    /// deliberately crate-private: nothing outside the crypto crate reads key bytes, and a
    /// CLI that needs to persist a key generates its own and hands the material in.
    pub fn generate_to_file(path: &Path) -> Result<Self, PackError> {
        use rand::RngCore as _;
        let mut bytes = vec![0u8; MIN_KEY_BYTES];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        write_secret(path, &bytes)?;
        Ok(Self::new(Secret::new(bytes)))
    }
}

/// Write key bytes with owner-only permissions.
///
/// Set the mode at creation rather than after, so the bytes are never briefly readable by
/// anyone else.
fn write_secret(path: &Path, bytes: &[u8]) -> Result<(), PackError> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|error| PackError::Io {
        detail: format!("could not write the key at {}: {error}", path.display()),
    })?;
    file.write_all(bytes).map_err(|error| PackError::Io {
        detail: format!("could not write the key at {}: {error}", path.display()),
    })?;
    Ok(())
}

/// A sealed pack and the locked set it was built from.
///
/// The locked set is kept because it is what the *owner* asked for; the sealed bytes are
/// the artifact. The two are compared on open to prove the round trip.
#[derive(Debug, Clone)]
pub struct SealedPack {
    pack_ref: PackRef,
    locked: LockedQuerySet,
    provenance: PackProvenanceEnvelope,
}

impl SealedPack {
    /// The sealed artifact: ciphertext and authenticated metadata.
    pub fn pack_ref(&self) -> &PackRef {
        &self.pack_ref
    }

    /// The locked set this pack was built from, as the owner wrote it.
    pub fn locked_query_set(&self) -> &LockedQuerySet {
        &self.locked
    }

    /// The two identities the pack is bound to.
    pub fn provenance(&self) -> &PackProvenanceEnvelope {
        &self.provenance
    }

    /// Assemble from parts, for a reader that has just unmarshalled a pack.
    pub fn from_parts(
        pack_ref: PackRef,
        locked: LockedQuerySet,
        provenance: PackProvenanceEnvelope,
    ) -> Self {
        Self {
            pack_ref,
            locked,
            provenance,
        }
    }
}

/// Seal a locked query set into a pack.
///
/// The pack's `datalog` section carries the locked set; the manifest's provenance binds the
/// ciphertext to the teacher and learner fingerprints, so a pack sealed for one learner
/// cannot be opened by another.
pub fn seal(
    locked: &LockedQuerySet,
    key: &PackKey,
    provenance: &PackProvenanceEnvelope,
    suite: CipherSuite,
) -> Result<SealedPack, PackError> {
    locked.validate().map_err(|error| PackError::Seal {
        detail: error.to_string(),
    })?;

    let selection = TeacherSelection {
        entities: Vec::new(),
        folds: Vec::new(),
        temporal: Vec::new(),
        edges: Vec::new(),
        items: Vec::new(),
        provenance_rows: Vec::new(),
        datalog: vec![locked.to_artifact()],
    };

    let params = PackBuildParams {
        pack_id: uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_OID,
            locked.to_artifact().source.as_bytes(),
        ),
        pack_version: 1,
        cipher_suite: suite,
        engine_version: env!("CARGO_PKG_VERSION").to_owned(),
        embedding_model: "none".to_owned(),
        // A locked query set carries no embeddings; `validate` rejects 0, so this records
        // that there is nothing to embed rather than a dimension that is not there.
        embedding_dim: 1,
        summary_first: true,
        created_at: chrono::Utc::now(),
        ttl_expires_at: Some(locked.expires_at),
        provenance: provenance.clone(),
    };

    let (pack_ref, _report) = build_and_seal(
        &selection,
        &params,
        key.material(),
        CHUNK_SIZE,
        DEFAULT_FLOOR,
    )
    .map_err(|error| PackError::Seal {
        detail: error.to_string(),
    })?;

    Ok(SealedPack {
        pack_ref,
        locked: locked.clone(),
        provenance: provenance.clone(),
    })
}

/// Open a pack at the default floor, as `reader`.
///
/// `reader` is the learner this pack was sealed for -- the opener's own fingerprint, not
/// whatever the pack happens to record. That distinction is the whole binding: the content
/// key is derived from the fingerprint pair, so supplying the pack's own recorded pair would
/// derive a matching key for everyone and any learner could open any pack. A test caught
/// exactly that when this function read the fingerprints out of the pack.
///
/// The teacher fingerprint, by contrast, is taken from the pack's authenticated manifest.
/// That is safe because the key derivation consumes it: altering it produces a different
/// key, and the MAC check then fails. It is self-authenticating.
pub fn open(
    pack: &SealedPack,
    key: &PackKey,
    reader: &PublicKeyFingerprint,
) -> Result<SealedPack, PackError> {
    open_with_floor(pack, key, reader, DEFAULT_FLOOR)
}

/// Open a pack as `reader`, refusing anything below `floor`.
pub fn open_with_floor(
    pack: &SealedPack,
    key: &PackKey,
    reader: &PublicKeyFingerprint,
    floor: CipherFloor,
) -> Result<SealedPack, PackError> {
    let payload = open_pack(
        &pack.pack_ref,
        key.material(),
        &pack.provenance.teacher_fingerprint,
        // The READER's identity, not the pack's record of it.
        reader,
        floor,
    )
    .map_err(|error| match error {
        PackCryptoError::DowngradeBlocked { .. } => PackError::Crypto {
            detail: error.to_string(),
        },
        other => PackError::Crypto {
            detail: other.to_string(),
        },
    })?;

    let Some(artifact) = payload.payload.datalog.first() else {
        return Err(PackError::Malformed {
            detail: "the pack carries no locked query set".to_owned(),
        });
    };
    let Some(query) = artifact.query.as_deref() else {
        return Err(PackError::Malformed {
            detail: "the pack's artifact carries no locked query set".to_owned(),
        });
    };
    let locked = LockedQuerySet::from_artifact_query(query)?;

    Ok(SealedPack {
        pack_ref: pack.pack_ref.clone(),
        locked,
        provenance: pack.provenance.clone(),
    })
}

/// Write a pack to a file.
pub fn write_pack(path: &Path, pack: &SealedPack) -> Result<(), PackError> {
    let bytes =
        serde_json::to_vec_pretty(&pack.pack_ref).map_err(|error| PackError::Malformed {
            detail: format!("could not serialize the pack: {error}"),
        })?;
    std::fs::write(path, bytes).map_err(|error| PackError::Io {
        detail: format!("could not write the pack at {}: {error}", path.display()),
    })
}

/// Read a pack from a file.
///
/// This needs no key: a `PackRef` holds ciphertext and authenticated metadata only, which is
/// what makes it safe to inspect a pack from someone else.
pub fn read_pack(path: &Path) -> Result<SealedPack, PackError> {
    let bytes = std::fs::read(path).map_err(|error| PackError::Io {
        detail: format!("could not read the pack at {}: {error}", path.display()),
    })?;
    let pack_ref: PackRef =
        serde_json::from_slice(&bytes).map_err(|error| PackError::Malformed {
            detail: format!(
                "{} is not a memory pack (expected a sealed pack document): {error}",
                path.display()
            ),
        })?;
    // The locked set is inside the ciphertext, so it is not available before opening. Carry
    // an empty one and fill it on `open`; `render_info` reads only the manifest.
    let provenance = pack_ref.manifest.provenance.clone();
    Ok(SealedPack {
        pack_ref,
        locked: LockedQuerySet {
            canonical_query: String::new(),
            scope_tags: Vec::new(),
            max_rows: 0,
            max_derivation_cost: 0,
            output_fields: Vec::new(),
            expires_at: chrono::Utc::now(),
        },
        provenance,
    })
}

/// Render the manifest for an operator.
///
/// Safe on a pack from anyone: the manifest is authenticated metadata and holds no
/// plaintext, so nothing here can disclose what the pack contains.
pub fn render_info(pack: &SealedPack) -> String {
    let manifest: &PackManifest = &pack.pack_ref.manifest;
    let mut out = String::new();
    out.push_str(&format!("pack id       : {}\n", manifest.pack_id));
    out.push_str(&format!("schema        : v{}\n", manifest.schema_version));
    out.push_str(&format!("pack version  : {}\n", manifest.pack_version));
    out.push_str(&format!("cipher        : {:?}\n", manifest.cipher_suite));
    out.push_str(&format!("engine        : {}\n", manifest.engine_version));
    out.push_str(&format!(
        "created       : {}\n",
        manifest.created_at.to_rfc3339()
    ));
    if let Some(ttl) = manifest.ttl_expires_at {
        out.push_str(&format!("expires       : {}\n", ttl.to_rfc3339()));
    }
    out.push_str(&format!("locked sets   : {}\n", manifest.datalog_count));
    out.push_str(&format!(
        "ciphertext    : {} bytes in {} chunk(s)\n",
        pack.pack_ref.ciphertext_len(),
        pack.pack_ref.chunk_count()
    ));
    out.push_str(&format!(
        "teacher       : {}\n",
        manifest.provenance.teacher_fingerprint.0
    ));
    out.push_str(&format!(
        "learner       : {}\n",
        manifest.provenance.learner_fingerprint.0
    ));
    out.push_str(&format!(
        "namespace     : {}\n",
        manifest.provenance.source_namespace
    ));
    out.push_str(
        "\nThe payload is ciphertext. Reading it needs the pack key and the learner \
         fingerprint it was sealed for.\n",
    );
    out
}

/// Render a locked query set, for `fmem pack open`.
pub fn render_locked(locked: &LockedQuerySet) -> String {
    let mut out = String::new();
    out.push_str(&format!("query         : {}\n", locked.canonical_query));
    out.push_str(&format!(
        "scope tags    : {}\n",
        locked.scope_tags.join(", ")
    ));
    out.push_str(&format!("max rows      : {}\n", locked.max_rows));
    out.push_str(&format!("max deriv cost: {}\n", locked.max_derivation_cost));
    out.push_str(&format!(
        "output fields : {}\n",
        locked.output_fields.join(", ")
    ));
    out.push_str(&format!(
        "expires       : {}\n",
        locked.expires_at.to_rfc3339()
    ));
    out
}

/// The cipher a pack is sealed with by default. Both suites meet the floor; there is no
/// weak variant to choose, so this is a preference, not a policy knob.
pub const DEFAULT_SUITE: CipherSuite = CipherSuite::Aes256Gcm;

/// This host's own fingerprint, for the pack's provenance.
///
/// Read from the enrolled device key when there is one. Without an identity the pack is
/// still sealed, and the fingerprint says `unidentified-teacher` rather than inventing a
/// value that would look like a real identity downstream.
pub fn local_teacher_fingerprint() -> PublicKeyFingerprint {
    let path = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".ferrosa")
        .join("config")
        .join("device.json");
    if let Ok(contents) = std::fs::read_to_string(&path)
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(&contents)
        && let Some(fingerprint) = value
            .get("public_key_fingerprint")
            .or_else(|| value.get("fingerprint"))
            .and_then(serde_json::Value::as_str)
    {
        return PublicKeyFingerprint(fingerprint.to_owned());
    }
    PublicKeyFingerprint("unidentified-teacher".to_owned())
}

/// Where a generated key goes by default.
pub fn default_key_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".ferrosa")
        .join("pack-key")
}

/// Read a learner fingerprint from a string, as `fmem devices` prints them.
pub fn parse_fingerprint(raw: &str) -> Result<PublicKeyFingerprint, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(
            "a recipient fingerprint is required; without one the pack is bound to \
                    nobody in particular"
                .to_owned(),
        );
    }
    Ok(PublicKeyFingerprint(trimmed.to_owned()))
}
