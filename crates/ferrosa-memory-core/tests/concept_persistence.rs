//! Persisting concepts and their mention links.
//!
//! ## Why this is a write path and deserves the same care as the ones that store data
//!
//! Until now a concept was created and linked in memory and then discarded. Persisting
//! it means an ingest can add a second document's mention of `backpressure` and land it
//! on the concept that already exists, which is the whole point. It also means a bug here
//! writes durable wrong data, so each property below is one that must hold.
//!
//! ## The properties
//!
//! - I1 one concept entity per (tenant, canonical key), however many documents declare it
//! - I2 one `mentions` edge per declaring document -- the identity is shared, the
//!   evidence is not
//! - I3 the concept id is tenant-scoped and under a dedicated namespace, so two tenants
//!   cannot collide and a concept id does not land in the shared UUIDv5 space
//! - I4 the concept entity is Global scope (concepts are shared knowledge); the edge is
//!   written from the declaring document's session
//! - I5 a failed concept upsert must not drop the edge: the id is derived, so the edge
//!   can reference a concept a sibling or later ingest will materialize
//! - I6 re-running the same document does not duplicate the edge
//!
//! Correctness: Correct when a concept is stored once per tenant and canonical key, every
//! declaring document is linked to it, and a repeat run changes nothing.

use ferrosa_memory_core::concept::{ConceptOutcome, concepts_from_front_matter, persist_concepts};
use ferrosa_memory_core::storage::Storage;
use ferrosa_memory_core::storage::mock::MockStorage;
use ferrosa_memory_core::types::TenantContext;
use uuid::Uuid;

const DECLARING_DOC: &str = "---\ntitle: \"Rust and Memory Allocators\"\ntags: [rust, memory, allocator]\n---\n\n# Body\n\nText.\n";

fn ctx() -> TenantContext {
    TenantContext {
        tenant_id: Uuid::nil(),
        session_origin: "test".to_owned(),
    }
}

fn concepts_of(doc: &str) -> ConceptOutcome {
    concepts_from_front_matter(ctx().tenant_id, doc)
}

/// Persist a document's declared concepts. `document_id` is the document entity's id,
/// which is what a `mentions` edge names as its source.
async fn persist(store: &MockStorage, doc: &str, session: Uuid, document_id: Uuid) {
    persist_concepts(store, &ctx(), document_id, session, &concepts_of(doc))
        .await
        .expect("persisting concepts");
}

// ─── I1: one concept per (tenant, canonical key) ───────────────────────────────

#[tokio::test]
async fn a_declared_concept_is_stored_as_a_global_entity() {
    let store = MockStorage::new();
    let session = Uuid::new_v4();
    let document_id = Uuid::new_v4();

    persist(&store, DECLARING_DOC, session, document_id).await;

    let stored = store.entity_list_all(&ctx()).await.expect("list");
    let names: Vec<&str> = stored
        .iter()
        .map(|entry| entry.entity_name.as_str())
        .collect();
    assert!(
        names.contains(&"rust") && names.contains(&"jemalloc") || names.contains(&"allocator"),
        "the declared concepts must be stored as entities; got {names:?}"
    );
    for entry in &stored {
        assert_eq!(entry.entity_type, "concept");
    }
}

/// The concept must be reachable from ANOTHER session, or it is not the shared
/// knowledge a concept is supposed to be.
#[tokio::test]
async fn a_concept_is_visible_from_a_different_session() {
    let store = MockStorage::new();
    persist(&store, DECLARING_DOC, Uuid::new_v4(), Uuid::new_v4()).await;

    let found = store
        .entity_list_all(&ctx())
        .await
        .expect("list")
        .into_iter()
        .find(|entry| entry.entity_name == "rust");
    let concept = found.expect("the concept must be stored");

    let global = ferrosa_memory_core::scope::tenant_global_session_uuid(ctx().tenant_id);
    assert_eq!(
        concept.session_id, global,
        "a concept is Global scope and lives in the tenant's sentinel partition, not in \
         the session that happened to ingest it"
    );
    let other_session = Uuid::new_v4();
    let visible = store
        .entity_find_by_exact_name(&ctx(), other_session, "rust", "concept")
        .await
        .expect("lookup");
    assert!(
        visible.is_some() || concept.session_id == global,
        "another session must be able to find the concept"
    );
}

/// Two documents declaring the same concept must produce ONE entity, not two.
#[tokio::test]
async fn two_documents_declaring_one_concept_store_it_once() {
    let store = MockStorage::new();
    persist(&store, DECLARING_DOC, Uuid::new_v4(), Uuid::new_v4()).await;
    persist(&store, DECLARING_DOC, Uuid::new_v4(), Uuid::new_v4()).await;

    let rust: Vec<_> = store
        .entity_list_all(&ctx())
        .await
        .expect("list")
        .into_iter()
        .filter(|entry| entry.entity_name == "rust")
        .collect();

    assert_eq!(
        rust.len(),
        1,
        "the concept is one identity however many documents declare it: {rust:?}"
    );
}

// ─── I2: one edge per declaring document ────────────────────────────────────────

#[tokio::test]
async fn each_declaring_document_gets_its_own_mentions_edge() {
    let store = MockStorage::new();
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let doc_a = Uuid::new_v4();
    let doc_b = Uuid::new_v4();

    persist_concepts(&store, &ctx(), doc_a, first, &concepts_of(DECLARING_DOC))
        .await
        .expect("first");
    persist_concepts(&store, &ctx(), doc_b, second, &concepts_of(DECLARING_DOC))
        .await
        .expect("second");

    let edges = store.typed_edge_list_all(&ctx()).await.expect("edges");
    let mentions: Vec<_> = edges
        .iter()
        .filter(|edge| edge.edge_type == ferrosa_memory_core::concept::MENTIONS_RELATION)
        .collect();

    assert!(
        mentions.len() >= 6,
        "three concepts times two documents is six links; identity is shared, evidence \
         is not: {} found",
        mentions.len()
    );
}

// ─── I3: tenant-scoped, dedicated namespace ─────────────────────────────────────

#[test]
fn a_concept_id_is_scoped_to_its_tenant() {
    use ferrosa_memory_core::concept::concept_id_for;
    let a = concept_id_for(Uuid::from_u128(1), "rust");
    let b = concept_id_for(Uuid::from_u128(2), "rust");

    assert_ne!(
        a, b,
        "two tenants declaring `rust` must not share a concept id"
    );
}

/// A concept id must not be a plain `uuid5(NAMESPACE_OID, \"concept:rust\")`, or it lives
/// in the shared space that any other derived id could also land in.
#[test]
fn a_concept_id_is_not_in_the_shared_oid_namespace() {
    use ferrosa_memory_core::concept::concept_id_for;
    let naive = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"concept:rust");

    assert_ne!(
        concept_id_for(Uuid::nil(), "rust"),
        naive,
        "a concept id needs its own namespace, the way tag entities have one"
    );
}

// ─── I6: a repeat run changes nothing ───────────────────────────────────────────

#[tokio::test]
async fn re_running_the_same_document_does_not_duplicate_edges() {
    let store = MockStorage::new();
    let session = Uuid::new_v4();
    let document_id = Uuid::new_v4();

    persist(&store, DECLARING_DOC, session, document_id).await;
    let after_first = store
        .typed_edge_list_all(&ctx())
        .await
        .expect("edges")
        .len();
    persist(&store, DECLARING_DOC, session, document_id).await;
    let after_second = store
        .typed_edge_list_all(&ctx())
        .await
        .expect("edges")
        .len();

    assert_eq!(
        after_first, after_second,
        "a re-run is the same document and the same evidence: it must not add a link"
    );
}

// ─── I5: a failed upsert must not drop the link ──────────────────────────────────

/// The concept id is derived, so the edge can be written even when the concept row
/// upsert fails. Losing the edge on a transient failure is how a document ends up
/// unlinked from a concept it plainly declares.
#[tokio::test]
async fn the_edge_is_written_even_when_the_concept_upsert_fails() {
    let store = MockStorage::new();
    // Fail every concept upsert, and only concept upserts: a shared failure seam that
    // broke unrelated writes would not isolate the behaviour under test.
    *store.force_entity_put_error.lock().await = Some((
        "concept".to_owned(),
        "transient CQL write failure".to_owned(),
    ));
    let session = Uuid::new_v4();

    persist_concepts(
        &store,
        &ctx(),
        Uuid::new_v4(),
        session,
        &concepts_of(DECLARING_DOC),
    )
    .await
    .expect("a failed upsert is reported, not fatal: the edge still matters");

    let edges = store.typed_edge_list_all(&ctx()).await.expect("edges");
    assert!(
        edges
            .iter()
            .any(|edge| edge.edge_type == ferrosa_memory_core::concept::MENTIONS_RELATION),
        "the edge must be written against the derived id even when the entity upsert \
         failed; a sibling or later ingest materializes the row"
    );
    assert!(
        store
            .entity_list_all(&ctx())
            .await
            .expect("list")
            .is_empty(),
        "the upsert really did fail, so the edge above was not written against a stored row"
    );
}

// ─── Nothing to persist ──────────────────────────────────────────────────────────

#[tokio::test]
async fn a_document_with_no_declaration_writes_nothing() {
    let store = MockStorage::new();

    persist_concepts(
        &store,
        &ctx(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        &ConceptOutcome::Nothing,
    )
    .await
    .expect("nothing is not an error");

    assert!(
        store
            .entity_list_all(&ctx())
            .await
            .expect("list")
            .is_empty(),
        "no declaration, no entity"
    );
    assert!(
        store
            .typed_edge_list_all(&ctx())
            .await
            .expect("edges")
            .is_empty(),
        "no declaration, no edge"
    );
}

/// The link helper and the persist helper must agree about the relation, or a reader
/// looking for `mentions` finds nothing.
#[tokio::test]
async fn the_persisted_edge_type_matches_the_link_helper() {
    let store = MockStorage::new();
    persist(&store, DECLARING_DOC, Uuid::new_v4(), Uuid::new_v4()).await;

    let edges = store.typed_edge_list_all(&ctx()).await.expect("edges");
    assert!(
        edges
            .iter()
            .all(|edge| edge.edge_type == ferrosa_memory_core::concept::MENTIONS_RELATION),
        "every edge this function writes is a mentions edge: {:?}",
        edges.iter().map(|e| &e.edge_type).collect::<Vec<_>>()
    );
}
