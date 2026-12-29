//! Temporal event chain handlers (Zep-inspired).
//!
//! Stores timestamped facts with supersession tracking. When a new fact
//! replaces an old one, the old fact's `valid_until` is set atomically
//! and a `SUPERSEDES` graph edge is created.
//!
//! ## Invariant
//!
//! At most one fact per entity has `valid_until IS NULL` (the current fact).
//! The batch read-invalidate-write is atomic (FMEA F21/F22).

pub(crate) mod evidence;
pub(crate) mod relative;
pub use relative::relative_date_hint;

use uuid::Uuid;

use crate::confidence;
use crate::storage::Storage;
use crate::types::{EntityEntry, TemporalEvent, TenantContext};

/// Write a new temporal fact for an entity.
///
/// If a current fact exists (valid_until IS NULL), it is superseded:
/// its valid_until is set and the new fact's supersedes_id points to it.
pub async fn write_temporal_fact(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    entity_id: Uuid,
    fact_text: &str,
    source_session: Uuid,
    confidence: f64,
) -> anyhow::Result<Uuid> {
    // Check for existing current fact
    let current = storage.temporal_get_current(ctx, entity_id).await?;
    let supersedes_id = if let Some(ref existing) = current {
        // Invalidate the old fact
        storage
            .temporal_invalidate(ctx, entity_id, existing.event_id)
            .await?;
        Some(existing.event_id)
    } else {
        None
    };

    let event = TemporalEvent {
        tenant_id: ctx.tenant_id,
        entity_id,
        event_time: jiff::Timestamp::now(),
        event_id: Uuid::now_v7(),
        fact_text: fact_text.to_string(),
        supersedes_id,
        valid_until: None,
        source_session,
        confidence,
    };
    put_current_fact(storage, ctx, &event).await?;
    let event_id = event.event_id;

    // Create SUPERSEDES edge if this fact replaces an older one
    if let Some(old_id) = supersedes_id
        && let Err(e) =
            crate::graph_write::create_supersedes_edge(storage, ctx, event_id, old_id, entity_id)
                .await
    {
        tracing::warn!(%event_id, %old_id, error = %e, "failed to create SUPERSEDES edge");
    }

    tracing::info!(%event_id, %entity_id, supersedes = ?supersedes_id, "temporal fact written");
    Ok(event_id)
}

/// Store a fact that is now current, and score it. The score is derived data,
/// so failing to write it is logged and does not fail the fact.
async fn put_current_fact(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    event: &TemporalEvent,
) -> anyhow::Result<()> {
    storage.temporal_put(ctx, event).await?;
    if let Err(e) =
        confidence::record_fact_confidence(storage, ctx, event.entity_id, &event.fact_text, 1, 0)
            .await
    {
        tracing::warn!(event_id = %event.event_id, error = %e, "fact confidence not recorded");
    }
    Ok(())
}

/// Record that the entity `entity_id`, which now says `fact_text`, replaced the
/// entity `replaced`.
///
/// `SUPERSEDES` links two facts of one entity, so the replaced entity is
/// written as the first fact of the new one's chain. It is named by its id, not
/// quoted: the text stays in one place, and forgetting the replaced entity for
/// good leaves no copy of it here.
///
/// Writes nothing twice, neither in a repeat after a partial failure nor when
/// several servers record the same replacement at once: the first fact is
/// stored once, and the key of the second follows from it.
pub async fn record_replacement(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    entity_id: Uuid,
    fact_text: &str,
    source_session: Uuid,
    replaced: &EntityEntry,
) -> anyhow::Result<()> {
    let now = jiff::Timestamp::now();
    let first = TemporalEvent {
        tenant_id: ctx.tenant_id,
        entity_id,
        event_time: replaced.created_at,
        event_id: replaced.entity_id,
        fact_text: format!("Said by entity {}, now replaced", replaced.entity_id),
        supersedes_id: None,
        valid_until: Some(now),
        source_session: replaced.session_id,
        confidence: replaced.confidence,
    };
    let ended = storage
        .temporal_put_if_absent(ctx, &first)
        .await?
        .unwrap_or(now);

    let current = match storage.temporal_get_current(ctx, entity_id).await? {
        Some(fact) if fact.fact_text == fact_text => fact,
        Some(_) => {
            write_temporal_fact(storage, ctx, entity_id, fact_text, source_session, 1.0).await?;
            return Ok(());
        }
        None => {
            let fact = TemporalEvent {
                event_time: ended,
                event_id: Uuid::new_v5(&entity_id, first.event_id.as_bytes()),
                fact_text: fact_text.to_string(),
                supersedes_id: Some(first.event_id),
                valid_until: None,
                source_session,
                confidence: 1.0,
                ..first.clone()
            };
            put_current_fact(storage, ctx, &fact).await?;
            fact
        }
    };
    crate::graph_write::create_supersedes_edge(
        storage,
        ctx,
        current.event_id,
        first.event_id,
        entity_id,
    )
    .await
}

/// Get the current (most recent valid) fact for an entity.
pub async fn get_current_fact(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    entity_id: Uuid,
) -> anyhow::Result<Option<TemporalEvent>> {
    storage.temporal_get_current(ctx, entity_id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::mock::MockStorage;

    fn test_ctx() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        }
    }

    #[tokio::test]
    async fn write_first_fact() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let eid = Uuid::new_v4();
        let sid = Uuid::new_v4();

        let event_id = write_temporal_fact(&store, &ctx, eid, "Alice works at Acme", sid, 0.9)
            .await
            .unwrap();

        let current = get_current_fact(&store, &ctx, eid).await.unwrap().unwrap();
        assert_eq!(current.event_id, event_id);
        assert_eq!(current.fact_text, "Alice works at Acme");
        assert!(current.supersedes_id.is_none());
        assert!(current.valid_until.is_none());
    }

    #[tokio::test]
    async fn supersession_chain() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let eid = Uuid::new_v4();
        let sid = Uuid::new_v4();

        let first = write_temporal_fact(&store, &ctx, eid, "Alice works at Acme", sid, 0.9)
            .await
            .unwrap();
        let second = write_temporal_fact(&store, &ctx, eid, "Alice works at Globex", sid, 0.95)
            .await
            .unwrap();

        // Current fact is the second one
        let current = get_current_fact(&store, &ctx, eid).await.unwrap().unwrap();
        assert_eq!(current.event_id, second);
        assert_eq!(current.supersedes_id, Some(first));
        assert!(current.valid_until.is_none());

        // First fact should now have valid_until set
        let events = store.temporal_events.lock().await;
        let old = events.iter().find(|e| e.event_id == first).unwrap();
        assert!(old.valid_until.is_some());
    }

    /// Two servers that record one replacement at once both find no current
    /// fact. What the later one stores must be the same rows.
    #[tokio::test]
    async fn a_replacement_recorded_twice_at_once_is_one_history() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let entity = Uuid::new_v4();
        let replaced = EntityEntry {
            tenant_id: ctx.tenant_id,
            entity_id: Uuid::new_v4(),
            created_at: jiff::Timestamp::now(),
            ..Default::default()
        };
        let mut histories = Vec::new();
        for _ in 0..2 {
            record_replacement(&store, &ctx, entity, "new text", Uuid::nil(), &replaced)
                .await
                .unwrap();
            let current = get_current_fact(&store, &ctx, entity).await.unwrap();
            let current = current.expect("a current fact");
            histories.push((current.event_time, current.event_id));
            // The second has not seen what the first stored last.
            let mut facts = store.temporal_events.lock().await;
            assert_eq!(facts.len(), 2);
            facts.retain(|fact| fact.event_id != current.event_id);
        }
        assert_eq!(histories[0], histories[1]);
        assert_eq!(store.edges.lock().await.len(), 1, "one SUPERSEDES edge");
    }

    #[tokio::test]
    async fn no_current_fact_returns_none() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let eid = Uuid::new_v4();

        let result = get_current_fact(&store, &ctx, eid).await.unwrap();
        assert!(result.is_none());
    }
}
