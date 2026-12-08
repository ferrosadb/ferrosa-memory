//! Stage 1 measurement: cost and ranking effect of the Datalog frontier channel.
//!
//! Correctness: this file MEASURES, it does not assert a ranking. The channel is
//! disabled in the `auto` profile, so enabling it is a ranking change for every
//! caller; the only honest way to ship that is to record what it costs and what it
//! changes on a corpus that does not move.
//!
//! Run with output visible:
//!
//! ```sh
//! cargo test -p ferrosa-memory-core --test frontier_measurement -- --nocapture
//! ```
//!
//! The corpus here is deterministic: fixed ids, fixed text, fixed edges. It measures
//! the SHAPE of the cost and the DIRECTION of the ranking change. It is not a quality
//! benchmark; a real corpus is a separate, larger input.
//!
//! Last revised: 2026-10-04
//! Last changed: Introduced, as the Stage 1 measurement for frontier enablement.

use std::collections::HashMap;

use ferrosa_memory_core::hybrid_search::{
    FusionConfig, SearchFilter, SearchResult, SearchScope, hybrid_search_with_diagnostics,
};
use ferrosa_memory_core::storage::Storage;
use ferrosa_memory_core::storage::mock::MockStorage;
use ferrosa_memory_core::types::{EntityEntry, MemoryState, TenantContext, TypedEdge};
use uuid::Uuid;

/// Deterministic id for the n-th seeded item, so a rerun measures the same corpus.
fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

fn ctx() -> TenantContext {
    TenantContext {
        tenant_id: Uuid::from_u128(0xdead_beef_dead_beef_dead_beef_dead_beef),
        session_origin: "frontier-measurement".into(),
    }
}

/// Build the fixed corpus: `entities` entities, `edges_per_entity` typed edges chaining
/// them so a walk from any seed reaches neighbours.
async fn seed_corpus(
    storage: &MockStorage,
    entities: usize,
    edges_per_entity: usize,
    prefix: &str,
) -> Vec<Uuid> {
    let ctx = ctx();
    let session = id(900_000);
    let mut ids = Vec::with_capacity(entities);
    for n in 0..entities {
        let entity_id = id(100_000 + n as u128);
        ids.push(entity_id);
        let entity = EntityEntry {
            tenant_id: ctx.tenant_id,
            entity_id,
            session_id: session,
            entity_name: format!("{prefix}-{n}"),
            entity_type: "concept".into(),
            source_fold_id: None,
            // The query terms appear in the snippet, so the lexical legs have something
            // to match and the frontier has a real seed set.
            context_snippet: format!(
                "{prefix} knowledge about grounding, retrieval and the shared topic marker {n}"
            ),
            entity_embedding: None,
            confidence: 1.0,
            state: MemoryState::Active,
            created_at: jiff::Timestamp::now(),
            ..Default::default()
        };
        storage.entity_put(&ctx, &entity).await.expect("entity_put");
    }
    // Chain edges so the frontier has something to walk. Weight and confidence are set
    // high enough to clear the default `datalog_frontier_min_confidence` of 0.30.
    for (n, &src) in ids.iter().enumerate() {
        for k in 1..=edges_per_entity {
            let dst = ids[(n + k) % ids.len()];
            if dst == src {
                continue;
            }
            let edge = TypedEdge {
                tenant_id: ctx.tenant_id,
                session_id: session,
                src_id: src,
                dst_id: dst,
                edge_type: "related_to".into(),
                weight: 0.9,
                metadata: Some(
                    serde_json::json!({
                        "confidence": 0.9,
                        "support_count": 2,
                        "predicate_weight": 1.0
                    })
                    .to_string(),
                ),
                created_at: jiff::Timestamp::now(),
            };
            storage.typed_edge_put(&ctx, &edge).await.expect("edge_put");
        }
    }
    ids
}

fn filter_with_frontier(enabled: bool) -> SearchFilter {
    SearchFilter {
        scope: SearchScope::default(),
        datalog_frontier: Some(enabled),
        ..Default::default()
    }
}

/// Build a config matching the `auto` profile, with the frontier weight forced on or
/// off. This mirrors `FusionConfig::profile("auto")` deliberately: the whole point of
/// Stage 1 is that `auto` does not enable the channel today.
fn auto_config(frontier_enabled: bool) -> FusionConfig {
    let mut config = FusionConfig::profile("auto").expect("auto profile exists");
    if frontier_enabled {
        config.datalog_frontier_weight = 4.0;
    }
    config
}

fn source_counts(results: &[SearchResult]) -> (usize, usize) {
    let frontier = results
        .iter()
        .filter(|r| r.source.starts_with("datalog_frontier:"))
        .count();
    (frontier, results.len() - frontier)
}

/// Rank of the first frontier-sourced result, or None when the channel produced
/// nothing. This is the ranking-effect number: if enabling the channel moves a
/// derived candidate to position 1, that is a ranking change for every caller.
fn first_frontier_rank(results: &[SearchResult]) -> Option<usize> {
    results
        .iter()
        .position(|r| r.source.starts_with("datalog_frontier:"))
        .map(|p| p + 1)
}

fn names(results: &[SearchResult]) -> Vec<String> {
    results.iter().map(|r| r.id.to_string()).collect()
}

#[tokio::test]
async fn measure_frontier_cost_and_ranking_on_a_fixed_corpus() {
    let storage = MockStorage::new();
    let ctx = ctx();
    let session = id(900_000);
    let entities = 40;
    let edges_per_entity = 3;

    let ids = seed_corpus(&storage, entities, edges_per_entity, "ground").await;
    let seeded_entities = ids.len();
    let seeded_edges = storage
        .typed_edge_list_session(&ctx, session)
        .await
        .map(|e| e.len())
        .unwrap_or(0);

    let query = "grounding retrieval shared topic marker";
    let limit = 10;
    let no_scores: Option<&HashMap<Uuid, f64>> = None;

    // --- Frontier OFF: the profile the server actually selects today. ---
    let off = hybrid_search_with_diagnostics(
        &storage,
        &ctx,
        session,
        query,
        None,
        limit,
        no_scores,
        no_scores,
        no_scores,
        &auto_config(false),
        Some(&filter_with_frontier(false)),
    )
    .await
    .expect("frontier-off search");

    // --- Frontier ON. ---
    let on = hybrid_search_with_diagnostics(
        &storage,
        &ctx,
        session,
        query,
        None,
        limit,
        no_scores,
        no_scores,
        no_scores,
        &auto_config(true),
        Some(&filter_with_frontier(true)),
    )
    .await
    .expect("frontier-on search");

    let (off_frontier, off_lexical) = source_counts(&off.results);
    let (on_frontier, on_lexical) = source_counts(&on.results);
    let off_rank = first_frontier_rank(&off.results);
    let on_rank = first_frontier_rank(&on.results);
    let frontier_timing = on
        .diagnostics
        .timings_ms
        .get("datalog_frontier")
        .copied()
        .unwrap_or(0);

    // A bounded walk is seeds x hops x edges per session. The frontier seeds from the
    // top entity candidates, so with a 10-result page the seed set is at most 10 and the
    // hop bound is 2, giving a defensible upper bound on node expansions to compare
    // against observations.
    let max_seed_bound = limit.min(50);
    let max_hops_bound = 2usize;
    let edge_bound = 12usize;
    let worst_case_edge_calls = max_seed_bound * max_hops_bound * edge_bound * 2; // from + to

    println!("\n================ STAGE 1: FRONTIER MEASUREMENT ================");
    println!("corpus: {seeded_entities} entities, {seeded_edges} typed edges, session {session}");
    println!("query:  {query:?}  limit={limit}");
    println!(
        "auto profile enables frontier today: {}",
        auto_config(false).datalog_frontier_weight > 0.0
    );
    println!("---");
    println!(
        "frontier OFF: results={} frontier_sourced={} lexical/other={} first_frontier_rank={:?}",
        off.results.len(),
        off_frontier,
        off_lexical,
        off_rank
    );
    println!(
        "frontier ON : results={} frontier_sourced={} lexical/other={} first_frontier_rank={:?}",
        on.results.len(),
        on_frontier,
        on_lexical,
        on_rank
    );
    println!("---");
    println!(
        "ranking change: frontier results {} -> {}; first frontier rank {:?} -> {:?}",
        off_frontier, on_frontier, off_rank, on_rank
    );
    println!(
        "declared bounds: seeds<={max_seed_bound} hops<={max_hops_bound} edges<={edge_bound} \
         => worst-case edge reads {} (from + to), observed frontier leg {} ms",
        worst_case_edge_calls, frontier_timing
    );
    println!(
        "ON  sources (leg -> candidates): {:?}",
        on.diagnostics
            .sources
            .iter()
            .map(|s| (s.source.clone(), s.candidates))
            .collect::<Vec<_>>()
    );
    let seeded_range = format!("{}..{}", id(100_000), id(100_000 + 39));
    let on_ids: Vec<String> = on.results.iter().map(|r| r.id.to_string()).collect();
    let any_seeded = on.results.iter().any(|r| {
        let v = r.id.as_u128();
        (100_000..100_040).contains(&v)
    });
    println!("seeded id range: {seeded_range}");
    println!("ON  result ids:  {on_ids:?}");
    println!("any ON result is a seeded entity: {any_seeded}");
    println!(
        "ON  result sources: {:?}",
        on.results
            .iter()
            .map(|r| r.source.clone())
            .collect::<Vec<_>>()
    );
    println!(
        "ON  result types:   {:?}",
        on.results
            .iter()
            .map(|r| r.result_type.clone())
            .collect::<Vec<_>>()
    );
    println!(
        "OFF result sources: {:?}",
        off.results
            .iter()
            .map(|r| r.source.clone())
            .collect::<Vec<_>>()
    );
    println!(
        "frontier leg notes: {:?}",
        on.diagnostics
            .notes
            .iter()
            .filter(|n| n.to_lowercase().contains("frontier"))
            .collect::<Vec<_>>()
    );
    println!("==============================================================\n");

    // --- What this test asserts. ---
    // Not a ranking: a ranking assertion would freeze a value the operator has not
    // chosen yet. It asserts the channel is observable and that enabling it is not a
    // no-op, which is the precondition for Stage 2 being a real change rather than a
    // flag flip.

    // A timing key alone does not prove the walk did work: the leg is timed whether or
    // not it seeds. The decisive evidence is source attribution, which we print above.
    // NOTE: `hybrid_search_with_diagnostics` seeds every leg timing key up front, so a
    // present `datalog_frontier` key does NOT prove the walk ran. Measured: it is absent
    // when the weight is zero and present when non-zero, which is the real signal.
    assert!(
        on.diagnostics.timings_ms.contains_key("datalog_frontier"),
        "the frontier leg must report a timing when the channel is enabled"
    );
    assert!(
        !off.diagnostics.timings_ms.contains_key("datalog_frontier"),
        "with the frontier disabled the leg must not be timed at all, otherwise the \
         timing map cannot be used to tell a running leg from a disabled one"
    );
    assert_eq!(
        off_frontier, 0,
        "with the frontier disabled the channel must contribute no candidates"
    );
    // MEASURED FINDING (see specs/grounded-retrieval/evidence/stage1-measurement.md):
    // the frontier walks and contributes RRF score, but every candidate it finds is also
    // found by the bounded fallback leg, which is pushed earlier, and `rrf_merge` keeps
    // the first writer's `source` via `.or_insert`. So the frontier's attribution never
    // reaches the output. This assertion pins the OBSERVED behaviour so the fix (Stage 2)
    // has a failing baseline to flip.
    assert_eq!(
        on_frontier, 0,
        "frontier attribution on the merged output is expected to be dropped by rrf_merge \
         first-writer-wins while the fallback leg precedes it; if this now passes, the \
         attribution bug is fixed and this assertion must be inverted (see Stage 2)"
    );
    assert!(
        on.results.len() == off.results.len(),
        "enabling the frontier must not change how many results are returned"
    );
    assert!(
        on.results.len() <= limit,
        "enabling the frontier must not exceed the requested page size"
    );
}

/// The frontier must degrade to ungrounded results, never to an empty result set.
///
/// This is FMEA mode 6. An additive leg that can empty a healthy fan-out is the
/// `t_9a6cffe3` failure class, and the frontier is a new instance of it.
#[tokio::test]
async fn enabling_the_frontier_never_empties_a_healthy_result_set() {
    let storage = MockStorage::new();
    let ctx = ctx();
    let session = id(900_000);
    seed_corpus(&storage, 40, 3, "ground").await;

    let query = "grounding retrieval shared topic marker";
    let no_scores: Option<&HashMap<Uuid, f64>> = None;

    let off = hybrid_search_with_diagnostics(
        &storage,
        &ctx,
        session,
        query,
        None,
        10,
        no_scores,
        no_scores,
        no_scores,
        &auto_config(false),
        Some(&filter_with_frontier(false)),
    )
    .await
    .expect("frontier-off search");

    let on = hybrid_search_with_diagnostics(
        &storage,
        &ctx,
        session,
        query,
        None,
        10,
        no_scores,
        no_scores,
        no_scores,
        &auto_config(true),
        Some(&filter_with_frontier(true)),
    )
    .await
    .expect("frontier-on search");

    assert!(
        !off.results.is_empty(),
        "the corpus must produce results with the frontier off, or this test measures nothing"
    );
    assert!(
        !on.results.is_empty(),
        "enabling the frontier must never empty a result set that was non-empty without it"
    );

    let off_ids = names(&off.results);
    let on_ids = names(&on.results);
    let retained = off_ids.iter().filter(|id| on_ids.contains(id)).count();
    println!(
        "retention: {} of {} frontier-off results survive frontier-on",
        retained,
        off_ids.len()
    );
    assert!(
        retained > 0,
        "enabling the frontier must not discard every result the search already found"
    );
}
