//! What `smart_ingest` reports against what it wrote.
//!
//! - An outcome that says something was stored is backed by a row holding it.
//! - No entry's text or links are changed by an ingest under another name,
//!   except by a supersession, which says so.
//! - A supersession that fails part way leaves the old entry and its links as
//!   they were, and the same ingest repeated completes it without duplicates.

use uuid::Uuid;

use super::{IngestConfig, IngestDecision, smart_ingest};
use crate::storage::Storage;
use crate::storage::mock::MockStorage;
use crate::types::{EntityEntry, TenantContext, TypedEdge};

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
                session_origin: "test".into(),
            },
            session: Uuid::new_v4(),
        }
    }

    /// Ingest a session-scoped entry. `by_meaning` gives it an embedding, so
    /// the comparison is with the nearest stored entry whatever its name.
    async fn ingest(
        &self,
        name: &str,
        content: &str,
        by_meaning: bool,
    ) -> anyhow::Result<IngestDecision> {
        let embedding = [0.1, 0.2];
        smart_ingest(
            &self.store,
            &self.ctx,
            self.session,
            content,
            "project",
            by_meaning.then_some(&embedding[..]),
            None,
            &IngestConfig::default(),
            Some(name),
            None,
        )
        .await
    }

    async fn created(&self, name: &str, content: &str) -> Uuid {
        match self.ingest(name, content, false).await.unwrap() {
            IngestDecision::Created { entity_id, .. } => entity_id,
            other => panic!("expected {name:?} to be created, got {other:?}"),
        }
    }

    async fn link(&self, src_id: Uuid, dst_id: Uuid) {
        let edge = TypedEdge {
            tenant_id: self.ctx.tenant_id,
            session_id: self.session,
            src_id,
            edge_type: "related_to".into(),
            dst_id,
            weight: 1.0,
            metadata: None,
            created_at: jiff::Timestamp::now(),
        };
        self.store.typed_edge_put(&self.ctx, &edge).await.unwrap();
    }

    /// Every stored entry, as `(name, text)`, sorted.
    async fn stored(&self) -> Vec<(String, String)> {
        let entities = self.store.entities.lock().await;
        let mut rows: Vec<_> = entities
            .iter()
            .map(|e: &EntityEntry| (e.entity_name.clone(), e.context_snippet.clone()))
            .collect();
        rows.sort();
        rows
    }

    async fn links_of(&self, id: Uuid) -> usize {
        let edges = self.store.typed_edge_list_all(&self.ctx).await.unwrap();
        edges
            .iter()
            .filter(|e| e.src_id == id || e.dst_id == id)
            .count()
    }
}

fn row(name: &str, text: &str) -> (String, String) {
    (name.into(), text.into())
}

const OLD: &str = "alpha beta gamma";
/// Shares two of four words with [`OLD`]: similar enough to supersede it.
const NEW: &str = "alpha beta delta";

/// The old entry, linked to another one, ready to be superseded by meaning.
async fn linked_old_entry() -> (Fixture, Uuid) {
    let f = Fixture::new();
    let old = f.created("Old Topic", OLD).await;
    let other = f.created("Rota", "who is on call").await;
    f.link(old, other).await;
    (f, old)
}

#[tokio::test]
async fn a_supersession_that_cannot_store_the_new_entry_keeps_the_old_links() {
    let (f, old) = linked_old_entry().await;
    *f.store.force_entity_put_error.lock().await = Some(("project".into(), "node down".into()));

    let failed = f.ingest("New Topic", NEW, true).await;
    assert!(failed.is_err(), "the failure is reported: {failed:?}");
    assert_eq!(f.links_of(old).await, 1, "the old entry keeps its link");
    assert_eq!(f.stored().await[0], row("Old Topic", OLD));

    *f.store.force_entity_put_error.lock().await = None;
    let retried = f.ingest("New Topic", NEW, true).await.unwrap();
    assert!(
        matches!(retried, IngestDecision::Superseded { old_entity_id, .. } if old_entity_id == old),
        "the same ingest completes the supersession: {retried:?}"
    );
    assert_eq!(f.links_of(old).await, 0);
    let names: Vec<String> = f.stored().await.into_iter().map(|(name, _)| name).collect();
    assert_eq!(names, ["New Topic", "Old Topic", "Rota"], "no duplicates");
    let facts = f.store.temporal_events.lock().await.len();
    assert_eq!(facts, 2, "one fact for each side of the replacement");
    let links = f.store.edges.lock().await.clone();
    assert_eq!(links.len(), 1, "one SUPERSEDES edge: {links:?}");
}

/// A failure after the new entry is stored: both entries are there, and a
/// repeat updates the new one instead of storing it again.
#[tokio::test]
async fn a_supersession_that_cannot_clear_the_old_links_is_reported_and_repeatable() {
    let (f, old) = linked_old_entry().await;
    f.store.arm_forget_crash(0);

    let error = f.ingest("New Topic", NEW, true).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("is stored"),
        "the error says what was written: {error:#}"
    );
    assert_eq!(f.links_of(old).await, 1);

    f.store.disarm_forget_crash();
    let retried = f.ingest("New Topic", NEW, true).await.unwrap();
    assert!(matches!(retried, IngestDecision::Updated { .. }));
    let names: Vec<String> = f.stored().await.into_iter().map(|(name, _)| name).collect();
    assert_eq!(names, ["New Topic", "Old Topic", "Rota"], "no duplicates");
}

/// A hard forget of the replaced entry must leave no copy of its text, so the
/// new entry's history names the old one by id only.
#[tokio::test]
async fn the_history_of_a_supersession_does_not_copy_the_old_text() {
    let (f, old) = linked_old_entry().await;
    f.ingest("New Topic", NEW, true).await.unwrap();
    let facts = f.store.temporal_events.lock().await.clone();
    assert!(facts.iter().all(|fact| !fact.fact_text.contains(OLD)));
    assert!(
        facts
            .iter()
            .any(|fact| fact.fact_text.contains(&old.to_string())),
        "the history says which entry was replaced: {facts:?}"
    );
}
