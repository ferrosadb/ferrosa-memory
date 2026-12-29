//! What a forget does to authority scores, and that a restore undoes it.

use super::authority::{DEPENDENT, FORGOTTEN};
use super::*;
use crate::storage::mock::MockStorage;
use crate::types::{TypedEdge, WarmthEntry};

const KEY: &[u8] = b"authority-test-key-0000000000000";

struct Fixture {
    store: MockStorage,
    ctx: TenantContext,
    session: Uuid,
}

impl Fixture {
    fn new() -> Self {
        Self {
            store: MockStorage::new(),
            ctx: TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: "authority-test".into(),
            },
            session: Uuid::new_v4(),
        }
    }

    /// An entry with a reputation and a rank.
    async fn entry(&self, name: &str, reputation: f64, pagerank: f64) -> Uuid {
        let entity_id = Uuid::new_v4();
        self.store
            .entity_put(
                &self.ctx,
                &EntityEntry {
                    tenant_id: self.ctx.tenant_id,
                    entity_id,
                    session_id: self.session,
                    entity_name: name.into(),
                    context_snippet: name.into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        self.score(entity_id, reputation, pagerank).await;
        entity_id
    }

    async fn score(&self, entity_id: Uuid, reputation: f64, pagerank: f64) {
        let now = jiff::Timestamp::now();
        let entry = WarmthEntry {
            tenant_id: self.ctx.tenant_id,
            entity_id,
            session_id: self.session,
            warmth: 0.6,
            pagerank,
            reputation,
            last_accessed_at: now,
            access_count: 3,
            decay_zone: crate::types::DecayZone::Knowledge,
            updated_at: now,
            decayed_at: None,
        };
        self.store.warmth_put(&self.ctx, &entry).await.unwrap();
    }

    /// `(reputation, pagerank)`, checking that nothing else of the row moved.
    async fn scores(&self, entity_id: Uuid) -> (f64, f64) {
        let row = self.store.warmth_get(&self.ctx, entity_id).await.unwrap();
        let row = row.expect("a warmth row");
        assert_eq!(row.session_id, self.session);
        assert_eq!((row.warmth, row.access_count), (0.6, 3));
        (row.reputation, row.pagerank)
    }

    async fn depends_on(&self, src_id: Uuid, dst_id: Uuid) {
        let edge = TypedEdge {
            tenant_id: self.ctx.tenant_id,
            session_id: self.session,
            src_id,
            edge_type: "depends_on".into(),
            dst_id,
            weight: 1.0,
            metadata: None,
            created_at: jiff::Timestamp::now(),
        };
        self.store.typed_edge_put(&self.ctx, &edge).await.unwrap();
    }

    async fn forget(&self, ids: &[Uuid]) -> ConfirmResult {
        let mut candidates = Vec::new();
        for id in ids {
            let entity = self
                .store
                .entity_get_by_id(&self.ctx, self.session, *id)
                .await
                .unwrap()
                .unwrap();
            candidates.push(CandidateRef {
                object_id: *id,
                object_type: "entity".into(),
                session_id: self.session,
                content_hash: entity_content_hash(&entity),
            });
        }
        let token = ForgetToken {
            candidates,
            scope_hash: "authority-test".into(),
            created_at: jiff::Timestamp::now().as_second(),
            tenant_id: self.ctx.tenant_id,
            actor: self.ctx.session_origin.clone(),
            nonce: Uuid::new_v4(),
        };
        confirm(
            &self.store,
            &self.ctx,
            &encode(&token, KEY).unwrap(),
            ids,
            ForgetMode::Retract,
            false,
            "r",
            "tester",
            KEY,
            600,
            7,
            25,
            jiff::Timestamp::now(),
        )
        .await
        .unwrap()
    }

    /// Forget as releases before this one did: the scores are lowered and the
    /// journal says nothing of what they were.
    async fn forget_unrecorded(&self, id: Uuid) {
        let forgotten = self.forget(&[id]).await;
        let mut journals = self.store.forget_journal.lock().await;
        let journal = journals
            .iter_mut()
            .find(|entry| entry.forget_id == forgotten.forget_id)
            .unwrap();
        let mut targets: serde_json::Value = serde_json::from_str(&journal.target_ids).unwrap();
        assert!(
            targets[0]
                .as_object_mut()
                .unwrap()
                .remove("prior_authority")
                .is_some()
        );
        journal.target_ids = targets.to_string();
    }

    async fn restore(&self, id: Uuid) -> bool {
        restore(&self.store, &self.ctx, id, 7, jiff::Timestamp::now())
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn a_restore_puts_back_the_scores_of_the_entry_and_its_dependents() {
    let f = Fixture::new();
    let entry = f.entry("Valve", 0.4, 0.7).await;
    let dependent = f.entry("Pump", 0.25, 0.5).await;
    f.depends_on(dependent, entry).await;

    let result = f.forget(&[entry]).await;
    assert_eq!(result.authority.forgotten_hard_negative, [entry]);
    assert_eq!(result.authority.dependents_demoted, [dependent]);
    assert_eq!(f.scores(entry).await, (FORGOTTEN, 0.0));
    assert_eq!(f.scores(dependent).await, (DEPENDENT, 0.5));

    assert!(f.restore(entry).await);
    assert_eq!(f.scores(entry).await, (0.4, 0.7));
    assert_eq!(f.scores(dependent).await, (0.25, 0.5));
}

/// A dependent of two forgotten entries stays lowered until both are back, and
/// then has its own score, in either order.
#[tokio::test]
async fn a_dependent_of_two_forgotten_entries_waits_for_both() {
    for first_back in [0, 1] {
        let f = Fixture::new();
        let entries = [
            f.entry("Valve", 0.4, 0.7).await,
            f.entry("Hose", 0.0, 0.1).await,
        ];
        let dependent = f.entry("Pump", 0.25, 0.5).await;
        for entry in entries {
            f.depends_on(dependent, entry).await;
            f.forget(&[entry]).await;
        }

        f.restore(entries[first_back]).await;
        assert_eq!(f.scores(dependent).await, (DEPENDENT, 0.5));
        f.restore(entries[1 - first_back]).await;
        assert_eq!(f.scores(dependent).await, (0.25, 0.5));
    }
}

/// The same when one confirmation forgot both.
#[tokio::test]
async fn a_dependent_of_two_entries_of_one_forget_waits_for_both() {
    let f = Fixture::new();
    let entries = [
        f.entry("Valve", 0.4, 0.7).await,
        f.entry("Hose", 0.0, 0.1).await,
    ];
    let dependent = f.entry("Pump", 0.25, 0.5).await;
    for entry in entries {
        f.depends_on(dependent, entry).await;
    }
    f.forget(&entries).await;

    f.restore(entries[0]).await;
    assert_eq!(f.scores(dependent).await, (DEPENDENT, 0.5));
    f.restore(entries[1]).await;
    assert_eq!(f.scores(dependent).await, (0.25, 0.5));
}

/// An entry lowered as a dependent and then forgotten itself gets the score it
/// had before either, once nothing lowers it.
#[tokio::test]
async fn a_dependent_that_is_forgotten_too_gets_its_own_score_back() {
    let f = Fixture::new();
    let entry = f.entry("Valve", 0.4, 0.7).await;
    let dependent = f.entry("Pump", 0.25, 0.5).await;
    f.depends_on(dependent, entry).await;
    f.forget(&[entry]).await;
    f.forget(&[dependent]).await;

    f.restore(dependent).await;
    assert_eq!(f.scores(dependent).await, (DEPENDENT, 0.5));
    f.restore(entry).await;
    assert_eq!(f.scores(dependent).await, (0.25, 0.5));
}

#[tokio::test]
async fn a_restore_leaves_a_score_that_changed_since_the_forget() {
    let f = Fixture::new();
    let entry = f.entry("Valve", 0.4, 0.7).await;
    let dependent = f.entry("Pump", 0.25, 0.5).await;
    f.depends_on(dependent, entry).await;
    f.forget(&[entry]).await;
    f.score(dependent, -0.6, 0.5).await;

    f.restore(entry).await;
    assert_eq!(f.scores(dependent).await, (-0.6, 0.5));
}

/// A forget lowers scores. One that is lower already is not raised.
#[tokio::test]
async fn a_forget_does_not_raise_a_dependents_score() {
    let f = Fixture::new();
    let entry = f.entry("Valve", 0.4, 0.7).await;
    let dependent = f.entry("Pump", -0.8, 0.5).await;
    f.depends_on(dependent, entry).await;
    f.forget(&[entry]).await;
    assert_eq!(f.scores(dependent).await, (-0.8, 0.5));
    f.restore(entry).await;
    assert_eq!(f.scores(dependent).await, (-0.8, 0.5));
}

/// A forget that a crash cut short before it lowered anything is finished by
/// recovery, scores included, and can be restored like any other.
#[tokio::test]
async fn recovery_finishes_lowering_the_scores() {
    let f = Fixture::new();
    let entry = f.entry("Valve", 0.4, 0.7).await;
    let dependent = f.entry("Pump", 0.25, 0.5).await;
    f.depends_on(dependent, entry).await;
    f.forget(&[entry]).await;
    f.score(entry, 0.4, 0.7).await;
    f.score(dependent, 0.25, 0.5).await;
    f.store.forget_journal.lock().await[0].status = "in_progress".into();

    let later = jiff::Timestamp::now() + jiff::Span::new().hours(1);
    let recovered = recover_unfinished_forgets(&f.store, &f.ctx, 7, later).await;
    assert_eq!(recovered.unwrap(), 1);
    assert_eq!(f.scores(entry).await, (FORGOTTEN, 0.0));
    assert_eq!(f.scores(dependent).await, (DEPENDENT, 0.5));

    assert!(f.restore(entry).await);
    assert_eq!(f.scores(entry).await, (0.4, 0.7));
    assert_eq!(f.scores(dependent).await, (0.25, 0.5));
}

/// What the scores were before an older forget is not known. Neutral ones let
/// search find the entries again.
#[tokio::test]
async fn an_entry_forgotten_by_an_older_release_comes_back_neutral() {
    let f = Fixture::new();
    let entry = f.entry("Valve", 0.4, 0.7).await;
    let dependent = f.entry("Pump", 0.25, 0.5).await;
    f.depends_on(dependent, entry).await;
    f.forget_unrecorded(entry).await;

    assert!(f.restore(entry).await);
    assert_eq!(f.scores(entry).await, (0.0, 0.0));
    assert_eq!(f.scores(dependent).await, (0.0, 0.5));
}

/// An older release restored entries and left them hidden from search. A
/// second restore finds nothing retracted, and puts that right.
#[tokio::test]
async fn an_entry_an_older_release_restored_is_found_again_by_restoring_it() {
    let f = Fixture::new();
    let entry = f.entry("Valve", FORGOTTEN, 0.0).await;
    let dependent = f.entry("Pump", DEPENDENT, 0.5).await;
    f.depends_on(dependent, entry).await;

    assert!(f.restore(entry).await);
    assert_eq!(f.scores(entry).await, (0.0, 0.0));
    assert_eq!(f.scores(dependent).await, (0.0, 0.5));
    assert!(!f.restore(entry).await, "nothing is left to restore");
}

/// Forgotten again while still hidden by the older release, the entry must not
/// come back hidden.
#[tokio::test]
async fn a_restore_never_puts_back_the_score_that_hides_an_entry() {
    let f = Fixture::new();
    let entry = f.entry("Valve", FORGOTTEN, 0.0).await;
    f.forget(&[entry]).await;
    f.restore(entry).await;
    assert_eq!(f.scores(entry).await, (0.0, 0.0));
}

/// Consolidation prunes the rows of entries that score low, as a forgotten one
/// and its dependents do. The scores are recorded, so a restore still knows.
#[tokio::test]
async fn a_restore_puts_back_scores_that_consolidation_pruned() {
    let f = Fixture::new();
    let entry = f.entry("Valve", 0.4, 0.7).await;
    let dependent = f.entry("Pump", 0.25, 0.5).await;
    let plain = f.entry("Hose", 0.0, 0.0).await;
    for id in [dependent, plain] {
        f.depends_on(id, entry).await;
    }
    f.forget(&[entry]).await;
    for id in [entry, dependent, plain] {
        f.store.warmth_delete(&f.ctx, id).await.unwrap();
    }

    assert!(f.restore(entry).await);
    let reputation = async |id| {
        let row = f.store.warmth_get(&f.ctx, id).await.unwrap();
        row.map(|row| row.reputation)
    };
    assert_eq!(reputation(entry).await, Some(0.4));
    assert_eq!(reputation(dependent).await, Some(0.25));
    assert_eq!(reputation(plain).await, None, "no row, no score");
}
