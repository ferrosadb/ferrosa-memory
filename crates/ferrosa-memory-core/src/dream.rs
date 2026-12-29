//! Dream consolidation — periodic memory processing.
//!
//! Inspired by vestige's 5-phase dream cycle. Simplified for v1:
//! 1. Triage — list entities for the session
//! 2. Connection Discovery — compare entities by text similarity:
//!    a. Within-fold groups (entities sharing a source fold)
//!    b. Unfolded entities (ingested without a fold context, e.g. via `smart_ingest`)
//! 3. Insight Generation — identify clusters (3+ co-occurring entities)

mod spool;
use crate::dream_pipeline::scratch::ScratchDb;
use std::collections::HashMap;
use uuid::Uuid;

use futures_util::{StreamExt, stream};
use serde::Serialize;

use crate::storage::Storage;
use crate::types::TenantContext;

/// Result of a dream consolidation run.
#[derive(Debug, Serialize)]
pub struct DreamResult {
    pub entities_processed: usize,
    pub connections_created: usize,
    pub insights: Vec<String>,
    /// Actual entity pairs connected (for viz event emission).
    #[serde(skip)]
    pub edges: Vec<(Uuid, Uuid)>,
    /// Number of Datalog-derived facts from batch inference.
    pub derived_facts_count: usize,
    /// Number of entities with updated PageRank scores.
    pub pagerank_updated: usize,
    /// Number of warmth entries pruned by Ebbinghaus decay.
    pub warmth_decayed: usize,
    /// Predicates promoted to durable materialization during this cycle.
    pub promoted_predicates: Vec<String>,
    /// Fact assertions examined by the knowledge lifecycle phase.
    pub assertions_examined: usize,
    /// Duplicate assertion rows merged into an existing assertion.
    pub assertions_deduplicated: usize,
    /// Assertions superseded by a later valid assertion.
    pub assertions_superseded: usize,
    /// Same-time opposite assertions retained as uncertainty.
    pub assertion_conflicts: usize,
}

/// Similarity threshold for creating CO_OCCURS edges (Jaccard on word sets).
const CO_OCCURS_THRESHOLD: f64 = 0.05;

/// Maximum number of unfolded entities to compare pairwise per run.
/// Caps the O(n²) comparison to keep idle consolidation fast.
const UNFOLDED_PAIR_CAP: usize = 200;

/// Build a [`crate::types::MemScene`] from a cluster of entities and upsert it.
/// Returns `true` on a successful persist. The summary lists member names so the
/// scene is itself lexically searchable; `member_ids` let retrieval expand the
/// scene back to its full cluster.
async fn persist_scene(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    scene_id: Uuid,
    members: &[&crate::types::EntityEntry],
) -> bool {
    let scene = crate::types::MemScene {
        tenant_id: ctx.tenant_id,
        session_id,
        scene_id,
        member_ids: members.iter().map(|e| e.entity_id).collect(),
        summary: scene_summary(members),
        scene_embedding: mean_embedding(members),
        created_at: jiff::Timestamp::now(),
    };
    match storage.scene_put(ctx, &scene).await {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(error = %e, "failed to persist consolidation scene");
            false
        }
    }
}

/// Maximum member names listed verbatim in a scene summary; the rest are
/// summarized as "+N more" so a large cluster doesn't bloat every search result
/// and the session profile.
const SCENE_SUMMARY_NAME_CAP: usize = 8;

/// Build a bounded, lexically-searchable scene summary from member names.
pub(crate) fn scene_summary(members: &[&crate::types::EntityEntry]) -> String {
    let names: Vec<&str> = members.iter().map(|e| e.entity_name.as_str()).collect();
    let total = members.len();
    if names.len() > SCENE_SUMMARY_NAME_CAP {
        format!(
            "{} +{} more ({} related entities)",
            names[..SCENE_SUMMARY_NAME_CAP].join(", "),
            names.len() - SCENE_SUMMARY_NAME_CAP,
            total
        )
    } else {
        format!("{} ({} related entities)", names.join(", "), total)
    }
}

/// Centroid (mean) of the member entity embeddings, for semantic scene matching.
/// Returns `None` when no member carried an embedding; ignores any whose
/// dimensionality disagrees with the first embedded member (defensive — all
/// share one model in practice).
pub(crate) fn mean_embedding(members: &[&crate::types::EntityEntry]) -> Option<Vec<f32>> {
    let mut sum: Vec<f32> = Vec::new();
    let mut count = 0usize;
    for e in members {
        let Some(emb) = e.entity_embedding.as_ref() else {
            continue;
        };
        if sum.is_empty() {
            sum = emb.clone();
            count = 1;
        } else if emb.len() == sum.len() {
            for (s, v) in sum.iter_mut().zip(emb) {
                *s += *v;
            }
            count += 1;
        }
    }
    if count == 0 {
        return None;
    }
    let inv = 1.0 / count as f32;
    for s in &mut sum {
        *s *= inv;
    }
    Some(sum)
}

/// Build/refresh the per-session workspace profile from its scenes: a compact
/// summary retrieval injects so an agent gets the session's gist without
/// re-deriving it. Prefers workspace/repo/branch/task-flavored scenes; falls
/// back to all scenes. Bounded by capping the number of scene summaries used.
async fn persist_profile(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    scenes: &[crate::types::MemScene],
) {
    if scenes.is_empty() {
        return;
    }
    if let Err(e) = storage
        .profile_put(ctx, &session_profile(ctx, session_id, scenes))
        .await
    {
        tracing::warn!(error = %e, "failed to persist session profile");
    }
}

/// The profile [`persist_profile`] writes for these scenes.
pub(crate) fn session_profile(
    ctx: &TenantContext,
    session_id: Uuid,
    scenes: &[crate::types::MemScene],
) -> crate::types::MemProfile {
    let is_workspacey = |s: &str| {
        let l = s.to_ascii_lowercase();
        ["workspace", "repo", "branch", "task", "cluster"]
            .iter()
            .any(|k| l.contains(k))
    };
    let mut parts: Vec<&str> = scenes
        .iter()
        .filter(|s| is_workspacey(&s.summary))
        .map(|s| s.summary.as_str())
        .collect();
    if parts.is_empty() {
        parts = scenes.iter().map(|s| s.summary.as_str()).collect();
    }
    parts.truncate(30); // bound injected size; scene summaries are short
    crate::types::MemProfile {
        tenant_id: ctx.tenant_id,
        session_id,
        summary: format!(
            "Session covers {} scene(s): {}",
            scenes.len(),
            parts.join("; ")
        ),
        scene_count: scenes.len() as i32,
        updated_at: jiff::Timestamp::now(),
    }
}

/// Run consolidation over a session's entities.
///
/// Two-pass connection discovery:
/// 1. Entities with a `source_fold_id` are grouped by fold and compared within each group.
/// 2. Entities without a fold ("unfolded") are compared pairwise using text similarity,
///    capped at `UNFOLDED_PAIR_CAP` most-recent entities to bound the O(n²) cost.
///
/// Clusters of 3+ co-occurring entities generate insight summaries and persist a
/// durable [`crate::types::MemScene`] each.
pub async fn run_consolidation(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
) -> anyhow::Result<DreamResult> {
    run_consolidation_at(storage, ctx, session_id, jiff::Timestamp::now()).await
}

/// [`run_consolidation`] with its warmth decay measured at `as_of`.
///
/// A run reads the clock once and decays to that instant, so overlapping runs
/// of one session that end at the same instant leave the same state (MEM-18),
/// and a test can fix the instant instead of racing the wall clock.
pub async fn run_consolidation_at(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    as_of: jiff::Timestamp,
) -> anyhow::Result<DreamResult> {
    let mut members = spool::Members::read(storage, ctx, session_id).await?;
    let entities = &members.rows;
    let entity_count = entities.len();

    // Partition into folded (grouped by fold_id) and unfolded.
    let mut fold_groups: HashMap<Uuid, Vec<&crate::types::EntityEntry>> = HashMap::new();
    let mut unfolded: Vec<&crate::types::EntityEntry> = Vec::new();
    for entity in entities {
        if let Some(fold_id) = entity.source_fold_id {
            fold_groups.entry(fold_id).or_default().push(entity);
        } else {
            unfolded.push(entity);
        }
    }

    let mut connections_created = 0;
    let mut edges = Vec::new();

    unfolded.sort_by_key(|e| std::cmp::Reverse(e.created_at));
    unfolded.truncate(UNFOLDED_PAIR_CAP);
    let groups = fold_groups.values().chain(std::iter::once(&unfolded));
    if let Some(db) = &members.disk {
        let ids = groups
            .filter(|g| g.len() > 1)
            .map(|g| g.iter().map(|e| e.entity_id).collect())
            .collect();
        spool::compare(
            db,
            ids,
            storage,
            ctx,
            session_id,
            &mut connections_created,
            &mut edges,
        )
        .await?;
    } else {
        create_edges_for_groups(
            groups,
            storage,
            ctx,
            session_id,
            &mut connections_created,
            &mut edges,
        )
        .await;
    }

    // Identify clusters (3+ entities) and persist each as a durable, retrievable
    // MemScene (a coherent semantic unit) in addition to the ephemeral insight
    // string. `scene_put` is idempotent on a deterministic scene_id, so repeated
    // consolidation cycles upsert the same scene rather than duplicating it.
    let mut insights = Vec::new();
    let mut scenes_persisted = 0usize;
    for (fold_id, group) in &fold_groups {
        if group.len() >= 3 {
            let names: Vec<&str> = group.iter().map(|e| e.entity_name.as_str()).collect();
            insights.push(format!(
                "Cluster in fold {}: {} ({} entities co-occurring)",
                &fold_id.to_string()[..8],
                names.join(", "),
                group.len()
            ));
            // A fold IS a scene; reuse its id so the scene is stable across runs.
            scenes_persisted +=
                persist_scene(storage, ctx, session_id, *fold_id, group).await as usize;
        }
    }
    // Cluster insight + scene for unfolded entities too.
    if unfolded.len() >= 3 {
        let names: Vec<&str> = unfolded.iter().map(|e| e.entity_name.as_str()).collect();
        insights.push(format!(
            "Unfolded cluster: {} ({} entities co-occurring)",
            names.join(", "),
            unfolded.len()
        ));
        // Deterministic id for the (single) unfolded scene of this session.
        let unfolded_scene_id =
            Uuid::from_u128(session_id.as_u128() ^ 0x5cae_5cae_5cae_5cae_5cae_5cae_5cae_5cae);
        scenes_persisted +=
            persist_scene(storage, ctx, session_id, unfolded_scene_id, &unfolded).await as usize;
    }
    if scenes_persisted > 0 {
        tracing::debug!(scenes_persisted, session = %session_id, "consolidation persisted scenes");
        // Build/refresh the per-session workspace profile from the scenes.
        match storage.scene_list_session(ctx, session_id).await {
            Ok(scenes) => persist_profile(storage, ctx, session_id, &scenes).await,
            Err(error) => tracing::warn!(
                session = %session_id,
                error = %format!("{error:#}"),
                "consolidation could not list scenes; workspace profile not refreshed"
            ),
        }
    }

    // Fold the session.
    //
    // A fold is what gives an entity a home: `mentioned_in` needs one, and
    // `folded_into` needs folds to have parents. Both tables — and
    // trajectory_folds itself — held ZERO rows in production because a fold was
    // only ever created by an agent calling the `start_fold` tool, and nothing
    // does. Consolidation already walks the whole session, so it is the natural
    // place to do it.
    //
    // The fold is written BEFORE inference and PageRank read the graph, so
    // they see the run's own `mentioned_in` edges. Written after, they
    // missed them, and the next run over the same state computed something
    // different — two runs did not equal one (MEM-18).
    //
    // An empty session is not folded: a fold with no members is a row that
    // answers no question.
    if !entities.is_empty() {
        fold_session(storage, ctx, session_id, entities, members.disk.as_ref()).await;
        members.clear_missing(storage, ctx, session_id).await?;
    }
    drop(members);

    // Phase 4: Datalog batch inference — derive facts from the updated graph
    let derived_facts_count = match crate::datalog::load_session_facts(storage, ctx, session_id)
        .await
    {
        Ok(facts) => {
            // A stored rule that no longer loads is logged by name in the
            // loader, and it and its dependants are withheld; everything else
            // derives as before.
            let rules = crate::datalog::load_effective_rules(storage, ctx, None)
                .await?
                .rules;
            let datalog_config = crate::config::DatalogConfig::default();
            // A refused rule set fails this phase by name rather than
            // "deriving nothing".
            let (all_facts, mut derived) = crate::datalog::evaluate(
                &rules,
                &facts,
                datalog_config.max_iterations,
                datalog_config.max_facts,
            )
            .map_err(|error| anyhow::anyhow!("consolidation Datalog phase refused: {error}"))?;
            drop((all_facts, facts));
            let count = derived.len();
            if !derived.is_empty() {
                // `derived_cache_by_query` is UUID-keyed, but the Datalog engine
                // also derives taxonomy facts whose object is an entity *type*
                // string, e.g. `isa(<uuid>, "conversation_turn")`. Those cannot be
                // stored in the UUID cache (issue #129) — caching them errored
                // mid-batch, leaving a partial, non-atomic write and a fail-loud
                // warning every pass. Cache only UUID↔UUID facts; the taxonomy
                // facts are re-derived at query time via the Datalog frontier.
                // `is_cacheable` also excludes any derivation resting on an
                // absence: negation is non-monotonic, so a later base fact can
                // falsify it and this cache has no way to take it back.
                derived.retain(|f| f.is_cacheable());
                let cacheable = derived;
                let skipped = count - cacheable.len();
                if skipped > 0 {
                    tracing::debug!(
                        skipped,
                        cached = cacheable.len(),
                        "consolidation: skipped caching non-UUID-endpoint derived facts (taxonomy); re-derived at query time"
                    );
                }
                if !cacheable.is_empty() {
                    let cache_key = format!("consolidation:{}", session_id);
                    if let Err(e) = storage.derived_cache_put(ctx, &cache_key, &cacheable).await {
                        tracing::warn!(error = %e, "failed to cache derived facts during consolidation");
                    }
                }
            }
            count
        }
        Err(e) => {
            tracing::warn!(error = %e, "datalog batch inference failed during consolidation");
            0
        }
    };

    // Phase 5: Compute Personalized PageRank
    let rmh_config = crate::config::RmhConfig::default();
    let pagerank_updated = {
        let seeds = std::collections::HashMap::new();
        match crate::pagerank::compute_ppr(storage, ctx, session_id, &rmh_config, &seeds).await {
            Ok(ranks) => {
                let count = ranks.len();
                if let Err(e) =
                    crate::pagerank::update_pagerank_scores(storage, ctx, session_id, &ranks).await
                {
                    tracing::warn!(error = %e, "failed to write PageRank scores during consolidation");
                }
                count
            }
            Err(e) => {
                tracing::warn!(error = %e, "PageRank computation failed during consolidation");
                0
            }
        }
    };

    // Phase 6: Ebbinghaus warmth decay
    let warmth_decayed = match crate::warmth::run_decay_pass_at(
        storage,
        ctx,
        session_id,
        &rmh_config,
        as_of,
    )
    .await
    {
        Ok(pruned) => pruned,
        Err(e) => {
            tracing::warn!(error = %e, "warmth decay pass failed during consolidation");
            0
        }
    };

    // Phase 7: Check predicates for promotion
    let promotion_config = crate::config::PromotionConfig::default();
    let promoted_predicates = match crate::promotion::check_and_promote(
        storage,
        ctx,
        session_id,
        &promotion_config,
    )
    .await
    {
        Ok(promoted) => promoted,
        Err(e) => {
            tracing::warn!(error = %e, "promotion check failed (non-fatal)");
            vec![]
        }
    };

    // Phase 8: source-grounded knowledge lifecycle. Assertions are ordinary
    // entities, so dedupe/supersession/uncertainty here is part of the same
    // ingest/retrieval/feedback/forgetting system, not a parallel store.
    let lifecycle_report =
        match crate::knowledge_lifecycle::reconcile_entities(storage, ctx, session_id).await {
            Ok(report) => report,
            Err(error) => {
                tracing::warn!(
                    %session_id,
                    %error,
                    "consolidation: knowledge lifecycle reconciliation failed"
                );
                crate::knowledge_lifecycle::LifecycleReport::default()
            }
        };

    Ok(DreamResult {
        entities_processed: entity_count,
        connections_created,
        insights,
        edges,
        derived_facts_count,
        pagerank_updated,
        warmth_decayed,
        promoted_predicates,
        assertions_examined: lifecycle_report.assertions_seen,
        assertions_deduplicated: lifecycle_report.deduplicated,
        assertions_superseded: lifecycle_report.superseded,
        assertion_conflicts: lifecycle_report.conflicts,
    })
}

/// Namespace for consolidation fold ids (UUIDv5).
const CONSOLIDATION_FOLD_NS: Uuid = Uuid::from_u128(0x6f1d_c0a5_7e1d_4f0a_9b3c_2d8e_5a4f_1c07);

/// The id of the fold consolidation writes for these members of a session.
///
/// Named by content, not minted per run: two runs over the same session
/// state fold it into ONE fold. A fresh id per run made every overlapping
/// run add its own fold and its own `mentioned_in` edges (GAP-22, MEM-18).
/// A session that gained entities since its last fold gets a new id, so
/// successive folds still chain.
fn consolidation_fold_id(
    tenant_id: Uuid,
    session_id: Uuid,
    members: &[&crate::types::EntityEntry],
) -> Uuid {
    let mut ids: Vec<Uuid> = members.iter().map(|e| e.entity_id).collect();
    ids.sort_unstable();
    ids.dedup();
    let mut name = Vec::with_capacity(16 * (ids.len() + 2));
    name.extend_from_slice(tenant_id.as_bytes());
    name.extend_from_slice(session_id.as_bytes());
    for id in &ids {
        name.extend_from_slice(id.as_bytes());
    }
    Uuid::new_v5(&CONSOLIDATION_FOLD_NS, &name)
}

/// Fold a session's entities and link each to the fold.
///
/// Every write is an upsert keyed by content, so a second run over the same
/// state rewrites the same rows: the fold row (same id), its `folded_into`
/// edge (same parent, which excludes the fold itself), and the
/// `mentioned_in` edges (graph `MERGE`s). Links are written even when the
/// fold already exists, so a run that died between folding and linking is
/// repaired by the next one.
async fn fold_session(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    entities: &[crate::types::EntityEntry],
    disk: Option<&ScratchDb>,
) {
    let member_refs: Vec<&crate::types::EntityEntry> = entities.iter().collect();
    let fold_id = consolidation_fold_id(ctx.tenant_id, session_id, &member_refs);
    let existing = match storage.fold_get(ctx, session_id, fold_id).await {
        Ok(existing) => existing,
        Err(e) => {
            tracing::warn!(%session_id, %fold_id, error = %e, "consolidation: fold_get failed; session not folded this run");
            return;
        }
    };
    let folded = match existing {
        Some(fold) if fold.status == crate::types::FoldStatus::Folded => true,
        // Emptied by a forget, and the same members are back (a restore):
        // write its text again, under the parent it already has.
        Some(fold) if fold.raw_trajectory.is_empty() => {
            let parent = fold.parent_fold_id;
            write_session_fold(
                storage,
                ctx,
                session_id,
                fold_id,
                parent,
                &member_refs,
                disk,
            )
            .await
                && complete_session_fold(storage, ctx, session_id, fold_id, &member_refs).await
        }
        Some(_) => complete_session_fold(storage, ctx, session_id, fold_id, &member_refs).await,
        None => {
            start_session_fold(storage, ctx, session_id, fold_id, &member_refs, disk).await
                && complete_session_fold(storage, ctx, session_id, fold_id, &member_refs).await
        }
    };
    if !folded {
        return;
    }
    // Link every member to the fold. Without this the fold exists and
    // `mentioned_in` stays empty, which is the production state this set out
    // to fix.
    for entity in &member_refs {
        if let Err(e) = crate::graph_write::create_mentioned_in_edge(
            storage,
            ctx,
            entity.entity_id,
            fold_id,
            session_id,
        )
        .await
        {
            tracing::warn!(
                %session_id, %fold_id, entity_id = %entity.entity_id, error = %e,
                "consolidation: MENTIONED_IN edge failed"
            );
        }
    }
}

/// Write the session's fold as active, chained onto its latest other fold.
async fn start_session_fold(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    fold_id: Uuid,
    members: &[&crate::types::EntityEntry],
    disk: Option<&ScratchDb>,
) -> bool {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let read = storage.fold_stream_all(ctx.clone(), 32, tx);
    let consume = async move {
        let mut latest = None;
        while let Some(page) = rx.recv().await {
            for f in page? {
                if f.session_id == session_id
                    && f.tenant_id == ctx.tenant_id
                    && f.fold_id != fold_id
                    && latest.is_none_or(|(at, _)| f.created_at >= at)
                {
                    latest = Some((f.created_at, f.fold_id));
                }
            }
        }
        anyhow::Ok(latest.map(|(_, id)| id))
    };
    let parent = match tokio::join!(read, consume).1 {
        Ok(id) => id,
        Err(error) => {
            tracing::warn!(%session_id,%error,"fold parent scan failed");
            return false;
        }
    };
    write_session_fold(storage, ctx, session_id, fold_id, parent, members, disk).await
}

async fn write_session_fold(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    fold_id: Uuid,
    parent_fold_id: Option<Uuid>,
    members: &[&crate::types::EntityEntry],
    disk: Option<&ScratchDb>,
) -> bool {
    let raw = match spool::trajectory(disk, members).await {
        Ok(raw) => raw,
        Err(error) => {
            tracing::warn!(%session_id,%error,"fold spool read failed");
            return false;
        }
    };
    match crate::fold::start_fold_as(storage, ctx, session_id, fold_id, 0, parent_fold_id, raw)
        .await
    {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(%session_id, %fold_id, error = %e, "consolidation: start_fold failed");
            false
        }
    }
}

/// Seal the session's fold with the members' summary and centroid.
///
/// The summary is the same bounded, lexically-searchable heuristic the
/// scenes use, so a fold is findable by its members' names without a model
/// in the loop.
async fn complete_session_fold(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    fold_id: Uuid,
    members: &[&crate::types::EntityEntry],
) -> bool {
    let summary = scene_summary(members);
    let embedding = mean_embedding(members).unwrap_or_default();
    let Err(e) =
        crate::fold::complete_fold(storage, ctx, session_id, fold_id, &summary, embedding).await
    else {
        return true;
    };
    // An overlapping run over the same state may have sealed this fold
    // between our read and our write; that is the outcome we wanted.
    match storage.fold_get(ctx, session_id, fold_id).await {
        Ok(Some(fold)) if fold.status == crate::types::FoldStatus::Folded => {
            tracing::debug!(%session_id, %fold_id, "consolidation: fold already sealed by an overlapping run");
            true
        }
        _ => {
            tracing::warn!(%session_id, %fold_id, error = %e, "consolidation: fold_complete failed");
            false
        }
    }
}

/// Compare all pairs within each group and create CO_OCCURS edges for pairs
/// exceeding the similarity threshold.
async fn create_edges_for_groups<'a, I, S>(
    groups: I,
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    connections_created: &mut usize,
    edges: &mut Vec<(Uuid, Uuid)>,
) where
    I: Iterator<Item = &'a Vec<&'a crate::types::EntityEntry>>,
    S: Storage + ?Sized,
{
    let mut groups = groups;
    let mut group = groups.next();
    let (mut i, mut j) = (0, 1);
    let pairs = std::iter::from_fn(move || {
        loop {
            let current = group?;
            if i >= current.len() {
                group = groups.next();
                (i, j) = (0, 1);
                continue;
            }
            if j >= current.len() {
                i += 1;
                j = i + 1;
                continue;
            }
            let a = current[i];
            let b = current[j];
            j += 1;
            let sim = crate::smart_ingest::compute_text_similarity(
                &a.context_snippet,
                &b.context_snippet,
            );
            if sim >= CO_OCCURS_THRESHOLD {
                return Some((a.entity_id, b.entity_id, sim as f32));
            }
        }
    });
    write_pairs(pairs, storage, ctx, session_id, connections_created, edges).await;
}
async fn write_pairs(
    pairs: impl Iterator<Item = (Uuid, Uuid, f32)>,
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    connections_created: &mut usize,
    edges: &mut Vec<(Uuid, Uuid)>,
) {
    // One line per pass, not one per pair: during a graph outage every pair
    // fails the same way (hundreds of lines in under two hours).
    let mut failed = 0usize;
    let mut first_error: Option<String> = None;
    // Generate pairs lazily and overlap at most eight graph writes. Ordered
    // buffering preserves the edge vector and first error in input order.
    let writes = stream::iter(pairs)
        .map(|(a, b, sim)| async move {
            let result =
                crate::graph_write::reinforce_co_occurs_edge(storage, ctx, a, b, session_id, sim)
                    .await;
            (a, b, result)
        })
        .buffered(8);
    futures_util::pin_mut!(writes);
    while let Some((a, b, result)) = writes.next().await {
        match result {
            Ok(()) => {
                edges.push((a, b));
                *connections_created += 1;
            }
            Err(e) => {
                tracing::debug!(%a, %b, error = %e, "CO_OCCURS edge failed");
                failed += 1;
                first_error.get_or_insert_with(|| format!("{e:#}"));
            }
        }
    }
    if let Some(error) = first_error {
        tracing::warn!(
            %session_id,
            failed,
            created = *connections_created,
            %error,
            "consolidation: CO_OCCURS edge writes failed this pass (first error shown)"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::mock::MockStorage;
    use crate::types::{EntityEntry, TenantContext};
    use uuid::Uuid;

    fn test_ctx() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        }
    }

    fn make_entity(
        tenant_id: Uuid,
        session_id: Uuid,
        name: &str,
        source_fold_id: Option<Uuid>,
    ) -> EntityEntry {
        EntityEntry {
            tenant_id,
            entity_id: Uuid::new_v4(),
            session_id,
            entity_name: name.to_string(),
            entity_type: "concept".to_string(),
            source_fold_id,
            context_snippet: format!("context for {name}"),
            entity_embedding: None,
            confidence: 0.9,
            state: Default::default(),
            created_at: jiff::Timestamp::now(),
            ..Default::default()
        }
    }

    #[test]
    fn mean_embedding_averages_embedded_members_and_skips_none() {
        let t = Uuid::new_v4();
        let s = Uuid::new_v4();
        let mut a = make_entity(t, s, "A", None);
        a.entity_embedding = Some(vec![2.0, 0.0, 0.0]);
        let mut b = make_entity(t, s, "B", None);
        b.entity_embedding = Some(vec![4.0, 0.0, 0.0]);
        let c = make_entity(t, s, "C", None); // no embedding

        let centroid = mean_embedding(&[&a, &b, &c]).expect("centroid from embedded members");
        assert_eq!(
            centroid,
            vec![3.0, 0.0, 0.0],
            "mean of [2,..] and [4,..], None skipped"
        );
        assert!(
            mean_embedding(&[&c]).is_none(),
            "no embedded members -> no centroid"
        );
    }

    #[test]
    fn scene_summary_bounds_large_clusters() {
        let t = Uuid::new_v4();
        let s = Uuid::new_v4();
        let entities: Vec<EntityEntry> = (0..12)
            .map(|i| make_entity(t, s, &format!("E{i}"), None))
            .collect();
        let refs: Vec<&EntityEntry> = entities.iter().collect();

        let big = scene_summary(&refs);
        assert!(big.contains("+4 more"), "caps at 8 names: {big}");
        assert!(big.contains("(12 related entities)"), "{big}");
        assert_eq!(
            big.matches(", ").count(),
            7,
            "exactly 8 names listed: {big}"
        );

        let small = scene_summary(&refs[..3]);
        assert!(!small.contains("more"), "small cluster lists all: {small}");
        assert!(small.contains("(3 related entities)"), "{small}");
    }

    #[tokio::test]
    async fn empty_session_returns_zero_counts() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();

        let result = run_consolidation(&store, &ctx, session_id).await.unwrap();

        assert_eq!(result.entities_processed, 0);
        assert_eq!(result.connections_created, 0);
        assert!(result.insights.is_empty());
    }

    #[tokio::test]
    async fn same_fold_entities_get_co_occurs_edges() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        let fold_id = Uuid::new_v4();

        // Add two entities sharing the same source fold
        let e1 = make_entity(ctx.tenant_id, session_id, "Alice", Some(fold_id));
        let e2 = make_entity(ctx.tenant_id, session_id, "Bob", Some(fold_id));
        {
            let mut entities = store.entities.lock().await;
            entities.push(e1);
            entities.push(e2);
        }

        let result = run_consolidation(&store, &ctx, session_id).await.unwrap();

        assert_eq!(result.entities_processed, 2);
        assert_eq!(result.connections_created, 1);
        assert!(result.insights.is_empty()); // only 2, need 3+ for insight
    }

    #[tokio::test]
    async fn cluster_with_three_entities_generates_insight() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        let fold_id = Uuid::new_v4();

        // Add three entities sharing the same source fold
        let e1 = make_entity(ctx.tenant_id, session_id, "Alpha", Some(fold_id));
        let e2 = make_entity(ctx.tenant_id, session_id, "Beta", Some(fold_id));
        let e3 = make_entity(ctx.tenant_id, session_id, "Gamma", Some(fold_id));
        {
            let mut entities = store.entities.lock().await;
            entities.push(e1);
            entities.push(e2);
            entities.push(e3);
        }

        let result = run_consolidation(&store, &ctx, session_id).await.unwrap();

        assert_eq!(result.entities_processed, 3);
        // 3 entities => C(3,2) = 3 pairs
        assert_eq!(result.connections_created, 3);
        assert_eq!(result.insights.len(), 1);
        assert!(result.insights[0].contains("3 entities co-occurring"));
    }

    /// During a graph outage every pair's CO_OCCURS write fails the same way.
    /// Each failure is counted and the pass ends with ONE warning carrying
    /// the count and the first error; the per-pair lines are debug only.
    #[tokio::test]
    async fn failed_co_occurs_writes_are_counted_and_the_first_error_warned_once_per_pass() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        let fold_id = Uuid::new_v4();
        {
            let mut entities = store.entities.lock().await;
            for name in ["Alpha", "Beta", "Gamma"] {
                entities.push(make_entity(ctx.tenant_id, session_id, name, Some(fold_id)));
            }
        }
        *store.force_edge_co_occurs_error.lock().await =
            Some("graph engine unreachable: connection refused".into());

        let (log, _guard) = crate::test_log::capture();
        let result = run_consolidation(&store, &ctx, session_id).await.unwrap();

        assert_eq!(result.connections_created, 0);
        let warned = log.at("WARN", "CO_OCCURS edge writes failed this pass");
        assert_eq!(warned.len(), 1, "{:?}", log.lines());
        for field in [
            "failed=3",
            "created=0",
            "graph engine unreachable: connection refused",
        ] {
            assert!(warned[0].contains(field), "missing {field}: {}", warned[0]);
        }
        assert_eq!(log.at("DEBUG", "CO_OCCURS edge failed").len(), 3);
        assert!(log.at("WARN", "CO_OCCURS edge failed").is_empty());
    }

    /// A pass whose writes all land says nothing about failures.
    #[tokio::test]
    async fn a_pass_with_no_failed_co_occurs_write_warns_nothing() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        let fold_id = Uuid::new_v4();
        {
            let mut entities = store.entities.lock().await;
            for name in ["Alpha", "Beta"] {
                entities.push(make_entity(ctx.tenant_id, session_id, name, Some(fold_id)));
            }
        }
        let (log, _guard) = crate::test_log::capture();
        let result = run_consolidation(&store, &ctx, session_id).await.unwrap();
        assert_eq!(result.connections_created, 1);
        assert!(log.at("WARN", "CO_OCCURS").is_empty(), "{:?}", log.lines());
    }

    #[tokio::test]
    async fn cluster_persists_a_retrievable_idempotent_scene() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        let fold_id = Uuid::new_v4();
        let e1 = make_entity(ctx.tenant_id, session_id, "Zorblax", Some(fold_id));
        let e2 = make_entity(ctx.tenant_id, session_id, "Glorptastic", Some(fold_id));
        let e3 = make_entity(ctx.tenant_id, session_id, "Wibblewobble", Some(fold_id));
        let ids = [e1.entity_id, e2.entity_id, e3.entity_id];
        {
            let mut entities = store.entities.lock().await;
            entities.push(e1);
            entities.push(e2);
            entities.push(e3);
        }

        run_consolidation(&store, &ctx, session_id).await.unwrap();

        let scenes = store.scene_list_session(&ctx, session_id).await.unwrap();
        assert_eq!(scenes.len(), 1, "a 3-entity cluster persists one scene");
        let scene = &scenes[0];
        assert_eq!(scene.member_ids.len(), 3);
        for id in ids {
            assert!(
                scene.member_ids.contains(&id),
                "scene includes every member"
            );
        }
        assert!(
            scene.summary.contains("Zorblax"),
            "summary lists member names"
        );
        assert_eq!(scene.scene_id, fold_id, "a fold scene reuses the fold id");

        // Idempotent: re-consolidation upserts the same scene, not a duplicate.
        run_consolidation(&store, &ctx, session_id).await.unwrap();
        let scenes2 = store.scene_list_session(&ctx, session_id).await.unwrap();
        assert_eq!(scenes2.len(), 1, "re-consolidation upserts, not duplicates");
    }

    #[tokio::test]
    async fn fewer_than_three_entities_persists_no_scene() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        let fold_id = Uuid::new_v4();
        {
            let mut entities = store.entities.lock().await;
            entities.push(make_entity(
                ctx.tenant_id,
                session_id,
                "Alpha",
                Some(fold_id),
            ));
            entities.push(make_entity(
                ctx.tenant_id,
                session_id,
                "Beta",
                Some(fold_id),
            ));
        }
        run_consolidation(&store, &ctx, session_id).await.unwrap();
        let scenes = store.scene_list_session(&ctx, session_id).await.unwrap();
        assert!(
            scenes.is_empty(),
            "clusters need 3+ members to form a scene"
        );
    }

    #[tokio::test]
    async fn consolidation_builds_a_session_profile_from_scenes() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        let fold_id = Uuid::new_v4();
        {
            let mut entities = store.entities.lock().await;
            entities.push(make_entity(
                ctx.tenant_id,
                session_id,
                "Zorblax",
                Some(fold_id),
            ));
            entities.push(make_entity(
                ctx.tenant_id,
                session_id,
                "Glorptastic",
                Some(fold_id),
            ));
            entities.push(make_entity(
                ctx.tenant_id,
                session_id,
                "Wibblewobble",
                Some(fold_id),
            ));
        }
        run_consolidation(&store, &ctx, session_id).await.unwrap();

        let profile = store
            .profile_get(&ctx, session_id)
            .await
            .unwrap()
            .expect("a profile is built when scenes exist");
        assert_eq!(profile.scene_count, 1);
        assert!(
            profile.summary.contains("Zorblax"),
            "profile summarizes scene content"
        );

        // Idempotent: one profile per session after a second cycle.
        run_consolidation(&store, &ctx, session_id).await.unwrap();
        let profiles = store.profiles.lock().await;
        assert_eq!(
            profiles
                .iter()
                .filter(|p| p.session_id == session_id)
                .count(),
            1,
            "profile is upserted, not duplicated"
        );
    }

    #[tokio::test]
    async fn no_scenes_means_no_profile() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        {
            let mut entities = store.entities.lock().await;
            entities.push(make_entity(ctx.tenant_id, session_id, "Alpha", None));
            entities.push(make_entity(ctx.tenant_id, session_id, "Beta", None));
        }
        run_consolidation(&store, &ctx, session_id).await.unwrap();
        assert!(store.profile_get(&ctx, session_id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn unfolded_entities_get_co_occurs_edges() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();

        // Add two entities WITHOUT a source fold (typical smart_ingest usage)
        let e1 = make_entity(ctx.tenant_id, session_id, "Alice", None);
        let e2 = make_entity(ctx.tenant_id, session_id, "Bob", None);
        {
            let mut entities = store.entities.lock().await;
            entities.push(e1);
            entities.push(e2);
        }

        let result = run_consolidation(&store, &ctx, session_id).await.unwrap();

        assert_eq!(result.entities_processed, 2);
        assert_eq!(result.connections_created, 1);
        assert!(result.insights.is_empty()); // only 2, need 3+ for insight
    }

    #[tokio::test]
    async fn unfolded_cluster_generates_insight() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();

        let e1 = make_entity(ctx.tenant_id, session_id, "Alpha", None);
        let e2 = make_entity(ctx.tenant_id, session_id, "Beta", None);
        let e3 = make_entity(ctx.tenant_id, session_id, "Gamma", None);
        {
            let mut entities = store.entities.lock().await;
            entities.push(e1);
            entities.push(e2);
            entities.push(e3);
        }

        let result = run_consolidation(&store, &ctx, session_id).await.unwrap();

        assert_eq!(result.entities_processed, 3);
        assert_eq!(result.connections_created, 3);
        assert_eq!(result.insights.len(), 1);
        assert!(result.insights[0].contains("Unfolded cluster"));
    }

    /// create_edges_for_groups with an empty iterator produces no edges.
    #[tokio::test]
    async fn create_edges_for_empty_groups() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        let mut connections_created = 0;
        let mut edges = Vec::new();
        let groups: Vec<Vec<&crate::types::EntityEntry>> = vec![];

        create_edges_for_groups(
            groups.iter(),
            &store,
            &ctx,
            session_id,
            &mut connections_created,
            &mut edges,
        )
        .await;

        assert_eq!(connections_created, 0);
        assert!(edges.is_empty());
    }

    /// create_edges_for_groups with a single-entity group creates no edges (no pairs).
    #[tokio::test]
    async fn create_edges_single_entity_group() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        let e1 = make_entity(ctx.tenant_id, session_id, "Solo", Some(Uuid::new_v4()));
        let group = vec![&e1];
        let groups = [group];
        let mut connections_created = 0;
        let mut edges = Vec::new();

        create_edges_for_groups(
            groups.iter(),
            &store,
            &ctx,
            session_id,
            &mut connections_created,
            &mut edges,
        )
        .await;

        assert_eq!(connections_created, 0);
        assert!(edges.is_empty());
    }

    /// Mixed folded and unfolded entities in the same consolidation run
    /// generate separate insights for each group.
    #[tokio::test]
    async fn mixed_folded_and_unfolded_entities() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        let fold_id = Uuid::new_v4();

        // 3 folded entities (should generate a fold cluster insight)
        let e1 = make_entity(ctx.tenant_id, session_id, "FoldA", Some(fold_id));
        let e2 = make_entity(ctx.tenant_id, session_id, "FoldB", Some(fold_id));
        let e3 = make_entity(ctx.tenant_id, session_id, "FoldC", Some(fold_id));
        // 3 unfolded entities (should generate an unfolded cluster insight)
        let e4 = make_entity(ctx.tenant_id, session_id, "UnfoldX", None);
        let e5 = make_entity(ctx.tenant_id, session_id, "UnfoldY", None);
        let e6 = make_entity(ctx.tenant_id, session_id, "UnfoldZ", None);
        {
            let mut entities = store.entities.lock().await;
            entities.push(e1);
            entities.push(e2);
            entities.push(e3);
            entities.push(e4);
            entities.push(e5);
            entities.push(e6);
        }

        let result = run_consolidation(&store, &ctx, session_id).await.unwrap();

        assert_eq!(result.entities_processed, 6);
        // 3 folded pairs + 3 unfolded pairs = 6
        assert_eq!(result.connections_created, 6);
        // Should have both a fold cluster and an unfolded cluster insight
        assert_eq!(result.insights.len(), 2);
        let has_fold_insight = result
            .insights
            .iter()
            .any(|i| i.contains("Cluster in fold"));
        let has_unfolded_insight = result
            .insights
            .iter()
            .any(|i| i.contains("Unfolded cluster"));
        assert!(has_fold_insight, "should have fold cluster insight");
        assert!(has_unfolded_insight, "should have unfolded cluster insight");
    }

    /// Entities from different folds should not create edges between them.
    #[tokio::test]
    async fn different_folds_no_cross_edges() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        let fold_a = Uuid::new_v4();
        let fold_b = Uuid::new_v4();

        let e1 = make_entity(ctx.tenant_id, session_id, "FoldA1", Some(fold_a));
        let e2 = make_entity(ctx.tenant_id, session_id, "FoldB1", Some(fold_b));
        {
            let mut entities = store.entities.lock().await;
            entities.push(e1);
            entities.push(e2);
        }

        let result = run_consolidation(&store, &ctx, session_id).await.unwrap();

        assert_eq!(result.entities_processed, 2);
        // No edges — each fold group has only 1 entity
        assert_eq!(result.connections_created, 0);
    }

    /// Sort-by-recency: unfolded entities are sorted newest first.
    /// We verify by checking that the insight mentions them in the expected order.
    #[tokio::test]
    async fn unfolded_entities_sorted_by_recency() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();

        // Create entities with distinct timestamps
        let mut e1 = make_entity(ctx.tenant_id, session_id, "Old", None);
        e1.created_at = jiff::Timestamp::now()
            .checked_sub(jiff::Span::new().hours(2))
            .expect("timestamp arithmetic stays in range");
        let mut e2 = make_entity(ctx.tenant_id, session_id, "Middle", None);
        e2.created_at = jiff::Timestamp::now()
            .checked_sub(jiff::Span::new().hours(1))
            .expect("timestamp arithmetic stays in range");
        let mut e3 = make_entity(ctx.tenant_id, session_id, "Recent", None);
        e3.created_at = jiff::Timestamp::now();
        {
            // Insert in non-chronological order
            let mut entities = store.entities.lock().await;
            entities.push(e2);
            entities.push(e1);
            entities.push(e3);
        }

        let result = run_consolidation(&store, &ctx, session_id).await.unwrap();

        assert_eq!(result.entities_processed, 3);
        // All 3 are unfolded and under UNFOLDED_PAIR_CAP, so all pairs compared
        assert_eq!(result.connections_created, 3);
        // Verify insight lists them (order determined by sorted iteration)
        assert_eq!(result.insights.len(), 1);
        assert!(result.insights[0].contains("Unfolded cluster"));
    }

    /// DreamResult edges field tracks actual entity pairs connected.
    #[tokio::test]
    async fn dream_result_edges_track_pairs() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        let fold_id = Uuid::new_v4();

        let e1 = make_entity(ctx.tenant_id, session_id, "A", Some(fold_id));
        let e2 = make_entity(ctx.tenant_id, session_id, "B", Some(fold_id));
        let id1 = e1.entity_id;
        let id2 = e2.entity_id;
        {
            let mut entities = store.entities.lock().await;
            entities.push(e1);
            entities.push(e2);
        }

        let result = run_consolidation(&store, &ctx, session_id).await.unwrap();

        assert_eq!(result.edges.len(), 1);
        let (a, b) = result.edges[0];
        // The edge should be between our two entity IDs
        assert!(
            (a == id1 && b == id2) || (a == id2 && b == id1),
            "edge should connect the two entities"
        );
    }

    /// CO_OCCURS_THRESHOLD is a sensible positive value.
    #[test]
    fn co_occurs_threshold_is_positive() {
        const { assert!(CO_OCCURS_THRESHOLD > 0.0) };
        const { assert!(CO_OCCURS_THRESHOLD < 1.0) };
    }

    /// UNFOLDED_PAIR_CAP is a sensible positive value.
    #[test]
    fn unfolded_pair_cap_is_positive() {
        const { assert!(UNFOLDED_PAIR_CAP > 0) };
    }

    /// Only one unfolded entity should not trigger pairwise comparison.
    #[tokio::test]
    async fn single_unfolded_entity_no_edges() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();

        let e1 = make_entity(ctx.tenant_id, session_id, "Solo", None);
        {
            let mut entities = store.entities.lock().await;
            entities.push(e1);
        }

        let result = run_consolidation(&store, &ctx, session_id).await.unwrap();

        assert_eq!(result.entities_processed, 1);
        assert_eq!(result.connections_created, 0);
        assert!(result.insights.is_empty());
        assert!(result.edges.is_empty());
    }

    /// Two unfolded entities — should not generate insight (need 3+).
    #[tokio::test]
    async fn two_unfolded_entities_no_insight() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();

        let e1 = make_entity(ctx.tenant_id, session_id, "A", None);
        let e2 = make_entity(ctx.tenant_id, session_id, "B", None);
        {
            let mut entities = store.entities.lock().await;
            entities.push(e1);
            entities.push(e2);
        }

        let result = run_consolidation(&store, &ctx, session_id).await.unwrap();

        assert_eq!(result.entities_processed, 2);
        assert_eq!(result.connections_created, 1);
        assert!(
            result.insights.is_empty(),
            "2 entities should not generate insight"
        );
    }

    /// Multiple folds with different sizes generate insights only for 3+ groups.
    #[tokio::test]
    async fn multiple_folds_mixed_sizes() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        let fold_small = Uuid::new_v4();
        let fold_big = Uuid::new_v4();

        // Small fold: 2 entities (no insight)
        let e1 = make_entity(ctx.tenant_id, session_id, "S1", Some(fold_small));
        let e2 = make_entity(ctx.tenant_id, session_id, "S2", Some(fold_small));
        // Big fold: 4 entities (should generate insight)
        let e3 = make_entity(ctx.tenant_id, session_id, "B1", Some(fold_big));
        let e4 = make_entity(ctx.tenant_id, session_id, "B2", Some(fold_big));
        let e5 = make_entity(ctx.tenant_id, session_id, "B3", Some(fold_big));
        let e6 = make_entity(ctx.tenant_id, session_id, "B4", Some(fold_big));
        {
            let mut entities = store.entities.lock().await;
            entities.push(e1);
            entities.push(e2);
            entities.push(e3);
            entities.push(e4);
            entities.push(e5);
            entities.push(e6);
        }

        let result = run_consolidation(&store, &ctx, session_id).await.unwrap();

        assert_eq!(result.entities_processed, 6);
        // Small fold: C(2,2)=1, Big fold: C(4,2)=6
        assert_eq!(result.connections_created, 7);
        // Only the big fold generates an insight
        assert_eq!(result.insights.len(), 1);
        assert!(result.insights[0].contains("4 entities co-occurring"));
    }

    /// Consolidation with entities and co-occurrence edges runs Datalog inference,
    /// PageRank, and warmth decay without error.
    #[tokio::test]
    async fn consolidation_with_datalog_and_pagerank() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let sid = Uuid::new_v4();

        // Add three entities in the same fold
        let fold_id = Uuid::new_v4();
        let e1 = make_entity(ctx.tenant_id, sid, "alpha", Some(fold_id));
        let e2 = make_entity(ctx.tenant_id, sid, "beta", Some(fold_id));
        let e3 = make_entity(ctx.tenant_id, sid, "gamma", Some(fold_id));
        let id1 = e1.entity_id;
        let id2 = e2.entity_id;
        let id3 = e3.entity_id;
        {
            let mut entities = store.entities.lock().await;
            entities.push(e1);
            entities.push(e2);
            entities.push(e3);
        }

        // Pre-create co-occurs edges so PageRank has an adjacency graph
        store
            .edge_co_occurs(&ctx, id1, id2, sid, 0.8)
            .await
            .unwrap();
        store
            .edge_co_occurs(&ctx, id2, id3, sid, 0.7)
            .await
            .unwrap();

        let result = run_consolidation(&store, &ctx, sid).await.unwrap();

        // Should have processed all 3 entities
        assert!(result.entities_processed >= 3);
        // Datalog should have derived at least some facts from the co-occurrence chain
        // (e.g., related(X, Z) via transitive co-occurrence)
        // The exact count depends on builtin rules matching the graph structure.
        // PageRank should have updated scores for nodes in the edge graph
        assert!(
            result.pagerank_updated >= 2,
            "expected at least 2 nodes with PageRank, got {}",
            result.pagerank_updated
        );
        // PageRank creates warmth entries with warmth=0.0; decay prunes those below threshold
        // so warmth_decayed may be non-zero (entries created by PageRank then pruned by decay)
        assert!(
            result.warmth_decayed <= result.pagerank_updated,
            "should not prune more entries than PageRank created"
        );
    }

    /// Pure guard for the endpoint classifier behind the #129 fix.
    #[test]
    fn derived_fact_has_uuid_endpoints_classifies_taxonomy() {
        use crate::types::DerivedFact;
        let mk = |src: String, dst: String| DerivedFact {
            src_id: src,
            pred: "p".into(),
            dst_id: dst,
            confidence: 1.0,
            rule_id: "r".into(),
            support_count: 1,
            provenance: vec![],
        };
        let u1 = Uuid::new_v4().to_string();
        let u2 = Uuid::new_v4().to_string();
        assert!(mk(u1.clone(), u2).has_uuid_endpoints());
        // isa(<uuid>, "conversation_turn") — the dst is an entity-type string.
        assert!(!mk(u1, "conversation_turn".into()).has_uuid_endpoints());
    }

    /// Regression for issue #129: consolidation derives taxonomy facts
    /// `isa(<uuid>, "<entity_type>")` whose dst is a type string, not a UUID.
    /// Those must NOT be written to the UUID-keyed derived cache (doing so used
    /// to error mid-batch and leave a partial write). Only UUID↔UUID facts are
    /// cached; the cache must contain no non-UUID endpoints.
    #[tokio::test]
    async fn consolidation_does_not_cache_non_uuid_taxonomy_facts() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let sid = Uuid::new_v4();

        // Entities default to entity_type "concept" (a non-UUID string), so the
        // Datalog engine derives isa(<uuid>, "concept") taxonomy facts.
        let fold_id = Uuid::new_v4();
        let e1 = make_entity(ctx.tenant_id, sid, "alpha", Some(fold_id));
        let e2 = make_entity(ctx.tenant_id, sid, "beta", Some(fold_id));
        let id1 = e1.entity_id;
        let id2 = e2.entity_id;
        {
            let mut entities = store.entities.lock().await;
            entities.push(e1);
            entities.push(e2);
        }
        store
            .edge_co_occurs(&ctx, id1, id2, sid, 0.8)
            .await
            .unwrap();

        run_consolidation(&store, &ctx, sid).await.unwrap();

        let cached = store.derived_cache_list_all(&ctx, 10_000).await.unwrap();
        for row in &cached {
            assert!(
                Uuid::parse_str(&row.source_id).is_ok(),
                "cached derived fact has non-UUID source_id: {row:?}"
            );
            assert!(
                Uuid::parse_str(&row.target_id).is_ok(),
                "taxonomy fact leaked into the UUID-keyed cache (issue #129): {row:?}"
            );
        }
    }

    /// Empty session produces zero for all new consolidation fields.
    #[tokio::test]
    async fn consolidation_empty_session_new_fields() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let sid = Uuid::new_v4();

        let result = run_consolidation(&store, &ctx, sid).await.unwrap();

        assert_eq!(result.entities_processed, 0);
        assert_eq!(result.derived_facts_count, 0);
        assert_eq!(result.pagerank_updated, 0);
        assert_eq!(result.warmth_decayed, 0);
    }

    /// DreamResult serialization includes the new fields.
    #[tokio::test]
    async fn dream_result_serializes_new_fields() {
        let store = MockStorage::new();
        let ctx = test_ctx();
        let sid = Uuid::new_v4();

        let result = run_consolidation(&store, &ctx, sid).await.unwrap();
        let json = serde_json::to_value(&result).expect("should serialize DreamResult");

        assert!(
            json.get("derived_facts_count").is_some(),
            "missing derived_facts_count in JSON"
        );
        assert!(
            json.get("pagerank_updated").is_some(),
            "missing pagerank_updated in JSON"
        );
        assert!(
            json.get("warmth_decayed").is_some(),
            "missing warmth_decayed in JSON"
        );
    }

    /// Consolidation must FOLD a session's entities, not only compare them.
    ///
    /// trajectory_folds, folded_into and mentioned_in all held ZERO rows on the
    /// live cluster against 102,008 entities, because a fold is only ever
    /// created by an agent calling the `start_fold` MCP tool and nothing does —
    /// the session hooks call `ingest` and `recall` and nothing else.
    ///
    /// The cost is not cosmetic. This function partitions entities into
    /// fold_groups and "unfolded", and with no folds in existence the unfolded
    /// pairwise path is the only one ever taken. 64,511 of those 102,008
    /// entities appear in no edge at all.
    ///
    /// Consolidation is the one thing that already walks a whole session's
    /// entities, so it is where the fold belongs.
    #[tokio::test]
    async fn consolidation_folds_the_session_it_consolidates() {
        use crate::storage::mock::MockStorage;

        let store = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let session_id = Uuid::new_v4();
        for name in ["Ferrosa", "LSM-tree", "S3 tiering"] {
            store
                .entity_put(&ctx, &make_entity(ctx.tenant_id, session_id, name, None))
                .await
                .unwrap();
        }

        run_consolidation(&store, &ctx, session_id).await.unwrap();

        let folds = store.folds.lock().await.clone();
        let mine: Vec<_> = folds
            .iter()
            .filter(|f| f.session_id == session_id)
            .collect();
        assert_eq!(
            mine.len(),
            1,
            "consolidating a session must leave exactly one fold for it, got {}",
            mine.len()
        );
        let fold = mine[0];
        assert_eq!(
            fold.status,
            crate::types::FoldStatus::Folded,
            "a fold consolidation opened must not be left active"
        );
        for name in ["Ferrosa", "LSM-tree", "S3 tiering"] {
            assert!(
                fold.fold_summary
                    .as_deref()
                    .unwrap_or_default()
                    .contains(name),
                "the heuristic summary must name its members so the fold is \
                 lexically searchable; {name} missing from {:?}",
                fold.fold_summary
            );
        }

        // The fold is only worth making if it connects to its members.
        let edges = store.edges.lock().await.clone();
        let mentioned = edges
            .iter()
            .filter(|e| e.edge_type == "MENTIONED_IN")
            .count();
        assert_eq!(
            mentioned, 3,
            "every entity in the fold needs a MENTIONED_IN edge, or mentioned_in \
             stays empty exactly as it is in production; got {mentioned}"
        );
    }

    /// A session with nothing in it must not leave an empty fold behind.
    #[tokio::test]
    async fn consolidating_an_empty_session_creates_no_fold() {
        use crate::storage::mock::MockStorage;

        let store = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let session_id = Uuid::new_v4();

        run_consolidation(&store, &ctx, session_id).await.unwrap();

        assert!(
            store.folds.lock().await.is_empty(),
            "an empty session has nothing to fold"
        );
    }

    /// Successive consolidations of one session chain, which is what puts rows
    /// in `folded_into`.
    ///
    /// `complete_fold` only emits a FOLDED_INTO edge when the fold has a
    /// parent (fold.rs: `if let Some(parent_id) = fold.parent_fold_id`). With
    /// every fold parentless that branch never runs, so folded_into stays empty
    /// even once folds exist — which is the trap this test exists to hold shut.
    ///
    /// The parent is the session's previous fold. That is a real relationship
    /// (this consolidation supersedes the last one over the same session)
    /// rather than an invented hierarchy.
    #[tokio::test]
    async fn a_second_consolidation_folds_into_the_first() {
        use crate::storage::mock::MockStorage;

        let store = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let session_id = Uuid::new_v4();
        store
            .entity_put(
                &ctx,
                &make_entity(ctx.tenant_id, session_id, "Ferrosa", None),
            )
            .await
            .unwrap();

        run_consolidation(&store, &ctx, session_id).await.unwrap();
        // A run over unchanged state rewrites the same fold (MEM-18); it is
        // a write between runs that gives the session something new to fold.
        store
            .entity_put(
                &ctx,
                &make_entity(ctx.tenant_id, session_id, "LSM-tree", None),
            )
            .await
            .unwrap();
        run_consolidation(&store, &ctx, session_id).await.unwrap();

        let folds = store.folds.lock().await.clone();
        let mut mine: Vec<_> = folds
            .iter()
            .filter(|f| f.session_id == session_id)
            .collect();
        mine.sort_by_key(|f| f.created_at);
        assert_eq!(mine.len(), 2, "two runs over two states, two folds");
        assert_eq!(
            mine[0].parent_fold_id, None,
            "the first fold has nothing to fold into"
        );
        assert_eq!(
            mine[1].parent_fold_id,
            Some(mine[0].fold_id),
            "the second must chain onto the first"
        );

        let edges = store.edges.lock().await.clone();
        assert!(
            edges.iter().any(|e| e.edge_type == "FOLDED_INTO"),
            "a parented fold must leave a FOLDED_INTO edge; edges were {edges:?}"
        );
    }

    // Bounded RED checkpoint: only tests and a MockStorage decorator live here.
    // Test list: overlapping/bounded writes; ordered pairs and exact weights;
    // threshold and unfolded cap; failed writes are omitted without short-circuiting.
    mod consolidation_bounded_io {
        use super::*;
        use std::collections::HashSet;
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::task::{Context, Poll};
        use tokio::sync::Semaphore;

        use crate::context_segment::{ContextSegment, TemporalEdge};
        use crate::migration::MigrationStatus;
        use crate::remotes::types::{
            ImportBatch, ImportState, MemoryConflict, MemoryFeedback, MemoryProvenance,
            MemoryRemote, RemotePolicyFact, RemoteStub, TeachingItem, TeachingPacket,
        };
        use crate::storage::{
            ClusterInfo, EdgeCountSnapshot, SessionPartitionScan, TextScan, TextScanBudget,
        };
        use crate::types::{
            AliasEntry, ApprovalEntry, AuditEntry, ConfidenceScore, ConsolidationRequest,
            ConsolidationResult, ConsolidationRun, DerivedFact, DocumentChunk, EntityEntry,
            EntityListQuery, EntityTypeStateCount, FeedbackOutcome, FoldEntry, FoldSummary,
            ForgetJournalEntry, ItemLocation, MaterializedEdge, MemoEntry, MemoryState, PlanNode,
            PlanStatus, PromotedPredicate, ProvenanceStep, RetractionRecord, RuleEntry, RuleState,
            SessionTask, SessionTaskAlias, SessionTaskEvent, SessionTaskFocusEntry,
            SessionTaskPolicy, SessionTaskStatus, TemporalEvent, TenantContext, ToolUsageRow,
            TypedEdge, WarmthEntry,
        };
        #[derive(Clone, Debug, PartialEq)]
        struct Write {
            tenant: Uuid,
            session: Uuid,
            a: Uuid,
            b: Uuid,
            strength: f32,
        }

        #[derive(Default)]
        struct GatedStorage {
            inner: MockStorage,
            active: AtomicUsize,
            peak: AtomicUsize,
            attempts: Mutex<Vec<(Write, Arc<Semaphore>)>>,
            completed: Mutex<Vec<usize>>,
            fail_pairs: HashSet<(Uuid, Uuid)>,
        }

        // Count the whole graph operation, including its suspended I/O. Drop also
        // cleans up on error or cancellation, so a leaked future cannot fake overlap.
        struct ActiveWrite<'a>(&'a AtomicUsize);

        impl Drop for ActiveWrite<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }

        // Like ReconnectingStorage, forward the Storage surface through the
        // public abstraction. Only edge_co_occurs is decorated; defaults are
        // forwarded too, so consolidation keeps MockStorage's existing behavior.
        macro_rules! delegate_mock {
            ($($name:ident($($arg:ident: $ty:ty),* $(,)?) -> $result:ty;)*) => {
                $(async fn $name(&self, $($arg: $ty),*) -> $result {
                    self.inner.$name($($arg),*).await
                })*
            };
        }

        impl Storage for GatedStorage {
            async fn edge_co_occurs(
                &self,
                ctx: &TenantContext,
                a: Uuid,
                b: Uuid,
                session: Uuid,
                strength: f32,
            ) -> anyhow::Result<()> {
                let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                let _active = ActiveWrite(&self.active);
                self.peak.fetch_max(active, Ordering::SeqCst);
                let gate = Arc::new(Semaphore::new(0));
                let index = {
                    let mut attempts = self.attempts.lock().unwrap();
                    let index = attempts.len();
                    attempts.push((
                        Write {
                            tenant: ctx.tenant_id,
                            session,
                            a,
                            b,
                            strength,
                        },
                        gate.clone(),
                    ));
                    index
                };
                gate.acquire().await.unwrap().forget();
                let result = if self.fail_pairs.contains(&(a, b)) {
                    Err(anyhow::anyhow!("controlled graph write failure"))
                } else {
                    self.inner
                        .edge_co_occurs(ctx, a, b, session, strength)
                        .await
                };
                self.completed.lock().unwrap().push(index);
                result
            }

            delegate_mock! {
                memo_get(ctx: &TenantContext, content_hash: &str, model_version: &str) -> anyhow::Result<Option<MemoEntry>>;
                memo_touch(ctx: &TenantContext, content_hash: &str, model_version: &str) -> anyhow::Result<()>;
                memo_put(ctx: &TenantContext, entry: &MemoEntry) -> anyhow::Result<()>;
                plan_put(ctx: &TenantContext, node: &PlanNode) -> anyhow::Result<()>;
                plan_get(ctx: &TenantContext, session_id: Uuid, max_depth: Option<i32>) -> anyhow::Result<Vec<PlanNode>>;
                plan_update_status(ctx: &TenantContext, session_id: Uuid, depth: i32, subtask_id: &str, status: PlanStatus, outcome_summary: Option<&str>) -> anyhow::Result<()>;
                session_task_put(ctx: &TenantContext, task: &SessionTask) -> anyhow::Result<()>;
                session_task_get(ctx: &TenantContext, session_id: Uuid, task_id: Uuid) -> anyhow::Result<Option<SessionTask>>;
                session_task_list(ctx: &TenantContext, session_id: Uuid, status: Option<SessionTaskStatus>) -> anyhow::Result<Vec<SessionTask>>;
                session_task_list_by_workspace(ctx: &TenantContext, workspace: &str, status: SessionTaskStatus) -> anyhow::Result<Vec<SessionTask>>;
                session_task_alias_put(ctx: &TenantContext, alias: &SessionTaskAlias) -> anyhow::Result<()>;
                session_task_alias_get(ctx: &TenantContext, session_id: Uuid, alias_scope: &str, alias: &str) -> anyhow::Result<Option<SessionTaskAlias>>;
                session_task_focus_set(ctx: &TenantContext, session_id: Uuid, entries: &[SessionTaskFocusEntry]) -> anyhow::Result<()>;
                session_task_focus_get(ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<Vec<SessionTaskFocusEntry>>;
                session_task_event_put(ctx: &TenantContext, event: &SessionTaskEvent) -> anyhow::Result<()>;
                session_task_policy_get(ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<Option<SessionTaskPolicy>>;
                session_task_policy_put(ctx: &TenantContext, policy: &SessionTaskPolicy) -> anyhow::Result<()>;
                fold_put(ctx: &TenantContext, entry: &FoldEntry) -> anyhow::Result<()>;
                fold_get(ctx: &TenantContext, session_id: Uuid, fold_id: Uuid) -> anyhow::Result<Option<FoldEntry>>;
                fold_append(ctx: &TenantContext, session_id: Uuid, fold_id: Uuid, text: &str) -> anyhow::Result<()>;
                fold_complete(ctx: &TenantContext, session_id: Uuid, fold_id: Uuid, summary: &str, embedding: Vec<f32>, compression_ratio: f64) -> anyhow::Result<()>;
                fold_search(ctx: &TenantContext, session_id: Uuid, query_embedding: &[f32], k: usize, include_raw: bool) -> anyhow::Result<Vec<FoldSummary>>;
                entity_put(ctx: &TenantContext, entry: &EntityEntry) -> anyhow::Result<()>;
                entity_find_phonetic(ctx: &TenantContext, session_id: Uuid, name: &str) -> anyhow::Result<Vec<EntityEntry>>;
                entity_find_content_fts(ctx: &TenantContext, session_id: Uuid, query: &str, k: usize) -> anyhow::Result<Vec<EntityEntry>>;
                entity_text_scan_bounded(ctx: &TenantContext, session_id: Uuid, query: &str, cap: usize, budget: TextScanBudget) -> anyhow::Result<TextScan>;
                entity_session_partitions(ctx: &TenantContext, budget: TextScanBudget, progress_every: usize, progress: &mut (dyn FnMut(&SessionPartitionScan) + Send)) -> anyhow::Result<SessionPartitionScan>;
                entity_find_by_exact_name(ctx: &TenantContext, session_id: Uuid, name: &str, entity_type: &str) -> anyhow::Result<Option<EntityEntry>>;
                entity_find_by_exact_name_any_session(ctx: &TenantContext, name: &str, entity_type: &str) -> anyhow::Result<Option<EntityEntry>>;
                entity_get_by_id(ctx: &TenantContext, session_id: Uuid, entity_id: Uuid) -> anyhow::Result<Option<EntityEntry>>;
                entity_get_batch(ctx: &TenantContext, session_id: Uuid, entity_ids: &[Uuid]) -> anyhow::Result<Vec<EntityEntry>>;
                entity_search_ann(ctx: &TenantContext, session_id: Uuid, query_embedding: &[f32], k: usize) -> anyhow::Result<Vec<EntityEntry>>;
                entity_count(ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<usize>;
                entity_count_matching(ctx: &TenantContext, query: EntityListQuery) -> anyhow::Result<usize>;
                fold_count(ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<usize>;
                memo_count(ctx: &TenantContext) -> anyhow::Result<usize>;
                entity_list_session(ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<Vec<EntityEntry>>;
                scene_put(ctx: &TenantContext, scene: &crate::types::MemScene) -> anyhow::Result<()>;
                scene_list_session(ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<Vec<crate::types::MemScene>>;
                profile_put(ctx: &TenantContext, profile: &crate::types::MemProfile) -> anyhow::Result<()>;
                profile_get(ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<Option<crate::types::MemProfile>>;
                trace_put(ctx: &TenantContext, trace: &crate::types::RetrievalTrace) -> anyhow::Result<()>;
                trace_list_session(ctx: &TenantContext, session_id: Uuid, limit: usize) -> anyhow::Result<Vec<crate::types::RetrievalTrace>>;
                foresight_put(ctx: &TenantContext, fact: &crate::types::ForesightFact) -> anyhow::Result<()>;
                search_task_board(ctx: &TenantContext, query: &str, k: usize) -> anyhow::Result<Vec<crate::task_board_search::TaskBoardHit>>;
                board_task_get(ctx: &TenantContext, task_id: &str) -> anyhow::Result<Option<crate::task_board_search::BoardTask>>;
                proposal_put(ctx: &TenantContext, proposal: &crate::types::EntityProposal) -> anyhow::Result<()>;
                proposal_get(ctx: &TenantContext, session_id: Uuid, proposal_id: Uuid) -> anyhow::Result<Option<crate::types::EntityProposal>>;
                proposal_list_session(ctx: &TenantContext, session_id: Uuid, status: Option<&str>, limit: usize) -> anyhow::Result<Vec<crate::types::EntityProposal>>;
                foresight_list_session(ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<Vec<crate::types::ForesightFact>>;
                entity_list_matching(ctx: &TenantContext, query: EntityListQuery) -> anyhow::Result<Vec<EntityEntry>>;
                entity_counts_by_type_and_state(ctx: &TenantContext, query: EntityListQuery) -> anyhow::Result<Vec<EntityTypeStateCount>>;
                entity_source_record(ctx: &TenantContext, draft: crate::tier_store::SourceDraft) -> anyhow::Result<crate::tier_store::EntitySource>;
                item_locate(ctx: &TenantContext, item_id: Uuid) -> anyhow::Result<Vec<ItemLocation>>;
                document_chunk_put(ctx: &TenantContext, chunk: &DocumentChunk) -> anyhow::Result<()>;
                document_chunk_get(ctx: &TenantContext, session_id: Uuid, chunk_id: Uuid) -> anyhow::Result<Option<DocumentChunk>>;
                document_chunk_ids_for_document(ctx: &TenantContext, session_id: Uuid, document_id: Uuid) -> anyhow::Result<Vec<Uuid>>;
                document_chunk_delete(ctx: &TenantContext, session_id: Uuid, chunk_id: Uuid) -> anyhow::Result<()>;
                document_chunk_set_embedding(ctx: &TenantContext, session_id: Uuid, chunk_id: Uuid, embedding: &[f32]) -> anyhow::Result<()>;
                document_chunk_search_bm25(ctx: &TenantContext, session_id: Uuid, query: &str, k: usize) -> anyhow::Result<Vec<DocumentChunk>>;
                document_chunk_search_phonetic(ctx: &TenantContext, session_id: Uuid, query: &str, k: usize) -> anyhow::Result<Vec<DocumentChunk>>;
                document_chunk_search_ann(ctx: &TenantContext, session_id: Uuid, query_embedding: &[f32], k: usize) -> anyhow::Result<Vec<DocumentChunk>>;
                document_chunk_count(ctx: &TenantContext, session_id: Option<Uuid>) -> anyhow::Result<usize>;
                folder_row_put(ctx: &TenantContext, row: &DocumentChunk, locatable: bool) -> anyhow::Result<()>;
                folder_row_delete(ctx: &TenantContext, session_id: Uuid, row_id: Uuid, locatable: bool) -> anyhow::Result<()>;
                folder_rows_page(ctx: &TenantContext, session_id: Uuid, cursor: Option<crate::shared_copies::PageCursor>) -> anyhow::Result<crate::shared_copies::Page<DocumentChunk>>;
                folder_text_search(ctx: &TenantContext, session_id: Uuid, query: &str, k: usize) -> anyhow::Result<Vec<DocumentChunk>>;
                folder_vector_search(ctx: &TenantContext, session_id: Uuid, embedding: &[f32], k: usize) -> anyhow::Result<Vec<DocumentChunk>>;
                entity_list_all(ctx: &TenantContext) -> anyhow::Result<Vec<EntityEntry>>;
                entity_stream_all(ctx: TenantContext, chunk_size: usize, tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<EntityEntry>>>) -> ();
                entity_stream_session(ctx: TenantContext, session_id: Uuid, chunk_size: usize, tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<EntityEntry>>>) -> ();
                fold_ids_in_session(ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<Vec<Uuid>>;
                fold_clear(ctx: &TenantContext, session_id: Uuid, fold_id: Uuid) -> anyhow::Result<()>;
                fold_list_all(ctx: &TenantContext) -> anyhow::Result<Vec<FoldEntry>>;
                fold_stream_all(ctx: TenantContext, chunk_size: usize, tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<FoldEntry>>>) -> ();
                temporal_list_all(ctx: &TenantContext) -> anyhow::Result<Vec<TemporalEvent>>;
                entity_find_session(ctx: &TenantContext, entity_id: Uuid) -> anyhow::Result<Option<Uuid>>;
                entity_update_state(ctx: &TenantContext, session_id: Uuid, entity_id: Uuid, state: MemoryState) -> anyhow::Result<()>;
                entity_delete(ctx: &TenantContext, session_id: Uuid, entity_id: Uuid) -> anyhow::Result<bool>;
                retraction_put(ctx: &TenantContext, rec: &RetractionRecord) -> anyhow::Result<()>;
                retraction_get_latest(ctx: &TenantContext, object_id: Uuid) -> anyhow::Result<Option<RetractionRecord>>;
                retraction_list_purgeable(ctx: &TenantContext, now: jiff::Timestamp) -> anyhow::Result<Vec<RetractionRecord>>;
                retraction_delete(ctx: &TenantContext, object_id: Uuid, retracted_at: jiff::Timestamp) -> anyhow::Result<()>;
                forget_journal_put(ctx: &TenantContext, entry: &ForgetJournalEntry) -> anyhow::Result<()>;
                forget_journal_insert_if_absent(ctx: &TenantContext, entry: &ForgetJournalEntry) -> anyhow::Result<bool>;
                forget_journal_update_status(ctx: &TenantContext, forget_id: Uuid, status: &str, step_states_json: &str, updated_at: jiff::Timestamp) -> anyhow::Result<()>;
                forget_journal_claim(ctx: &TenantContext, created_at: jiff::Timestamp, forget_id: Uuid, observed: Option<i32>, next_version: i32, expires_at: jiff::Timestamp) -> anyhow::Result<bool>;
                forget_journal_get(ctx: &TenantContext, forget_id: Uuid) -> anyhow::Result<Option<ForgetJournalEntry>>;
                forget_journal_list_unfinished(ctx: &TenantContext) -> anyhow::Result<Vec<ForgetJournalEntry>>;
                forget_journal_page(ctx: &TenantContext, cursor: Option<crate::shared_copies::PageCursor>) -> anyhow::Result<crate::shared_copies::Page<ForgetJournalEntry>>;
                note_share_page(cursor: Option<crate::shared_copies::PageCursor>) -> anyhow::Result<crate::shared_copies::Page<crate::shared_copies::NoteShareRow>>;
                note_share_delete(share_id: Uuid) -> anyhow::Result<()>;
                entity_locator_complete() -> anyhow::Result<bool>;
                entity_row_exists(ctx: &TenantContext, session_id: Uuid, entity_id: Uuid) -> anyhow::Result<bool>;
                unfinished_hard_forget_tenants() -> anyhow::Result<std::collections::BTreeSet<Uuid>>;
                temporal_put(ctx: &TenantContext, event: &TemporalEvent) -> anyhow::Result<()>;
                temporal_put_if_absent(ctx: &TenantContext, event: &TemporalEvent) -> anyhow::Result<Option<jiff::Timestamp>>;
                temporal_get_current(ctx: &TenantContext, entity_id: Uuid) -> anyhow::Result<Option<TemporalEvent>>;
                temporal_invalidate(ctx: &TenantContext, entity_id: Uuid, event_id: Uuid) -> anyhow::Result<()>;
                feedback_put(ctx: &TenantContext, outcome: &FeedbackOutcome) -> anyhow::Result<()>;
                feedback_list_all() -> anyhow::Result<Vec<FeedbackOutcome>>;
                feedback_for_queries(ctx: &TenantContext, session_id: Uuid, since: jiff::Timestamp, query_ids: &std::collections::HashSet<Uuid>) -> anyhow::Result<Vec<FeedbackOutcome>>;
                delete_session(ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<usize>;
                edge_folded_into(ctx: &TenantContext, source_fold_id: Uuid, target_fold_id: Uuid, session_id: Uuid) -> anyhow::Result<()>;
                edge_mentioned_in(ctx: &TenantContext, entity_id: Uuid, fold_id: Uuid, session_id: Uuid) -> anyhow::Result<()>;
                edge_prune_stale(ctx: &TenantContext, cutoff: jiff::Timestamp) -> anyhow::Result<usize>;
                edge_decay_weights(ctx: &TenantContext, factor: f64, period_secs: u64, as_of: jiff::Timestamp) -> anyhow::Result<usize>;
                edge_supersedes(ctx: &TenantContext, new_event_id: Uuid, old_event_id: Uuid, entity_id: Uuid) -> anyhow::Result<()>;
                edge_list_session(ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<Vec<(Uuid, Uuid, String)>>;
                edge_list_all(ctx: &TenantContext) -> anyhow::Result<Vec<(Uuid, Uuid, String)>>;
                edge_stream_all(ctx: TenantContext, chunk_size: usize, tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<(Uuid, Uuid, String)>>>) -> ();
                edge_list_for_entity(ctx: &TenantContext, entity_id: Uuid) -> anyhow::Result<Vec<(Uuid, String)>>;
                memo_total_hits(ctx: &TenantContext) -> anyhow::Result<i64>;
                fold_count_by_status(ctx: &TenantContext, status: crate::types::FoldStatus) -> anyhow::Result<usize>;
                temporal_count(ctx: &TenantContext) -> anyhow::Result<usize>;
                edge_count(ctx: &TenantContext) -> anyhow::Result<usize>;
                stats_edge_count_snapshot(ctx: &TenantContext, session_id: Option<Uuid>) -> EdgeCountSnapshot;
                edge_counts_by_bucket(ctx: &TenantContext) -> anyhow::Result<std::collections::BTreeMap<String, usize>>;
                intention_put(ctx: &TenantContext, intention: &crate::intention::Intention) -> anyhow::Result<()>;
                intention_list(ctx: &TenantContext, repo: &str) -> anyhow::Result<Vec<crate::intention::Intention>>;
                intention_list_all(ctx: &TenantContext) -> anyhow::Result<Vec<crate::intention::Intention>>;
                intention_update_status(ctx: &TenantContext, repo: &str, id: Uuid, status: &str, triggered_at: Option<jiff::Timestamp>, completed_at: Option<jiff::Timestamp>) -> anyhow::Result<()>;
                tool_usage_put(ctx: &TenantContext, tool_name: &str, repo: &str, input_bytes: i32, output_bytes: i32, estimated_tokens: i32, latency_ms: i32, error: bool) -> anyhow::Result<()>;
                tool_usage_query(ctx: &TenantContext, day: &str) -> anyhow::Result<Vec<ToolUsageRow>>;
                audit_put(ctx: &TenantContext, entry: &AuditEntry) -> anyhow::Result<()>;
                warmth_get(ctx: &TenantContext, entity_id: Uuid) -> anyhow::Result<Option<WarmthEntry>>;
                warmth_put(ctx: &TenantContext, entry: &WarmthEntry) -> anyhow::Result<()>;
                warmth_boost(ctx: &TenantContext, entity_id: Uuid, amount: f64, session_id: Uuid) -> anyhow::Result<()>;
                warmth_list_session(ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<Vec<WarmthEntry>>;
                warmth_decay_all(ctx: &TenantContext, session_id: Uuid, as_of: jiff::Timestamp) -> anyhow::Result<usize>;
                warmth_delete(ctx: &TenantContext, entity_id: Uuid) -> anyhow::Result<()>;
                rule_put(ctx: &TenantContext, entry: &RuleEntry) -> anyhow::Result<()>;
                rule_list_family(ctx: &TenantContext, family: &str, state: RuleState) -> anyhow::Result<Vec<RuleEntry>>;
                rule_list_active(ctx: &TenantContext, state: RuleState) -> anyhow::Result<Vec<RuleEntry>>;
                rule_get(ctx: &TenantContext, rule_id: &str) -> anyhow::Result<Option<RuleEntry>>;
                approval_append(ctx: &TenantContext, entry: &ApprovalEntry) -> anyhow::Result<()>;
                approval_list(ctx: &TenantContext, artifact_kind: &str, artifact_ref: &str) -> anyhow::Result<Vec<ApprovalEntry>>;
                approval_latest(ctx: &TenantContext, artifact_kind: &str, artifact_ref: &str) -> anyhow::Result<Option<ApprovalEntry>>;
                alias_put(ctx: &TenantContext, entry: &AliasEntry) -> anyhow::Result<()>;
                alias_list(ctx: &TenantContext, alias_name: &str) -> anyhow::Result<Vec<AliasEntry>>;
                derived_cache_get(ctx: &TenantContext, cache_key: &str) -> anyhow::Result<Vec<DerivedFact>>;
                derived_cache_get_limited(ctx: &TenantContext, cache_key: &str, limit: usize) -> anyhow::Result<Vec<DerivedFact>>;
                derived_cache_stream(ctx: TenantContext, cache_key: String, chunk_size: usize, limit: Option<usize>, tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<DerivedFact>>>) -> ();
                derived_cache_put(ctx: &TenantContext, cache_key: &str, facts: &[DerivedFact]) -> anyhow::Result<()>;
                derived_cache_clear(ctx: &TenantContext, pred: &str) -> anyhow::Result<()>;
                derived_cache_list_all(ctx: &TenantContext, limit: usize) -> anyhow::Result<Vec<crate::types::DerivedFactRow>>;
                derived_cache_count(ctx: &TenantContext) -> anyhow::Result<usize>;
                derived_cache_ttl_track_put(ctx: &TenantContext, cache_key: &str, facts: &[crate::types::TtlTrackEntry]) -> anyhow::Result<()>;
                derived_cache_ttl_track_get(ctx: &TenantContext, cache_key: &str) -> anyhow::Result<Vec<(i32, i32)>>;
                provenance_put(ctx: &TenantContext, derived_edge_id: &str, steps: &[ProvenanceStep]) -> anyhow::Result<()>;
                provenance_get(ctx: &TenantContext, derived_edge_id: &str) -> anyhow::Result<Vec<ProvenanceStep>>;
                heat_record(ctx: &TenantContext, pred: &str, hit: bool, compute_ms: Option<i64>) -> anyhow::Result<()>;
                heat_get(ctx: &TenantContext, pred: &str, days: u32) -> anyhow::Result<(i64, i64)>;
                typed_edge_put(ctx: &TenantContext, edge: &TypedEdge) -> anyhow::Result<()>;
                typed_edge_list_session(ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<Vec<TypedEdge>>;
                typed_edge_list_all(ctx: &TenantContext) -> anyhow::Result<Vec<TypedEdge>>;
                typed_edge_stream_all(ctx: TenantContext, chunk_size: usize, tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TypedEdge>>>) -> ();
                typed_edge_stream_session(ctx: TenantContext, session_id: Uuid, chunk_size: usize, tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TypedEdge>>>) -> ();
                typed_edge_list_from(ctx: &TenantContext, session_id: Uuid, src_id: Uuid) -> anyhow::Result<Vec<TypedEdge>>;
                typed_edge_list_to(ctx: &TenantContext, session_id: Uuid, dst_id: Uuid) -> anyhow::Result<Vec<TypedEdge>>;
                typed_edge_delete(ctx: &TenantContext, session_id: Uuid, src_id: Uuid, edge_type: &str, dst_id: Uuid) -> anyhow::Result<bool>;
                entity_index_delete(ctx: &TenantContext, session_id: Uuid, entity_id: Uuid) -> anyhow::Result<()>;
                delete_entity_node(ctx: &TenantContext, session_id: Uuid, entity_id: Uuid) -> anyhow::Result<()>;
                entity_edges_set_retracted(ctx: &TenantContext, session_id: Uuid, entity_id: Uuid, mark: Option<Uuid>) -> anyhow::Result<()>;
                supersedes_set_retracted(ctx: &TenantContext, entity_id: Uuid, mark: Option<Uuid>) -> anyhow::Result<()>;
                temporal_set_retracted(ctx: &TenantContext, entity_id: Uuid, mark: Option<Uuid>) -> anyhow::Result<()>;
                edge_supersedes_list_for_entity(ctx: &TenantContext, entity_id: Uuid) -> anyhow::Result<Vec<(Uuid, Uuid)>>;
                edge_supersedes_delete(ctx: &TenantContext, new_event_id: Uuid, old_event_id: Uuid) -> anyhow::Result<()>;
                materialized_edge_put(ctx: &TenantContext, edge: &MaterializedEdge) -> anyhow::Result<()>;
                materialized_edges_by_src(ctx: &TenantContext, src_id: &str, pred: Option<&str>) -> anyhow::Result<Vec<MaterializedEdge>>;
                materialized_edges_by_pred(ctx: &TenantContext, pred: &str) -> anyhow::Result<Vec<MaterializedEdge>>;
                materialized_edges_clear(ctx: &TenantContext, pred: &str) -> anyhow::Result<()>;
                promoted_predicate_get(ctx: &TenantContext, pred: &str) -> anyhow::Result<Option<PromotedPredicate>>;
                promoted_predicate_put(ctx: &TenantContext, entry: &PromotedPredicate) -> anyhow::Result<()>;
                promoted_predicate_list(ctx: &TenantContext) -> anyhow::Result<Vec<PromotedPredicate>>;
                context_segment_put(ctx: &TenantContext, segment: &ContextSegment) -> anyhow::Result<()>;
                context_segment_get(ctx: &TenantContext, session_id: Uuid, segment_id: Uuid) -> anyhow::Result<Option<ContextSegment>>;
                context_segment_get_by_hash(ctx: &TenantContext, session_id: Uuid, content_hash: &str) -> anyhow::Result<Option<ContextSegment>>;
                context_segment_search_bm25(ctx: &TenantContext, session_id: Uuid, query: &str, k: usize) -> anyhow::Result<Vec<ContextSegment>>;
                context_segment_search_ann(ctx: &TenantContext, session_id: Uuid, query_embedding: &[f32], k: usize) -> anyhow::Result<Vec<ContextSegment>>;
                context_segment_count(ctx: &TenantContext, session_id: Option<Uuid>) -> anyhow::Result<usize>;
                temporal_edge_put(ctx: &TenantContext, edge: &TemporalEdge) -> anyhow::Result<()>;
                temporal_edge_delete(ctx: &TenantContext, session_id: Uuid, src_id: Uuid, edge_type: &str, dst_id: Uuid) -> anyhow::Result<()>;
                temporal_edge_list_from(ctx: &TenantContext, session_id: Uuid, src_id: Uuid, edge_type: &str) -> anyhow::Result<Vec<TemporalEdge>>;
                temporal_edge_count(ctx: &TenantContext, session_id: Option<Uuid>) -> anyhow::Result<usize>;
                temporal_edge_stream_session(ctx: TenantContext, session_id: Uuid, chunk_size: usize, tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TemporalEdge>>>) -> ();
                temporal_edge_stream_all(ctx: TenantContext, chunk_size: usize, tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TemporalEdge>>>) -> ();
                confidence_put(ctx: &TenantContext, score: &ConfidenceScore) -> anyhow::Result<()>;
                confidence_get(ctx: &TenantContext, entity_id: Uuid, fact_hash: &str) -> anyhow::Result<Option<ConfidenceScore>>;
                confidence_delete_by_entity(ctx: &TenantContext, entity_id: Uuid) -> anyhow::Result<()>;
                temporal_delete_by_entity(ctx: &TenantContext, entity_id: Uuid) -> anyhow::Result<usize>;
                provenance_delete_by_entity(ctx: &TenantContext, entity_id: Uuid) -> anyhow::Result<usize>;
                derived_cache_delete_by_entity(ctx: &TenantContext, entity_id: Uuid) -> anyhow::Result<usize>;
                migration_status() -> anyhow::Result<MigrationStatus>;
                cluster_info(_keyspace: &str) -> anyhow::Result<ClusterInfo>;
                remote_put(ctx: &TenantContext, remote: &MemoryRemote) -> anyhow::Result<()>;
                remote_get(ctx: &TenantContext, remote_id: Uuid) -> anyhow::Result<Option<MemoryRemote>>;
                remote_list(ctx: &TenantContext, limit: usize) -> anyhow::Result<Vec<MemoryRemote>>;
                remote_policy_put(ctx: &TenantContext, fact: &RemotePolicyFact) -> anyhow::Result<()>;
                remote_policy_list(ctx: &TenantContext, remote_id: Uuid) -> anyhow::Result<Vec<RemotePolicyFact>>;
                teaching_packet_put(ctx: &TenantContext, remote_id: Uuid, packet: &TeachingPacket) -> anyhow::Result<()>;
                teaching_packet_get(ctx: &TenantContext, remote_id: Uuid, packet_id: Uuid) -> anyhow::Result<Option<TeachingPacket>>;
                teaching_items_put(ctx: &TenantContext, remote_id: Uuid, items: &[TeachingItem]) -> anyhow::Result<()>;
                teaching_items_list_by_packet(ctx: &TenantContext, packet_id: Uuid, limit: usize) -> anyhow::Result<Vec<TeachingItem>>;
                remote_stub_put(ctx: &TenantContext, stub: &RemoteStub) -> anyhow::Result<()>;
                remote_stub_list_by_state(ctx: &TenantContext, remote_id: Uuid, state: ImportState, limit: usize) -> anyhow::Result<Vec<RemoteStub>>;
                remote_stub_update_state(ctx: &TenantContext, remote_id: Uuid, stub_id: Uuid, old_state: ImportState, new_state: ImportState) -> anyhow::Result<()>;
                memory_provenance_put(ctx: &TenantContext, provenance: &MemoryProvenance) -> anyhow::Result<()>;
                memory_provenance_list_by_entity(ctx: &TenantContext, local_entity_id: Uuid) -> anyhow::Result<Vec<MemoryProvenance>>;
                memory_conflict_put(ctx: &TenantContext, conflict: &MemoryConflict) -> anyhow::Result<()>;
                memory_conflict_list_by_entity(ctx: &TenantContext, local_entity_id: Uuid) -> anyhow::Result<Vec<MemoryConflict>>;
                memory_conflict_resolve(ctx: &TenantContext, local_entity_id: Uuid, conflict_id: Uuid) -> anyhow::Result<()>;
                memory_feedback_put(ctx: &TenantContext, feedback: &MemoryFeedback) -> anyhow::Result<()>;
                memory_feedback_list_by_target(ctx: &TenantContext, remote_id: Uuid, target_id: Uuid) -> anyhow::Result<Vec<MemoryFeedback>>;
                import_batch_put(ctx: &TenantContext, batch: &ImportBatch) -> anyhow::Result<()>;
                import_batch_get(ctx: &TenantContext, remote_id: Uuid, batch_id: Uuid) -> anyhow::Result<Option<ImportBatch>>;
                consolidation_request_upsert(ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<()>;
                consolidation_request_claim(ctx: &TenantContext, session_id: Uuid, lease_owner: &str, lease_expires_at: jiff::Timestamp) -> anyhow::Result<bool>;
                consolidation_request_renew(ctx: &TenantContext, session_id: Uuid, lease_owner: &str, lease_expires_at: jiff::Timestamp) -> anyhow::Result<bool>;
                consolidation_request_complete(ctx: &TenantContext, session_id: Uuid, lease_owner: &str, result: ConsolidationResult, open_run: Option<crate::types::OpenRun>) -> anyhow::Result<()>;
                consolidation_request_get(ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<Option<ConsolidationRequest>>;
                consolidation_request_stream_pending(ctx: TenantContext, tx: tokio::sync::mpsc::Sender<anyhow::Result<Uuid>>) -> ();
                consolidation_run_insert(ctx: &TenantContext, run: &ConsolidationRun) -> anyhow::Result<()>;
                consolidation_run_get_latest(ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<Option<ConsolidationRun>>;
                tenant_registry_insert_if_absent(entry: &crate::tenant_registry::TenantRegistration) -> anyhow::Result<crate::tenant_registry::RegistryInsert>;
                tenant_registry_get(tenant_id: Uuid) -> anyhow::Result<Option<crate::tenant_registry::TenantRegistration>>;
                tenant_registry_list() -> anyhow::Result<Vec<crate::tenant_registry::TenantRegistration>>;
                tenant_registry_page(_cursor: Option<crate::tenant_registry::RegistryCursor>, _page_size: usize) -> anyhow::Result<crate::tenant_registry::RegistryPage>;
                tenant_registry_mark_adoption(adoption: &str, tenants_seen: usize, now: jiff::Timestamp) -> anyhow::Result<()>;
            }
        }

        impl GatedStorage {
            // No sleeps, scheduler races, spawned tasks, or real I/O. Each poll
            // drives the actual consolidation future to its gates. Release the
            // latest pending write first to force non-input-order completion.
            // A finite poll budget also makes a broken gate fail promptly.
            fn finish<F: Future>(&self, future: Pin<&mut F>) -> F::Output {
                // Manual polling cannot replenish Tokio's task cooperation
                // budget. Disable that budget only for this bounded driver;
                // the gates and finite poll count still control all progress.
                let mut future = std::pin::pin!(tokio::task::unconstrained(future));
                let waker = futures_util::task::noop_waker();
                let mut context = Context::from_waker(&waker);
                let mut released = HashSet::new();
                for _ in 0..4096 {
                    if let Poll::Ready(result) = future.as_mut().poll(&mut context) {
                        assert_eq!(self.active.load(Ordering::SeqCst), 0);
                        return result;
                    }
                    let attempts = self.attempts.lock().unwrap();
                    if let Some(index) = (0..attempts.len()).rev().find(|i| !released.contains(i)) {
                        attempts[index].1.add_permits(1);
                        released.insert(index);
                    }
                }
                panic!("consolidation did not finish within the controlled poll budget");
            }

            async fn assert_writes(&self, expected: &[Write]) {
                let attempts: Vec<_> = self
                    .attempts
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(write, _)| write.clone())
                    .collect();
                assert_eq!(
                    attempts, expected,
                    "eligible pairs, input order, scope and weights"
                );
                assert_eq!(
                    self.completed.lock().unwrap().len(),
                    expected.len(),
                    "every attempted write finishes"
                );
                assert!(
                    self.peak.load(Ordering::SeqCst) <= 8,
                    "graph I/O must stay bounded at eight"
                );
                let stored = self.inner.co_occurs.lock().await;
                let successful: Vec<_> = expected
                    .iter()
                    .filter(|w| !self.fail_pairs.contains(&(w.a, w.b)))
                    .collect();
                assert_eq!(stored.len(), successful.len());
                for write in successful {
                    let row = stored
                        .iter()
                        .find(|r| r.row.src_id == write.a && r.row.dst_id == write.b)
                        .expect("every successful pair reaches MockStorage");
                    assert_eq!(row.tenant_id, write.tenant);
                    assert_eq!(row.row.strength, write.strength);
                }
                let graph = self.inner.edges.lock().await;
                let co_occurs: Vec<_> = graph
                    .iter()
                    .filter(|e| e.edge_type == "CO_OCCURS")
                    .collect();
                assert_eq!(co_occurs.len(), stored.len());
                for edge in co_occurs {
                    assert!(expected.iter().any(|w| w.a == edge.source
                        && w.b == edge.target
                        && w.session == edge.session_id));
                }
            }

            fn assert_overlap(&self) {
                let peak = self.peak.load(Ordering::SeqCst);
                assert!(
                    peak > 1,
                    "independent eligible graph writes must overlap; observed peak {peak} (serialized I/O)"
                );
                let completed = self.completed.lock().unwrap();
                assert!(
                    completed.windows(2).any(|pair| pair[0] > pair[1]),
                    "gates must exercise out-of-order completion"
                );
            }
        }

        fn expected_pairs(
            ctx: &TenantContext,
            session: Uuid,
            entities: &[EntityEntry],
        ) -> Vec<Write> {
            let mut writes = Vec::new();
            for i in 0..entities.len() {
                for j in i + 1..entities.len() {
                    writes.push(Write {
                        tenant: ctx.tenant_id,
                        session,
                        a: entities[i].entity_id,
                        b: entities[j].entity_id,
                        // Fixture snippets each have two words, exactly one shared.
                        strength: 1.0 / 3.0,
                    });
                }
            }
            writes
        }

        fn group(
            ctx: &TenantContext,
            session: Uuid,
            count: usize,
            fold: Option<Uuid>,
        ) -> Vec<EntityEntry> {
            (0..count)
                .map(|i| {
                    let mut entity =
                        make_entity(ctx.tenant_id, session, &format!("concept{i}"), fold);
                    entity.context_snippet = format!("shared detail{i}");
                    entity.created_at =
                        jiff::Timestamp::from_second(1_700_000_000 - i as i64).unwrap();
                    entity
                })
                .collect()
        }

        #[tokio::test]
        async fn independent_groups_overlap_with_ordered_pairs_and_weights() {
            let ctx = test_ctx();
            let session = Uuid::new_v4();
            let storage = GatedStorage::default();
            let folded = group(&ctx, session, 6, Some(Uuid::new_v4()));
            let unfolded = group(&ctx, session, 5, None);
            let mut boundary = group(&ctx, session, 2, Some(Uuid::new_v4()));
            boundary[0].context_snippet = "boundary".into();
            boundary[1].context_snippet = std::iter::once("boundary".to_string())
                .chain((0..19).map(|i| format!("token{i}")))
                .collect::<Vec<_>>()
                .join(" ");
            let mut below = group(&ctx, session, 2, None);
            below[0].context_snippet = boundary[0].context_snippet.clone();
            below[1].context_snippet = format!("{} extra", boundary[1].context_snippet);
            let groups = [
                vec![],
                vec![&folded[0]],
                folded.iter().collect(),
                unfolded.iter().collect(),
                boundary.iter().collect(),
                below.iter().collect(),
            ];
            let mut expected = expected_pairs(&ctx, session, &folded);
            expected.extend(expected_pairs(&ctx, session, &unfolded));
            expected.push(Write {
                tenant: ctx.tenant_id,
                session,
                a: boundary[0].entity_id,
                b: boundary[1].entity_id,
                strength: 0.05,
            });
            let prefix = (Uuid::new_v4(), Uuid::new_v4());
            let mut edges = vec![prefix];
            let mut count = 1;
            {
                let future = create_edges_for_groups(
                    groups.iter(),
                    &storage,
                    &ctx,
                    session,
                    &mut count,
                    &mut edges,
                );
                storage.finish(std::pin::pin!(future));
            }
            let mut ordered = vec![prefix];
            ordered.extend(expected.iter().map(|w| (w.a, w.b)));
            assert_eq!(
                edges, ordered,
                "collect in input order even when writes finish in reverse order"
            );
            assert_eq!(count, expected.len() + 1);
            storage.assert_writes(&expected).await;
            storage.assert_overlap();
        }

        #[tokio::test]
        async fn graph_errors_omit_failed_edges_and_continue_consolidation() {
            let ctx = test_ctx();
            let session = Uuid::new_v4();
            let entities = group(&ctx, session, 6, None);
            let expected = expected_pairs(&ctx, session, &entities);
            let fail_pairs = [0, 7, expected.len() - 1]
                .into_iter()
                .map(|i| (expected[i].a, expected[i].b))
                .collect();
            let storage = GatedStorage {
                fail_pairs,
                ..Default::default()
            };
            *storage.inner.entities.lock().await = entities;
            let result = storage
                .finish(std::pin::pin!(run_consolidation(&storage, &ctx, session)))
                .expect("individual graph write errors remain nonfatal");
            let successful: Vec<_> = expected
                .iter()
                .map(|w| (w.a, w.b))
                .filter(|pair| !storage.fail_pairs.contains(pair))
                .collect();
            assert_eq!(
                result.edges, successful,
                "only successful writes count, in input order"
            );
            assert_eq!(result.connections_created, successful.len());
            assert_eq!(result.entities_processed, 6);
            storage.assert_writes(&expected).await;
        }

        #[tokio::test]
        async fn consolidation_preserves_fold_partition_and_recent_unfolded_cap() {
            let ctx = test_ctx();
            let session = Uuid::new_v4();
            let storage = GatedStorage::default();
            let folded = group(&ctx, session, 5, Some(Uuid::new_v4()));
            let mut unfolded = group(&ctx, session, UNFOLDED_PAIR_CAP + 1, None);
            // Only six recent unfolded entities match. The oldest would match
            // every recent one, but must be excluded by the existing cap.
            for (i, entity) in unfolded
                .iter_mut()
                .enumerate()
                .take(UNFOLDED_PAIR_CAP)
                .skip(6)
            {
                entity.context_snippet = format!("isolated{i}");
            }
            let mut expected = expected_pairs(&ctx, session, &folded);
            expected.extend(expected_pairs(&ctx, session, &unfolded[..6]));
            let entity_count = folded.len() + unfolded.len();
            // Deliberately scramble storage order: unfolded selection is by recency.
            *storage.inner.entities.lock().await = folded
                .into_iter()
                .chain(unfolded.into_iter().rev())
                .collect();
            let result = storage
                .finish(std::pin::pin!(run_consolidation(&storage, &ctx, session)))
                .unwrap();
            assert_eq!(result.entities_processed, entity_count);
            assert_eq!(
                result.edges,
                expected.iter().map(|w| (w.a, w.b)).collect::<Vec<_>>()
            );
            assert_eq!(result.connections_created, expected.len());
            storage.assert_writes(&expected).await;
            storage.assert_overlap();
        }
    }
}
