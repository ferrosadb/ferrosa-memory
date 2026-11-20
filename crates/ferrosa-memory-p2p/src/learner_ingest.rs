//! MAAS-T-27 — learner-side pack ingest: verify → atomic+idempotent apply →
//! provenance + TTL.
//!
//! This module takes a host-side [`PackRef`] plus the shared keying material and
//! peer fingerprints, then:
//!
//! 1. **Verifies the whole pack via AEAD before any plaintext parse**
//!    (MR-P2P-10). [`crate::pack_crypto::open_pack`] decrypts and tag-checks
//!    every chunk first; only then is the plaintext deserialized.
//! 2. **Validates every field at the boundary** (MR-P2P-14): size/counts/edge
//!    closure/embedding-dim/finiteness/TTL — all via [`KnowledgePack::validate`]
//!    plus the replay/version checks here. No `unwrap`/`expect`/indexing on
//!    untrusted bytes.
//! 3. **Applies as a single atomic unit** (MR-P2P-11, GAP-20) by
//!    **stage-then-flip**: [`PackApplyStore::stage`] writes the whole pack
//!    somewhere invisible, and [`PackApplyStore::flip`] makes it visible in ONE
//!    transition. A failure or crash at any point before that transition
//!    leaves nothing applied. See "Atomicity" below.
//! 4. **Idempotent, monotone versions** (MR-P2P-12). An older version is
//!    rejected; the same version is a no-op only if its content digest matches
//!    what was applied, and a [`IngestError::VersionConflict`] otherwise
//!    (GAP-19). The flip is a compare-and-set on the applied version, so
//!    concurrent applies can never move it backwards; the loser is told
//!    ([`IngestError::Superseded`], GAP-18).
//! 5. **Commits provenance + UTC-anchored TTL in the same atomic unit**
//!    (MR-P2P-13). The sender identity is **channel-attested** — taken from the
//!    `attested_*` fingerprints the caller supplies (from the secure channel /
//!    T-29 DTLS vouch), **never** from the pack's self-claimed provenance.
//!
//! # Atomicity
//!
//! The production store is [`crate::learner_store::StoragePackApplyStore`],
//! backed by Ferrosa Memory's own tables (migration 077). A pack is staged as
//! rows readers cannot see, keyed by `(pack_id, pack_version,
//! content_digest)`, and made visible by one LWT on a per-pack applied
//! pointer that readers resolve through, conditional on the version the
//! writer read. Staging that can no longer be flipped is removed on the next
//! touch of the pack and when the store opens.
//!
//! The directory of `applied-*.json` files earlier builds wrote is no longer
//! written; [`crate::learner_store::import_legacy_dir`] imports it.

// Fail-loud on untrusted input. Tests may use unwrap/expect on known-good
// fixtures (the denies guard production paths handling untrusted bytes).
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::indexing_slicing)]
#![deny(clippy::panic)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic
    )
)]

use ferrosa_memory_core::remote_identity::{ContentHash, PublicKeyFingerprint};
use ferrosa_memory_core::remotes::types::MemoryProvenance;
use ferrosa_memory_core::types::{EntityEntry, FoldEntry, TemporalEvent, TypedEdge};
use uuid::Uuid;

use crate::pack::{KnowledgePack, PackError, PackRef};
use crate::pack_crypto::{CipherFloor, PackCryptoError, Secret, open_pack};

/// Channel-attested sender identity (MR-P2P-13).
///
/// These fingerprints come from the secure transport / DTLS vouch (T-29) —
/// **not** from the pack's self-claimed provenance. The learner trusts these,
/// not `pack.manifest.provenance.*`. The ingest path cross-checks that the
/// pack was *sealed for* this learner and *by* this teacher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelAttestation {
    /// Teacher fingerprint as attested by the channel.
    pub attested_teacher: PublicKeyFingerprint,
    /// This learner's own fingerprint as attested by the channel.
    pub attested_learner: PublicKeyFingerprint,
    /// Remote id this channel maps to (for provenance rows).
    pub remote_id: Uuid,
}

/// The last-applied version record for a pack, used for replay defense.
///
/// `content_digest` is [`StagedPack::content_digest`] of the rows that version
/// applied. It is what tells a harmless re-send of the same version apart from
/// a different pack reusing an applied version number (GAP-19).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedVersion {
    pub pack_id: Uuid,
    pub pack_version: u64,
    pub content_digest: ContentHash,
}

impl AppliedVersion {
    /// The record a store keeps once `staged` is applied.
    pub fn of(staged: &StagedPack) -> Result<Self, IngestError> {
        Ok(Self {
            pack_id: staged.pack_id,
            pack_version: staged.pack_version,
            content_digest: staged.content_digest()?,
        })
    }
}

/// Errors from the learner ingest path. All fail-closed.
#[derive(Debug, thiserror::Error)]
pub enum IngestError {
    #[error("crypto verification failed: {0}")]
    Crypto(#[from] PackCryptoError),

    #[error("pack validation failed: {0}")]
    Pack(#[from] PackError),

    #[error(
        "channel attestation mismatch: pack sealed for ({pack_teacher}, {pack_learner}) but \
         channel attests ({chan_teacher}, {chan_learner})"
    )]
    AttestationMismatch {
        pack_teacher: String,
        pack_learner: String,
        chan_teacher: String,
        chan_learner: String,
    },

    #[error(
        "replay rejected: pack {pack_id} version {incoming} is not newer than applied {applied}"
    )]
    ReplayRejected {
        pack_id: Uuid,
        incoming: u64,
        applied: u64,
    },

    #[error(
        "version conflict: pack {pack_id} version {version} is already applied with content \
         {applied_digest}, but the incoming pack has content {incoming_digest}"
    )]
    VersionConflict {
        pack_id: Uuid,
        version: u64,
        applied_digest: ContentHash,
        incoming_digest: ContentHash,
    },

    #[error(
        "apply lost a race: pack {pack_id} version {incoming} was not applied because version \
         {applied} was committed concurrently"
    )]
    Superseded {
        pack_id: Uuid,
        incoming: u64,
        applied: u64,
    },

    #[error(
        "pack {pack_id} carries {items} teaching item(s) and {datalog} Datalog artifact(s); \
         this ingest path cannot apply either, so the pack is refused (nothing applied)"
    )]
    UnappliableSections {
        pack_id: Uuid,
        items: usize,
        datalog: usize,
    },

    #[error("content digest failed (nothing applied): {0}")]
    Digest(String),

    #[error("staging failed (nothing applied): {0}")]
    StagingFailed(String),

    #[error("flip failed mid-apply (resumable re-apply required): {0}")]
    FlipFailed(String),
}

/// Outcome of a successful ingest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestOutcome {
    pub pack_id: Uuid,
    pub pack_version: u64,
    pub entities_applied: usize,
    pub folds_applied: usize,
    pub temporal_applied: usize,
    pub edges_applied: usize,
    pub provenance_rows: usize,
    /// True if this exact pack (same id, version and content digest) was
    /// already applied and the call was a no-op. Every `*_applied` count is
    /// then 0: nothing was written by this call.
    pub idempotent_noop: bool,
}

/// What a [`PackApplyStore::flip`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlipOutcome {
    /// The staged version is now the applied one.
    Applied,
    /// The conditional flip did not commit: `current`, a version at least as
    /// new as the staged one, was already applied (possibly by a concurrent
    /// apply that won the race). Nothing of the staged pack became visible.
    NotApplied { current: AppliedVersion },
}

/// The apply seam (MR-P2P-11). A learner store that supports stage-then-flip.
///
/// Implementers stage all rows for `(pack_id, pack_version)`, then make them
/// visible in a single `flip`; a test mock can fail at a chosen step to prove
/// "nothing applied on interrupt".
///
/// All writes are idempotent upsert-by-PK (MR-P2P-12).
pub trait PackApplyStore {
    /// Return the last-applied version of `pack_id` and the content digest of
    /// what it applied, if any. Used for replay and same-version conflict
    /// defense.
    fn last_applied(
        &self,
        pack_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<AppliedVersion>>> + Send;

    /// Stage all rows for one pack version. MUST NOT make anything visible.
    /// Returning an error here means **nothing applied**. Concurrent stages of
    /// different versions, or of different content under one version, MUST
    /// NOT overwrite each other.
    fn stage(
        &self,
        staged: &StagedPack,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Make the staged pack visible AND record provenance + TTL + applied
    /// version in the same unit — **conditionally** (GAP-18).
    ///
    /// Visibility changes in ONE atomic step (GAP-20): an error or crash
    /// before it leaves nothing of the pack visible, and after it all of it.
    /// Writing rows one by one inside `flip` does not meet this contract.
    ///
    /// The flip is a compare-and-set on the applied version: it commits only
    /// if no version `>= staged.pack_version` is applied, checked atomically
    /// with the commit (an LWT `IF`, an exclusive create, or equivalent). When
    /// the condition fails it returns [`FlipOutcome::NotApplied`] with the
    /// record that won, and changes nothing. The applied version is therefore
    /// monotone however many applies race; a read-then-write flip is a bug.
    fn flip(
        &self,
        staged: &StagedPack,
    ) -> impl std::future::Future<Output = anyhow::Result<FlipOutcome>> + Send;
}

/// The set of rows to apply for one pack, plus provenance + TTL + version.
///
/// Provenance and TTL travel *with* the staged rows so the flip commits them in
/// the same unit (MR-P2P-13).
///
/// No `PartialEq`: core payload component types do not implement it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StagedPack {
    pub pack_id: Uuid,
    pub pack_version: u64,
    pub entities: Vec<EntityEntry>,
    pub folds: Vec<FoldEntry>,
    pub temporal: Vec<TemporalEvent>,
    pub edges: Vec<TypedEdge>,
    pub provenance: Vec<MemoryProvenance>,
    /// UTC-anchored TTL committed alongside the rows.
    pub ttl_expires_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Channel-attested remote id (sender identity is channel-attested).
    pub remote_id: Uuid,
}

impl StagedPack {
    /// SHA-256 over the canonical JSON of everything this pack applies.
    ///
    /// Computed from the staged unit itself, not from the ciphertext (a re-seal
    /// of the same plaintext uses fresh nonces), so a store can recompute it
    /// from what it persisted rather than storing it separately.
    pub fn content_digest(&self) -> Result<ContentHash, IngestError> {
        ContentHash::sha256_json(self).map_err(|e| IngestError::Digest(e.to_string()))
    }
}

/// Ingest a pack end-to-end. The single entry point for T-27.
///
/// Order is security-critical:
/// 1. AEAD-open (verify-before-parse, MR-P2P-10),
/// 2. structural validation (already done inside `open_pack`; re-checked),
/// 3. channel-attestation cross-check (MR-P2P-13),
/// 4. replay/version check (MR-P2P-12),
/// 5. stage,
/// 6. flip (atomic unit: rows + provenance + TTL, MR-P2P-11/13).
pub async fn ingest_pack<S: PackApplyStore>(
    store: &S,
    pack_ref: &PackRef,
    ikm: &Secret,
    attestation: &ChannelAttestation,
    floor: CipherFloor,
) -> Result<IngestOutcome, IngestError> {
    let pack = open_attested(pack_ref, ikm, attestation, floor)?;
    refuse_unappliable_sections(&pack)?;

    // Build the staged unit. Provenance rows carry the channel-attested
    // remote_id (sender identity is channel-attested, MR-P2P-13).
    let staged = build_staged(&pack, attestation);
    apply_staged(store, &staged).await
}

/// Steps (4)–(6) of [`ingest_pack`] for a unit that is already verified:
/// replay/version check, stage, conditional flip.
///
/// Also the import path for packs the directory store applied before the
/// database store existed ([`crate::learner_store::import_legacy_dir`]), so an
/// import follows exactly the rules a received pack does.
pub async fn apply_staged<S: PackApplyStore>(
    store: &S,
    staged: &StagedPack,
) -> Result<IngestOutcome, IngestError> {
    let digest = staged.content_digest()?;

    // (4) Replay defense (MR-P2P-12): an older version is rejected; the same
    // version is a no-op only when its content is identical (GAP-19).
    let applied = store
        .last_applied(staged.pack_id)
        .await
        .map_err(|e| IngestError::StagingFailed(format!("version lookup: {e}")))?;
    if let Some(applied) = applied
        && let Some(noop) = check_against_applied(staged, &digest, &applied)?
    {
        return Ok(noop);
    }

    // (5) Stage. Failure here ⇒ nothing applied (MR-P2P-11).
    store
        .stage(staged)
        .await
        .map_err(|e| IngestError::StagingFailed(e.to_string()))?;

    // (6) Flip: rows + provenance + TTL committed as one unit, conditional on
    // nothing at least as new having been applied meanwhile (GAP-18).
    let flipped = store
        .flip(staged)
        .await
        .map_err(|e| IngestError::FlipFailed(e.to_string()))?;
    match flipped {
        FlipOutcome::Applied => Ok(applied_outcome(staged)),
        FlipOutcome::NotApplied { current } => resolve_lost_flip(staged, &digest, &current),
    }
}

/// Refuse a pack carrying sections this path has no way to apply.
///
/// [`StagedPack`] holds entities, folds, temporal events, edges and
/// provenance. Teaching items need the learner policy (activate, stub,
/// quarantine, …) that this path does not run, and Datalog artifacts are
/// inactive on receipt until an approval path that does not exist yet
/// activates them. Dropping either while reporting the pack applied would be a
/// silent partial apply, so the whole pack is refused instead.
fn refuse_unappliable_sections(pack: &KnowledgePack) -> Result<(), IngestError> {
    let (items, datalog) = (pack.payload.items.len(), pack.payload.datalog.len());
    if items == 0 && datalog == 0 {
        return Ok(());
    }
    Err(IngestError::UnappliableSections {
        pack_id: pack.manifest.pack_id,
        items,
        datalog,
    })
}

/// Steps (1)–(3): AEAD-open, validate, and cross-check the attested peers.
fn open_attested(
    pack_ref: &PackRef,
    ikm: &Secret,
    attestation: &ChannelAttestation,
    floor: CipherFloor,
) -> Result<KnowledgePack, IngestError> {
    // (1)+(2) AEAD-verify the whole pack BEFORE any plaintext parse (and reject
    // any sub-floor cipher — downgrade — inside open_pack), then re-validate the
    // recovered plaintext's structural invariants.
    let pack = open_pack(
        pack_ref,
        ikm,
        &attestation.attested_teacher,
        &attestation.attested_learner,
        floor,
    )?;
    pack.validate()?;

    // (3) Sender identity is channel-attested, NOT pack-claimed. Cross-check
    // that the pack was sealed by/for the attested peers. (open_pack already
    // guarantees the *key* matched the attested fingerprints — every tag
    // verified — so this is a defense-in-depth equality check on the claimed
    // provenance to catch a pack whose self-claim disagrees with the channel.)
    let prov = &pack.manifest.provenance;
    if prov.teacher_fingerprint != attestation.attested_teacher
        || prov.learner_fingerprint != attestation.attested_learner
    {
        return Err(IngestError::AttestationMismatch {
            pack_teacher: prov.teacher_fingerprint.0.clone(),
            pack_learner: prov.learner_fingerprint.0.clone(),
            chan_teacher: attestation.attested_teacher.0.clone(),
            chan_learner: attestation.attested_learner.0.clone(),
        });
    }

    Ok(pack)
}

/// The outcome of a flip that committed `staged`.
fn applied_outcome(staged: &StagedPack) -> IngestOutcome {
    IngestOutcome {
        pack_id: staged.pack_id,
        pack_version: staged.pack_version,
        entities_applied: staged.entities.len(),
        folds_applied: staged.folds.len(),
        temporal_applied: staged.temporal.len(),
        edges_applied: staged.edges.len(),
        provenance_rows: staged.provenance.len(),
        idempotent_noop: false,
    }
}

/// A conditional flip refused to commit because `current` was applied first.
///
/// A newer version winning is reported as [`IngestError::Superseded`]; the
/// same version winning is the GAP-19 comparison (no-op or conflict). A store
/// that refuses a flip over an OLDER version broke the [`PackApplyStore::flip`]
/// contract, which is reported rather than treated as success.
fn resolve_lost_flip(
    staged: &StagedPack,
    digest: &ContentHash,
    current: &AppliedVersion,
) -> Result<IngestOutcome, IngestError> {
    match current.pack_version.cmp(&staged.pack_version) {
        std::cmp::Ordering::Greater => Err(IngestError::Superseded {
            pack_id: staged.pack_id,
            incoming: staged.pack_version,
            applied: current.pack_version,
        }),
        std::cmp::Ordering::Equal => match check_against_applied(staged, digest, current)? {
            Some(noop) => Ok(noop),
            None => Err(IngestError::FlipFailed(
                "same-version comparison asked to proceed".into(),
            )),
        },
        std::cmp::Ordering::Less => Err(IngestError::FlipFailed(format!(
            "store refused v{} although only v{} is applied (flip contract violated)",
            staged.pack_version, current.pack_version
        ))),
    }
}

/// Compare an incoming pack against the version already applied.
///
/// - older → [`IngestError::ReplayRejected`];
/// - same version, same digest → `Some(no-op outcome)` with zero counts;
/// - same version, different digest → [`IngestError::VersionConflict`];
/// - newer → `None`: proceed to apply.
fn check_against_applied(
    staged: &StagedPack,
    digest: &ContentHash,
    applied: &AppliedVersion,
) -> Result<Option<IngestOutcome>, IngestError> {
    match staged.pack_version.cmp(&applied.pack_version) {
        std::cmp::Ordering::Less => Err(IngestError::ReplayRejected {
            pack_id: staged.pack_id,
            incoming: staged.pack_version,
            applied: applied.pack_version,
        }),
        std::cmp::Ordering::Equal if *digest == applied.content_digest => Ok(Some(IngestOutcome {
            pack_id: staged.pack_id,
            pack_version: staged.pack_version,
            entities_applied: 0,
            folds_applied: 0,
            temporal_applied: 0,
            edges_applied: 0,
            provenance_rows: 0,
            idempotent_noop: true,
        })),
        std::cmp::Ordering::Equal => Err(IngestError::VersionConflict {
            pack_id: staged.pack_id,
            version: staged.pack_version,
            applied_digest: applied.content_digest.clone(),
            incoming_digest: digest.clone(),
        }),
        std::cmp::Ordering::Greater => Ok(None),
    }
}

/// Build the staged unit from a verified pack + channel attestation.
fn build_staged(pack: &KnowledgePack, attestation: &ChannelAttestation) -> StagedPack {
    // Provenance rows: prefer the pack's declared provenance rows but stamp the
    // channel-attested remote_id onto each (sender identity is channel-attested).
    let provenance: Vec<MemoryProvenance> = pack
        .payload
        .provenance_rows
        .iter()
        .map(|p| MemoryProvenance {
            remote_id: attestation.remote_id,
            ..p.clone()
        })
        .collect();

    StagedPack {
        pack_id: pack.manifest.pack_id,
        pack_version: pack.manifest.pack_version,
        entities: pack.payload.entities.clone(),
        folds: pack.payload.folds.clone(),
        temporal: pack.payload.temporal.clone(),
        edges: pack.payload.edges.clone(),
        provenance,
        ttl_expires_at: pack.manifest.ttl_expires_at,
        remote_id: attestation.remote_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::{
        CipherSuite, PACK_SCHEMA_VERSION, PackManifest, PackPayload, PackProvenanceEnvelope,
    };
    use crate::pack_crypto::seal_pack;
    use ferrosa_memory_core::remote_identity::{InstanceId, InstanceSigningIdentity};
    use ferrosa_memory_core::types::MemoryState;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn fp(seed: u128) -> PublicKeyFingerprint {
        InstanceSigningIdentity::generate(InstanceId(id(seed)))
            .public_identity()
            .public_key_fingerprint
    }

    fn entity(n: u128) -> EntityEntry {
        EntityEntry {
            tenant_id: id(99),
            entity_id: id(n),
            session_id: id(1),
            entity_name: format!("e{n}"),
            entity_type: "concept".into(),
            context_snippet: "ctx".into(),
            confidence: 0.9,
            state: MemoryState::Active,
            created_at: chrono::Utc::now(),
            ..Default::default()
        }
    }

    fn provenance_row(n: u128) -> MemoryProvenance {
        MemoryProvenance {
            provenance_id: id(n + 5000),
            local_entity_id: id(n),
            remote_id: id(0), // will be overwritten by channel attestation
            packet_id: id(1000),
            item_id: id(n + 6000),
            content_hash: ContentHash("ch".into()),
            signature_hash: ContentHash("sh".into()),
            imported_at: chrono::Utc::now(),
        }
    }

    /// Build a sealed pack for (teacher, learner) with a given version.
    fn sealed_pack(
        teacher: &PublicKeyFingerprint,
        learner: &PublicKeyFingerprint,
        ikm: &Secret,
        version: u64,
    ) -> PackRef {
        sealed_pack_with(teacher, learner, ikm, version, vec![entity(1), entity(2)])
    }

    /// Build a sealed pack for (teacher, learner) carrying `entities`.
    fn sealed_pack_with(
        teacher: &PublicKeyFingerprint,
        learner: &PublicKeyFingerprint,
        ikm: &Secret,
        version: u64,
        entities: Vec<EntityEntry>,
    ) -> PackRef {
        let payload = PackPayload {
            entities,
            folds: vec![],
            temporal: vec![],
            edges: vec![],
            items: vec![],
            provenance_rows: vec![provenance_row(1), provenance_row(2)],
            datalog: vec![],
        };
        seal_payload(teacher, learner, ikm, version, payload)
    }

    /// Seal `payload` as version `version` of pack 1000, with a manifest
    /// whose counts and hashes describe it.
    fn seal_payload(
        teacher: &PublicKeyFingerprint,
        learner: &PublicKeyFingerprint,
        ikm: &Secret,
        version: u64,
        payload: PackPayload,
    ) -> PackRef {
        let created = chrono::Utc::now();
        let manifest = PackManifest {
            pack_id: id(1000),
            schema_version: PACK_SCHEMA_VERSION,
            pack_version: version,
            declared_size_bytes: 4096,
            entity_count: payload.entities.len() as u64,
            fold_count: payload.folds.len() as u64,
            temporal_count: payload.temporal.len() as u64,
            edge_count: payload.edges.len() as u64,
            item_count: payload.items.len() as u64,
            datalog_count: payload.datalog.len() as u64,
            entities_hash: ContentHash::sha256_json(&payload.entities)
                .unwrap_or(ContentHash(String::new())),
            folds_hash: ContentHash::sha256_json(&payload.folds)
                .unwrap_or(ContentHash(String::new())),
            temporal_hash: ContentHash::sha256_json(&payload.temporal)
                .unwrap_or(ContentHash(String::new())),
            edges_hash: ContentHash::sha256_json(&payload.edges)
                .unwrap_or(ContentHash(String::new())),
            items_hash: ContentHash::sha256_json(&payload.items)
                .unwrap_or(ContentHash(String::new())),
            datalog_hash: ContentHash::sha256_json(&payload.datalog)
                .unwrap_or(ContentHash(String::new())),
            chunk_macs: vec![],
            pack_mac: None,
            cipher_suite: CipherSuite::Aes256Gcm,
            engine_version: "ferrosa-test".into(),
            embedding_model: "test".into(),
            embedding_dim: 4,
            provenance: PackProvenanceEnvelope {
                teacher_instance_id: InstanceId(id(2)),
                teacher_fingerprint: teacher.clone(),
                learner_fingerprint: learner.clone(),
                request_id: None,
                source_namespace: "ns".into(),
            },
            created_at: created,
            ttl_expires_at: Some(created + chrono::Duration::hours(1)),
            summary_first: false,
        };
        let pack = KnowledgePack { manifest, payload };
        seal_pack(&pack, ikm, teacher, learner, 32, CipherFloor::default()).expect("seal")
    }

    /// In-memory apply store with controllable failure points.
    #[derive(Default)]
    struct MockStore {
        applied_versions: Mutex<HashMap<Uuid, AppliedVersion>>,
        committed_entities: Mutex<Vec<EntityEntry>>,
        committed_provenance: Mutex<Vec<MemoryProvenance>>,
        committed_ttl: Mutex<Option<chrono::DateTime<chrono::Utc>>>,
        fail_stage: bool,
        /// Fail the flip after this many entity writes (simulate interrupt).
        fail_flip_after: Option<usize>,
        flip_calls: AtomicUsize,
    }

    impl PackApplyStore for MockStore {
        async fn last_applied(&self, pack_id: Uuid) -> anyhow::Result<Option<AppliedVersion>> {
            Ok(self
                .applied_versions
                .lock()
                .map_err(|_| anyhow::anyhow!("poisoned"))?
                .get(&pack_id)
                .cloned())
        }

        async fn stage(&self, _staged: &StagedPack) -> anyhow::Result<()> {
            if self.fail_stage {
                anyhow::bail!("staging blew up");
            }
            Ok(())
        }

        async fn flip(&self, staged: &StagedPack) -> anyhow::Result<FlipOutcome> {
            self.flip_calls.fetch_add(1, Ordering::SeqCst);
            // The version guard is held for the whole flip: check and commit
            // are one step, as the trait contract requires.
            let mut versions = self
                .applied_versions
                .lock()
                .map_err(|_| anyhow::anyhow!("poisoned"))?;
            if let Some(current) = versions.get(&staged.pack_id)
                && current.pack_version >= staged.pack_version
            {
                return Ok(FlipOutcome::NotApplied {
                    current: current.clone(),
                });
            }
            // Apply entities one-by-one; optionally fail mid-way to simulate an
            // interrupt. Because we only record applied_version at the END, a
            // mid-flip failure leaves nothing "committed" from the caller's POV.
            let mut staged_entities = Vec::new();
            for (i, e) in staged.entities.iter().enumerate() {
                if let Some(limit) = self.fail_flip_after
                    && i >= limit
                {
                    anyhow::bail!("flip interrupted after {limit} entities");
                }
                staged_entities.push(e.clone());
            }
            // Commit only on full success (the "flip" is the single visible
            // transition). Idempotent upsert-by-PK: replace existing rows.
            {
                let mut ents = self
                    .committed_entities
                    .lock()
                    .map_err(|_| anyhow::anyhow!("poisoned"))?;
                for e in staged_entities {
                    if let Some(pos) = ents
                        .iter()
                        .position(|x| x.entity_id == e.entity_id && x.session_id == e.session_id)
                    {
                        if let Some(slot) = ents.get_mut(pos) {
                            *slot = e;
                        }
                    } else {
                        ents.push(e);
                    }
                }
            }
            *self
                .committed_provenance
                .lock()
                .map_err(|_| anyhow::anyhow!("poisoned"))? = staged.provenance.clone();
            *self
                .committed_ttl
                .lock()
                .map_err(|_| anyhow::anyhow!("poisoned"))? = staged.ttl_expires_at;
            versions.insert(staged.pack_id, AppliedVersion::of(staged)?);
            Ok(FlipOutcome::Applied)
        }
    }

    fn attestation(
        teacher: &PublicKeyFingerprint,
        learner: &PublicKeyFingerprint,
    ) -> ChannelAttestation {
        ChannelAttestation {
            attested_teacher: teacher.clone(),
            attested_learner: learner.clone(),
            remote_id: id(42),
        }
    }

    // MT-P2P-13 — provenance + TTL committed atomically; sender channel-attested.
    #[tokio::test]
    async fn mt_p2p_13_provenance_and_ttl_committed_atomically_with_attested_sender() {
        let t = fp(10);
        let l = fp(11);
        let ikm = Secret::random(32);
        let pack_ref = sealed_pack(&t, &l, &ikm, 1);
        let store = MockStore::default();
        let att = attestation(&t, &l);

        let outcome = ingest_pack(&store, &pack_ref, &ikm, &att, CipherFloor::default())
            .await
            .expect("ingest");
        assert_eq!(outcome.entities_applied, 2);
        assert_eq!(outcome.provenance_rows, 2);

        // TTL committed.
        assert!(store.committed_ttl.lock().unwrap().is_some());
        // Provenance rows carry the channel-attested remote_id, NOT pack-claimed.
        let prov = store.committed_provenance.lock().unwrap();
        assert_eq!(prov.len(), 2);
        for p in prov.iter() {
            assert_eq!(p.remote_id, id(42), "remote_id must be channel-attested");
        }
    }

    // MT-P2P-10 — flip ciphertext/tag bits ⇒ reject, no partial apply.
    #[tokio::test]
    async fn mt_p2p_10_tampered_ciphertext_rejected_no_partial_apply() {
        let t = fp(10);
        let l = fp(11);
        let ikm = Secret::random(32);
        let mut pack_ref = sealed_pack(&t, &l, &ikm, 1);
        // Flip a bit in the first chunk's ciphertext.
        if let Some(chunk) = pack_ref.chunks.get_mut(0)
            && let Some(byte) = chunk.ciphertext.get_mut(0)
        {
            *byte ^= 0xff;
        }
        let store = MockStore::default();
        let att = attestation(&t, &l);

        let err = ingest_pack(&store, &pack_ref, &ikm, &att, CipherFloor::default())
            .await
            .unwrap_err();
        assert!(matches!(err, IngestError::Crypto(PackCryptoError::Decrypt)));
        // Nothing applied.
        assert!(store.committed_entities.lock().unwrap().is_empty());
        assert!(store.committed_provenance.lock().unwrap().is_empty());
        assert_eq!(store.flip_calls.load(Ordering::SeqCst), 0);
    }

    // MT-P2P-11 — interrupt mid-apply ⇒ nothing applied.
    #[tokio::test]
    async fn mt_p2p_11_interrupt_mid_flip_applies_nothing() {
        let t = fp(10);
        let l = fp(11);
        let ikm = Secret::random(32);
        let pack_ref = sealed_pack(&t, &l, &ikm, 1);
        let store = MockStore {
            fail_flip_after: Some(1), // fail after first entity
            ..Default::default()
        };
        let att = attestation(&t, &l);

        let err = ingest_pack(&store, &pack_ref, &ikm, &att, CipherFloor::default())
            .await
            .unwrap_err();
        assert!(matches!(err, IngestError::FlipFailed(_)));
        // The flip aborted before committing — nothing visible, no version set.
        assert!(store.committed_entities.lock().unwrap().is_empty());
        assert!(store.last_applied(id(1000)).await.unwrap().is_none());
    }

    // MT-P2P-12 — apply twice == once; older-version replay rejected.
    #[tokio::test]
    async fn mt_p2p_12_idempotent_and_replay_rejected() {
        let t = fp(10);
        let l = fp(11);
        let ikm = Secret::random(32);
        let store = MockStore::default();
        let att = attestation(&t, &l);

        // Apply version 2.
        let v2 = sealed_pack(&t, &l, &ikm, 2);
        let o1 = ingest_pack(&store, &v2, &ikm, &att, CipherFloor::default())
            .await
            .expect("apply v2");
        assert!(!o1.idempotent_noop);
        assert_eq!(store.committed_entities.lock().unwrap().len(), 2);

        // Apply version 2 again ⇒ idempotent no-op, still 2 entities.
        let o2 = ingest_pack(&store, &v2, &ikm, &att, CipherFloor::default())
            .await
            .expect("reapply v2");
        assert!(o2.idempotent_noop);
        assert_eq!(store.committed_entities.lock().unwrap().len(), 2);

        // Apply older version 1 ⇒ replay rejected.
        let v1 = sealed_pack(&t, &l, &ikm, 1);
        let err = ingest_pack(&store, &v1, &ikm, &att, CipherFloor::default())
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            IngestError::ReplayRejected {
                incoming: 1,
                applied: 2,
                ..
            }
        ));
    }

    // GAP-19 — re-sending the SAME (id, version, content) is a no-op that
    // reports nothing applied; the same (id, version) with DIFFERENT content is
    // a conflict, never a silent "already applied".
    #[tokio::test]
    async fn gap_19_same_version_different_content_is_a_conflict_not_a_noop() {
        let t = fp(10);
        let l = fp(11);
        let ikm = Secret::random(32);
        let store = MockStore::default();
        let att = attestation(&t, &l);

        let v2 = sealed_pack(&t, &l, &ikm, 2);
        ingest_pack(&store, &v2, &ikm, &att, CipherFloor::default())
            .await
            .expect("apply v2");

        // Same bytes again: an idempotent no-op that applied nothing.
        let again = ingest_pack(&store, &v2, &ikm, &att, CipherFloor::default())
            .await
            .expect("reapply v2");
        assert!(again.idempotent_noop);
        assert_eq!(
            (
                again.entities_applied,
                again.folds_applied,
                again.temporal_applied,
                again.edges_applied,
                again.provenance_rows
            ),
            (0, 0, 0, 0, 0),
            "a no-op must not report rows as applied"
        );

        // Same id + version, different content: a conflict naming both digests.
        let forged = sealed_pack_with(&t, &l, &ikm, 2, vec![entity(1), entity(3)]);
        let err = ingest_pack(&store, &forged, &ikm, &att, CipherFloor::default())
            .await
            .expect_err("different content under an applied version must be refused");
        match err {
            IngestError::VersionConflict {
                pack_id,
                version,
                applied_digest,
                incoming_digest,
            } => {
                assert_eq!(pack_id, id(1000));
                assert_eq!(version, 2);
                assert_ne!(applied_digest, incoming_digest);
            }
            other => panic!("expected VersionConflict, got {other:?}"),
        }
        // The applied rows are the first pack's, untouched.
        let ents = store.committed_entities.lock().unwrap();
        assert!(ents.iter().all(|e| e.entity_id != id(3)));
    }

    type DbStore = crate::learner_store::StoragePackApplyStore<
        ferrosa_memory_core::storage::mock::MockStorage,
    >;

    fn tenant() -> ferrosa_memory_core::types::TenantContext {
        ferrosa_memory_core::types::TenantContext {
            tenant_id: id(99),
            session_origin: "learner-ingest-test".into(),
        }
    }

    /// A database store over a fresh in-memory `Storage`, plus that storage
    /// so a test can reopen the store over the same rows.
    async fn db_store() -> (
        DbStore,
        std::sync::Arc<ferrosa_memory_core::storage::mock::MockStorage>,
    ) {
        let storage = std::sync::Arc::new(ferrosa_memory_core::storage::mock::MockStorage::new());
        let store = DbStore::open(std::sync::Arc::clone(&storage), tenant())
            .await
            .expect("open");
        (store, storage)
    }

    /// The staged rows of pack 1000, as `(version, complete)`.
    async fn staged_rows(
        storage: &ferrosa_memory_core::storage::mock::MockStorage,
    ) -> Vec<(u64, bool)> {
        use ferrosa_memory_core::storage::Storage;
        let mut rows: Vec<(u64, bool)> = storage
            .learner_pack_stage_list(&tenant(), id(1000))
            .await
            .expect("list")
            .into_iter()
            .map(|s| (s.key.pack_version, s.complete))
            .collect();
        rows.sort();
        rows
    }

    fn staged_unit(
        teacher: &PublicKeyFingerprint,
        learner: &PublicKeyFingerprint,
        ikm: &Secret,
        version: u64,
    ) -> StagedPack {
        let sealed = sealed_pack(teacher, learner, ikm, version);
        build_staged(
            &open_pack(&sealed, ikm, teacher, learner, CipherFloor::default()).expect("open"),
            &attestation(teacher, learner),
        )
    }

    // GAP-19 on the database store: the digest its pointer records must equal
    // the one ingest computes, or every re-send of an applied version would
    // read as a conflict. The applied pack reads back whole and unchanged.
    #[tokio::test]
    async fn gap_19_db_store_tells_a_resend_from_a_conflict() {
        let t = fp(10);
        let l = fp(11);
        let ikm = Secret::random(32);
        let att = attestation(&t, &l);
        let (store, _storage) = db_store().await;

        let v2 = sealed_pack(&t, &l, &ikm, 2);
        let first = ingest_pack(&store, &v2, &ikm, &att, CipherFloor::default())
            .await
            .expect("apply v2");
        assert!(!first.idempotent_noop);
        let again = ingest_pack(&store, &v2, &ikm, &att, CipherFloor::default())
            .await
            .expect("re-send v2");
        assert!(again.idempotent_noop);
        assert_eq!(again.entities_applied, 0);

        let forged = sealed_pack_with(&t, &l, &ikm, 2, vec![entity(7)]);
        let err = ingest_pack(&store, &forged, &ikm, &att, CipherFloor::default())
            .await
            .expect_err("conflict");
        assert!(matches!(
            err,
            IngestError::VersionConflict { version: 2, .. }
        ));
        let applied = store
            .applied_pack(id(1000))
            .await
            .expect("read")
            .expect("applied");
        let ids: Vec<Uuid> = applied.entities.iter().map(|e| e.entity_id).collect();
        assert_eq!(
            ids,
            vec![id(1), id(2)],
            "the conflict must not touch v2's rows"
        );
    }

    // GAP-20 — an apply interrupted after staging leaves nothing visible; a
    // half-written stage can never be flipped; and reopening the store
    // removes staging no flip can commit any more.
    #[tokio::test]
    async fn gap_20_interrupted_apply_is_invisible_and_recovery_cleans_it() {
        use ferrosa_memory_core::learner_pack::LearnerPackPointer;
        use ferrosa_memory_core::storage::Storage;
        let t = fp(10);
        let l = fp(11);
        let ikm = Secret::random(32);
        let (store, storage) = db_store().await;

        // v2 is staged and the process dies before the flip.
        let v2 = staged_unit(&t, &l, &ikm, 2);
        store.stage(&v2).await.expect("stage v2");
        drop(store);
        let store = DbStore::open(std::sync::Arc::clone(&storage), tenant())
            .await
            .expect("reopen");
        assert!(
            store.last_applied(id(1000)).await.expect("read").is_none(),
            "a staged-but-unflipped pack must not be visible as applied"
        );
        assert!(store.applied_pack(id(1000)).await.expect("read").is_none());

        // A stage whose writer died between its rows is never flippable.
        let v3 = staged_unit(&t, &l, &ikm, 3);
        let half = ferrosa_memory_core::learner_pack::LearnerPackStage {
            key: ferrosa_memory_core::learner_pack::LearnerPackKey {
                pack_id: id(1000),
                pack_version: 3,
                content_digest: v3.content_digest().expect("digest").0,
            },
            chunk_count: 1,
            complete: false,
        };
        storage
            .learner_pack_stage_put(&tenant(), &half)
            .await
            .expect("half stage");
        store
            .flip(&v3)
            .await
            .expect_err("an incomplete stage must not flip");
        assert!(store.last_applied(id(1000)).await.expect("read").is_none());

        // v3 is restaged and committed by a writer that dies before its
        // sweep: the pointer moves, v2's staging is left behind.
        store.stage(&v3).await.expect("stage v3");
        let committed = storage
            .learner_pack_applied_cas(
                &tenant(),
                id(1000),
                None,
                &LearnerPackPointer {
                    pack_version: 3,
                    content_digest: half.key.content_digest.clone(),
                },
            )
            .await
            .expect("cas");
        assert!(committed);
        assert_eq!(staged_rows(&storage).await, vec![(2, true), (3, true)]);
        drop(store);

        let store = DbStore::open(std::sync::Arc::clone(&storage), tenant())
            .await
            .expect("recover");
        assert_eq!(
            staged_rows(&storage).await,
            vec![(3, true)],
            "recovery must remove staging below the applied version"
        );
        let applied = store
            .applied_pack(id(1000))
            .await
            .expect("read")
            .expect("v3");
        assert_eq!(applied.pack_version, 3);
    }

    // A pack larger than one chunk row is staged as several and reads back
    // byte for byte through the pointer.
    #[tokio::test]
    async fn db_store_round_trips_a_pack_spanning_several_chunks() {
        let t = fp(10);
        let l = fp(11);
        let ikm = Secret::random(32);
        let att = attestation(&t, &l);
        let (store, _storage) = db_store().await;
        let mut big = entity(1);
        big.context_snippet = "x".repeat(1_300_000);
        let pack = sealed_pack_with(&t, &l, &ikm, 1, vec![big]);
        ingest_pack(&store, &pack, &ikm, &att, CipherFloor::default())
            .await
            .expect("apply");
        let applied = store
            .applied_pack(id(1000))
            .await
            .expect("read")
            .expect("v1");
        assert_eq!(
            applied.entities.first().map(|e| e.context_snippet.len()),
            Some(1_300_000)
        );
    }

    /// One store call made by `ingest_pack`, for scripting an interleaving.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Step {
        Read,
        Stage,
        Flip,
    }

    /// Wraps a real store and admits each store call only when it is next in
    /// `script`, so two concurrent `ingest_pack` calls run in exactly the
    /// scripted order. No sleeps: each call waits on a watch channel for its
    /// turn.
    struct Scripted<'a, P> {
        inner: &'a P,
        script: Vec<(u64, Step)>,
        turn: tokio::sync::watch::Sender<usize>,
    }

    impl<'a, P: PackApplyStore + Sync> Scripted<'a, P> {
        fn new(inner: &'a P, script: Vec<(u64, Step)>) -> Self {
            Self {
                inner,
                script,
                turn: tokio::sync::watch::Sender::new(0),
            }
        }

        async fn wait_until(&self, next: impl Fn(&(u64, Step)) -> bool) {
            let mut rx = self.turn.subscribe();
            rx.wait_for(|t| self.script.get(*t).is_some_and(&next))
                .await
                .expect("turn channel open");
        }

        async fn my_turn(&self, version: u64, step: Step) {
            self.wait_until(|s| *s == (version, step)).await;
        }

        fn done(&self) {
            self.turn.send_modify(|t| *t += 1);
        }
    }

    impl<P: PackApplyStore + Sync> PackApplyStore for Scripted<'_, P> {
        async fn last_applied(&self, pack_id: Uuid) -> anyhow::Result<Option<AppliedVersion>> {
            // A read does not know which version is asking; it only has to
            // happen while the script is at a read, i.e. before any flip.
            self.wait_until(|s| s.1 == Step::Read).await;
            let result = self.inner.last_applied(pack_id).await;
            self.done();
            result
        }

        async fn stage(&self, staged: &StagedPack) -> anyhow::Result<()> {
            self.my_turn(staged.pack_version, Step::Stage).await;
            let result = self.inner.stage(staged).await;
            self.done();
            result
        }

        async fn flip(&self, staged: &StagedPack) -> anyhow::Result<FlipOutcome> {
            self.my_turn(staged.pack_version, Step::Flip).await;
            let result = self.inner.flip(staged).await;
            self.done();
            result
        }
    }

    /// Run v2 and v3 of one pack through `ingest_pack` concurrently in the
    /// scripted order against a fresh database store.
    async fn race_v2_v3(
        script: Vec<(u64, Step)>,
    ) -> (
        Result<IngestOutcome, IngestError>,
        Result<IngestOutcome, IngestError>,
        Option<AppliedVersion>,
        ContentHash,
    ) {
        let t = fp(10);
        let l = fp(11);
        let ikm = Secret::random(32);
        let att = attestation(&t, &l);
        let v2 = sealed_pack(&t, &l, &ikm, 2);
        let v3 = sealed_pack(&t, &l, &ikm, 3);
        let v3_digest = build_staged(
            &open_pack(&v3, &ikm, &t, &l, CipherFloor::default()).expect("open v3"),
            &att,
        )
        .content_digest()
        .expect("digest");

        let (inner, _storage) = db_store().await;
        let store = Scripted::new(&inner, script);
        let (r2, r3) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::join!(
                ingest_pack(&store, &v2, &ikm, &att, CipherFloor::default()),
                ingest_pack(&store, &v3, &ikm, &att, CipherFloor::default()),
            )
        })
        .await
        .expect("script deadlocked: the store calls did not follow it");
        let last = inner.last_applied(id(1000)).await.expect("read back");
        if let Some(applied) = inner.applied_pack(id(1000)).await.expect("read pack") {
            assert_eq!(
                applied.content_digest().expect("digest"),
                last.as_ref().expect("pointer").content_digest,
                "the applied rows are not the ones the pointer names"
            );
        }
        (r2, r3, last, v3_digest)
    }

    // GAP-18 — both applies read "nothing applied", v3 commits, then v2
    // commits. last_applied must stay at v3 and v2 must be told it lost.
    #[tokio::test]
    async fn gap_18_concurrent_older_apply_cannot_regress_last_applied() {
        use Step::*;
        let (r2, r3, last, v3_digest) = race_v2_v3(vec![
            (2, Read),
            (3, Read),
            (3, Stage),
            (3, Flip),
            (2, Stage),
            (2, Flip),
        ])
        .await;
        assert!(r3.is_ok(), "v3 applies: {r3:?}");
        let last = last.expect("something applied");
        assert_eq!(last.pack_version, 3, "last_applied regressed to v2");
        assert_eq!(last.content_digest, v3_digest);
        assert!(
            matches!(
                r2,
                Err(IngestError::Superseded {
                    incoming: 2,
                    applied: 3,
                    ..
                })
            ),
            "the losing apply must be reported, got {r2:?}"
        );
    }

    // GAP-18 — v2 stages between v3's stage and v3's flip. v3's flip must
    // publish v3's rows, never the rows v2 staged.
    #[tokio::test]
    async fn gap_18_concurrent_stage_cannot_swap_the_flipped_rows() {
        use Step::*;
        let (r2, r3, last, v3_digest) = race_v2_v3(vec![
            (2, Read),
            (3, Read),
            (3, Stage),
            (2, Stage),
            (3, Flip),
            (2, Flip),
        ])
        .await;
        assert!(r3.is_ok(), "v3 applies: {r3:?}");
        let last = last.expect("something applied");
        assert_eq!(last.pack_version, 3);
        assert_eq!(
            last.content_digest, v3_digest,
            "v3's flip published another apply's staged rows"
        );
        assert!(
            matches!(r2, Err(IngestError::Superseded { .. })),
            "the losing apply must be reported, got {r2:?}"
        );
    }

    fn teaching_item(n: u128) -> ferrosa_memory_core::remotes::types::TeachingItem {
        use ferrosa_memory_core::remotes::types::{
            ApplicabilityFrame, SafetyClassification, SafetyRisk, TeachingItem, TeachingKind,
        };
        TeachingItem {
            item_id: id(n),
            packet_id: id(500),
            kind: TeachingKind::Fact,
            title: "t".into(),
            summary: "the summary".into(),
            body: Some("body".into()),
            content_hash: ContentHash("h".into()),
            applicability: ApplicabilityFrame {
                namespaces: vec!["ns".into()],
                host_os: None,
                container_runtime: None,
                hardware: vec![],
                required_tags: vec![],
                excluded_tags: vec![],
                confidence: 0.9,
            },
            safety: SafetyClassification {
                risk: SafetyRisk::Low,
                reasons: vec![],
                redacted: false,
                requires_human: false,
            },
            detail_ref: None,
            metadata: serde_json::Value::Null,
            created_at: chrono::Utc::now(),
        }
    }

    fn payload_with(
        items: Vec<ferrosa_memory_core::remotes::types::TeachingItem>,
        datalog: Vec<crate::pack::DatalogArtifact>,
    ) -> PackPayload {
        PackPayload {
            entities: vec![entity(1)],
            folds: vec![],
            temporal: vec![],
            edges: vec![],
            items,
            provenance_rows: vec![],
            datalog,
        }
    }

    // A pack carrying teaching items or Datalog artifacts must be refused by
    // name, not applied with those sections silently dropped: this path has
    // no specified way to apply either (no activation/stub policy for items,
    // no approval path for the inactive-on-receipt Datalog artifacts).
    #[tokio::test]
    async fn pack_with_items_or_datalog_is_refused_not_partially_applied() {
        let t = fp(10);
        let l = fp(11);
        let ikm = Secret::random(32);
        let att = attestation(&t, &l);
        let artifact = crate::pack::DatalogArtifact {
            artifact_id: id(700),
            version: 2,
            source: "trusted(X) :- person(X).".into(),
            query: Some("trusted(X)".into()),
            ontology_refs: vec!["core".into()],
        };
        let cases = [
            ("items", payload_with(vec![teaching_item(20)], vec![]), 1, 0),
            ("datalog", payload_with(vec![], vec![artifact]), 0, 1),
        ];
        for (label, payload, want_items, want_datalog) in cases {
            let store = MockStore::default();
            let pack = seal_payload(&t, &l, &ikm, 1, payload);
            let err = ingest_pack(&store, &pack, &ikm, &att, CipherFloor::default())
                .await
                .expect_err(label);
            match err {
                IngestError::UnappliableSections { items, datalog, .. } => {
                    assert_eq!((items, datalog), (want_items, want_datalog), "{label}");
                }
                other => panic!("{label}: expected UnappliableSections, got {other:?}"),
            }
            assert_eq!(store.flip_calls.load(Ordering::SeqCst), 0, "{label}");
            assert!(
                store.committed_entities.lock().unwrap().is_empty(),
                "{label}"
            );
        }
    }

    // MT-P2P-14 — malformed/truncated/oversized pack rejected without panic.
    #[tokio::test]
    async fn mt_p2p_14_truncated_pack_rejected_without_panic() {
        let t = fp(10);
        let l = fp(11);
        let ikm = Secret::random(32);
        let mut pack_ref = sealed_pack(&t, &l, &ikm, 1);
        // Truncate the first chunk's ciphertext (shorter than the tag).
        if let Some(chunk) = pack_ref.chunks.get_mut(0) {
            chunk.ciphertext.truncate(3);
        }
        let store = MockStore::default();
        let att = attestation(&t, &l);
        let err = ingest_pack(&store, &pack_ref, &ikm, &att, CipherFloor::default())
            .await
            .unwrap_err();
        assert!(matches!(err, IngestError::Crypto(PackCryptoError::Decrypt)));
        assert!(store.committed_entities.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn attestation_mismatch_rejected() {
        let t = fp(10);
        let l = fp(11);
        let ikm = Secret::random(32);
        let pack_ref = sealed_pack(&t, &l, &ikm, 1);
        let store = MockStore::default();
        // Attest with a DIFFERENT teacher: open_pack fails first (wrong key).
        let wrong = fp(777);
        let att = attestation(&wrong, &l);
        let err = ingest_pack(&store, &pack_ref, &ikm, &att, CipherFloor::default())
            .await
            .unwrap_err();
        // Wrong key ⇒ tag failure surfaces as Crypto(Decrypt) before attestation
        // equality is even checked — fail-closed at the earliest gate.
        assert!(matches!(err, IngestError::Crypto(PackCryptoError::Decrypt)));
    }
}
