//! Automatic temporal edge chaining for `turn` entities.
//!
//! When a new turn entity is ingested for the first time, this module finds
//! the most recent prior turn entity in the same session partition and writes
//! bidirectional temporal edges so that sessions form traversable linked
//! threads rather than disjoint nodes.
//!
//! ## Edge types
//!
//! | name              | direction     | meaning                         |
//! |-------------------|---------------|---------------------------------|
//! | `next_turn`       | prev → new    | follow-forward in time          |
//! | `previous_turn`   | new  → prev   | walk backward from new turn     |
//!
//! These mirror the `next_context_segment` / `previous_context_segment`
//! pattern in [`crate::context_segment`].
//!
//! ## Ordering semantics
//!
//! Turns are ordered by **their own order**: `captured_at_ms` in the entity's
//! properties, which the turn hook stamps when the turn happens. A turn that
//! carries none falls back to `created_at` (insert time), and the edge metadata
//! says `order=created_at` so such a chain is identifiable.
//!
//! Insert time used to be the only order. It misplaced a turn whenever turns
//! were written out of order: when an `ingest_many` batch partially failed (it
//! answers `isError`) and the client resent it, the middle turn
//! that failed was inserted last and linked after the newest turn, giving
//! t1 -> t3 -> t2.
//!
//! ## Out-of-order arrival
//!
//! A turn that arrives after a later one is spliced in: the predecessor's
//! stale `next_turn` (and its mirror `previous_turn`) is deleted and the new
//! turn is linked to both neighbours, so every turn keeps at most one
//! neighbour per direction, which `conversation.rs` validates. Neighbours are
//! looked for in a bounded page of the 50 most recently written turns of the
//! session; a resend rewrites its stored turns, which puts them in that page.
//!
//! ## Idempotency
//!
//! This function is called **only for newly-inserted** entities
//! (`entity_inserted` path in `handle_ingest_entities`).  Callers that use
//! `on_conflict: skip` (the turn hook default) will skip the entity
//! entirely on re-ingest, so this function is never called twice for the same
//! turn entity.
//!
//! `temporal_edge_put` is an upsert by primary key
//! `(tenant_id, session_id, src_id, edge_type, dst_id)`, so even if this
//! function were called twice it would write identical rows rather than
//! creating duplicates.
//!
//! ## Session anchor (skipped)
//!
//! An optional "session" sentinel entity + `contains_turn` edge was
//! considered but skipped to keep scope narrow.  The chain formed by
//! `next_turn` / `previous_turn` edges already gives traversal from any
//! turn.  A session anchor would add value for visualizers that want a single
//! root node per thread — that can be added later without touching this
//! module.

use uuid::Uuid;

use crate::context_segment::TemporalEdge;
use crate::storage::Storage;
use crate::types::{EntityEntry, EntityListQuery, EntityListScope, TenantContext};

/// Canonical set of turn-like entity types that the auto-chainer links into
/// session threads. The Claude turn-hook ingests `turn`; the Hermes harness
/// ingests `conversation_turn`. Both must be chained identically.
pub const TURN_TYPES: &[&str] = &["turn", "conversation_turn"];

/// True if `entity_type` is a turn-like type the chainer should link.
pub fn is_turn_type(entity_type: &str) -> bool {
    TURN_TYPES.contains(&entity_type)
}

/// Where a turn sits in its conversation, and what that position came from.
///
/// A turn that carries `captured_at_ms` (the turn hook stamps it when the turn
/// happens) is placed by it. One that carries nothing is placed by insert time,
/// the only order the server has for it; the edge metadata records which was
/// used, so a chain built from insert time is visible as such.
fn turn_order(entry: &EntityEntry) -> (jiff::Timestamp, &'static str) {
    entry
        .properties
        .get("captured_at_ms")
        .and_then(serde_json::Value::as_i64)
        .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
        .map(|ts| (ts, "captured_at_ms"))
        .unwrap_or((entry.created_at, "created_at"))
}

/// Link `new_turn` into its session's `next_turn` / `previous_turn` chain at
/// the place its own order puts it.
///
/// The predecessor is the turn with the latest order strictly before the new
/// turn; the successor is the one with the earliest order strictly after it.
/// When the predecessor already pointed at a turn that belongs after the new
/// one (a resent batch whose middle turn failed the first time), that link is
/// removed and the new turn is spliced between them, so the chain keeps one
/// neighbour per direction.
///
/// Returns the number of edges written; 0 for the first turn in a session.
///
/// Errors are non-fatal from the caller's perspective: the caller logs them
/// but does not fail the ingest.
pub async fn link_turn_to_predecessor<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    new_turn: &EntityEntry,
) -> anyhow::Result<usize> {
    debug_assert!(
        is_turn_type(&new_turn.entity_type),
        "link_turn_to_predecessor called with non-turn entity: {}",
        new_turn.entity_type
    );

    // Prior turns of the SAME turn-like type in this session partition, a
    // bounded page of the most recently written. A resend rewrites its stored
    // turns, so their neighbours are inside this page.
    let query = EntityListQuery {
        session_id,
        entity_type: Some(new_turn.entity_type.clone()),
        filters: Default::default(),
        scope: EntityListScope::Session,
        limit: 50,
    };
    let candidates = storage.entity_list_matching(ctx, query).await?;

    let (new_order, order_source) = turn_order(new_turn);
    let others = candidates
        .iter()
        .filter(|e| e.entity_id != new_turn.entity_id)
        .map(|e| (turn_order(e).0, e));
    let predecessor = others
        .clone()
        .filter(|(order, _)| *order < new_order)
        .max_by_key(|(order, e)| (*order, e.entity_id))
        .map(|(_, e)| e);
    let successor = others
        .filter(|(order, _)| *order > new_order)
        .min_by_key(|(order, e)| (*order, e.entity_id))
        .map(|(_, e)| e);

    let metadata = format!("session_id={session_id};order={order_source}");
    let mut written = 0;
    if let Some(prev) = predecessor {
        // A link from the predecessor to a turn that belongs after the new one
        // is the gap the new turn fills; drop it rather than leave two.
        for stale in storage
            .temporal_edge_list_from(ctx, session_id, prev.entity_id, "next_turn")
            .await?
        {
            if stale.dst_id != new_turn.entity_id {
                storage
                    .temporal_edge_delete(
                        ctx,
                        session_id,
                        prev.entity_id,
                        "next_turn",
                        stale.dst_id,
                    )
                    .await?;
                storage
                    .temporal_edge_delete(
                        ctx,
                        session_id,
                        stale.dst_id,
                        "previous_turn",
                        prev.entity_id,
                    )
                    .await?;
            }
        }
        written += put_pair(storage, ctx, session_id, prev, new_turn, &metadata).await?;
    }
    if let Some(next) = successor {
        written += put_pair(storage, ctx, session_id, new_turn, next, &metadata).await?;
    }
    Ok(written)
}

/// Write `earlier --next_turn--> later` and `later --previous_turn--> earlier`.
async fn put_pair<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    earlier: &EntityEntry,
    later: &EntityEntry,
    metadata: &str,
) -> anyhow::Result<usize> {
    let now = jiff::Timestamp::now();
    let edge = |src: &EntityEntry, edge_type: &str, dst: &EntityEntry| TemporalEdge {
        tenant_id: ctx.tenant_id,
        session_id,
        src_id: src.entity_id,
        edge_type: edge_type.into(),
        dst_id: dst.entity_id,
        relation_time: turn_order(dst).0,
        ordinal: 0,
        metadata: metadata.to_owned(),
        created_at: now,
    };
    storage
        .temporal_edge_put(ctx, &edge(earlier, "next_turn", later))
        .await?;
    storage
        .temporal_edge_put(ctx, &edge(later, "previous_turn", earlier))
        .await?;
    Ok(2)
}

/// Walk the `next_turn` chain forward from `start_turn_id`, returning up to
/// `limit` turns in chronological order (start_turn first).
///
/// This is the traversal primitive exposed through the MCP tool
/// `get_turn_chain`.  It mirrors the segment window walker in
/// [`crate::context_segment::get_context_window`].
pub async fn walk_turn_chain_forward<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    start_turn_id: Uuid,
    limit: usize,
) -> anyhow::Result<Vec<EntityEntry>> {
    let limit = limit.clamp(1, 50);
    let mut result = Vec::with_capacity(limit);

    // Load the starting turn.
    let start = storage
        .entity_get_by_id(ctx, session_id, start_turn_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("turn entity not found: {}", start_turn_id))?;
    result.push(start);

    // Walk forward through next_turn edges.
    for _ in 1..limit {
        let current_id = result.last().expect("result is non-empty").entity_id;
        let edges = storage
            .temporal_edge_list_from(ctx, session_id, current_id, "next_turn")
            .await?;
        let Some(edge) = edges.into_iter().next() else {
            break;
        };
        let Some(next) = storage
            .entity_get_by_id(ctx, session_id, edge.dst_id)
            .await?
        else {
            break;
        };
        result.push(next);
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::mock::MockStorage;
    use crate::types::{EntityEntry, EntityScope, MemoryState};

    fn ctx() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "turn-chain-test".into(),
        }
    }

    /// Build a minimal turn EntityEntry with a given created_at offset from
    /// the Unix epoch (seconds).  Using distinct offsets keeps ordering
    /// deterministic without sleeping.
    fn turn_entity(ctx: &TenantContext, session_id: Uuid, created_offset_secs: i64) -> EntityEntry {
        let id = Uuid::new_v4();
        let ts = jiff::Timestamp::from_second(created_offset_secs)
            .unwrap_or_else(|_| jiff::Timestamp::now());
        EntityEntry {
            tenant_id: ctx.tenant_id,
            entity_id: id,
            session_id,
            entity_name: format!("turn-{id}"),
            entity_type: "turn".into(),
            source_fold_id: None,
            context_snippet: "test turn".into(),
            entity_embedding: None,
            confidence: 0.7,
            state: MemoryState::Active,
            created_at: ts,
            description: None,
            description_embedding: None,
            tags: vec![],
            properties: serde_json::json!({}),
            content_hash: None,
            updated_at: Some(ts),
            scope: EntityScope::Session,
            ingested_by_session: Some(session_id),
        }
    }

    async fn store_turn(storage: &MockStorage, ctx: &TenantContext, entry: &EntityEntry) {
        storage
            .entity_put(ctx, entry)
            .await
            .expect("entity_put should succeed");
    }

    /// Build a turn-like entity with an explicit `entity_type` (e.g. the
    /// Hermes harness's `conversation_turn`) at a deterministic created_at.
    fn turn_entity_typed(
        ctx: &TenantContext,
        session_id: Uuid,
        created_offset_secs: i64,
        entity_type: &str,
    ) -> EntityEntry {
        let mut e = turn_entity(ctx, session_id, created_offset_secs);
        e.entity_type = entity_type.into();
        e
    }

    // -----------------------------------------------------------------------
    // Hermes ingests turns as entity_type="conversation_turn"; the chainer
    // must link those exactly like canonical "turn" entities.
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn conversation_turns_link_via_predecessor() {
        let storage = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();

        let t1 = turn_entity_typed(&ctx, sid, 1000, "conversation_turn");
        let t2 = turn_entity_typed(&ctx, sid, 2000, "conversation_turn");
        store_turn(&storage, &ctx, &t1).await;
        store_turn(&storage, &ctx, &t2).await;

        let linked = link_turn_to_predecessor(&storage, &ctx, sid, &t2)
            .await
            .expect("link should succeed");
        assert!(
            linked > 0,
            "conversation_turn should link to its predecessor"
        );

        let edges = storage.temporal_edges.lock().await;
        let next = edges
            .iter()
            .find(|e| e.edge_type == "next_turn")
            .expect("next_turn edge must exist for conversation_turn");
        assert_eq!(next.src_id, t1.entity_id);
        assert_eq!(next.dst_id, t2.entity_id);
    }

    // -----------------------------------------------------------------------
    // link_turn_to_predecessor: basic happy path
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn first_turn_in_session_produces_no_edges() {
        let storage = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();

        let t1 = turn_entity(&ctx, sid, 1000);
        store_turn(&storage, &ctx, &t1).await;

        let linked = link_turn_to_predecessor(&storage, &ctx, sid, &t1)
            .await
            .expect("link should succeed");
        assert!(linked == 0, "first turn should produce no edges");

        let edges = storage.temporal_edges.lock().await;
        assert!(edges.is_empty(), "no edges expected for first turn");
    }

    #[tokio::test]
    async fn second_turn_creates_bidirectional_edges() {
        let storage = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();

        let t1 = turn_entity(&ctx, sid, 1000);
        let t2 = turn_entity(&ctx, sid, 2000);
        store_turn(&storage, &ctx, &t1).await;
        store_turn(&storage, &ctx, &t2).await;

        let linked = link_turn_to_predecessor(&storage, &ctx, sid, &t2)
            .await
            .expect("link should succeed");
        assert!(linked > 0, "should have found predecessor");

        let edges = storage.temporal_edges.lock().await;
        assert_eq!(edges.len(), 2, "expected next_turn + previous_turn");

        let next = edges
            .iter()
            .find(|e| e.edge_type == "next_turn")
            .expect("next_turn edge must exist");
        assert_eq!(next.src_id, t1.entity_id);
        assert_eq!(next.dst_id, t2.entity_id);

        let prev = edges
            .iter()
            .find(|e| e.edge_type == "previous_turn")
            .expect("previous_turn edge must exist");
        assert_eq!(prev.src_id, t2.entity_id);
        assert_eq!(prev.dst_id, t1.entity_id);
    }

    // -----------------------------------------------------------------------
    // N turns → 2*(N-1) edges with correct forward/backward types
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn n_turns_produce_2n_minus_2_edges_in_correct_order() {
        let storage = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();

        let n = 5;
        let mut turns = Vec::new();
        for i in 0..n {
            let t = turn_entity(&ctx, sid, 1000 + i as i64 * 1000);
            store_turn(&storage, &ctx, &t).await;
            turns.push(t);
        }

        // Link each turn to its predecessor (simulate sequential ingest).
        for t in &turns {
            link_turn_to_predecessor(&storage, &ctx, sid, t)
                .await
                .expect("link should succeed");
        }

        let edges = storage.temporal_edges.lock().await;
        let next_count = edges.iter().filter(|e| e.edge_type == "next_turn").count();
        let prev_count = edges
            .iter()
            .filter(|e| e.edge_type == "previous_turn")
            .count();

        assert_eq!(
            next_count,
            n - 1,
            "expected {n}-1 next_turn edges, got {next_count}"
        );
        assert_eq!(
            prev_count,
            n - 1,
            "expected {n}-1 previous_turn edges, got {prev_count}"
        );
        assert_eq!(edges.len(), 2 * (n - 1), "total edges should be 2*(N-1)");

        // Verify the chain is fully connected: t[i] --next_turn--> t[i+1]
        for i in 0..(n - 1) {
            let has_forward = edges.iter().any(|e| {
                e.edge_type == "next_turn"
                    && e.src_id == turns[i].entity_id
                    && e.dst_id == turns[i + 1].entity_id
            });
            assert!(
                has_forward,
                "missing next_turn edge from turn[{i}] to turn[{}]",
                i + 1
            );
        }
    }

    // -----------------------------------------------------------------------
    // Cross-session isolation: turns in different sessions must not link
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn cross_session_turns_do_not_link() {
        let storage = MockStorage::new();
        let ctx = ctx();
        let sid_a = Uuid::new_v4();
        let sid_b = Uuid::new_v4();

        // Insert a turn into session A.
        let ta = turn_entity(&ctx, sid_a, 1000);
        store_turn(&storage, &ctx, &ta).await;

        // Insert a turn into session B and try to link it.
        let tb = turn_entity(&ctx, sid_b, 2000);
        store_turn(&storage, &ctx, &tb).await;

        let linked = link_turn_to_predecessor(&storage, &ctx, sid_b, &tb)
            .await
            .expect("link should succeed");
        assert!(
            linked == 0,
            "turn in session B must not link to turn in session A"
        );

        let edges = storage.temporal_edges.lock().await;
        assert!(edges.is_empty(), "no cross-session edges expected");
    }

    // -----------------------------------------------------------------------
    // Re-ingest idempotency: calling link twice with the same new turn must
    // not produce duplicate edges (temporal_edge_put is an upsert).
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn re_linking_same_turn_does_not_duplicate_edges() {
        let storage = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();

        let t1 = turn_entity(&ctx, sid, 1000);
        let t2 = turn_entity(&ctx, sid, 2000);
        store_turn(&storage, &ctx, &t1).await;
        store_turn(&storage, &ctx, &t2).await;

        // Link twice.
        link_turn_to_predecessor(&storage, &ctx, sid, &t2)
            .await
            .expect("first link should succeed");
        link_turn_to_predecessor(&storage, &ctx, sid, &t2)
            .await
            .expect("second link should succeed");

        // MockStorage::temporal_edge_put is an upsert — duplicates are
        // replaced, so the count must remain 2.
        let edges = storage.temporal_edges.lock().await;
        assert_eq!(edges.len(), 2, "re-linking must not create duplicate edges");
    }

    #[tokio::test]
    async fn equal_timestamp_turns_do_not_link() {
        let storage = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();

        let t1 = turn_entity(&ctx, sid, 1000);
        let t2 = turn_entity(&ctx, sid, 1000);
        store_turn(&storage, &ctx, &t1).await;
        store_turn(&storage, &ctx, &t2).await;

        let linked = link_turn_to_predecessor(&storage, &ctx, sid, &t2)
            .await
            .expect("link should succeed");
        assert!(
            linked == 0,
            "equal timestamps are not a strict predecessor relationship"
        );

        let edges = storage.temporal_edges.lock().await;
        assert!(edges.is_empty(), "equal timestamp turns must not link");
    }

    // -----------------------------------------------------------------------
    // Traversal: walk_turn_chain_forward returns turns in arrival order
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn walk_forward_returns_turns_in_order() {
        let storage = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();

        let n = 4;
        let mut turns = Vec::new();
        for i in 0..n {
            let t = turn_entity(&ctx, sid, 1000 + i as i64 * 1000);
            store_turn(&storage, &ctx, &t).await;
            turns.push(t);
        }
        for t in &turns {
            link_turn_to_predecessor(&storage, &ctx, sid, t)
                .await
                .expect("link should succeed");
        }

        let chain = walk_turn_chain_forward(&storage, &ctx, sid, turns[0].entity_id, 10)
            .await
            .expect("walk should succeed");

        assert_eq!(chain.len(), n, "should return all {n} turns");
        for i in 0..n {
            assert_eq!(
                chain[i].entity_id, turns[i].entity_id,
                "turn[{i}] should be at position {i} in the chain"
            );
        }
    }

    #[tokio::test]
    async fn walk_forward_respects_limit() {
        let storage = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();

        let mut turns = Vec::new();
        for i in 0..5 {
            let t = turn_entity(&ctx, sid, 1000 + i as i64 * 1000);
            store_turn(&storage, &ctx, &t).await;
            turns.push(t);
        }
        for t in &turns {
            link_turn_to_predecessor(&storage, &ctx, sid, t)
                .await
                .expect("link should succeed");
        }

        let chain = walk_turn_chain_forward(&storage, &ctx, sid, turns[0].entity_id, 3)
            .await
            .expect("walk should succeed");

        assert_eq!(chain.len(), 3, "walk should stop at limit=3");
        assert_eq!(chain[0].entity_id, turns[0].entity_id);
        assert_eq!(chain[1].entity_id, turns[1].entity_id);
        assert_eq!(chain[2].entity_id, turns[2].entity_id);
    }
}
