//! What `smart_ingest` reports against what it wrote.
//!
//! - An outcome that says something was stored is backed by a row holding it.
//! - No entry's text or links are changed by an ingest under another name,
//!   except by a supersession, which says so and needs the names to be two
//!   spellings of one.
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
        self.ingest_as("project", name, content, by_meaning).await
    }

    /// The same for an entry of the type `entity_type`.
    async fn ingest_as(
        &self,
        entity_type: &str,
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
            entity_type,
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
    let old = f.created("Retry Policy", OLD).await;
    let other = f.created("Rota", "who is on call").await;
    f.link(old, other).await;
    (f, old)
}

#[tokio::test]
async fn a_supersession_that_cannot_store_the_new_entry_keeps_the_old_links() {
    let (f, old) = linked_old_entry().await;
    *f.store.force_entity_put_error.lock().await = Some(("project".into(), "node down".into()));

    let failed = f.ingest("retry-policy", NEW, true).await;
    assert!(failed.is_err(), "the failure is reported: {failed:?}");
    assert_eq!(f.links_of(old).await, 1, "the old entry keeps its link");
    assert_eq!(f.stored().await[0], row("Retry Policy", OLD));

    *f.store.force_entity_put_error.lock().await = None;
    let retried = f.ingest("retry-policy", NEW, true).await.unwrap();
    assert!(
        matches!(retried, IngestDecision::Superseded { old_entity_id, .. } if old_entity_id == old),
        "the same ingest completes the supersession: {retried:?}"
    );
    assert_eq!(f.links_of(old).await, 0);
    let names: Vec<String> = f.stored().await.into_iter().map(|(name, _)| name).collect();
    assert_eq!(
        names,
        ["Retry Policy", "Rota", "retry-policy"],
        "no duplicates"
    );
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

    let error = f.ingest("retry-policy", NEW, true).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("is stored"),
        "the error says what was written: {error:#}"
    );
    assert_eq!(f.links_of(old).await, 1);

    f.store.disarm_forget_crash();
    let retried = f.ingest("retry-policy", NEW, true).await.unwrap();
    assert!(matches!(retried, IngestDecision::Updated { .. }));
    let names: Vec<String> = f.stored().await.into_iter().map(|(name, _)| name).collect();
    assert_eq!(
        names,
        ["Retry Policy", "Rota", "retry-policy"],
        "no duplicates"
    );
}

/// A hard forget of the replaced entry must leave no copy of its text, so the
/// new entry's history names the old one by id only.
#[tokio::test]
async fn the_history_of_a_supersession_does_not_copy_the_old_text() {
    let (f, old) = linked_old_entry().await;
    f.ingest("retry-policy", NEW, true).await.unwrap();
    let facts = f.store.temporal_events.lock().await.clone();
    assert!(facts.iter().all(|fact| !fact.fact_text.contains(OLD)));
    assert!(
        facts
            .iter()
            .any(|fact| fact.fact_text.contains(&old.to_string())),
        "the history says which entry was replaced: {facts:?}"
    );
}

/// The entry an outcome points at as similar, if it was stored beside one.
fn similar_name(decision: &IngestDecision) -> Option<&str> {
    match decision {
        IngestDecision::Created { similar, .. } => similar.as_ref().map(|s| s.entity_name.as_str()),
        _ => None,
    }
}

#[tokio::test]
async fn similar_text_under_another_name_keeps_both_texts() {
    let f = Fixture::new();
    let two = "Nightly backup runs at two in the morning on the main server";
    let four = "Nightly backup runs at four in the morning on the main server";
    f.created("Backup windows", two).await;

    let decision = f.ingest("Backup window", four, false).await.unwrap();
    assert_eq!(similar_name(&decision), Some("Backup windows"));
    assert_eq!(
        f.stored().await,
        [row("Backup window", four), row("Backup windows", two)]
    );
}

#[tokio::test]
async fn a_long_text_that_differs_only_in_a_date_is_stored() {
    let f = Fixture::new();
    let freeze = |date: &str| {
        format!(
            "The release freeze for the billing service starts on the date below and nobody may \
             merge schema changes payment rules or invoice templates before the owner has \
             signed the checklist {date}"
        )
    };
    let (march, april) = (freeze("2026-03-01"), freeze("2026-04-01"));
    f.created("Release freezes", &march).await;

    let decision = f.ingest("Release freeze", &april, false).await.unwrap();
    assert_eq!(similar_name(&decision), Some("Release freezes"));
    assert_eq!(
        f.stored().await,
        [
            row("Release freeze", &april),
            row("Release freezes", &march)
        ]
    );
}

#[tokio::test]
async fn the_same_text_under_a_variant_of_the_name_is_skipped_and_says_so() {
    let f = Fixture::new();
    f.created("Backup windows", "Nightly at two").await;

    let decision = f
        .ingest("Backup window", "Nightly  at two\n", false)
        .await
        .unwrap();
    match decision {
        IngestDecision::Skipped { reason, .. } => {
            assert!(reason.contains("Backup windows"), "{reason}");
            assert!(reason.contains("nothing was written"), "{reason}");
        }
        other => panic!("expected Skipped, got {other:?}"),
    }
    assert_eq!(f.stored().await, [row("Backup windows", "Nightly at two")]);
}

/// Names that number things name different things, whatever their texts say.
#[tokio::test]
async fn numbered_names_are_never_taken_for_one_another() {
    for (first, second) in [
        // The same text, a similar one, and one similar enough to supersede.
        ("Runs Debian in rack two", "Runs Debian in rack two"),
        (
            "Runs Debian with 64 GB in rack two",
            "Runs Debian with 64 GB in rack nine",
        ),
        (OLD, NEW),
    ] {
        for (one, two) in [("Server 1", "Server 2"), ("Plan A", "Plan B")] {
            let f = Fixture::new();
            let old = f.created(one, first).await;
            let other = f.created("Rota", "who is on call").await;
            f.link(old, other).await;

            let decision = f.ingest(two, second, true).await.unwrap();
            assert!(
                matches!(decision, IngestDecision::Created { .. }),
                "{one} / {two}: {decision:?}"
            );
            assert_eq!(f.links_of(old).await, 1, "{one} keeps its link");
            let stored = f.stored().await;
            assert!(stored.contains(&row(one, first)) && stored.contains(&row(two, second)));
        }
    }
}

/// With an embedding the nearest entry can have any name. The same text under
/// an unrelated name is a second thing, not a duplicate.
#[tokio::test]
async fn the_same_text_under_an_unrelated_name_is_stored() {
    let f = Fixture::new();
    f.created("Billing", "Owned by the platform team").await;
    let decision = f
        .ingest("Shipping", "Owned by the platform team", true)
        .await
        .unwrap();
    assert_eq!(similar_name(&decision), Some("Billing"));
    assert_eq!(f.stored().await.len(), 2);
}

/// Texts similar enough to supersede, under names of two things: names with
/// nothing in common, which the nearest entry by meaning can have, and names
/// that contain one another. Both entries and the links stay.
#[tokio::test]
async fn an_entry_with_the_name_of_another_thing_is_not_superseded() {
    for (one, two) in [
        ("Printer in the north hall", "Coffee machine"),
        ("Anna Lind", "Anna Lindqvist"),
        ("Payments ledger export", "Payments ledger"),
        ("C++", "C"),
        ("Zone 5", "Zone -5"),
    ] {
        for by_meaning in [true, false] {
            let f = Fixture::new();
            let old = f.created(one, OLD).await;
            let other = f.created("Rota", "who is on call").await;
            f.link(old, other).await;

            let decision = f.ingest(two, NEW, by_meaning).await.unwrap();
            assert!(
                matches!(decision, IngestDecision::Created { .. }),
                "{one} / {two}: {decision:?}"
            );
            assert_eq!(f.links_of(old).await, 1, "{one} keeps its link");
            let stored = f.stored().await;
            assert!(stored.contains(&row(one, OLD)) && stored.contains(&row(two, NEW)));
        }
    }
}

/// A name of one type and the same name of another are two things. The texts
/// range from nothing in common to the same.
#[tokio::test]
async fn an_entry_of_another_type_is_not_overwritten() {
    for text in ["a planet", NEW, OLD] {
        for name in ["Mercury", "mercury"] {
            for by_meaning in [true, false] {
                let f = Fixture::new();
                let project = f.created("Mercury", OLD).await;
                let other = f.created("Rota", "who is on call").await;
                f.link(project, other).await;

                let decision = f.ingest_as("bug", name, text, by_meaning).await.unwrap();
                assert_eq!(similar_name(&decision), Some("Mercury"), "{decision:?}");
                assert_eq!(f.links_of(project).await, 1);
                let stored = f.stored().await;
                assert!(stored.contains(&row("Mercury", OLD)), "{stored:?}");
                assert!(stored.contains(&row(name, text)), "{stored:?}");
            }
        }
    }
}

/// The nearest entries by meaning can be about something else while the one of
/// that name comes after them.
#[tokio::test]
async fn an_entry_of_the_same_name_is_compared_before_a_nearer_one() {
    let f = Fixture::new();
    for name in [
        "Coffee machine",
        "Harbor crane",
        "Night shift",
        "Label roll",
    ] {
        f.created(name, NEW).await;
    }
    let old = f.created("Retry Policy", OLD).await;
    let decision = f.ingest("retry-policy", NEW, true).await.unwrap();
    assert!(
        matches!(decision, IngestDecision::Superseded { old_entity_id, .. } if old_entity_id == old),
        "{decision:?}"
    );
}

/// Ingest texts without a name, as an agent does that leaves it out.
async fn ingest_unnamed(f: &Fixture, content: &str, by_meaning: bool) -> IngestDecision {
    let embedding = [0.1, 0.2];
    smart_ingest(
        &f.store,
        &f.ctx,
        f.session,
        content,
        "tool",
        by_meaning.then_some(&embedding[..]),
        None,
        &IngestConfig::default(),
        None,
        None,
    )
    .await
    .unwrap()
}

/// The name is then guessed from the text, and two texts that mention one thing
/// get the same guess. That does not make the second a new version of the first.
#[tokio::test]
async fn texts_without_a_name_never_replace_one_another() {
    let texts = [
        "Docker runs on the build box",
        "Docker licence expires in May",
        "Docker runs on the build machine",
        // The same opening words as the one before, too.
        "Docker runs on the build machine in the north hall and nowhere else",
        "Docker runs on the build machine in the south hall and nowhere else",
    ];
    for by_meaning in [true, false] {
        let f = Fixture::new();
        for text in texts {
            let decision = ingest_unnamed(&f, text, by_meaning).await;
            assert!(
                matches!(decision, IngestDecision::Created { .. }),
                "{text}: {decision:?}"
            );
        }
        // Each repeat finds its own text, under whatever name it was stored.
        for text in texts {
            let decision = ingest_unnamed(&f, text, by_meaning).await;
            assert!(
                matches!(decision, IngestDecision::Skipped { .. }),
                "{text}: {decision:?}"
            );
        }
        let stored = f.stored().await;
        let mut kept: Vec<_> = stored.iter().map(|(_, text)| text.as_str()).collect();
        kept.sort_unstable();
        let mut expected = texts;
        expected.sort_unstable();
        assert_eq!(kept, expected);
        let names: std::collections::BTreeSet<_> = stored.iter().map(|(name, _)| name).collect();
        assert_eq!(names.len(), texts.len(), "one name each: {stored:?}");
    }
}

/// Nor does a guessed name replace the entry somebody stored under it.
#[tokio::test]
async fn a_text_without_a_name_leaves_a_named_entry_as_it_is() {
    for by_meaning in [true, false] {
        for name in ["Docker", "docker"] {
            let f = Fixture::new();
            f.ingest_as("tool", name, OLD, false).await.unwrap();
            let text = "Docker alpha beta delta";
            let decision = ingest_unnamed(&f, text, by_meaning).await;
            assert!(
                matches!(decision, IngestDecision::Created { .. }),
                "{name}: {decision:?}"
            );
            let stored = f.stored().await;
            assert!(stored.contains(&row(name, OLD)), "{stored:?}");
            assert!(stored.iter().any(|(_, t)| t == text), "{stored:?}");
        }
    }
}

/// The id of a replacement is derived from the entry it replaces. By the time
/// the same name replaces that entry again, the row under the id can belong to
/// something else, and must not take the new text.
#[tokio::test]
async fn a_replacement_does_not_take_the_row_of_another_entry() {
    type Change = fn(&mut EntityEntry);
    let changes: [(&str, Change); 3] = [
        ("renamed", |e| e.entity_name = "Backoff policy".into()),
        ("given another type", |e| e.entity_type = "bug".into()),
        ("hidden", |e| {
            e.state = crate::types::MemoryState::Unavailable
        }),
    ];
    for (what, change) in changes {
        let (f, old) = linked_old_entry().await;
        let first = f.ingest("retry-policy", NEW, true).await.unwrap();
        let IngestDecision::Superseded {
            new_entity_id: first,
            ..
        } = first
        else {
            panic!("expected Superseded, got {first:?}");
        };
        let kept = {
            let mut entities = f.store.entities.lock().await;
            let entry = entities.iter_mut().find(|e| e.entity_id == first).unwrap();
            change(entry);
            row(&entry.entity_name, &entry.context_snippet)
        };

        let text = "alpha beta epsilon";
        let second = f.ingest("retry-policy", text, true).await.unwrap();
        assert!(
            matches!(second, IngestDecision::Superseded { new_entity_id, old_entity_id, .. }
                if new_entity_id != first && old_entity_id == old),
            "{what}: {second:?}"
        );
        let stored = f.stored().await;
        assert!(stored.contains(&kept), "{what}: {stored:?}");
        assert!(
            stored.contains(&row("retry-policy", text)),
            "{what}: {stored:?}"
        );
    }
}

/// The embedding is written after the text, so an ingest can fail, or run
/// without a model, and leave an entry that search by meaning cannot find.
/// Sending the text again adds it.
#[tokio::test]
async fn a_repeated_text_without_a_name_adds_the_missing_embedding() {
    let f = Fixture::new();
    let text = "Docker runs on the build box";
    ingest_unnamed(&f, text, false).await;

    let repeat = ingest_unnamed(&f, text, true).await;
    assert!(
        matches!(repeat, IngestDecision::Updated { .. }),
        "something was written: {repeat:?}"
    );
    {
        let entities = f.store.entities.lock().await;
        assert_eq!(entities.len(), 1);
        assert!(entities[0].entity_embedding.is_some());
        assert_eq!(entities[0].context_snippet, text);
    }
    let again = ingest_unnamed(&f, text, true).await;
    assert!(
        matches!(again, IngestDecision::Skipped { .. }),
        "nothing is missing now: {again:?}"
    );
}

/// Every name a text can get may hold another text, because entries can be
/// edited. The text then gets a name of its own.
#[tokio::test]
async fn a_text_whose_guessed_names_are_all_taken_gets_a_free_one() {
    let f = Fixture::new();
    let text = "Docker runs on the build box";
    let (guess, kind) = crate::ner::heuristic_extract_entity(text);
    let taken = super::guessed_names(guess, text);
    for name in &taken {
        f.ingest_as(&kind, name, "something else", false)
            .await
            .unwrap();
    }
    let before = f.stored().await;

    ingest_unnamed(&f, text, false).await;
    let stored = f.stored().await;
    assert!(before.iter().all(|entry| stored.contains(entry)));
    let (name, _) = stored.iter().find(|(_, t)| t == text).unwrap();
    assert!(!taken.contains(name), "{name:?} was taken");
}
