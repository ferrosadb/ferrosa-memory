//! `ingest_many` never keeps an embedding of text the entity no longer has
//! (t_525ed448).
//!
//! Correctness: Correct when an update that changes an entity's `context`
//! either computes a new embedding or stores none (and says so), and an update
//! that leaves `context` unchanged keeps the stored embedding.
//!
//! Test list:
//! - [x] Unchanged context: the stored embedding is kept.
//! - [x] Changed context, `embed_missing: false`: the old embedding is dropped
//!   and the drop is counted in `embeddings.invalidated`.
//! - [x] Changed context, `embed_missing: true`, no embedding endpoint: the
//!   entity fails as `embedding_unavailable`, as a new entity would, and the
//!   stored row keeps its old text and embedding together.

use ferrosa_memory_core::dispatch::{SessionState, dispatch};
use ferrosa_memory_core::storage::Storage;
use ferrosa_memory_core::storage::mock::MockStorage;
use ferrosa_memory_core::types::TenantContext;
use serde_json::{Value, json};
use uuid::Uuid;

fn test_ctx() -> TenantContext {
    TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "test".into(),
    }
}

/// No embedding endpoint at all. `SessionState::default()` names Ollama, and a
/// test must never reach a real local service.
fn no_endpoint() -> SessionState {
    SessionState {
        embed_provider: "none".into(),
        ..SessionState::default()
    }
}

/// The deterministic in-process provider: an endpoint that always answers.
fn synthetic() -> SessionState {
    SessionState {
        embed_provider: "synthetic".into(),
        ..SessionState::default()
    }
}

async fn ingest(
    store: &MockStorage,
    ctx: &TenantContext,
    session_id: Uuid,
    entity: Value,
    embed_missing: bool,
) -> Value {
    ingest_with(
        store,
        ctx,
        &no_endpoint(),
        session_id,
        entity,
        embed_missing,
    )
    .await
}

async fn ingest_with(
    store: &MockStorage,
    ctx: &TenantContext,
    session: &SessionState,
    session_id: Uuid,
    entity: Value,
    embed_missing: bool,
) -> Value {
    let result = dispatch(
        "tools/call",
        json!({
            "name": "ingest_many",
            "arguments": {
                "session_id": session_id.to_string(),
                "entities": [entity],
                "options": {"scope": "session", "embed_missing": embed_missing},
            }
        }),
        store,
        ctx,
        session,
    )
    .await
    .expect("ingest_many answers");
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn vector() -> Vec<f32> {
    // The mock does not check dimensions; SessionState::default() expects 768.
    vec![0.25; 768]
}

async fn stored(
    store: &MockStorage,
    ctx: &TenantContext,
    session_id: Uuid,
    id: Uuid,
) -> ferrosa_memory_core::types::EntityEntry {
    store
        .entity_get_by_id(ctx, session_id, id)
        .await
        .unwrap()
        .expect("entity stored")
}

#[tokio::test]
async fn an_unchanged_context_keeps_its_embedding() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session_id = Uuid::new_v4();
    let id = Uuid::new_v4();
    let entity = |embedding: Option<Vec<f32>>| {
        let mut e = json!({"id": id, "name": "host-a", "entity_type": "host",
                           "context": "a host in lax"});
        if let Some(v) = embedding {
            e["embedding"] = json!(v);
        }
        e
    };
    ingest(&store, &ctx, session_id, entity(Some(vector())), false).await;
    let body = ingest(&store, &ctx, session_id, entity(None), false).await;

    assert_eq!(body["entities"]["updated"], 1, "{body}");
    assert_eq!(body["embeddings"]["invalidated"], 0, "{body}");
    assert_eq!(
        stored(&store, &ctx, session_id, id).await.entity_embedding,
        Some(vector())
    );
}

#[tokio::test]
async fn a_changed_context_drops_the_old_embedding_and_says_so() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session_id = Uuid::new_v4();
    let id = Uuid::new_v4();
    ingest(
        &store,
        &ctx,
        session_id,
        json!({"id": id, "name": "host-a", "entity_type": "host",
               "context": "a host in lax", "embedding": vector()}),
        false,
    )
    .await;
    let body = ingest(
        &store,
        &ctx,
        session_id,
        json!({"id": id, "name": "host-a", "entity_type": "host",
               "context": "a host moved to sfo"}),
        false,
    )
    .await;

    assert_eq!(body["entities"]["updated"], 1, "{body}");
    assert_eq!(body["embeddings"]["invalidated"], 1, "{body}");
    let row = stored(&store, &ctx, session_id, id).await;
    assert_eq!(row.context_snippet, "a host moved to sfo");
    assert_eq!(
        row.entity_embedding, None,
        "an embedding of the old text must not rank the new text"
    );
}

#[tokio::test]
async fn a_changed_context_with_no_endpoint_fails_like_a_new_entity() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session_id = Uuid::new_v4();
    let id = Uuid::new_v4();
    ingest(
        &store,
        &ctx,
        session_id,
        json!({"id": id, "name": "host-a", "entity_type": "host",
               "context": "a host in lax", "embedding": vector()}),
        false,
    )
    .await;
    let body = ingest(
        &store,
        &ctx,
        session_id,
        json!({"id": id, "name": "host-a", "entity_type": "host",
               "context": "a host moved to sfo"}),
        true,
    )
    .await;

    assert_eq!(body["entities"]["updated"], 0, "{body}");
    assert_eq!(
        body["entities"]["failed"][0]["reason"], "embedding_unavailable",
        "{body}"
    );
    let row = stored(&store, &ctx, session_id, id).await;
    assert_eq!(row.context_snippet, "a host in lax");
    assert_eq!(row.entity_embedding, Some(vector()));
}

#[tokio::test]
async fn a_changed_context_with_an_endpoint_is_embedded_again() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session = synthetic();
    let session_id = Uuid::new_v4();
    let id = Uuid::new_v4();
    ingest_with(
        &store,
        &ctx,
        &session,
        session_id,
        json!({"id": id, "name": "host-a", "entity_type": "host",
               "context": "a host in lax", "embedding": vector()}),
        true,
    )
    .await;
    let body = ingest_with(
        &store,
        &ctx,
        &session,
        session_id,
        json!({"id": id, "name": "host-a", "entity_type": "host",
               "context": "a host moved to sfo"}),
        true,
    )
    .await;

    assert_eq!(body["embeddings"]["computed"], 1, "{body}");
    assert_eq!(body["embeddings"]["invalidated"], 0, "{body}");
    let row = stored(&store, &ctx, session_id, id).await;
    let embedding = row.entity_embedding.expect("re-embedded");
    assert_ne!(embedding, vector(), "the new text has its own embedding");
}
