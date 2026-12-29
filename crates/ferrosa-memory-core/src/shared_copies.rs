//! Deletes the stored text of a shared note once the note is permanently
//! forgotten.
//!
//! Releases up to 0.59 could share a note. A share made with a frozen summary
//! stored that text in `note_share_entitlements.entitlement_json`, with the
//! sharing tenant in `owner_account_id` and the note's id in `note_id`. The
//! feature is gone and no command reaches the table, so forgetting is what has
//! to clear it: a note is not permanently forgotten while its text is still in
//! the database.
//!
//! - `delete_copies_of` runs inside every permanent forget, before the
//!   journal (or the retraction record) that would redo it is closed.
//! - [`sweep_forgotten_copies`] clears what forgets made by earlier releases
//!   left behind. It runs once per server start and in the retention sweep.
//!
//! ## What the sweep needs to see
//!
//! The table cannot say why a note is missing. `note_id` was never checked when
//! a share was made, so it may name nothing at all. The sweep deletes a row
//! only when both hold:
//!
//! 1. The owner's forget journal has a completed forget of that note. A hard
//!    forget deleted it. A retract proves the note existed, and one whose
//!    retraction record is gone was either restored or purged.
//! 2. The note is in no session: by primary key in the session the journal
//!    names, and in every session the item locator lists. The locator is
//!    written before the row it names, and the sweep deletes nothing until its
//!    backfill of older rows has completed. A read that fails is an error,
//!    never an absence, and the check is repeated right before the delete.
//!
//! Every other row stays. Rows whose note is missing without that proof are
//! counted in a warning.
//!
//! ## Cost
//!
//! The table has no index by note or owner, so each forget and each sweep
//! streams it once, a page at a time, reading ids only. The journal is read
//! only for a page that names a missing note. An empty table costs one read,
//! and a missing one the lookup that proves it missing.
//!
//! Read counters and the read audit hold no note text and are left alone.
//!
//! Last revised: 2026-12-28
//! Last changed: Created, when note sharing was removed.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use uuid::Uuid;

use crate::forget::decode_targets;
use crate::storage::Storage;
use crate::types::{ItemKind, TenantContext};

/// Where a paged read continues, as the backend gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageCursor(pub Arc<[u8]>);

/// One page of a streamed read. A page may be empty and still have a `next`.
#[derive(Debug)]
pub struct Page<T> {
    pub rows: Vec<T>,
    pub next: Option<PageCursor>,
}

/// The ids of one `note_share_entitlements` row. The text is never read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoteShareRow {
    pub share_id: Uuid,
    /// The tenant that shared the note.
    pub owner: Option<Uuid>,
    pub note_id: Option<Uuid>,
}

/// What [`sweep_forgotten_copies`] did with the rows it read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SharedCopySweep {
    /// Rows deleted because their note was permanently forgotten.
    pub deleted: usize,
    /// Rows kept because their note still exists or can still be restored.
    pub kept: usize,
    /// Rows kept because nothing proves what happened to their note.
    pub unproven: usize,
}

impl std::ops::AddAssign for SharedCopySweep {
    fn add_assign(&mut self, other: Self) {
        self.deleted += other.deleted;
        self.kept += other.kept;
        self.unproven += other.unproven;
    }
}

/// Progress through a paged read. A backend that hands back the cursor it was
/// given would never finish, so that is an error.
#[derive(Default)]
struct Pages {
    cursor: Option<PageCursor>,
    finished: bool,
}

impl Pages {
    fn advance(&mut self, next: Option<PageCursor>) -> anyhow::Result<()> {
        anyhow::ensure!(
            next.is_none() || next != self.cursor,
            "paged read returned the cursor it was given"
        );
        self.finished = next.is_none();
        self.cursor = next;
        Ok(())
    }
}

/// Whether the tenant still has `note_id` in any session, retracted or not.
pub(crate) async fn note_exists(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    note_id: Uuid,
) -> anyhow::Result<bool> {
    for location in storage.item_locate(ctx, note_id).await? {
        // The locator can outlive its row, so the row itself is read.
        if location.kind == ItemKind::Entity
            && storage
                .entity_get_by_id(ctx, location.session_id, note_id)
                .await?
                .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

// ─── During a forget ──────────────────────────────────────────────

/// Delete this tenant's shared copies of `notes`, which the caller has just
/// permanently deleted. Returns how many were deleted.
///
/// Fails on the first copy it cannot delete, so the caller leaves its journal
/// open and the forget is finished later. Idempotent.
///
/// A copy is kept, and logged, when its note is still in another session: an
/// interrupted scope move leaves a note in two, and forgetting one leaves the
/// other.
pub(crate) async fn delete_copies_of(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    notes: &BTreeSet<Uuid>,
) -> anyhow::Result<usize> {
    if notes.is_empty() {
        return Ok(0);
    }
    let mut still_exists: BTreeMap<Uuid, bool> = BTreeMap::new();
    let mut deleted = 0usize;
    let mut pages = Pages::default();
    while !pages.finished {
        let page = storage.note_share_page(pages.cursor.clone()).await?;
        for row in page.rows {
            let Some(note_id) = row.note_id.filter(|id| notes.contains(id)) else {
                continue;
            };
            if row.owner != Some(ctx.tenant_id) {
                continue;
            }
            let exists = match still_exists.get(&note_id) {
                Some(exists) => *exists,
                None => {
                    let exists = note_exists(storage, ctx, note_id).await?;
                    still_exists.insert(note_id, exists);
                    exists
                }
            };
            if exists {
                tracing::warn!(
                    share_id = %row.share_id,
                    %note_id,
                    "forget: the note is still stored in another session; its shared copy is kept"
                );
                continue;
            }
            delete_copy(storage, row.share_id, note_id).await?;
            deleted += 1;
        }
        pages.advance(page.next)?;
    }
    if deleted > 0 {
        tracing::info!(
            tenant_id = %ctx.tenant_id,
            deleted,
            "forget: shared copies of forgotten notes deleted"
        );
    }
    Ok(deleted)
}

async fn delete_copy(
    storage: &(impl Storage + ?Sized),
    share_id: Uuid,
    note_id: Uuid,
) -> anyhow::Result<()> {
    storage.note_share_delete(share_id).await?;
    tracing::info!(%share_id, %note_id, "shared copy of a forgotten note deleted");
    Ok(())
}

// ─── Leftovers of earlier forgets ─────────────────────────────────

/// What the journal says of a note that is not where it was.
#[derive(Default)]
struct JournalEvidence {
    /// A completed hard forget named it. Otherwise only retracts did.
    hard: bool,
    /// The sessions it was forgotten in. Empty: no completed forget named it.
    sessions: BTreeSet<Uuid>,
}

/// Delete the shared copies that permanent forgets of earlier releases left
/// behind, for every tenant that has any. See the module docs for the proof a
/// deletion needs.
///
/// **Continues, then fails loud.** A tenant whose rows cannot be judged is
/// logged with its error and its rows on that page are kept; the others are
/// still swept, and the call then returns an error.
pub async fn sweep_forgotten_copies(
    storage: &(impl Storage + ?Sized),
    origin: &str,
) -> anyhow::Result<SharedCopySweep> {
    let mut report = SharedCopySweep::default();
    let mut failures = 0usize;
    // Asked once, and only if there is a row to judge.
    let mut located: Option<bool> = None;
    let mut pages = Pages::default();
    while !pages.finished {
        let page = storage.note_share_page(pages.cursor.clone()).await?;
        if !page.rows.is_empty() && located.is_none() {
            located = Some(storage.entity_locator_complete().await?);
        }
        let mut by_owner: BTreeMap<Uuid, Vec<(Uuid, Uuid)>> = BTreeMap::new();
        for row in page.rows {
            match (row.owner, row.note_id) {
                (Some(owner), Some(note_id)) if located == Some(true) => by_owner
                    .entry(owner)
                    .or_default()
                    .push((row.share_id, note_id)),
                _ => report.unproven += 1,
            }
        }
        for (owner, rows) in by_owner {
            let ctx = TenantContext {
                tenant_id: owner,
                session_origin: origin.to_string(),
            };
            match sweep_owner(storage, &ctx, &rows).await {
                Ok(swept) => report += swept,
                Err(e) => {
                    failures += 1;
                    tracing::error!(
                        tenant_id = %owner,
                        rows = rows.len(),
                        error = %format!("{e:#}"),
                        "shared copy sweep: tenant failed; its remaining copies are kept"
                    );
                }
            }
        }
        pages.advance(page.next)?;
    }
    if report.deleted > 0 {
        tracing::info!(
            deleted = report.deleted,
            kept = report.kept,
            "shared copy sweep: copies of permanently forgotten notes deleted"
        );
    }
    if report.unproven > 0 {
        tracing::warn!(
            unproven = report.unproven,
            locator_backfill_complete = located == Some(true),
            "shared copy sweep: kept stored note shares whose note is missing but not \
             recorded as permanently forgotten"
        );
    }
    anyhow::ensure!(
        failures == 0,
        "shared copy sweep: {failures} tenant page(s) failed and keep their copies \
         ({} deleted elsewhere); see logs",
        report.deleted
    );
    Ok(report)
}

/// Judge one page's rows of one tenant, as `(share_id, note_id)`.
async fn sweep_owner(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    rows: &[(Uuid, Uuid)],
) -> anyhow::Result<SharedCopySweep> {
    let mut missing: BTreeMap<Uuid, JournalEvidence> = BTreeMap::new();
    for note_id in rows.iter().map(|(_, note)| *note).collect::<BTreeSet<_>>() {
        if !note_exists(storage, ctx, note_id).await? {
            missing.insert(note_id, JournalEvidence::default());
        }
    }
    if !missing.is_empty() {
        read_journal_evidence(storage, ctx, &mut missing).await?;
    }
    let mut report = SharedCopySweep::default();
    for (share_id, note_id) in rows {
        match missing.get(note_id) {
            None => report.kept += 1,
            Some(evidence) if evidence.sessions.is_empty() => report.unproven += 1,
            Some(evidence) => {
                if permanently_forgotten(storage, ctx, *note_id, evidence).await? {
                    delete_copy(storage, *share_id, *note_id).await?;
                    report.deleted += 1;
                } else {
                    report.kept += 1;
                }
            }
        }
    }
    Ok(report)
}

/// Stream the tenant's journal once and note every completed forget of one of
/// the `missing` notes.
async fn read_journal_evidence(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    missing: &mut BTreeMap<Uuid, JournalEvidence>,
) -> anyhow::Result<()> {
    let mut pages = Pages::default();
    while !pages.finished {
        let page = storage
            .forget_journal_page(ctx, pages.cursor.clone())
            .await?;
        for entry in page.rows {
            // An unfinished forget proves nothing yet: recovery finishes it,
            // and deletes the copies itself if it is a hard one.
            if entry.status != "completed" || !matches!(entry.mode.as_str(), "hard" | "retract") {
                continue;
            }
            let targets = match decode_targets(&entry.target_ids) {
                Ok(targets) => targets,
                Err(e) => {
                    tracing::warn!(
                        forget_id = %entry.forget_id,
                        error = %e,
                        "shared copy sweep: a completed forget journal is unreadable and \
                         proves nothing"
                    );
                    continue;
                }
            };
            for target in targets {
                if let Some(evidence) = missing.get_mut(&target.object_id) {
                    evidence.hard |= entry.mode == "hard";
                    evidence.sessions.insert(target.session_id);
                }
            }
        }
        pages.advance(page.next)?;
    }
    Ok(())
}

/// Whether a note the journal names is gone for good.
async fn permanently_forgotten(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    note_id: Uuid,
    evidence: &JournalEvidence,
) -> anyhow::Result<bool> {
    // A retraction record is dropped only by a restore or a finished purge.
    // While it is there the purge has not finished, and will do this itself.
    if !evidence.hard && storage.retraction_get_latest(ctx, note_id).await?.is_some() {
        return Ok(false);
    }
    for session_id in &evidence.sessions {
        if storage
            .entity_get_by_id(ctx, *session_id, note_id)
            .await?
            .is_some()
        {
            return Ok(false);
        }
    }
    // Again, now that the journal has been read: a scope move in between
    // could have hidden the note from the first check.
    Ok(!note_exists(storage, ctx, note_id).await?)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::forget::{
        self, CandidateRef, ConfirmResult, FORGET_LEASE_SECS, FORGET_LEASE_SKEW_MARGIN_SECS,
        ForgetMode, ForgetToken,
    };
    use crate::storage::mock::{MockNoteShare, MockStorage};
    use crate::types::{EntityEntry, ForgetJournalEntry, TemporalEvent};

    const KEY: &[u8] = b"forget-test-key-0000000000000000";
    const PURGE_DAYS: u32 = 7;

    fn ctx() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        }
    }

    /// After the restore window of anything retracted by now.
    fn after_window() -> jiff::Timestamp {
        jiff::Timestamp::now() + jiff::SignedDuration::from_hours(i64::from(PURGE_DAYS) * 24 + 1)
    }

    /// After the lease of any forget started by now has run out.
    fn after_lease() -> jiff::Timestamp {
        jiff::Timestamp::now()
            + jiff::SignedDuration::from_secs(FORGET_LEASE_SECS + FORGET_LEASE_SKEW_MARGIN_SECS + 1)
    }

    async fn put_note(store: &MockStorage, ctx: &TenantContext, session_id: Uuid) -> EntityEntry {
        let note = EntityEntry {
            tenant_id: ctx.tenant_id,
            entity_id: Uuid::new_v4(),
            session_id,
            entity_name: "a note".into(),
            entity_type: "fact".into(),
            context_snippet: "private text".into(),
            confidence: 1.0,
            created_at: jiff::Timestamp::now(),
            ..Default::default()
        };
        store.entity_put(ctx, &note).await.unwrap();
        note
    }

    /// Store a share as release 0.59.2 did.
    async fn put_share(store: &MockStorage, owner: Uuid, note_id: Uuid) -> Uuid {
        let share_id = Uuid::new_v4();
        store.note_shares.lock().await.insert(
            share_id,
            MockNoteShare {
                owner: Some(owner),
                note_id: Some(note_id),
                entitlement_json: r#"{"content":{"FrozenSummary":"private text"}}"#.into(),
            },
        );
        share_id
    }

    /// Store a share row that names no owner.
    async fn put_ownerless_share(store: &MockStorage, note_id: Option<Uuid>) -> Uuid {
        let share_id = Uuid::new_v4();
        store.note_shares.lock().await.insert(
            share_id,
            MockNoteShare {
                owner: None,
                note_id,
                entitlement_json: String::new(),
            },
        );
        share_id
    }

    async fn shares(store: &MockStorage) -> BTreeSet<Uuid> {
        store.note_shares.lock().await.keys().copied().collect()
    }

    async fn forget_notes(
        store: &MockStorage,
        ctx: &TenantContext,
        notes: &[&EntityEntry],
        mode: ForgetMode,
    ) -> anyhow::Result<ConfirmResult> {
        let now = jiff::Timestamp::now();
        let token = ForgetToken {
            candidates: notes
                .iter()
                .map(|note| CandidateRef {
                    object_id: note.entity_id,
                    object_type: "entity".into(),
                    session_id: note.session_id,
                    content_hash: forget::entity_content_hash(note),
                })
                .collect(),
            scope_hash: "scope".into(),
            created_at: now.as_second(),
            tenant_id: ctx.tenant_id,
            actor: ctx.session_origin.clone(),
            nonce: Uuid::new_v4(),
        };
        let ids: Vec<Uuid> = notes.iter().map(|note| note.entity_id).collect();
        forget::confirm(
            store,
            ctx,
            &forget::encode(&token, KEY)?,
            &ids,
            mode,
            true,
            "r",
            "tester",
            KEY,
            600,
            PURGE_DAYS,
            25,
            now,
        )
        .await
    }

    /// A journal row as an earlier release wrote it: `(note, session)` targets.
    async fn put_journal(
        store: &MockStorage,
        ctx: &TenantContext,
        targets: &[(Uuid, Uuid)],
        mode: &str,
        status: &str,
    ) {
        let targets: Vec<_> = targets
            .iter()
            .map(|(note, session)| {
                serde_json::json!({
                    "object_type": "entity", "object_id": note, "session_id": session,
                })
            })
            .collect();
        let at = jiff::Timestamp::now();
        store.forget_journal.lock().await.push(ForgetJournalEntry {
            tenant_id: ctx.tenant_id,
            forget_id: Uuid::new_v4(),
            target_ids: serde_json::to_string(&targets).unwrap(),
            mode: mode.into(),
            step_states: "{}".into(),
            status: status.into(),
            reason: "r".into(),
            actor: "tester".into(),
            created_at: at,
            updated_at: at,
            lease_version: None,
            lease_expires_at: None,
        });
    }

    async fn recover(store: &MockStorage, ctx: &TenantContext) -> anyhow::Result<usize> {
        forget::recover_unfinished_forgets(store, ctx, PURGE_DAYS, after_lease()).await
    }

    async fn retention_sweep(store: &MockStorage) -> forget::RetentionSweepReport {
        forget::sweep_registered_tenants(store, "test", PURGE_DAYS, jiff::Timestamp::now())
            .await
            .unwrap()
    }

    async fn sweep(store: &MockStorage) -> SharedCopySweep {
        sweep_forgotten_copies(store, "test").await.unwrap()
    }

    fn swept(deleted: usize, kept: usize, unproven: usize) -> SharedCopySweep {
        SharedCopySweep {
            deleted,
            kept,
            unproven,
        }
    }

    // ─── New forgets ──────────────────────────────────────────────

    // A hard forget deletes every share of the notes it names, over more than
    // one page, and nothing else: not a share of another note, not another
    // tenant's share naming the same id, not a row with no owner.
    #[tokio::test]
    async fn a_hard_forget_deletes_only_this_tenants_shares_of_its_notes() {
        let store = MockStorage::new();
        let (tenant, other) = (ctx(), ctx());
        let sid = Uuid::new_v4();
        let a = put_note(&store, &tenant, sid).await;
        let b = put_note(&store, &tenant, sid).await;
        let living = put_note(&store, &tenant, sid).await;
        for note in [&a, &a, &a, &b, &b] {
            put_share(&store, tenant.tenant_id, note.entity_id).await;
        }
        let kept = BTreeSet::from([
            put_share(&store, tenant.tenant_id, living.entity_id).await,
            put_share(&store, other.tenant_id, a.entity_id).await,
            put_ownerless_share(&store, Some(a.entity_id)).await,
        ]);

        let result = forget_notes(&store, &tenant, &[&a, &b], ForgetMode::Hard)
            .await
            .unwrap();

        assert_eq!(result.forgotten.len(), 2);
        assert_eq!(shares(&store).await, kept);
        let journal = store.forget_journal.lock().await;
        let steps = &journal[0].step_states;
        assert!(steps.contains(r#""shared_copies":"done""#), "{steps}");
    }

    // A retract is reversible, so neither it nor the restore touches a share,
    // and the sweep leaves the share of a retracted note alone as well.
    #[tokio::test]
    async fn a_retract_and_its_restore_leave_the_share_intact() {
        let store = MockStorage::new();
        let tenant = ctx();
        let note = put_note(&store, &tenant, Uuid::new_v4()).await;
        put_share(&store, tenant.tenant_id, note.entity_id).await;
        let before = store.note_shares.lock().await.clone();

        forget_notes(&store, &tenant, &[&note], ForgetMode::Retract)
            .await
            .unwrap();
        assert_eq!(sweep(&store).await, swept(0, 1, 0));
        assert_eq!(*store.note_shares.lock().await, before);

        let now = jiff::Timestamp::now();
        assert!(
            forget::restore(&store, &tenant, note.entity_id, PURGE_DAYS, now)
                .await
                .unwrap()
        );
        assert_eq!(sweep(&store).await, swept(0, 1, 0));
        assert_eq!(*store.note_shares.lock().await, before);
    }

    // The purge that makes a retract permanent deletes the shares, in one pass
    // over the table however many notes it purges.
    #[tokio::test]
    async fn the_purge_of_expired_retractions_deletes_their_shares_in_one_pass() {
        let store = MockStorage::new();
        let tenant = ctx();
        let sid = Uuid::new_v4();
        let a = put_note(&store, &tenant, sid).await;
        let b = put_note(&store, &tenant, sid).await;
        let living = put_note(&store, &tenant, sid).await;
        put_share(&store, tenant.tenant_id, a.entity_id).await;
        put_share(&store, tenant.tenant_id, b.entity_id).await;
        let kept = put_share(&store, tenant.tenant_id, living.entity_id).await;
        forget_notes(&store, &tenant, &[&a, &b], ForgetMode::Retract)
            .await
            .unwrap();

        let purged = forget::purge_expired_retractions(&store, &tenant, after_window())
            .await
            .unwrap();

        assert_eq!(purged, 2);
        assert_eq!(shares(&store).await, BTreeSet::from([kept]));
        assert!(store.retractions.lock().await.is_empty());
        // Three rows at two a page, deleted from while being read.
        let pages = store.note_share_pages.load(Ordering::SeqCst);
        assert!(pages <= 2, "{pages} pages: more than one pass");
    }

    // A share that cannot be cleared fails the purge, and the retraction
    // record stays so that the next run finishes it.
    #[tokio::test]
    async fn a_purge_that_cannot_clear_the_shares_keeps_its_record_for_the_next_run() {
        let store = MockStorage::new();
        let tenant = ctx();
        let note = put_note(&store, &tenant, Uuid::new_v4()).await;
        put_share(&store, tenant.tenant_id, note.entity_id).await;
        forget_notes(&store, &tenant, &[&note], ForgetMode::Retract)
            .await
            .unwrap();

        *store.force_note_share_error.lock().await = Some("shares unreadable".into());
        let err = forget::purge_expired_retractions(&store, &tenant, after_window())
            .await
            .expect_err("a purge that leaves the text behind is not a purge");
        assert!(err.to_string().contains("1 of 1"), "{err}");
        assert_eq!(store.retractions.lock().await.len(), 1);

        *store.force_note_share_error.lock().await = None;
        let kept = sweep(&store).await;
        assert_eq!(kept, swept(0, 1, 0), "the open purge still owns the share");
        let purged = forget::purge_expired_retractions(&store, &tenant, after_window())
            .await
            .unwrap();
        assert_eq!(purged, 1);
        assert!(shares(&store).await.is_empty());
    }

    // The forget must not report success while the text is still there, and
    // recovery must finish it although the note itself is already gone.
    #[tokio::test]
    async fn a_hard_forget_that_cannot_clear_the_shares_fails_and_is_finished_by_recovery() {
        let store = MockStorage::new();
        let tenant = ctx();
        let note = put_note(&store, &tenant, Uuid::new_v4()).await;
        put_share(&store, tenant.tenant_id, note.entity_id).await;
        *store.force_note_share_error.lock().await = Some("shares unreadable".into());

        let err = forget_notes(&store, &tenant, &[&note], ForgetMode::Hard)
            .await
            .expect_err("the text is still stored");
        assert!(err.to_string().contains("shares unreadable"), "{err}");
        assert!(store.entities.lock().await.is_empty());
        recover(&store, &tenant)
            .await
            .expect_err("still unreadable, so still unfinished");

        *store.force_note_share_error.lock().await = None;
        assert_eq!(recover(&store, &tenant).await.unwrap(), 1);
        assert!(shares(&store).await.is_empty());
    }

    // Crash a hard forget before each of its writes in turn: once recovery has
    // run, neither the note, nor its facts, nor its shares are left, unless the
    // crash came before the journal committed the forget at all.
    #[tokio::test]
    async fn a_hard_forget_crashed_at_any_write_is_finished_by_recovery() {
        for writes in 0..64 {
            let store = MockStorage::new();
            let tenant = ctx();
            let note = put_note(&store, &tenant, Uuid::new_v4()).await;
            let fact = TemporalEvent {
                tenant_id: tenant.tenant_id,
                entity_id: note.entity_id,
                event_time: jiff::Timestamp::now(),
                event_id: Uuid::new_v4(),
                fact_text: "private fact".into(),
                supersedes_id: None,
                valid_until: None,
                source_session: note.session_id,
                confidence: 1.0,
            };
            store.temporal_put(&tenant, &fact).await.unwrap();
            put_share(&store, tenant.tenant_id, note.entity_id).await;
            put_share(&store, tenant.tenant_id, note.entity_id).await;

            store.arm_forget_crash(writes);
            let confirmed = forget_notes(&store, &tenant, &[&note], ForgetMode::Hard).await;
            store.disarm_forget_crash();
            if confirmed.is_ok() {
                assert!(shares(&store).await.is_empty());
                assert!(writes > 8, "only {writes} crash points were reached");
                return;
            }
            let committed = !store.forget_journal.lock().await.is_empty();
            recover(&store, &tenant).await.unwrap();
            let left = [
                store.entities.lock().await.len(),
                store.temporal_events.lock().await.len(),
                shares(&store).await.len(),
            ];
            let expected = if committed { [0, 0, 0] } else { [1, 1, 2] };
            assert_eq!(left, expected, "notes, facts, shares at write {writes}");
        }
        panic!("the forget never ran to completion");
    }

    // An interrupted scope move leaves a note in two sessions. Forgetting one
    // leaves the other, so the note still exists and so does its share.
    #[tokio::test]
    async fn a_note_still_in_another_session_keeps_its_share() {
        let store = MockStorage::new();
        let tenant = ctx();
        let note = put_note(&store, &tenant, Uuid::new_v4()).await;
        let copy = EntityEntry {
            session_id: Uuid::new_v4(),
            ..note.clone()
        };
        store.entity_put(&tenant, &copy).await.unwrap();
        let share = put_share(&store, tenant.tenant_id, note.entity_id).await;

        forget_notes(&store, &tenant, &[&note], ForgetMode::Hard)
            .await
            .unwrap();
        assert_eq!(shares(&store).await, BTreeSet::from([share]));
        assert_eq!(sweep(&store).await, swept(0, 1, 0));

        forget_notes(&store, &tenant, &[&copy], ForgetMode::Hard)
            .await
            .unwrap();
        assert!(shares(&store).await.is_empty());
    }

    // Recovery of a hard forget whose note has since moved to another session
    // keeps the note's share.
    #[tokio::test]
    async fn recovery_leaves_a_note_that_moved_alone() {
        let store = MockStorage::new();
        let tenant = ctx();
        let note = put_note(&store, &tenant, Uuid::new_v4()).await;
        let share = put_share(&store, tenant.tenant_id, note.entity_id).await;
        let was_in = Uuid::new_v4();
        put_journal(
            &store,
            &tenant,
            &[(note.entity_id, was_in)],
            "hard",
            "in_progress",
        )
        .await;

        assert_eq!(recover(&store, &tenant).await.unwrap(), 1);
        assert_eq!(shares(&store).await, BTreeSet::from([share]));
    }

    // ─── Leftovers of earlier releases ────────────────────────────

    // The retention sweep deletes what an earlier release's hard forget and
    // purge left, and running it again finds nothing more to do.
    #[tokio::test]
    async fn the_retention_sweep_deletes_leftovers_of_earlier_permanent_forgets() {
        let store = MockStorage::new();
        let (a, b) = (ctx(), ctx());
        let (hard, purged, sid) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for _ in 0..3 {
            put_share(&store, a.tenant_id, hard).await;
            put_share(&store, b.tenant_id, purged).await;
        }
        // Enough journals that the evidence need not be on the first page.
        for _ in 0..5 {
            put_journal(&store, &a, &[(Uuid::new_v4(), sid)], "hard", "completed").await;
        }
        let batch = [(Uuid::new_v4(), sid), (hard, sid)];
        put_journal(&store, &a, &batch, "hard", "completed").await;
        put_journal(&store, &b, &[(purged, sid)], "retract", "completed").await;

        let report = retention_sweep(&store).await;
        assert_eq!(report.shared_copies, swept(6, 0, 0));
        assert_eq!(report.shared_copies_error, None);
        assert!(shares(&store).await.is_empty());
        assert_eq!(retention_sweep(&store).await.shared_copies, swept(0, 0, 0));
    }

    // Everything that is not proven to be permanently forgotten stays.
    #[tokio::test]
    async fn the_sweep_keeps_every_share_it_has_no_proof_against() {
        let store = MockStorage::new();
        let (tenant, other) = (ctx(), ctx());
        let (sid, owner) = (Uuid::new_v4(), tenant.tenant_id);

        let living = put_note(&store, &tenant, sid).await;
        // Retracted once, then restored.
        let restored = put_note(&store, &tenant, sid).await;
        let target = [(restored.entity_id, sid)];
        put_journal(&store, &tenant, &target, "retract", "completed").await;
        // Forgotten in one session, stored in another.
        let elsewhere = put_note(&store, &tenant, Uuid::new_v4()).await;
        let target = [(elsewhere.entity_id, sid)];
        put_journal(&store, &tenant, &target, "hard", "completed").await;
        for note in [&living, &restored, &elsewhere] {
            put_share(&store, owner, note.entity_id).await;
        }
        assert_eq!(sweep(&store).await, swept(0, 3, 0));

        // An id that never named a note.
        put_share(&store, owner, Uuid::new_v4()).await;
        // Forgotten, but by another tenant: not this owner's journal.
        let theirs = Uuid::new_v4();
        put_share(&store, owner, theirs).await;
        put_journal(&store, &other, &[(theirs, sid)], "hard", "completed").await;
        // A forget that has not finished.
        let pending = Uuid::new_v4();
        put_share(&store, owner, pending).await;
        put_journal(&store, &tenant, &[(pending, sid)], "hard", "in_progress").await;
        put_ownerless_share(&store, None).await;
        // An unreadable journal proves nothing and stops nothing.
        store.forget_journal.lock().await[0].target_ids = "not json".into();

        let before = store.note_shares.lock().await.clone();
        assert_eq!(sweep(&store).await, swept(0, 3, 4));
        assert_eq!(*store.note_shares.lock().await, before);
    }

    // Until every old row is in the locator, a note with no location may still
    // exist, so nothing is deleted whatever the journal says.
    #[tokio::test]
    async fn the_sweep_waits_for_the_locator_backfill() {
        let store = MockStorage::new();
        let tenant = ctx();
        let (note, sid) = (Uuid::new_v4(), Uuid::new_v4());
        put_share(&store, tenant.tenant_id, note).await;
        put_journal(&store, &tenant, &[(note, sid)], "hard", "completed").await;
        store
            .entity_locator_incomplete
            .store(true, Ordering::SeqCst);
        assert_eq!(sweep(&store).await, swept(0, 0, 1));
        store
            .entity_locator_incomplete
            .store(false, Ordering::SeqCst);
        assert_eq!(sweep(&store).await, swept(1, 0, 0));
    }

    // A failed read is an error, not an absence: nothing is deleted, and the
    // retention sweep reports it.
    #[tokio::test]
    async fn a_sweep_that_cannot_read_reports_it_and_deletes_nothing() {
        let store = MockStorage::new();
        let tenant = ctx();
        let (note, sid) = (Uuid::new_v4(), Uuid::new_v4());
        put_share(&store, tenant.tenant_id, note).await;
        put_journal(&store, &tenant, &[(note, sid)], "hard", "completed").await;
        *store.force_note_share_error.lock().await = Some("shares unreadable".into());

        let report = retention_sweep(&store).await;
        let error = report.shared_copies_error.expect("the failure is reported");
        assert!(error.contains("shares unreadable"), "{error}");
        assert_eq!(shares(&store).await.len(), 1);
    }

    // One tenant whose copy cannot be deleted does not stop the others.
    #[tokio::test]
    async fn a_tenant_that_fails_is_reported_and_the_others_are_swept() {
        let store = MockStorage::new();
        let sid = Uuid::new_v4();
        for tenant in [ctx(), ctx()] {
            let note = Uuid::new_v4();
            put_share(&store, tenant.tenant_id, note).await;
            put_journal(&store, &tenant, &[(note, sid)], "hard", "completed").await;
        }
        store.arm_forget_crash(1);
        let err = sweep_forgotten_copies(&store, "test")
            .await
            .expect_err("one tenant's copy is still there");
        store.disarm_forget_crash();
        assert!(err.to_string().contains("1 tenant page(s) failed"), "{err}");
        assert_eq!(shares(&store).await.len(), 1);
        assert_eq!(sweep(&store).await, swept(1, 0, 0));
    }

    // With no share stored, a forget and a sweep each cost one empty read.
    #[tokio::test]
    async fn an_empty_table_costs_one_read() {
        let store = MockStorage::new();
        let tenant = ctx();
        let note = put_note(&store, &tenant, Uuid::new_v4()).await;
        forget_notes(&store, &tenant, &[&note], ForgetMode::Hard)
            .await
            .unwrap();
        assert_eq!(store.note_share_pages.load(Ordering::SeqCst), 1);
        assert_eq!(sweep(&store).await, SharedCopySweep::default());
        assert_eq!(store.note_share_pages.load(Ordering::SeqCst), 2);
        assert_eq!(store.forget_journal_pages.load(Ordering::SeqCst), 0);
    }

    // A backend that hands back the same cursor for ever is an error.
    #[test]
    fn a_page_that_does_not_advance_is_an_error() {
        let cursor = || Some(PageCursor(Arc::from([1u8].as_slice())));
        let mut pages = Pages::default();
        pages.advance(cursor()).unwrap();
        assert!(!pages.finished);
        pages.advance(cursor()).unwrap_err();
        pages.advance(None).unwrap();
        assert!(pages.finished);
    }
}
