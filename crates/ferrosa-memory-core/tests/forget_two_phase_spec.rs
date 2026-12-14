//! Two-phase forget, through the dispatcher a client actually calls.
//!
//! `forget.rs` has round-trip coverage, and it passes — every one of its tests
//! hands `propose` an explicit session, so the candidate's session and the
//! partition it was read from are trivially the same value.
//!
//! They are not the same value in production. Search spans three partitions
//! (`caller`, tenant-global, nil), but `propose` re-read every hit from the
//! *caller's* partition and recorded that as the candidate's session — because
//! CQL's `entity_get_by_id` echoes the session it was handed rather than
//! reading the column. A tenant-global entity therefore either vanished from
//! the proposal or got stamped with a session it does not live in, and
//! `confirm` then looked it up there and reported
//! `entity not found: <the id propose had just handed back>`.
//!
//! Reported as t_6f2fe662: phase one proposes candidates and phase two cannot
//! resolve the ids it just handed back.

use ferrosa_memory_core::dispatch::{SessionState, dispatch};
use ferrosa_memory_core::storage::Storage;
use ferrosa_memory_core::storage::mock::MockStorage;
use ferrosa_memory_core::types::{EntityEntry, MemoryState, TenantContext};
use serde_json::{Value, json};
use uuid::Uuid;

fn ctx() -> TenantContext {
    TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "test".into(),
    }
}

async fn put_entity(
    store: &MockStorage,
    ctx: &TenantContext,
    session_id: Uuid,
    name: &str,
) -> Uuid {
    let id = Uuid::new_v4();
    store
        .entity_put(
            ctx,
            &EntityEntry {
                tenant_id: ctx.tenant_id,
                entity_id: id,
                session_id,
                entity_name: name.to_string(),
                entity_type: "concept".to_string(),
                source_fold_id: None,
                context_snippet: format!("snippet for {name}"),
                entity_embedding: None,
                confidence: 1.0,
                state: MemoryState::Active,
                created_at: jiff::Timestamp::now(),
                ..Default::default()
            },
        )
        .await
        .expect("entity stored");
    id
}

fn unwrap_tool_result(result: Value) -> Value {
    result
        .get("content")
        .and_then(|v| v.as_array())
        .and_then(|items| items.first())
        .and_then(|item| item.get("text"))
        .and_then(|t| t.as_str())
        .map(|text| serde_json::from_str(text).expect("tool result is json"))
        .expect("tool result present")
}

async fn forget(
    store: &MockStorage,
    ctx: &TenantContext,
    session: &SessionState,
    args: Value,
) -> Value {
    let params = json!({"name": "forget", "arguments": args});
    let out = dispatch("tools/call", params, store, ctx, session)
        .await
        .unwrap_or_else(|e| panic!("forget dispatch failed: {} {}", e.0, e.1));
    unwrap_tool_result(out)
}

/// The reported bug, called the way the reporter called it: no `session_id` on
/// either phase.
#[tokio::test]
async fn a_proposed_candidate_can_be_confirmed_without_naming_a_session() {
    let store = MockStorage::new();
    let ctx = ctx();
    let session = SessionState::default();
    // Tenant-global, which is the shape that breaks: an unscoped search sees
    // it, and a by-id read under the caller's (nil) partition does not.
    let owning = ferrosa_memory_core::scope::tenant_global_session_uuid(ctx.tenant_id);
    let id = put_entity(&store, &ctx, owning, "wb-forget-probe").await;

    let proposed = forget(&store, &ctx, &session, json!({"query": "wb-forget-probe"})).await;

    let candidates = proposed
        .get("candidates")
        .and_then(|c| c.as_array())
        .cloned()
        .unwrap_or_default();
    assert!(
        candidates.iter().any(|c| c["object_id"] == id.to_string()),
        "phase one must propose the entity it can see; got {proposed}"
    );
    let token = proposed["forget_token"]
        .as_str()
        .expect("a token")
        .to_string();

    let confirmed = forget(
        &store,
        &ctx,
        &session,
        json!({
            "forget_token": token,
            "confirm": true,
            "selected_ids": [id.to_string()],
            "reason": "regression test",
        }),
    )
    .await;

    // The whole point of two-phase forget: what phase one proposed, phase two
    // must be able to act on.
    let forgotten = confirmed
        .get("forgotten")
        .and_then(|f| f.as_array())
        .cloned()
        .unwrap_or_default();
    let skipped = confirmed.get("skipped").cloned().unwrap_or(json!([]));
    assert!(
        forgotten
            .iter()
            .any(|f| f.as_str() == Some(&id.to_string())
                || f["id"].as_str() == Some(&id.to_string())),
        "phase two could not act on the id phase one proposed. skipped={skipped} full={confirmed}"
    );
}

/// The same round trip with the session named. This is what `forget.rs`'s own
/// tests do, and it is why they pass while the product does not.
#[tokio::test]
async fn the_round_trip_works_when_the_session_is_named_on_both_phases() {
    let store = MockStorage::new();
    let ctx = ctx();
    let session = SessionState::default();
    let sid = Uuid::new_v4();
    let id = put_entity(&store, &ctx, sid, "wb-forget-probe-scoped").await;

    let proposed = forget(
        &store,
        &ctx,
        &session,
        json!({"query": "wb-forget-probe-scoped", "session_id": sid.to_string()}),
    )
    .await;
    let token = proposed["forget_token"]
        .as_str()
        .expect("a token")
        .to_string();
    assert!(
        proposed["candidates"]
            .as_array()
            .is_some_and(|c| c.iter().any(|x| x["object_id"] == id.to_string())),
        "named-session propose should see the entity: {proposed}"
    );

    let confirmed = forget(
        &store,
        &ctx,
        &session,
        json!({
            "forget_token": token,
            "confirm": true,
            "selected_ids": [id.to_string()],
            "session_id": sid.to_string(),
            "reason": "regression test",
        }),
    )
    .await;
    assert!(
        confirmed
            .get("forgotten")
            .and_then(|f| f.as_array())
            .is_some_and(|f| !f.is_empty()),
        "named-session round trip must work: {confirmed}"
    );
}

/// A proposal that finds nothing must say so. It still returns a valid signed
/// token and `candidate_count: 0`, which on its own is indistinguishable from
/// a successful call — the warning is the only signal the caller gets.
#[tokio::test]
async fn an_empty_proposal_warns_instead_of_returning_a_silent_token() {
    let store = MockStorage::new();
    let ctx = ctx();
    let session = SessionState::default();

    let proposed = forget(
        &store,
        &ctx,
        &session,
        json!({"query": "nothing-is-stored-under-this-phrase"}),
    )
    .await;

    assert_eq!(proposed["summary"]["candidate_count"], 0);
    let warnings = proposed["warnings"].as_array().cloned().unwrap_or_default();
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().is_some_and(|w| w.contains("nothing to forget"))),
        "an empty proposal must warn; got {proposed}"
    );
}
