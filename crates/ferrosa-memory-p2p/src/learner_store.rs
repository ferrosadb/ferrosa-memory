//! The database-backed learner pack apply store (migration 077).
//!
//! [`StoragePackApplyStore`] is the production [`PackApplyStore`]: it keeps
//! received packs in Ferrosa Memory's own tables through the [`Storage`]
//! trait, not in files.
//!
//! # Stage, then flip
//!
//! - **stage** writes the pack's canonical JSON as chunk rows under
//!   `(pack_id, pack_version, content_digest)`, then marks that stage row
//!   complete. Two applies of different versions, or of different content
//!   under one version, write disjoint rows and cannot overwrite each other.
//! - **flip** is one LWT on the pack's applied pointer row, conditional on the
//!   version the writer read (`IF NOT EXISTS` for the first apply,
//!   `IF applied_version = <read>` after). The pointer names the applied
//!   version and its digest; readers resolve a pack only through it
//!   ([`StoragePackApplyStore::applied_pack`]), so a stage that never flipped
//!   is invisible, and a flip makes the whole pack visible in one step.
//!   A writer whose LWT loses re-reads the pointer: a version at least as new
//!   is reported as [`FlipOutcome::NotApplied`], so the applied version only
//!   moves forward and the loser is told (GAP-18).
//!
//! # Cleanup
//!
//! Staging at or below the applied version that is not the applied content
//! can never become visible: the pointer only moves forward, and an LWT that
//! compares an older read fails. It is removed whenever the pack is touched
//! and, for every applied pack, by [`StoragePackApplyStore::recover`] at open.
//! Removal never races a flip, because a removed stage is one no flip can
//! commit. Staging NEWER than the applied version is kept: a re-send of that
//! version flips it. A pack that has never been applied has no pointer, so its
//! staging stays until its first apply, like the directory store before it.
//!
//! # Importing the directory store
//!
//! Before this store, received packs were files in a directory
//! (`applied-<pack>-v<version>.json`). [`import_legacy_dir`] applies the newest
//! file of each pack through the same path as a received pack, so it is
//! idempotent (same digest: no-op) and re-runnable, and a different pack under
//! an applied version is a loud error. It runs at every `p2p-receive` start,
//! which is how a pack an older binary wrote to the directory during an
//! upgrade reaches the database.

// Fail-loud on stored bytes; production paths never unwrap. Tests assert on
// known-good fixtures and are exempt.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)
)]

use std::sync::Arc;

use ferrosa_memory_core::learner_pack::{LearnerPackKey, LearnerPackPointer, LearnerPackStage};
use ferrosa_memory_core::remote_identity::ContentHash;
use ferrosa_memory_core::storage::Storage;
use ferrosa_memory_core::types::TenantContext;
use uuid::Uuid;

use crate::learner_ingest::{
    AppliedVersion, FlipOutcome, IngestError, PackApplyStore, StagedPack, apply_staged,
};
use crate::peer_cli::LegacyPackDir;

/// Bytes per chunk row. Well under a CQL frame, so one row never needs a
/// large mutation, and a pack of any size is a bounded number of writes.
const CHUNK_BYTES: usize = 512 * 1024;

/// How many times a flip retries a lost LWT before giving up loudly. Each
/// loss means another writer moved the pointer, which a retry observes; this
/// bound only matters if the pointer keeps moving under a writer.
const MAX_CAS_ATTEMPTS: usize = 16;

/// Applied pointers read per page during recovery.
const RECOVERY_PAGE: usize = 256;

/// A [`PackApplyStore`] over Ferrosa Memory's [`Storage`], scoped to one
/// tenant.
pub struct StoragePackApplyStore<S> {
    storage: Arc<S>,
    ctx: TenantContext,
    /// Test seam: hold the first LWT of each flip until released, so a test
    /// can move the pointer between the flip's read and its LWT.
    #[cfg(test)]
    pause_before_cas: Option<tests::CasPause>,
}

/// What [`StoragePackApplyStore::recover`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Packs with an applied pointer that were checked.
    pub packs: usize,
    /// Dead staging entries removed.
    pub removed: usize,
}

impl<S: Storage> StoragePackApplyStore<S> {
    /// Open the store for `ctx`'s tenant and run [`recover`](Self::recover).
    pub async fn open(storage: Arc<S>, ctx: TenantContext) -> anyhow::Result<Self> {
        let store = Self {
            storage,
            ctx,
            #[cfg(test)]
            pause_before_cas: None,
        };
        let report = store.recover().await?;
        tracing::info!(
            packs = report.packs,
            removed = report.removed,
            "learner pack store recovered"
        );
        Ok(store)
    }

    /// Remove, for every applied pack, staging no flip can commit any more.
    pub async fn recover(&self) -> anyhow::Result<RecoveryReport> {
        let mut report = RecoveryReport::default();
        let mut after = None;
        loop {
            let page = self
                .storage
                .learner_pack_applied_page(&self.ctx, after, RECOVERY_PAGE)
                .await?;
            let Some((last, _)) = page.last() else {
                return Ok(report);
            };
            after = Some(*last);
            for (pack_id, pointer) in &page {
                report.packs += 1;
                report.removed += self.sweep(*pack_id, pointer).await?;
            }
        }
    }

    /// The applied pack, read back through its pointer and checked against
    /// the digest the pointer records. `None` if nothing is applied.
    pub async fn applied_pack(&self, pack_id: Uuid) -> anyhow::Result<Option<StagedPack>> {
        let Some(pointer) = self
            .storage
            .learner_pack_applied_get(&self.ctx, pack_id)
            .await?
        else {
            return Ok(None);
        };
        let key = LearnerPackKey {
            pack_id,
            pack_version: pointer.pack_version,
            content_digest: pointer.content_digest.clone(),
        };
        let stage = self
            .storage
            .learner_pack_stage_get(&self.ctx, &key)
            .await?
            .ok_or_else(|| anyhow::anyhow!("applied pack {key:?} has no staged rows"))?;
        let bytes = self.read_chunks(&key, stage.chunk_count).await?;
        let pack: StagedPack = serde_json::from_slice(&bytes)?;
        let digest = pack.content_digest()?;
        if (pack.pack_id, pack.pack_version, digest.0.as_str())
            != (
                pack_id,
                pointer.pack_version,
                pointer.content_digest.as_str(),
            )
        {
            anyhow::bail!(
                "applied pack {key:?} reads back as pack {} v{} with digest {digest}",
                pack.pack_id,
                pack.pack_version
            );
        }
        Ok(Some(pack))
    }

    async fn read_chunks(&self, key: &LearnerPackKey, count: u32) -> anyhow::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        for index in 0..count {
            let chunk = self
                .storage
                .learner_pack_stage_chunk_get(&self.ctx, key, index)
                .await?
                .ok_or_else(|| anyhow::anyhow!("staged pack {key:?} is missing chunk {index}"))?;
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    /// Remove staging of `pack_id` that `pointer` makes dead: at or below the
    /// applied version and not the applied content. Returns how many were
    /// removed. A failed removal is logged and left for the next sweep; a
    /// leftover dead stage is never read, because readers go through the
    /// pointer.
    async fn sweep(&self, pack_id: Uuid, pointer: &LearnerPackPointer) -> anyhow::Result<usize> {
        let stages = self
            .storage
            .learner_pack_stage_list(&self.ctx, pack_id)
            .await?;
        let mut removed = 0;
        for stage in stages.iter().filter(|s| is_dead(s, pointer)) {
            match self
                .storage
                .learner_pack_stage_delete(&self.ctx, &stage.key)
                .await
            {
                Ok(()) => removed += 1,
                Err(error) => tracing::warn!(
                    key = ?stage.key,
                    %error,
                    "could not remove dead pack staging; the next sweep retries"
                ),
            }
        }
        Ok(removed)
    }

    /// [`sweep`](Self::sweep) once the flip's outcome is decided. Its
    /// failure must not turn a committed flip into an error, so it is logged;
    /// the dead staging it leaves is invisible and recovery removes it.
    async fn sweep_after_flip(&self, pack_id: Uuid, pointer: &LearnerPackPointer) {
        if let Err(error) = self.sweep(pack_id, pointer).await {
            tracing::warn!(%pack_id, %error, "could not list pack staging to sweep; recovery retries");
        }
    }

    async fn stage_once(&self, staged: &StagedPack) -> anyhow::Result<()> {
        let key = key_of(staged)?;
        if let Some(existing) = self.storage.learner_pack_stage_get(&self.ctx, &key).await?
            && existing.complete
        {
            // Same version and digest, so the same bytes: already staged.
            return Ok(());
        }
        let bytes = serde_json::to_vec(staged)?;
        let chunk_count = u32::try_from(bytes.len().div_ceil(CHUNK_BYTES))?;
        let mut row = LearnerPackStage {
            key,
            chunk_count,
            complete: false,
        };
        self.storage.learner_pack_stage_put(&self.ctx, &row).await?;
        for (index, chunk) in (0u32..).zip(bytes.chunks(CHUNK_BYTES)) {
            self.storage
                .learner_pack_stage_chunk_put(&self.ctx, &row.key, index, chunk)
                .await?;
        }
        row.complete = true;
        self.storage.learner_pack_stage_put(&self.ctx, &row).await
    }

    async fn require_complete_stage(&self, key: &LearnerPackKey) -> anyhow::Result<()> {
        let stage = self.storage.learner_pack_stage_get(&self.ctx, key).await?;
        if !stage.is_some_and(|s| s.complete) {
            anyhow::bail!("refusing to flip {key:?}: it is not completely staged");
        }
        Ok(())
    }

    async fn flip_once(&self, staged: &StagedPack) -> anyhow::Result<FlipOutcome> {
        let key = key_of(staged)?;
        let next = LearnerPackPointer {
            pack_version: key.pack_version,
            content_digest: key.content_digest.clone(),
        };
        for attempt in 0..MAX_CAS_ATTEMPTS {
            let current = self
                .storage
                .learner_pack_applied_get(&self.ctx, key.pack_id)
                .await?;
            if let Some(current) = current.as_ref()
                && current.pack_version >= key.pack_version
            {
                self.sweep_after_flip(key.pack_id, current).await;
                return Ok(FlipOutcome::NotApplied {
                    current: applied_version(key.pack_id, current),
                });
            }
            // Checked after the pointer, not before: a sweep removes this
            // stage only once a version at least as new is applied, which the
            // read above reports as a lost race rather than a missing stage.
            // If that happens between this check and the LWT, the LWT fails
            // on the moved pointer and the next read reports it.
            self.require_complete_stage(&key).await?;
            let expected = current.map(|c| c.pack_version);
            #[cfg(test)]
            if attempt == 0
                && let Some(pause) = &self.pause_before_cas
            {
                pause.hold().await;
            }
            if self
                .storage
                .learner_pack_applied_cas(&self.ctx, key.pack_id, expected, &next)
                .await?
            {
                self.sweep_after_flip(key.pack_id, &next).await;
                return Ok(FlipOutcome::Applied);
            }
            tracing::info!(
                ?key,
                ?expected,
                attempt,
                "applied pointer moved under the flip; re-reading"
            );
        }
        anyhow::bail!(
            "flip of {key:?} lost the applied-pointer LWT {MAX_CAS_ATTEMPTS} times in a row"
        )
    }
}

impl<S: Storage> PackApplyStore for StoragePackApplyStore<S> {
    async fn last_applied(&self, pack_id: Uuid) -> anyhow::Result<Option<AppliedVersion>> {
        let pointer = self
            .storage
            .learner_pack_applied_get(&self.ctx, pack_id)
            .await?;
        Ok(pointer.map(|p| applied_version(pack_id, &p)))
    }

    async fn stage(&self, staged: &StagedPack) -> anyhow::Result<()> {
        self.stage_once(staged).await
    }

    async fn flip(&self, staged: &StagedPack) -> anyhow::Result<FlipOutcome> {
        self.flip_once(staged).await
    }
}

fn key_of(staged: &StagedPack) -> anyhow::Result<LearnerPackKey> {
    Ok(LearnerPackKey {
        pack_id: staged.pack_id,
        pack_version: staged.pack_version,
        content_digest: staged.content_digest()?.0,
    })
}

fn applied_version(pack_id: Uuid, pointer: &LearnerPackPointer) -> AppliedVersion {
    AppliedVersion {
        pack_id,
        pack_version: pointer.pack_version,
        content_digest: ContentHash(pointer.content_digest.clone()),
    }
}

/// A stage no flip can commit any more, given the applied `pointer`.
fn is_dead(stage: &LearnerPackStage, pointer: &LearnerPackPointer) -> bool {
    stage.key.pack_version <= pointer.pack_version
        && (stage.key.pack_version, stage.key.content_digest.as_str())
            != (pointer.pack_version, pointer.content_digest.as_str())
}

/// What [`import_legacy_dir`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LegacyImportReport {
    /// Packs the directory held.
    pub packs: usize,
    /// Packs this run applied to the database.
    pub imported: usize,
    /// Packs the database already held with the same content.
    pub already_present: usize,
    /// Packs the database already holds a newer version of.
    pub older_than_database: usize,
}

/// Apply the newest pack file of each pack in `legacy` to `store`.
///
/// Idempotent and re-runnable: a pack already applied with the same content is
/// a no-op, and a pack the database holds a newer version of is skipped (and
/// logged). A different pack under an already-applied version is
/// [`IngestError::VersionConflict`], which stops the import: the two copies
/// disagree and neither is silently chosen.
pub async fn import_legacy_dir<P: PackApplyStore>(
    store: &P,
    legacy: &LegacyPackDir,
) -> anyhow::Result<LegacyImportReport> {
    let heads = legacy.applied_heads()?;
    let mut report = LegacyImportReport {
        packs: heads.len(),
        ..Default::default()
    };
    for (pack_id, version) in heads {
        let staged = legacy.read_applied(pack_id, version)?;
        match apply_staged(store, &staged).await {
            Ok(outcome) if outcome.idempotent_noop => report.already_present += 1,
            Ok(_) => report.imported += 1,
            Err(
                IngestError::ReplayRejected { applied, .. }
                | IngestError::Superseded { applied, .. },
            ) => {
                tracing::info!(
                    %pack_id,
                    version,
                    applied,
                    dir = %legacy.path().display(),
                    "legacy pack file is older than the applied version; not imported"
                );
                report.older_than_database += 1;
            }
            Err(error) => {
                return Err(anyhow::anyhow!(
                    "importing pack {pack_id} v{version} from {}: {error}",
                    legacy.path().display()
                ));
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrosa_memory_core::storage::mock::MockStorage;

    /// Where a paused flip waits: it signals `reached`, then waits for
    /// `resume`. `Notify` keeps one permit, so neither side can miss the other.
    #[derive(Clone, Default)]
    pub(super) struct CasPause {
        reached: Arc<tokio::sync::Notify>,
        resume: Arc<tokio::sync::Notify>,
    }

    impl CasPause {
        pub(super) async fn hold(&self) {
            self.reached.notify_one();
            self.resume.notified().await;
        }
    }

    fn ctx() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::from_u128(99),
            session_origin: "learner-store-test".into(),
        }
    }

    fn pack(version: u64) -> StagedPack {
        StagedPack {
            pack_id: Uuid::from_u128(1000),
            pack_version: version,
            entities: vec![],
            folds: vec![],
            temporal: vec![],
            edges: vec![],
            provenance: vec![],
            ttl_expires_at: None,
            remote_id: Uuid::from_u128(42),
        }
    }

    async fn applied_version_of(store: &StoragePackApplyStore<MockStorage>) -> Option<u64> {
        store
            .last_applied(Uuid::from_u128(1000))
            .await
            .expect("read")
            .map(|a| a.pack_version)
    }

    /// v`older` reads the pointer, then v3 commits before v`older`'s LWT.
    /// The LWT must fail on the moved pointer, and the flip must report the
    /// loss instead of moving the pointer back.
    async fn older_flip_loses_to_a_commit_between_read_and_lwt(seed: Option<u64>, older: u64) {
        let storage = Arc::new(MockStorage::new());
        let mut slow = StoragePackApplyStore::open(Arc::clone(&storage), ctx())
            .await
            .expect("open");
        let fast = StoragePackApplyStore::open(Arc::clone(&storage), ctx())
            .await
            .expect("open");
        if let Some(seed) = seed {
            apply_staged(&fast, &pack(seed)).await.expect("seed");
        }
        let pause = CasPause::default();
        slow.pause_before_cas = Some(pause.clone());

        let older_pack = pack(older);
        let slow_apply = apply_staged(&slow, &older_pack);
        let racer = async {
            pause.reached.notified().await;
            apply_staged(&fast, &pack(3)).await.expect("v3 applies");
            pause.resume.notify_one();
        };
        let (lost, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::join!(slow_apply, racer)
        })
        .await
        .expect("the paused flip never reached its LWT");

        assert!(
            matches!(
                lost,
                Err(IngestError::Superseded { incoming, applied: 3, .. }) if incoming == older
            ),
            "the losing flip must be reported, got {lost:?}"
        );
        assert_eq!(
            applied_version_of(&fast).await,
            Some(3),
            "the pointer moved back"
        );
    }

    // GAP-18 on the database store, first apply: the losing LWT is the
    // INSERT IF NOT EXISTS.
    #[tokio::test]
    async fn first_flip_lwt_loses_when_another_apply_inserts_first() {
        older_flip_loses_to_a_commit_between_read_and_lwt(None, 2).await;
    }

    // GAP-18 on the database store, later apply: the losing LWT is the
    // UPDATE IF applied_version = <read>.
    #[tokio::test]
    async fn later_flip_lwt_loses_when_the_pointer_moves_after_its_read() {
        older_flip_loses_to_a_commit_between_read_and_lwt(Some(1), 2).await;
    }

    // Applying the same pack twice through the store is one apply, and the
    // flip of a version that is not staged is refused.
    #[tokio::test]
    async fn flip_requires_a_complete_stage_and_reapply_is_a_noop() {
        let storage = Arc::new(MockStorage::new());
        let store = StoragePackApplyStore::open(storage, ctx())
            .await
            .expect("open");
        store
            .flip(&pack(1))
            .await
            .expect_err("nothing staged, nothing to flip");
        assert_eq!(applied_version_of(&store).await, None);
        let first = apply_staged(&store, &pack(1)).await.expect("apply");
        assert!(!first.idempotent_noop);
        let again = apply_staged(&store, &pack(1)).await.expect("re-apply");
        assert!(again.idempotent_noop);
        assert_eq!(applied_version_of(&store).await, Some(1));
    }

    fn write_legacy(dir: &std::path::Path, staged: &StagedPack) {
        let name = format!("applied-{}-v{}.json", staged.pack_id, staged.pack_version);
        std::fs::write(
            dir.join(name),
            serde_json::to_vec_pretty(staged).expect("json"),
        )
        .expect("write legacy file");
    }

    // Packs the directory store applied are imported, the import is
    // idempotent and re-runnable, a pack an older binary writes after the
    // first import is picked up by the next, a file older than the database
    // is skipped, and a different pack under an applied version stops the
    // import loudly.
    #[tokio::test]
    async fn legacy_import_is_idempotent_rerunnable_and_refuses_conflicts() {
        let dir = std::env::temp_dir().join(format!("legacy-import-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let pack_of = |id: Uuid, version: u64| StagedPack {
            pack_id: id,
            ..pack(version)
        };
        write_legacy(&dir, &pack_of(a, 1));
        write_legacy(&dir, &pack_of(a, 2));
        write_legacy(&dir, &pack_of(b, 5));
        let storage = Arc::new(MockStorage::new());
        let store = StoragePackApplyStore::open(storage, ctx())
            .await
            .expect("open");
        let legacy = LegacyPackDir::open(&dir).expect("legacy");

        let first = import_legacy_dir(&store, &legacy).await.expect("import");
        assert_eq!((first.packs, first.imported), (2, 2), "{first:?}");
        let again = import_legacy_dir(&store, &legacy).await.expect("re-import");
        assert_eq!((again.imported, again.already_present), (0, 2), "{again:?}");

        // An older binary still writing the directory applies a3 after the
        // first import; the next start imports it.
        write_legacy(&dir, &pack_of(a, 3));
        let later = import_legacy_dir(&store, &legacy)
            .await
            .expect("later import");
        assert_eq!((later.imported, later.already_present), (1, 1), "{later:?}");
        let applied = store.applied_pack(a).await.expect("read").expect("a");
        assert_eq!(applied.pack_version, 3);

        // The database moves past the directory: its file is older, skipped.
        apply_staged(&store, &pack_of(b, 6)).await.expect("b6");
        let skipped = import_legacy_dir(&store, &legacy).await.expect("skip");
        assert_eq!(skipped.older_than_database, 1, "{skipped:?}");

        // A different pack under b's applied version 6 in the directory.
        let mut forged = pack_of(b, 6);
        forged.remote_id = Uuid::from_u128(7);
        write_legacy(&dir, &forged);
        let err = import_legacy_dir(&store, &legacy)
            .await
            .expect_err("a conflicting legacy pack must stop the import");
        assert!(err.to_string().contains("version conflict"), "{err}");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
