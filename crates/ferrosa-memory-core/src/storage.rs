//! Storage trait — abstract CQL operations for testability.
//!
//! All tool modules depend on this trait, not a concrete CQL client. This is
//! the critical abstraction identified by the DSM analysis: `cql_client` has
//! 86% propagation cost, so a stable trait interface prevents cascading changes.
//!
//! ## Design
//!
//! The trait defines typed operations at the domain level (memo, plan) rather
//! than raw CQL. This keeps the CQL dialect inside the concrete implementation
//! and lets us swap backends (mock, embedded, real Ferrosa) without changing
//! tool handler code.

use uuid::Uuid;

use crate::context_segment::{ContextSegment, TemporalEdge};
use crate::migration::{MIGRATIONS, MigrationStatus, PRE_VERSIONING_BASELINE};
use crate::remotes::types::{
    ImportBatch, ImportState, MemoryConflict, MemoryFeedback, MemoryProvenance, MemoryRemote,
    RemotePolicyFact, RemoteStub, TeachingItem, TeachingPacket,
};
use crate::types::{
    AliasEntry, ApprovalEntry, AuditEntry, ConfidenceScore, ConsolidationRequest,
    ConsolidationResult, ConsolidationRun, DerivedFact, DocumentChunk, EntityEntry,
    EntityListQuery, EntityListScope, EntityTypeStateCount, FeedbackOutcome, FoldEntry,
    FoldSummary, ForgetJournalEntry, MaterializedEdge, MemoEntry, MemoryState, PlanNode,
    PlanStatus, PromotedPredicate, ProvenanceStep, RetractionRecord, RuleEntry, RuleState,
    SessionTask, SessionTaskAlias, SessionTaskEvent, SessionTaskFocusEntry, SessionTaskPolicy,
    SessionTaskStatus, TemporalEvent, TenantContext, ToolUsageRow, TypedEdge, WarmthEntry,
};

pub(crate) fn entity_list_sessions(
    tenant_id: Uuid,
    caller_session: Uuid,
    scope: EntityListScope,
) -> Option<Vec<Uuid>> {
    let global = crate::scope::tenant_global_session_uuid(tenant_id);
    let nil = Uuid::nil();
    let mut sessions = match scope {
        EntityListScope::Session => vec![caller_session],
        EntityListScope::Global => vec![global, nil],
        EntityListScope::Both => vec![caller_session, global, nil],
        EntityListScope::All => return None,
    };
    sessions.sort_unstable();
    sessions.dedup();
    Some(sessions)
}

fn json_scalar_matches(actual: &serde_json::Value, expected: &serde_json::Value) -> bool {
    match (actual, expected) {
        (serde_json::Value::Array(values), _) => values.iter().any(|value| value == expected),
        (serde_json::Value::String(actual), serde_json::Value::String(expected)) => {
            actual == expected
        }
        (serde_json::Value::Number(actual), serde_json::Value::Number(expected)) => {
            actual == expected
        }
        (serde_json::Value::Bool(actual), serde_json::Value::Bool(expected)) => actual == expected,
        _ => actual == expected,
    }
}

fn property_path_value<'a>(
    properties: &'a serde_json::Value,
    path: &str,
) -> Option<&'a serde_json::Value> {
    let mut current = properties;
    for part in path.split('.') {
        current = current.get(part)?;
    }
    Some(current)
}

pub(crate) fn entity_matches_list_query(
    entry: &EntityEntry,
    ctx: &TenantContext,
    query: &EntityListQuery,
) -> bool {
    if entry.tenant_id != ctx.tenant_id {
        return false;
    }
    if let Some(entity_type) = query.entity_type.as_deref()
        && entry.entity_type != entity_type
    {
        return false;
    }

    query
        .filters
        .iter()
        .all(|(key, expected)| match key.as_str() {
            "entity_id" | "id" => expected == &serde_json::json!(entry.entity_id.to_string()),
            "session_id" => expected == &serde_json::json!(entry.session_id.to_string()),
            "entity_name" | "name" => expected == &serde_json::json!(entry.entity_name),
            "entity_type" => expected == &serde_json::json!(entry.entity_type),
            "state" => expected == &serde_json::json!(entry.state.to_string()),
            "scope" => {
                let scope = match entry.scope {
                    crate::types::EntityScope::Session => "session",
                    crate::types::EntityScope::Global => "global",
                };
                expected == &serde_json::json!(scope)
            }
            "content_hash" => entry
                .content_hash
                .as_ref()
                .is_some_and(|hash| expected == &serde_json::json!(hash)),
            "tags" => match expected {
                serde_json::Value::Array(required) => required.iter().all(|tag| {
                    tag.as_str()
                        .is_some_and(|tag| entry.tags.iter().any(|actual| actual == tag))
                }),
                serde_json::Value::String(tag) => entry.tags.iter().any(|actual| actual == tag),
                _ => false,
            },
            "confidence" => expected
                .as_f64()
                .is_some_and(|expected| (entry.confidence - expected).abs() < f64::EPSILON),
            key => {
                let property_key = key.strip_prefix("properties.").unwrap_or(key);
                property_path_value(&entry.properties, property_key)
                    .is_some_and(|actual| json_scalar_matches(actual, expected))
            }
        })
}

/// Core storage operations for the memory system.
///
/// All methods are async and take `&self` (shared reference) because the
/// underlying CQL client manages its own connection pool.
///
/// Every method that accesses tenant data requires a [`TenantContext`] to
/// enforce tenant isolation at the trait boundary.
///
/// Futures are `Send` so `tokio::spawn` can move a storage call to a
/// worker thread — the HTTP accept loop depends on this to handle
/// connections concurrently. `async fn` in trait position would not
/// imply `Send`; the explicit `impl Future + Send` form is what the
/// spawn site needs.
/// Tokenize a query for the bounded lexical fallback ([`Storage::entity_text_scan_bounded`]):
/// lowercase, split on non-alphanumeric boundaries, keep tokens of length ≥ 3,
/// and dedup. Short tokens are dropped so the fallback doesn't match on noise
/// like "is"/"of".
pub(crate) fn lexical_query_tokens(query: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for tok in query
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() >= 3)
    {
        if seen.insert(tok.to_string()) {
            out.push(tok.to_string());
        }
    }
    out
}

/// True if any query token is a substring of the entity's name or context
/// snippet. Used by the bounded lexical fallback only.
pub(crate) fn entity_matches_query_tokens(entry: &EntityEntry, tokens: &[String]) -> bool {
    let name = entry.entity_name.to_lowercase();
    let snippet = entry.context_snippet.to_lowercase();
    tokens
        .iter()
        .any(|t| name.contains(t.as_str()) || snippet.contains(t.as_str()))
}

#[allow(clippy::manual_async_fn)]
pub trait Storage: Send + Sync {
    /// Check memo cache by content hash.
    fn memo_get(
        &self,
        ctx: &TenantContext,
        content_hash: &str,
        model_version: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<MemoEntry>>> + Send;

    /// Increment hit count and update last_hit_at on cache hit.
    fn memo_touch(
        &self,
        ctx: &TenantContext,
        content_hash: &str,
        model_version: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Store a new memo cache entry.
    fn memo_put(
        &self,
        ctx: &TenantContext,
        entry: &MemoEntry,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Write a plan node.
    fn plan_put(
        &self,
        ctx: &TenantContext,
        node: &PlanNode,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Get all plan nodes for a session up to max_depth.
    fn plan_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        max_depth: Option<i32>,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<PlanNode>>> + Send;

    /// Update a plan node's status and optional outcome summary.
    fn plan_update_status(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        depth: i32,
        subtask_id: &str,
        status: PlanStatus,
        outcome_summary: Option<&str>,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Upsert a durable session task and its status index.
    fn session_task_put(
        &self,
        ctx: &TenantContext,
        task: &SessionTask,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Get one durable session task by canonical fmem-generated task id.
    fn session_task_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        task_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<SessionTask>>> + Send;

    /// List durable session tasks for a session, optionally filtered by status.
    fn session_task_list(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        status: Option<SessionTaskStatus>,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<SessionTask>>> + Send;

    /// List durable session tasks for a workspace across all sessions by status.
    fn session_task_list_by_workspace(
        &self,
        ctx: &TenantContext,
        workspace: &str,
        status: SessionTaskStatus,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<SessionTask>>> + Send;

    /// Upsert a scoped alias for a canonical task id.
    fn session_task_alias_put(
        &self,
        ctx: &TenantContext,
        alias: &SessionTaskAlias,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Resolve a scoped alias to a canonical task id.
    fn session_task_alias_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        alias_scope: &str,
        alias: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<SessionTaskAlias>>> + Send;

    /// Replace the deterministic focus stack for a session.
    fn session_task_focus_set(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entries: &[SessionTaskFocusEntry],
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Read the deterministic focus stack for a session.
    fn session_task_focus_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<SessionTaskFocusEntry>>> + Send;

    /// Append a task lifecycle/recovery event.
    fn session_task_event_put(
        &self,
        ctx: &TenantContext,
        event: &SessionTaskEvent,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Read deterministic task behavior policy for a session.
    fn session_task_policy_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<SessionTaskPolicy>>> + Send;

    /// Upsert deterministic task behavior policy for a session.
    fn session_task_policy_put(
        &self,
        ctx: &TenantContext,
        policy: &SessionTaskPolicy,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    // --- Fold operations (Sprint 2) ---

    /// Create a new active fold.
    fn fold_put(
        &self,
        ctx: &TenantContext,
        entry: &FoldEntry,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Get a fold by ID.
    fn fold_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        fold_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<FoldEntry>>> + Send;

    /// Append text to a fold's raw_trajectory.
    fn fold_append(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        fold_id: Uuid,
        text: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Update fold status, summary, embedding, and compression info.
    fn fold_complete(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        fold_id: Uuid,
        summary: &str,
        embedding: Vec<f32>,
        compression_ratio: f64,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Retrieve fold summaries by embedding similarity (ANN search).
    fn fold_search(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query_embedding: &[f32],
        k: usize,
        include_raw: bool,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<FoldSummary>>> + Send;

    // --- Entity operations (Sprint 3) ---

    /// Store a new entity.
    fn entity_put(
        &self,
        ctx: &TenantContext,
        entry: &EntityEntry,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Find entities by name match, ranked by relevance.
    /// Matches on exact name, :: segment, and substring (in that priority order).
    fn entity_find_phonetic(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        name: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<EntityEntry>>> + Send;

    /// Find entities whose CONTENT body (`context_snippet`) matches `query` via
    /// Ferrosa native full-text search (`fts_match`), capped at `k`.
    ///
    /// Unlike [`Storage::entity_find_phonetic`] (entity NAME only), this serves
    /// content-term recall WITHOUT embeddings — closing the gap where a fresh
    /// install with no ANN returned nothing for a content query. Requires the
    /// `idx_entity_context_snippet_fts` native FTS index (ddl/043). The default
    /// returns empty; only the CQL backend implements it.
    fn entity_find_content_fts(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<EntityEntry>>> + Send {
        let _ = (ctx, session_id, query, k);
        async { Ok(Vec::new()) }
    }

    /// Bounded lexical fallback for the zero-candidate search case.
    ///
    /// Scans this session's entities via the already-bounded
    /// [`Storage::entity_list_session`] and returns those whose name or context
    /// snippet contains a query token, capped at `cap`. This exists ONLY so a
    /// fresh install with no embeddings (ANN unavailable) and no populated
    /// lexical index isn't left with an empty `hybrid_search` even though
    /// `find`/`list` can see the entity — an entity's content body is not
    /// fts-indexed, only its name is. It is NOT a general retrieval path:
    /// `hybrid_search` calls it solely when every other strategy returned zero
    /// candidates, and labels the results `entity_store_fallback`. Capped +
    /// gated so it never becomes an unbounded scan on a large store.
    ///
    /// Default implementation composes the bounded session scan; storage
    /// backends do not need to override it.
    fn entity_text_scan_bounded(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        cap: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<EntityEntry>>> + Send {
        async move {
            let tokens = lexical_query_tokens(query);
            if tokens.is_empty() || cap == 0 {
                return Ok(Vec::new());
            }
            let mut hits = Vec::new();
            for entry in self.entity_list_session(ctx, session_id).await? {
                if entry.state.is_retrievable() && entity_matches_query_tokens(&entry, &tokens) {
                    hits.push(entry);
                    if hits.len() >= cap {
                        break;
                    }
                }
            }
            Ok(hits)
        }
    }

    /// Exact `(entity_name, entity_type)` lookup inside a session. Returns
    /// the fully-populated entity or `None`. Used as the idempotency key for
    /// by-name writers like `ingest_skill`: a substring/fuzzy scan cannot
    /// distinguish a skill from a like-named tag and must not be used to
    /// decide create-vs-update.
    fn entity_find_by_exact_name(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        name: &str,
        entity_type: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<EntityEntry>>> + Send;

    /// Exact `(entity_name, entity_type)` lookup across every session in the
    /// tenant. Used for conservative cross-session duplicate suppression.
    fn entity_find_by_exact_name_any_session(
        &self,
        ctx: &TenantContext,
        name: &str,
        entity_type: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<EntityEntry>>> + Send {
        async move {
            Ok(self.entity_list_all(ctx).await?.into_iter().find(|entry| {
                entry.tenant_id == ctx.tenant_id
                    && entry.entity_name == name
                    && entry.entity_type == entity_type
            }))
        }
    }

    /// Get a single entity by primary key (targeted lookup, no scan).
    fn entity_get_by_id(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<EntityEntry>>> + Send;

    /// Batch get multiple entities by their IDs (single query).
    fn entity_get_batch(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_ids: &[Uuid],
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<EntityEntry>>> + Send;

    /// Search entities by embedding similarity.
    fn entity_search_ann(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query_embedding: &[f32],
        k: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<EntityEntry>>> + Send;

    /// Count entities in a session (for rate limiting).
    fn entity_count(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send;

    /// Count entities matching structured predicates without materializing
    /// matching rows. CQL storage streams rows from the driver and increments
    /// a counter as each row passes the predicate.
    fn entity_count_matching(
        &self,
        ctx: &TenantContext,
        query: EntityListQuery,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send;

    /// Count folds in a session.
    fn fold_count(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send;

    /// Count memo cache entries for the tenant.
    fn memo_count(
        &self,
        ctx: &TenantContext,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send;

    /// List all entities for a session (for consolidation).
    fn entity_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<EntityEntry>>> + Send;

    /// Upsert a consolidation scene (a durable, summarized entity cluster).
    fn scene_put(
        &self,
        ctx: &TenantContext,
        scene: &crate::types::MemScene,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// List all scenes for a session (bounded — scenes are coarse clusters).
    fn scene_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<crate::types::MemScene>>> + Send;

    /// Upsert the per-session workspace/profile summary.
    fn profile_put(
        &self,
        ctx: &TenantContext,
        profile: &crate::types::MemProfile,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Get the per-session workspace/profile summary, if one has been built.
    fn profile_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<crate::types::MemProfile>>> + Send;

    /// Append a retrieval trace (best-effort; one row per search).
    fn trace_put(
        &self,
        ctx: &TenantContext,
        trace: &crate::types::RetrievalTrace,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// List recent retrieval traces for a session, newest first (capped).
    fn trace_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        limit: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<crate::types::RetrievalTrace>>> + Send;

    /// Upsert a time-bounded foresight fact.
    fn foresight_put(
        &self,
        ctx: &TenantContext,
        fact: &crate::types::ForesightFact,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// List all foresight facts for a session (retrieval filters by validity).
    fn foresight_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<crate::types::ForesightFact>>> + Send;

    /// List entities with structured equality predicates over entity columns
    /// and JSON `properties`.
    fn entity_list_matching(
        &self,
        ctx: &TenantContext,
        query: EntityListQuery,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<EntityEntry>>> + Send {
        async move {
            let mut candidates = Vec::new();
            if let Some(sessions) =
                entity_list_sessions(ctx.tenant_id, query.session_id, query.scope)
            {
                for session_id in sessions {
                    candidates.extend(self.entity_list_session(ctx, session_id).await?);
                }
            } else {
                candidates = self.entity_list_all(ctx).await?;
            }

            let limit = query.limit.max(1);
            candidates.sort_by(|a, b| {
                let a_time = a.updated_at.unwrap_or(a.created_at);
                let b_time = b.updated_at.unwrap_or(b.created_at);
                b_time
                    .cmp(&a_time)
                    .then_with(|| a.entity_name.cmp(&b.entity_name))
                    .then_with(|| a.entity_id.cmp(&b.entity_id))
            });
            Ok(candidates
                .into_iter()
                // Exclude retracted (Unavailable) entities from recall. CQL's
                // override filters these in collect_entity_matches_from_paged_iter;
                // mirror it here so non-CQL backends stay consistent.
                .filter(|entry| entry.state.is_retrievable())
                .filter(|entry| entity_matches_list_query(entry, ctx, &query))
                .take(limit)
                .collect())
        }
    }

    /// Return a flat histogram over entity type and state in the query scope.
    ///
    /// Implementations must aggregate while scanning and avoid materializing
    /// tenant-wide entity rows solely to compute the histogram.
    fn entity_counts_by_type_and_state(
        &self,
        ctx: &TenantContext,
        query: EntityListQuery,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<EntityTypeStateCount>>> + Send;

    // --- Knowledge tiers ---

    /// Record where an entity came from, so it can be tiered.
    ///
    /// The PATH is what the caller knows; the canonical root and the alias
    /// that produced it are worked out by the implementation against the
    /// tenant's alias set. A caller cannot record a resolution that disagrees
    /// with the rules, because it never supplies one.
    ///
    /// Best-effort at the call site: an entity is still ingested if this
    /// fails. It is logged rather than swallowed — a store where nothing has
    /// a source is a store where every tier reads zero, and that has to be
    /// visible as a failure rather than as an empty library.
    fn entity_source_record(
        &self,
        ctx: &TenantContext,
        draft: crate::tier_store::SourceDraft,
    ) -> impl std::future::Future<Output = anyhow::Result<crate::tier_store::EntitySource>> + Send;

    // --- Document chunk retrieval plane ---

    /// Store one semantic document chunk plus its retrieval indexes.
    fn document_chunk_put(
        &self,
        ctx: &TenantContext,
        chunk: &DocumentChunk,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Get a document chunk by ID.
    fn document_chunk_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        chunk_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<DocumentChunk>>> + Send;

    /// Search document chunks by lexical/BM25-style term index.
    fn document_chunk_search_bm25(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<DocumentChunk>>> + Send;

    /// Search document chunks by phonetic term index.
    fn document_chunk_search_phonetic(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<DocumentChunk>>> + Send;

    /// Search document chunks by ANN over chunk embeddings.
    fn document_chunk_search_ann(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query_embedding: &[f32],
        k: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<DocumentChunk>>> + Send;

    /// Count document chunks for the tenant, optionally scoped to one session.
    fn document_chunk_count(
        &self,
        ctx: &TenantContext,
        session_id: Option<Uuid>,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send;

    /// List all entities for a tenant (for viz snapshot).
    fn entity_list_all(
        &self,
        ctx: &TenantContext,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<EntityEntry>>> + Send;

    /// Stream all entities for a tenant in bounded chunks.
    ///
    /// The default implementation preserves compatibility for non-CQL test
    /// backends by chunking `entity_list_all()`. CQL storage overrides this
    /// with a paged driver iterator so tenant-wide viz SELECT rows can flow to
    /// the websocket without waiting for a full in-memory result set first.
    fn entity_stream_all(
        &self,
        ctx: TenantContext,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<EntityEntry>>>,
    ) -> impl std::future::Future<Output = ()> + Send {
        async move {
            let chunk_size = chunk_size.max(1);
            match self.entity_list_all(&ctx).await {
                Ok(entities) => {
                    for chunk in entities.chunks(chunk_size) {
                        if tx.send(Ok(chunk.to_vec())).await.is_err() {
                            break;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                }
            }
        }
    }

    /// Stream entities for one session in bounded chunks.
    ///
    /// The default implementation chunks `entity_list_session()` for in-memory
    /// test backends. CQL storage overrides this with a paged driver iterator
    /// so scoped viz snapshots do not materialize an entire session before the
    /// first WebSocket chunk is sent.
    fn entity_stream_session(
        &self,
        ctx: TenantContext,
        session_id: Uuid,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<EntityEntry>>>,
    ) -> impl std::future::Future<Output = ()> + Send {
        async move {
            let chunk_size = chunk_size.max(1);
            match self.entity_list_session(&ctx, session_id).await {
                Ok(entities) => {
                    for chunk in entities.chunks(chunk_size) {
                        if tx.send(Ok(chunk.to_vec())).await.is_err() {
                            break;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                }
            }
        }
    }

    /// List all folds for a tenant (sync/export use only — uses ALLOW FILTERING).
    fn fold_list_all(
        &self,
        ctx: &TenantContext,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<FoldEntry>>> + Send;

    /// Stream all folds for a tenant in bounded chunks.
    ///
    /// The default implementation chunks `fold_list_all()` for in-memory test
    /// backends. CQL storage overrides this with paged driver iteration and a
    /// viz-safe projection that omits heavy raw trajectory/embedding columns.
    fn fold_stream_all(
        &self,
        ctx: TenantContext,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<FoldEntry>>>,
    ) -> impl std::future::Future<Output = ()> + Send {
        async move {
            let chunk_size = chunk_size.max(1);
            match self.fold_list_all(&ctx).await {
                Ok(folds) => {
                    for chunk in folds.chunks(chunk_size) {
                        if tx.send(Ok(chunk.to_vec())).await.is_err() {
                            break;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                }
            }
        }
    }

    /// List all temporal events for a tenant (sync/export use only — uses ALLOW FILTERING).
    fn temporal_list_all(
        &self,
        ctx: &TenantContext,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<TemporalEvent>>> + Send;

    /// Update an entity's memory state (promote/demote lifecycle).
    fn entity_update_state(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
        state: MemoryState,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Delete a single entity row by primary key.
    fn entity_delete(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<bool>> + Send;

    // --- Retraction records (forget feature) ---

    /// Persist a retraction record (audit + restore metadata for a
    /// soft-forgotten object). INSERT into the `retraction` table.
    fn retraction_put(
        &self,
        ctx: &TenantContext,
        rec: &RetractionRecord,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Latest retraction record for an object, or `None` if it was never
    /// retracted. Clustering order is `retracted_at DESC`, so `LIMIT 1`
    /// returns the most recent retraction.
    fn retraction_get_latest(
        &self,
        ctx: &TenantContext,
        object_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<RetractionRecord>>> + Send;

    /// All retraction records whose restore window has elapsed
    /// (`restorable_until < now`) and are therefore eligible for hard purge.
    fn retraction_list_purgeable(
        &self,
        ctx: &TenantContext,
        now: jiff::Timestamp,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<RetractionRecord>>> + Send;

    /// Delete a specific retraction record by its full clustering key.
    fn retraction_delete(
        &self,
        ctx: &TenantContext,
        object_id: Uuid,
        retracted_at: jiff::Timestamp,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    // --- Forget journal (forget feature, atomicity backstop) ---

    /// Persist a forget-journal entry. INSERT into the `forget_journal` table.
    /// Written BEFORE any mutation so a crash mid-forget leaves a recoverable
    /// `in_progress` record.
    fn forget_journal_put(
        &self,
        ctx: &TenantContext,
        entry: &ForgetJournalEntry,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Advance a journal entry's `status` + `step_states` (and `updated_at`).
    /// Looks up the entry by `forget_id` to recover its clustering key
    /// (`created_at`), then rewrites the row.
    fn forget_journal_update_status(
        &self,
        ctx: &TenantContext,
        forget_id: Uuid,
        status: &str,
        step_states_json: &str,
        updated_at: jiff::Timestamp,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Look up a single journal entry by `forget_id`, or `None`.
    fn forget_journal_get(
        &self,
        ctx: &TenantContext,
        forget_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<ForgetJournalEntry>>> + Send;

    /// All journal entries whose `status != "completed"` (resume / crash
    /// recovery sweep).
    fn forget_journal_list_unfinished(
        &self,
        ctx: &TenantContext,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<ForgetJournalEntry>>> + Send;

    // --- Temporal event operations (Sprint 3) ---

    /// Store a temporal event.
    fn temporal_put(
        &self,
        ctx: &TenantContext,
        event: &TemporalEvent,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Get the current (valid_until IS NULL) fact for an entity.
    fn temporal_get_current(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<TemporalEvent>>> + Send;

    /// Invalidate a temporal event (set valid_until).
    fn temporal_invalidate(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
        event_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    // --- Feedback operations (Sprint 3) ---

    /// Record a feedback outcome.
    fn feedback_put(
        &self,
        ctx: &TenantContext,
        outcome: &FeedbackOutcome,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// List all feedback outcomes across tenants (batch job use only).
    ///
    /// Returns all rows from `feedback_outcomes`. In production this would
    /// use token-range scanning; the current implementation issues a single
    /// full-table query suitable for moderate data volumes.
    fn feedback_list_all(
        &self,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<FeedbackOutcome>>> + Send;

    // --- Session lifecycle ---

    /// Delete all data for a session (right-to-deletion).
    fn delete_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send;

    // --- Graph edge operations ---

    /// Create a FOLDED_INTO edge (child fold -> parent fold).
    fn edge_folded_into(
        &self,
        ctx: &TenantContext,
        source_fold_id: Uuid,
        target_fold_id: Uuid,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Create a MENTIONED_IN edge (entity -> fold).
    fn edge_mentioned_in(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
        fold_id: Uuid,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Create or reinforce a CO_OCCURS_WITH edge (entity <-> entity).
    /// `strength` is the similarity score (0.0-1.0).
    fn edge_co_occurs(
        &self,
        ctx: &TenantContext,
        entity_a: Uuid,
        entity_b: Uuid,
        session_id: Uuid,
        strength: f32,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Delete CO_OCCURS edges not reinforced since `cutoff`.
    fn edge_prune_stale(
        &self,
        ctx: &TenantContext,
        cutoff: jiff::Timestamp,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send;

    /// Multiply all CO_OCCURS edge weights by `factor` (0.0–1.0).
    /// Returns the number of edges decayed.
    fn edge_decay_weights(
        &self,
        ctx: &TenantContext,
        factor: f64,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send;

    /// Create a SUPERSEDES edge (new fact -> old fact).
    fn edge_supersedes(
        &self,
        ctx: &TenantContext,
        new_event_id: Uuid,
        old_event_id: Uuid,
        entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// List all edges for a session as (source, target, edge_type) triples.
    ///
    /// Queries all four edge tables (folded_into, mentioned_in, co_occurs_with,
    /// supersedes) and returns a unified list for visualization snapshots.
    fn edge_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<(Uuid, Uuid, String)>>> + Send;

    /// List all edges for a tenant (for viz snapshot when session is unknown).
    fn edge_list_all(
        &self,
        ctx: &TenantContext,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<(Uuid, Uuid, String)>>> + Send;

    /// Stream all graph edges for a tenant in bounded chunks.
    ///
    /// The default implementation chunks `edge_list_all()` for in-memory test
    /// backends. CQL storage overrides this with paged driver iteration.
    fn edge_stream_all(
        &self,
        ctx: TenantContext,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<(Uuid, Uuid, String)>>>,
    ) -> impl std::future::Future<Output = ()> + Send {
        async move {
            let chunk_size = chunk_size.max(1);
            match self.edge_list_all(&ctx).await {
                Ok(edges) => {
                    for chunk in edges.chunks(chunk_size) {
                        if tx.send(Ok(chunk.to_vec())).await.is_err() {
                            break;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                }
            }
        }
    }

    /// List all neighbors of an entity as (neighbor_id, edge_type) pairs.
    ///
    /// Searches mentioned_in, co_occurs_with, and supersedes edges where the
    /// given entity_id appears as source or target. Used for spreading activation.
    fn edge_list_for_entity(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<(Uuid, String)>>> + Send;

    // --- Observability operations (Sprint 4) ---

    /// Sum of hit_count across all memos for this tenant.
    fn memo_total_hits(
        &self,
        ctx: &TenantContext,
    ) -> impl std::future::Future<Output = anyhow::Result<i64>> + Send;

    /// Count folds by status for a tenant.
    fn fold_count_by_status(
        &self,
        ctx: &TenantContext,
        status: crate::types::FoldStatus,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send;

    /// Count temporal events for a tenant.
    fn temporal_count(
        &self,
        ctx: &TenantContext,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send;

    /// Count graph edges for a tenant (0 if graph backend not connected).
    fn edge_count(
        &self,
        ctx: &TenantContext,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send;

    /// Count graph edges by durable relationship bucket for a tenant.
    fn edge_counts_by_bucket(
        &self,
        ctx: &TenantContext,
    ) -> impl std::future::Future<Output = anyhow::Result<std::collections::BTreeMap<String, usize>>>
    + Send {
        async move {
            let mut counts = std::collections::BTreeMap::new();
            for (_, _, edge_type) in self.edge_list_all(ctx).await? {
                *counts.entry(edge_type.to_ascii_lowercase()).or_insert(0) += 1;
            }
            let temporal_links = self.temporal_edge_count(ctx, None).await?;
            if temporal_links > 0 {
                counts.insert("temporal_links".to_string(), temporal_links);
            }
            Ok(counts)
        }
    }

    // --- Intention operations ---

    /// Store a new intention (repo is on the Intention struct).
    fn intention_put(
        &self,
        ctx: &TenantContext,
        intention: &crate::intention::Intention,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// List intentions for a tenant, scoped to a specific repo.
    fn intention_list(
        &self,
        ctx: &TenantContext,
        repo: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<crate::intention::Intention>>> + Send;

    /// List all intentions for a tenant across all repos (for sync/admin).
    fn intention_list_all(
        &self,
        ctx: &TenantContext,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<crate::intention::Intention>>> + Send;

    /// Update an intention's status and optional timestamps.
    fn intention_update_status(
        &self,
        ctx: &TenantContext,
        repo: &str,
        id: Uuid,
        status: &str,
        triggered_at: Option<jiff::Timestamp>,
        completed_at: Option<jiff::Timestamp>,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    // --- Tool usage logging ---

    /// Log a tool call's token usage (fire-and-forget, best-effort).
    #[allow(clippy::too_many_arguments)]
    fn tool_usage_put(
        &self,
        ctx: &TenantContext,
        tool_name: &str,
        repo: &str,
        input_bytes: i32,
        output_bytes: i32,
        estimated_tokens: i32,
        latency_ms: i32,
        error: bool,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Query tool usage for a given day (YYYY-MM-DD string).
    fn tool_usage_query(
        &self,
        ctx: &TenantContext,
        day: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<ToolUsageRow>>> + Send;

    // --- Audit log operations ---

    /// Persist an audit log entry (append-only, STRIDE R1).
    fn audit_put(
        &self,
        ctx: &TenantContext,
        entry: &AuditEntry,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    // --- Warmth operations (Sprint 5) ---

    /// Get the warmth entry for an entity.
    fn warmth_get(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<WarmthEntry>>> + Send;

    /// Store or replace a warmth entry.
    fn warmth_put(
        &self,
        ctx: &TenantContext,
        entry: &WarmthEntry,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Boost an entity's warmth score by `amount`, creating the entry if needed.
    fn warmth_boost(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
        amount: f64,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// List all warmth entries for a session.
    fn warmth_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<WarmthEntry>>> + Send;

    /// Apply time-based decay to all warmth entries in a session.
    /// Returns the number of entries pruned (dropped below threshold).
    fn warmth_decay_all(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        elapsed_hours: f64,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send;

    /// Delete a warmth entry by entity_id.
    fn warmth_delete(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    // --- Rule registry operations (Sprint 5) ---

    /// Store a rule entry.
    fn rule_put(
        &self,
        ctx: &TenantContext,
        entry: &RuleEntry,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// List rules matching a family and state, sorted by version descending.
    fn rule_list_family(
        &self,
        ctx: &TenantContext,
        family: &str,
        state: RuleState,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<RuleEntry>>> + Send;

    /// List all rules matching a state across families, sorted by family then version descending.
    fn rule_list_active(
        &self,
        ctx: &TenantContext,
        state: RuleState,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<RuleEntry>>> + Send;

    /// Get the highest-version rule entry by rule_id.
    fn rule_get(
        &self,
        ctx: &TenantContext,
        rule_id: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<RuleEntry>>> + Send;

    // --- Approval log operations (Sprint 8) ---

    /// Append an approval decision for an artifact. Append-only authority.
    fn approval_append(
        &self,
        ctx: &TenantContext,
        entry: &ApprovalEntry,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// List approval decisions for one artifact, newest first.
    fn approval_list(
        &self,
        ctx: &TenantContext,
        artifact_kind: &str,
        artifact_ref: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<ApprovalEntry>>> + Send;

    /// Get the latest approval decision for one artifact.
    fn approval_latest(
        &self,
        ctx: &TenantContext,
        artifact_kind: &str,
        artifact_ref: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<ApprovalEntry>>> + Send;

    // --- Alias registry operations (Sprint 8) ---

    /// Upsert one alias row for an exact alias + scope pair.
    fn alias_put(
        &self,
        ctx: &TenantContext,
        entry: &AliasEntry,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// List all alias rows for one alias name across scopes.
    fn alias_list(
        &self,
        ctx: &TenantContext,
        alias_name: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<AliasEntry>>> + Send;

    // --- Derived cache operations (Sprint 5) ---

    /// Get cached derived facts by cache key.
    fn derived_cache_get(
        &self,
        ctx: &TenantContext,
        cache_key: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<DerivedFact>>> + Send;

    /// Get at most `limit` cached derived facts by cache key.
    fn derived_cache_get_limited(
        &self,
        ctx: &TenantContext,
        cache_key: &str,
        limit: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<DerivedFact>>> + Send;

    /// Stream cached derived facts by cache key in bounded chunks.
    ///
    /// The default implementation chunks `derived_cache_get()` for in-memory
    /// test backends. CQL storage overrides this with paged driver iteration so
    /// viz routes can write a response as rows arrive instead of enforcing a
    /// hidden row cap.
    fn derived_cache_stream(
        &self,
        ctx: TenantContext,
        cache_key: String,
        chunk_size: usize,
        limit: Option<usize>,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<DerivedFact>>>,
    ) -> impl std::future::Future<Output = ()> + Send {
        async move {
            let chunk_size = chunk_size.max(1);
            let facts = match limit {
                Some(limit) => {
                    self.derived_cache_get_limited(&ctx, &cache_key, limit)
                        .await
                }
                None => self.derived_cache_get(&ctx, &cache_key).await,
            };
            match facts {
                Ok(facts) => {
                    for chunk in facts.chunks(chunk_size) {
                        if tx.send(Ok(chunk.to_vec())).await.is_err() {
                            break;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                }
            }
        }
    }

    /// Store derived facts under a cache key.
    fn derived_cache_put(
        &self,
        ctx: &TenantContext,
        cache_key: &str,
        facts: &[DerivedFact],
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Clear derived cache entries whose key starts with `pred`.
    fn derived_cache_clear(
        &self,
        ctx: &TenantContext,
        pred: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// List all derived cache facts for a tenant (used for inspection/debugging).
    /// Returns up to `limit` rows sorted by computed_at DESC.
    fn derived_cache_list_all(
        &self,
        ctx: &TenantContext,
        limit: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<crate::types::DerivedFactRow>>> + Send;

    /// Count all derived-cache rows for a tenant without materializing them.
    fn derived_cache_count(
        &self,
        ctx: &TenantContext,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send;

    /// Store TTL tracking entries for derived facts.
    /// Called when facts are written to record their TTL rule and next maintenance window.
    fn derived_cache_ttl_track_put(
        &self,
        ctx: &TenantContext,
        cache_key: &str,
        facts: &[crate::types::TtlTrackEntry],
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Get TTL tracking entries for a cache key.
    /// Returns (seq, ttl_seconds) tuples.
    fn derived_cache_ttl_track_get(
        &self,
        ctx: &TenantContext,
        cache_key: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<(i32, i32)>>> + Send;

    // --- Provenance operations (Sprint 5) ---

    /// Store provenance steps for a derived edge.
    fn provenance_put(
        &self,
        ctx: &TenantContext,
        derived_edge_id: &str,
        steps: &[ProvenanceStep],
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Get provenance steps for a derived edge.
    fn provenance_get(
        &self,
        ctx: &TenantContext,
        derived_edge_id: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<ProvenanceStep>>> + Send;

    // --- Heat telemetry operations (Sprint 5) ---

    /// Record a heat telemetry event for a predicate.
    fn heat_record(
        &self,
        ctx: &TenantContext,
        pred: &str,
        hit: bool,
        compute_ms: Option<i64>,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Get aggregated heat telemetry for a predicate over `days`.
    /// Returns (count_of_hits, sum_of_compute_ms).
    fn heat_get(
        &self,
        ctx: &TenantContext,
        pred: &str,
        days: u32,
    ) -> impl std::future::Future<Output = anyhow::Result<(i64, i64)>> + Send;

    // --- Typed edge operations ---

    /// Create a typed, labeled edge between two entities.
    fn typed_edge_put(
        &self,
        ctx: &TenantContext,
        edge: &TypedEdge,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// List all typed edges for a session.
    fn typed_edge_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<TypedEdge>>> + Send;

    /// List every typed edge across all sessions for the tenant. Used by viz
    /// so skills (tenant-global-session), codebase ingests (nil session), and
    /// per-session runs all appear together without the caller having to
    /// enumerate every session_id.
    fn typed_edge_list_all(
        &self,
        ctx: &TenantContext,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<TypedEdge>>> + Send;

    /// Stream all typed edges for a tenant in bounded chunks.
    ///
    /// The default implementation chunks `typed_edge_list_all()` for in-memory
    /// test backends. CQL storage overrides this with paged driver iteration.
    fn typed_edge_stream_all(
        &self,
        ctx: TenantContext,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TypedEdge>>>,
    ) -> impl std::future::Future<Output = ()> + Send {
        async move {
            let chunk_size = chunk_size.max(1);
            match self.typed_edge_list_all(&ctx).await {
                Ok(edges) => {
                    for chunk in edges.chunks(chunk_size) {
                        if tx.send(Ok(chunk.to_vec())).await.is_err() {
                            break;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                }
            }
        }
    }

    /// Stream typed edges for one session in bounded chunks.
    ///
    /// The default implementation chunks `typed_edge_list_session()` for
    /// in-memory test backends. CQL storage overrides this with a paged driver
    /// iterator for scoped viz snapshots.
    fn typed_edge_stream_session(
        &self,
        ctx: TenantContext,
        session_id: Uuid,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TypedEdge>>>,
    ) -> impl std::future::Future<Output = ()> + Send {
        async move {
            let chunk_size = chunk_size.max(1);
            match self.typed_edge_list_session(&ctx, session_id).await {
                Ok(edges) => {
                    for chunk in edges.chunks(chunk_size) {
                        if tx.send(Ok(chunk.to_vec())).await.is_err() {
                            break;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                }
            }
        }
    }

    /// List typed edges from a specific source entity.
    fn typed_edge_list_from(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        src_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<TypedEdge>>> + Send;

    /// List INBOUND typed edges pointing at a specific destination entity.
    ///
    /// Reads come from the CQL `typed_edges` table (see `typed_edge_list_from`).
    /// Because `dst_id` is not part of the partition key, this is a
    /// single-partition `ALLOW FILTERING` scan within `(tenant_id, session_id)`.
    /// Used by the forget/cascade path to find references *into* a victim
    /// entity that must be torn down.
    fn typed_edge_list_to(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        dst_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<TypedEdge>>> + Send;

    /// Delete a typed edge by composite key.
    fn typed_edge_delete(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        src_id: Uuid,
        edge_type: &str,
        dst_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<bool>> + Send;

    /// Hard-delete an entity's graph node and ALL its incident edges via the
    /// graph engine's `DETACH DELETE` (typed + legacy, both directions, atomic).
    ///
    /// The default is a **no-op** because only the graph-backed storage
    /// (`ReconnectingStorage`, which wraps a `GraphClient`) has `:Entity` nodes.
    /// `CqlStorage` and `MockStorage` carry no graph, so there is no node to
    /// detach and the default `Ok(())` is correct, not a swallowed failure.
    fn delete_entity_node(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send {
        async move {
            let _ = (ctx, session_id, entity_id);
            Ok(())
        }
    }

    // --- Durable materialization operations (B10) ---

    /// Store a materialized edge (durable).
    fn materialized_edge_put(
        &self,
        ctx: &TenantContext,
        edge: &MaterializedEdge,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Query materialized edges by source ID.
    fn materialized_edges_by_src(
        &self,
        ctx: &TenantContext,
        src_id: &str,
        pred: Option<&str>,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<MaterializedEdge>>> + Send;

    /// Query materialized edges by predicate.
    fn materialized_edges_by_pred(
        &self,
        ctx: &TenantContext,
        pred: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<MaterializedEdge>>> + Send;

    /// Delete all materialized edges for a predicate (for rematerialization).
    fn materialized_edges_clear(
        &self,
        ctx: &TenantContext,
        pred: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    // --- Promotion registry operations (B10) ---

    /// Get promotion status for a predicate.
    fn promoted_predicate_get(
        &self,
        ctx: &TenantContext,
        pred: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<PromotedPredicate>>> + Send;

    /// Set promotion status for a predicate.
    fn promoted_predicate_put(
        &self,
        ctx: &TenantContext,
        entry: &PromotedPredicate,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// List all promoted predicates.
    fn promoted_predicate_list(
        &self,
        ctx: &TenantContext,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<PromotedPredicate>>> + Send;

    // --- Context segment operations ---

    /// Store a raw, ordered context segment.
    fn context_segment_put(
        &self,
        ctx: &TenantContext,
        segment: &ContextSegment,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Get a context segment by ID.
    fn context_segment_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        segment_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<ContextSegment>>> + Send;

    /// Get a context segment by stable content hash.
    fn context_segment_get_by_hash(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        content_hash: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<ContextSegment>>> + Send;

    /// Lexical/BM25-style context segment search.
    fn context_segment_search_bm25(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<ContextSegment>>> + Send;

    /// ANN context segment search.
    fn context_segment_search_ann(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query_embedding: &[f32],
        k: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<ContextSegment>>> + Send;

    /// Count raw context segments for the tenant, optionally scoped to one session.
    fn context_segment_count(
        &self,
        ctx: &TenantContext,
        session_id: Option<Uuid>,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send;

    /// Store a temporal edge between two context artifacts.
    fn temporal_edge_put(
        &self,
        ctx: &TenantContext,
        edge: &TemporalEdge,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// List temporal edges of a type from a source ID.
    fn temporal_edge_list_from(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        src_id: Uuid,
        edge_type: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<TemporalEdge>>> + Send;

    /// Count temporal traversal links for the tenant, optionally scoped to one session.
    fn temporal_edge_count(
        &self,
        ctx: &TenantContext,
        session_id: Option<Uuid>,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send;

    /// Stream all temporal edges for one session partition in bounded chunks.
    ///
    /// Backed by a paged cursor (single `(tenant_id, session_id)` partition), so
    /// callers never materialize the full edge set: chunks are pushed to `tx` as
    /// the cursor advances. Required (no materializing default) so every backend
    /// — including the production `ReconnectingStorage` wrapper — streams.
    fn temporal_edge_stream_session(
        &self,
        ctx: TenantContext,
        session_id: Uuid,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TemporalEdge>>>,
    ) -> impl std::future::Future<Output = ()> + Send;

    /// Stream every temporal edge for the tenant in bounded chunks via a paged
    /// full-table cursor. Like `temporal_edge_stream_session` but tenant-wide;
    /// must not materialize — used by the all-scope viz snapshot.
    fn temporal_edge_stream_all(
        &self,
        ctx: TenantContext,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TemporalEdge>>>,
    ) -> impl std::future::Future<Output = ()> + Send;

    // --- Confidence operations ---

    /// Store or update a confidence score for a fact.
    fn confidence_put(
        &self,
        ctx: &TenantContext,
        score: &ConfidenceScore,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Retrieve a confidence score by entity and fact hash.
    fn confidence_get(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
        fact_hash: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<ConfidenceScore>>> + Send;

    // --- Forget / cascade-cleanup operations ---

    /// Delete all confidence-score rows for an entity.
    ///
    /// `confidence_scores` is partitioned by `(entity_id)` (see
    /// `ddl/026_confidence_scoring.cql`), so this is a single-partition DELETE.
    /// The default no-op exists for in-memory backends that don't track
    /// confidence scores.
    fn confidence_delete_by_entity(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send {
        async move {
            let _ = (ctx, entity_id);
            Ok(())
        }
    }

    /// Hard-delete all temporal events for an entity. Returns the number of
    /// rows removed.
    ///
    /// `temporal_events` is partitioned by `(tenant_id, entity_id)` (see
    /// `ddl/030_temporal_events_uuid_columns.cql`), so this drops the whole
    /// partition. The default no-op returns 0 for backends without temporal
    /// storage.
    fn temporal_delete_by_entity(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send {
        async move {
            let _ = (ctx, entity_id);
            Ok(0)
        }
    }

    /// Best-effort delete of derivation-provenance rows referencing an entity.
    ///
    /// `derivation_provenance` is partitioned by `(tenant_id, derived_edge_id)`
    /// and has no index on entity ids (see `ddl/014_derivation_provenance.cql`):
    /// the entity can only appear inside the `parent_src` / `parent_dst` /
    /// `derived_edge_id` text columns, none of which are queryable by value.
    /// There is therefore no clean by-entity delete. The default is a logged
    /// no-op returning 0; CQL storage documents the same and does not scan the
    /// full table.
    fn provenance_delete_by_entity(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send {
        async move {
            let _ = (ctx, entity_id);
            Ok(0)
        }
    }

    /// Delete derived-cache rows whose `src_id` or `dst_id` equals the entity.
    /// Returns the number of rows removed.
    ///
    /// `derived_cache_by_query` is partitioned by `(tenant_id, cache_key)` and
    /// keyed by `seq`; `src_id`/`dst_id` are non-key columns, so this scans the
    /// tenant's cache and deletes matching `(cache_key, seq)` rows one by one.
    /// The default no-op returns 0 for backends without a derived cache.
    fn derived_cache_delete_by_entity(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<usize>> + Send {
        async move {
            let _ = (ctx, entity_id);
            Ok(0)
        }
    }

    /// Read-only migration status for operator diagnostics.
    fn migration_status(
        &self,
    ) -> impl std::future::Future<Output = anyhow::Result<MigrationStatus>> + Send {
        async move {
            let binary_version = MIGRATIONS
                .iter()
                .map(|m| m.version)
                .max()
                .unwrap_or(PRE_VERSIONING_BASELINE);
            Ok(MigrationStatus {
                db_version: binary_version,
                binary_version,
                pending: Vec::new(),
                last_applied: None,
            })
        }
    }

    /// Live cluster metadata read from the ferrosa CQL system tables
    /// (`system.local`, `system.peers_v2`, `system_schema.keyspaces`).
    ///
    /// Read-only. The default implementation fails loudly: backends that are
    /// not backed by a real CQL cluster cannot fabricate this, so callers see
    /// an explicit error rather than invented topology.
    fn cluster_info(
        &self,
        _keyspace: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<ClusterInfo>> + Send {
        async move { anyhow::bail!("cluster_info is only available on a live CQL backend") }
    }

    // --- Remote teacher/learner storage operations ---

    fn remote_put(
        &self,
        ctx: &TenantContext,
        remote: &MemoryRemote,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    fn remote_get(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<MemoryRemote>>> + Send;

    fn remote_list(
        &self,
        ctx: &TenantContext,
        limit: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<MemoryRemote>>> + Send;

    fn remote_policy_put(
        &self,
        ctx: &TenantContext,
        fact: &RemotePolicyFact,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    fn remote_policy_list(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<RemotePolicyFact>>> + Send;

    fn teaching_packet_put(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
        packet: &TeachingPacket,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    fn teaching_packet_get(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
        packet_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<TeachingPacket>>> + Send;

    fn teaching_items_put(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
        items: &[TeachingItem],
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    fn teaching_items_list_by_packet(
        &self,
        ctx: &TenantContext,
        packet_id: Uuid,
        limit: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<TeachingItem>>> + Send;

    fn remote_stub_put(
        &self,
        ctx: &TenantContext,
        stub: &RemoteStub,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    fn remote_stub_list_by_state(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
        state: ImportState,
        limit: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<RemoteStub>>> + Send;

    fn remote_stub_update_state(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
        stub_id: Uuid,
        old_state: ImportState,
        new_state: ImportState,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    fn memory_provenance_put(
        &self,
        ctx: &TenantContext,
        provenance: &MemoryProvenance,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    fn memory_provenance_list_by_entity(
        &self,
        ctx: &TenantContext,
        local_entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<MemoryProvenance>>> + Send;

    fn memory_conflict_put(
        &self,
        ctx: &TenantContext,
        conflict: &MemoryConflict,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    fn memory_conflict_list_by_entity(
        &self,
        ctx: &TenantContext,
        local_entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<MemoryConflict>>> + Send;

    fn memory_conflict_resolve(
        &self,
        ctx: &TenantContext,
        local_entity_id: Uuid,
        conflict_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    fn memory_feedback_put(
        &self,
        ctx: &TenantContext,
        feedback: &MemoryFeedback,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    fn memory_feedback_list_by_target(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
        target_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<MemoryFeedback>>> + Send;

    fn import_batch_put(
        &self,
        ctx: &TenantContext,
        batch: &ImportBatch,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    fn import_batch_get(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
        batch_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<ImportBatch>>> + Send;

    /// Upsert a durable consolidation request for a session.
    fn consolidation_request_upsert(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Attempt to claim the lease for a session using an atomic compare-and-set.
    /// Returns true if this caller now owns the lease.
    fn consolidation_request_claim(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        lease_owner: &str,
        lease_expires_at: jiff::Timestamp,
    ) -> impl std::future::Future<Output = anyhow::Result<bool>> + Send;

    /// Renew an existing lease owned by this caller.
    fn consolidation_request_renew(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        lease_owner: &str,
        lease_expires_at: jiff::Timestamp,
    ) -> impl std::future::Future<Output = anyhow::Result<bool>> + Send;

    /// Mark a consolidation request completed or failed and release the lease.
    fn consolidation_request_complete(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        lease_owner: &str,
        result: ConsolidationResult,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Read the current coordination row for a session.
    fn consolidation_request_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<ConsolidationRequest>>> + Send;

    /// Stream every session with consolidation work outstanding.
    ///
    /// Deliberately takes no limit. A limit would force a decision about WHICH
    /// items to return, which forces an ordering, which forces buffering the
    /// candidates to sort them — the bound on the RESULT is what creates the
    /// materialisation it appears to prevent. Delivering the whole set means
    /// there is no selection, so no ordering requirement, and nothing to hold.
    ///
    /// The work is bounded instead by the channel: `tx` is expected to be
    /// bounded, so a consumer that claims and processes slowly throttles the
    /// producer rather than letting it accumulate. A consumer that has had
    /// enough drops the receiver and the producer stops.
    ///
    /// Ordering is NOT guaranteed. Nothing selects a subset, so every
    /// outstanding item is delivered in the same pass and order affects only
    /// the sequence work is picked up in, never whether it is. If ordering is
    /// ever required it must come from the schema (a clustering key), not from
    /// sorting on the client.
    fn consolidation_request_stream_pending(
        &self,
        ctx: TenantContext,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Uuid>>,
    ) -> impl std::future::Future<Output = ()> + Send;

    /// Append a consolidation run audit record.
    fn consolidation_run_insert(
        &self,
        ctx: &TenantContext,
        run: &ConsolidationRun,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Read the latest consolidation run for a session.
    fn consolidation_run_get_latest(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<ConsolidationRun>>> + Send;

    /// Whether note-share records are durably persisted by this backend.
    /// In-memory test stores deliberately return false; the CQL backend
    /// overrides this and implements the four persistence operations below.
    fn note_share_persistence_enabled(&self) -> bool {
        false
    }

    fn note_share_persist(
        &self,
        _owner_account_id: Uuid,
        _share: &crate::note_share::NoteShare,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send {
        async { anyhow::bail!("note-share persistence is unavailable") }
    }

    fn note_share_load(
        &self,
        _share_id: Uuid,
    ) -> impl std::future::Future<
        Output = anyhow::Result<Option<(Uuid, crate::note_share::NoteShare)>>,
    > + Send {
        async { anyhow::bail!("note-share persistence is unavailable") }
    }

    fn note_share_audit_read(
        &self,
        _share_id: Uuid,
        _recipient_account_id: Uuid,
        _result: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send {
        async { anyhow::bail!("note-share persistence is unavailable") }
    }

    fn note_share_revoke_durable(
        &self,
        _share_id: Uuid,
        _owner_account_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<bool>> + Send {
        async { anyhow::bail!("note-share persistence is unavailable") }
    }
}

/// Live cluster metadata sourced from the ferrosa CQL system tables. All
/// fields are queried, never hardcoded; absent columns remain `None`.
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterInfo {
    pub cluster_name: Option<String>,
    pub release_version: Option<String>,
    pub cql_version: Option<String>,
    pub native_protocol_version: Option<String>,
    pub partitioner: Option<String>,
    pub data_center: Option<String>,
    pub rack: Option<String>,
    pub host_id: Option<String>,
    pub schema_version: Option<String>,
    /// Total nodes in the cluster (local node + discovered peers).
    pub node_count: usize,
    /// Discovered peer nodes (excludes the local node).
    pub peer_count: usize,
    /// Replication strategy/options for the active keyspace, as reported by
    /// `system_schema.keyspaces`.
    pub replication: std::collections::BTreeMap<String, String>,
}

/// In-memory mock storage for unit tests.
///
/// Stores data in `Vec`s behind a `tokio::sync::Mutex`. Not for production use.
#[cfg(any(test, feature = "mock-storage"))]
pub mod mock {
    use super::*;
    use crate::http::OperatorQuerySurface;
    use crate::types::{ConsolidationRequestState, DecayZone, FoldStatus};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex;

    /// An edge stored in mock storage: (source, target, edge_type, session_id).
    #[derive(Clone)]
    pub struct MockEdge {
        pub source: Uuid,
        pub target: Uuid,
        pub edge_type: String,
        pub session_id: Uuid,
    }

    #[derive(Default)]
    pub struct MockStorage {
        pub memos: Mutex<Vec<MemoEntry>>,
        pub plans: Mutex<Vec<PlanNode>>,
        pub session_tasks: Mutex<Vec<SessionTask>>,
        pub session_task_aliases: Mutex<Vec<SessionTaskAlias>>,
        pub session_task_focus: Mutex<Vec<SessionTaskFocusEntry>>,
        pub session_task_events: Mutex<Vec<SessionTaskEvent>>,
        pub session_task_policies: Mutex<Vec<SessionTaskPolicy>>,
        pub folds: Mutex<Vec<FoldEntry>>,
        pub entities: Mutex<Vec<EntityEntry>>,
        pub scenes: Mutex<Vec<crate::types::MemScene>>,
        pub profiles: Mutex<Vec<crate::types::MemProfile>>,
        pub traces: Mutex<Vec<crate::types::RetrievalTrace>>,
        pub foresight: Mutex<Vec<crate::types::ForesightFact>>,
        pub retractions: Mutex<Vec<RetractionRecord>>,
        pub forget_journal: Mutex<Vec<ForgetJournalEntry>>,
        pub temporal_events: Mutex<Vec<TemporalEvent>>,
        pub feedback: Mutex<Vec<FeedbackOutcome>>,
        pub intentions: Mutex<Vec<crate::intention::Intention>>,
        pub edges: Mutex<Vec<MockEdge>>,
        pub audit_entries: Mutex<Vec<AuditEntry>>,
        pub warmth_entries: Mutex<Vec<WarmthEntry>>,
        pub rules: Mutex<Vec<RuleEntry>>,
        pub approvals: Mutex<Vec<ApprovalEntry>>,
        pub aliases: Mutex<Vec<AliasEntry>>,
        pub derived_cache: Mutex<HashMap<String, Vec<DerivedFact>>>,
        pub ttl_track: Mutex<HashMap<String, Vec<crate::types::TtlTrackEntry>>>,
        pub provenance: Mutex<HashMap<String, Vec<ProvenanceStep>>>,
        pub heat_records: Mutex<Vec<(String, bool, Option<i64>)>>,
        pub materialized_edges: Mutex<Vec<MaterializedEdge>>,
        pub promoted_predicates: Mutex<Vec<PromotedPredicate>>,
        pub typed_edges: Mutex<Vec<TypedEdge>>,
        pub confidence_scores: Mutex<Vec<ConfidenceScore>>,
        pub context_segments: Mutex<Vec<ContextSegment>>,
        pub document_chunks: Mutex<Vec<DocumentChunk>>,
        pub temporal_edges: Mutex<Vec<TemporalEdge>>,
        pub memory_remotes: Mutex<Vec<MemoryRemote>>,
        pub remote_policy_facts: Mutex<Vec<RemotePolicyFact>>,
        pub teaching_packets: Mutex<Vec<(Uuid, TeachingPacket)>>,
        pub teaching_items: Mutex<Vec<TeachingItem>>,
        pub remote_stubs: Mutex<Vec<RemoteStub>>,
        pub memory_provenance: Mutex<Vec<MemoryProvenance>>,
        pub memory_conflicts: Mutex<Vec<MemoryConflict>>,
        pub memory_feedback: Mutex<Vec<MemoryFeedback>>,
        pub import_batches: Mutex<Vec<ImportBatch>>,
        pub consolidation_requests: Mutex<Vec<ConsolidationRequest>>,
        pub consolidation_runs: Mutex<Vec<ConsolidationRun>>,
        pub edge_list_all_calls: AtomicUsize,
        pub edge_list_session_calls: AtomicUsize,
        pub edge_list_for_entity_calls: AtomicUsize,
        pub derived_cache_get_calls: AtomicUsize,
        pub derived_cache_get_limited_calls: AtomicUsize,
        pub derived_cache_get_limited_last_limit: AtomicUsize,
        /// Test hook: when Some, `entity_find_phonetic` returns Err with
        /// this message. Used to verify callers propagate phonetic-scan
        /// errors instead of fail-quieting them into empty results, and
        /// to verify that read paths which shouldn't depend on the fuzzy
        /// scan don't route through it.
        pub force_phonetic_error: Mutex<Option<String>>,
        /// Test hook: when Some, `entity_find_by_exact_name` returns Err
        /// with this message. Parallel to `force_phonetic_error` so a
        /// test can target one lookup path without disabling the other.
        pub force_exact_name_error: Mutex<Option<String>>,
        /// Test hook: when Some, `entity_list_all` returns Err with this
        /// message. Used to verify operator endpoints surface list-scan
        /// backpressure instead of converting it into empty successful state.
        pub force_entity_list_all_error: Mutex<Option<String>>,
        /// Test hook: when Some((entity_type, msg)), `entity_put` returns
        /// Err(msg) for any entry whose `entity_type` matches. Lets a
        /// test simulate transient CQL write failures targeting a
        /// specific kind of entity (e.g., tag upserts failing under
        /// concurrent contention) without breaking unrelated writes.
        pub force_entity_put_error: Mutex<Option<(String, String)>>,
        /// Test hook: entity types whose `entity_put` call returns Ok but
        /// intentionally leaves storage unchanged. This models storage-layer
        /// false positives where a client reports success even though the row
        /// is not visible after the write.
        pub silently_drop_entity_put_types: Mutex<Vec<String>>,
    }

    impl MockStorage {
        pub fn new() -> Self {
            Self::default()
        }
    }

    impl OperatorQuerySurface for MockStorage {
        async fn cql_query_passthrough(
            &self,
            _ctx: &TenantContext,
            query: &str,
            limit: usize,
        ) -> anyhow::Result<serde_json::Value> {
            if query.trim().is_empty() {
                anyhow::bail!("query must not be empty");
            }
            Ok(serde_json::json!({
                "query": query,
                "columns": ["value"],
                "rows": [{"value": format!("limit:{limit}")}],
                "count": 1,
                "total_rows": 1,
                "truncated": false,
                "source": "mock-cql",
            }))
        }

        async fn sparql_query_passthrough(
            &self,
            _ctx: &TenantContext,
            query: &str,
            limit: usize,
        ) -> anyhow::Result<serde_json::Value> {
            if query.trim().is_empty() {
                anyhow::bail!("query must not be empty");
            }
            Ok(serde_json::json!({
                "query": query,
                "columns": ["value"],
                "rows": [{"value": format!("limit:{limit}")}],
                "count": 1,
                "total_rows": 1,
                "truncated": false,
                "source": "mock-sparql",
            }))
        }
    }

    impl Storage for MockStorage {
        /// Resolves against an empty alias set, so a test entity has a path
        /// and no root. Tests that care about tiering use InMemoryTierStore,
        /// which has the rules.
        async fn entity_source_record(
            &self,
            _ctx: &TenantContext,
            draft: crate::tier_store::SourceDraft,
        ) -> anyhow::Result<crate::tier_store::EntitySource> {
            Ok(crate::tier_store::EntitySource {
                entity_id: draft.entity_id,
                session_id: draft.session_id,
                title: draft.title,
                source_path: draft.source_path,
                source_root: None,
                matched_alias: None,
                recorded_at: jiff::Timestamp::now(),
            })
        }

        // --- Remote teacher/learner storage operations ---

        async fn remote_put(
            &self,
            _ctx: &TenantContext,
            remote: &MemoryRemote,
        ) -> anyhow::Result<()> {
            let mut remotes = self.memory_remotes.lock().await;
            if let Some(existing) = remotes.iter_mut().find(|r| r.remote_id == remote.remote_id) {
                *existing = remote.clone();
            } else {
                remotes.push(remote.clone());
            }
            Ok(())
        }
        async fn remote_get(
            &self,
            _ctx: &TenantContext,
            remote_id: Uuid,
        ) -> anyhow::Result<Option<MemoryRemote>> {
            Ok(self
                .memory_remotes
                .lock()
                .await
                .iter()
                .find(|r| r.remote_id == remote_id)
                .cloned())
        }
        async fn remote_list(
            &self,
            _ctx: &TenantContext,
            limit: usize,
        ) -> anyhow::Result<Vec<MemoryRemote>> {
            Ok(self
                .memory_remotes
                .lock()
                .await
                .iter()
                .take(limit)
                .cloned()
                .collect())
        }
        async fn remote_policy_put(
            &self,
            _ctx: &TenantContext,
            fact: &RemotePolicyFact,
        ) -> anyhow::Result<()> {
            self.remote_policy_facts.lock().await.push(fact.clone());
            Ok(())
        }
        async fn remote_policy_list(
            &self,
            _ctx: &TenantContext,
            remote_id: Uuid,
        ) -> anyhow::Result<Vec<RemotePolicyFact>> {
            Ok(self
                .remote_policy_facts
                .lock()
                .await
                .iter()
                .filter(|f| f.remote_id == remote_id)
                .cloned()
                .collect())
        }
        async fn teaching_packet_put(
            &self,
            _ctx: &TenantContext,
            remote_id: Uuid,
            packet: &TeachingPacket,
        ) -> anyhow::Result<()> {
            self.teaching_packets
                .lock()
                .await
                .push((remote_id, packet.clone()));
            Ok(())
        }
        async fn teaching_packet_get(
            &self,
            _ctx: &TenantContext,
            remote_id: Uuid,
            packet_id: Uuid,
        ) -> anyhow::Result<Option<TeachingPacket>> {
            Ok(self
                .teaching_packets
                .lock()
                .await
                .iter()
                .find(|(r, p)| *r == remote_id && p.packet_id == packet_id)
                .map(|(_, p)| p.clone()))
        }
        async fn teaching_items_put(
            &self,
            _ctx: &TenantContext,
            _remote_id: Uuid,
            items: &[TeachingItem],
        ) -> anyhow::Result<()> {
            self.teaching_items
                .lock()
                .await
                .extend(items.iter().cloned());
            Ok(())
        }
        async fn teaching_items_list_by_packet(
            &self,
            _ctx: &TenantContext,
            packet_id: Uuid,
            limit: usize,
        ) -> anyhow::Result<Vec<TeachingItem>> {
            Ok(self
                .teaching_items
                .lock()
                .await
                .iter()
                .filter(|i| i.packet_id == packet_id)
                .take(limit)
                .cloned()
                .collect())
        }
        async fn remote_stub_put(
            &self,
            _ctx: &TenantContext,
            stub: &RemoteStub,
        ) -> anyhow::Result<()> {
            let mut stubs = self.remote_stubs.lock().await;
            if let Some(existing) = stubs.iter_mut().find(|s| s.stub_id == stub.stub_id) {
                *existing = stub.clone();
            } else {
                stubs.push(stub.clone());
            }
            Ok(())
        }
        async fn remote_stub_list_by_state(
            &self,
            _ctx: &TenantContext,
            remote_id: Uuid,
            state: ImportState,
            limit: usize,
        ) -> anyhow::Result<Vec<RemoteStub>> {
            Ok(self
                .remote_stubs
                .lock()
                .await
                .iter()
                .filter(|s| s.remote_id == remote_id && s.state == state)
                .take(limit)
                .cloned()
                .collect())
        }
        async fn remote_stub_update_state(
            &self,
            _ctx: &TenantContext,
            remote_id: Uuid,
            stub_id: Uuid,
            old_state: ImportState,
            new_state: ImportState,
        ) -> anyhow::Result<()> {
            let mut stubs = self.remote_stubs.lock().await;
            if let Some(stub) = stubs
                .iter_mut()
                .find(|s| s.remote_id == remote_id && s.stub_id == stub_id && s.state == old_state)
            {
                stub.state = new_state;
                stub.updated_at = jiff::Timestamp::now();
            }
            Ok(())
        }
        async fn memory_provenance_put(
            &self,
            _ctx: &TenantContext,
            provenance: &MemoryProvenance,
        ) -> anyhow::Result<()> {
            self.memory_provenance.lock().await.push(provenance.clone());
            Ok(())
        }
        async fn memory_provenance_list_by_entity(
            &self,
            _ctx: &TenantContext,
            local_entity_id: Uuid,
        ) -> anyhow::Result<Vec<MemoryProvenance>> {
            Ok(self
                .memory_provenance
                .lock()
                .await
                .iter()
                .filter(|p| p.local_entity_id == local_entity_id)
                .cloned()
                .collect())
        }
        async fn memory_conflict_put(
            &self,
            _ctx: &TenantContext,
            conflict: &MemoryConflict,
        ) -> anyhow::Result<()> {
            self.memory_conflicts.lock().await.push(conflict.clone());
            Ok(())
        }
        async fn memory_conflict_list_by_entity(
            &self,
            _ctx: &TenantContext,
            local_entity_id: Uuid,
        ) -> anyhow::Result<Vec<MemoryConflict>> {
            Ok(self
                .memory_conflicts
                .lock()
                .await
                .iter()
                .filter(|c| c.local_entity_id == local_entity_id)
                .cloned()
                .collect())
        }
        async fn memory_conflict_resolve(
            &self,
            _ctx: &TenantContext,
            local_entity_id: Uuid,
            conflict_id: Uuid,
        ) -> anyhow::Result<()> {
            if let Some(conflict) = self
                .memory_conflicts
                .lock()
                .await
                .iter_mut()
                .find(|c| c.local_entity_id == local_entity_id && c.conflict_id == conflict_id)
            {
                conflict.resolved = true;
                conflict.resolved_at = Some(jiff::Timestamp::now());
            }
            Ok(())
        }
        async fn memory_feedback_put(
            &self,
            _ctx: &TenantContext,
            feedback: &MemoryFeedback,
        ) -> anyhow::Result<()> {
            self.memory_feedback.lock().await.push(feedback.clone());
            Ok(())
        }
        async fn memory_feedback_list_by_target(
            &self,
            _ctx: &TenantContext,
            remote_id: Uuid,
            target_id: Uuid,
        ) -> anyhow::Result<Vec<MemoryFeedback>> {
            Ok(self
                .memory_feedback
                .lock()
                .await
                .iter()
                .filter(|f| f.remote_id == remote_id && f.target_id == target_id)
                .cloned()
                .collect())
        }
        async fn import_batch_put(
            &self,
            _ctx: &TenantContext,
            batch: &ImportBatch,
        ) -> anyhow::Result<()> {
            self.import_batches.lock().await.push(batch.clone());
            Ok(())
        }
        async fn import_batch_get(
            &self,
            _ctx: &TenantContext,
            remote_id: Uuid,
            batch_id: Uuid,
        ) -> anyhow::Result<Option<ImportBatch>> {
            Ok(self
                .import_batches
                .lock()
                .await
                .iter()
                .find(|b| b.remote_id == remote_id && b.batch_id == batch_id)
                .cloned())
        }
        async fn memo_get(
            &self,
            ctx: &TenantContext,
            content_hash: &str,
            model_version: &str,
        ) -> anyhow::Result<Option<MemoEntry>> {
            let memos = self.memos.lock().await;
            let _ = ctx; // tenant scoping would filter here in real impl
            Ok(memos
                .iter()
                .find(|m| m.content_hash == content_hash && m.model_version == model_version)
                .cloned())
        }

        async fn memo_touch(
            &self,
            _ctx: &TenantContext,
            content_hash: &str,
            model_version: &str,
        ) -> anyhow::Result<()> {
            let mut memos = self.memos.lock().await;
            if let Some(m) = memos
                .iter_mut()
                .find(|m| m.content_hash == content_hash && m.model_version == model_version)
            {
                m.hit_count += 1;
                m.last_hit_at = Some(jiff::Timestamp::now());
            }
            Ok(())
        }

        async fn memo_put(&self, _ctx: &TenantContext, entry: &MemoEntry) -> anyhow::Result<()> {
            let mut memos = self.memos.lock().await;
            memos.push(entry.clone());
            Ok(())
        }

        async fn plan_put(&self, _ctx: &TenantContext, node: &PlanNode) -> anyhow::Result<()> {
            let mut plans = self.plans.lock().await;
            plans.push(node.clone());
            Ok(())
        }

        async fn plan_get(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            max_depth: Option<i32>,
        ) -> anyhow::Result<Vec<PlanNode>> {
            let plans = self.plans.lock().await;
            Ok(plans
                .iter()
                .filter(|p| p.session_id == session_id && max_depth.is_none_or(|d| p.depth <= d))
                .cloned()
                .collect())
        }

        async fn plan_update_status(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            depth: i32,
            subtask_id: &str,
            status: PlanStatus,
            outcome_summary: Option<&str>,
        ) -> anyhow::Result<()> {
            let mut plans = self.plans.lock().await;
            if let Some(p) = plans.iter_mut().find(|p| {
                p.session_id == session_id && p.depth == depth && p.subtask_id == subtask_id
            }) {
                p.status = status;
                if let Some(summary) = outcome_summary {
                    p.outcome_summary = Some(summary.to_string());
                }
                if p.status == PlanStatus::Complete || p.status == PlanStatus::Failed {
                    p.completed_at = Some(jiff::Timestamp::now());
                }
            }
            Ok(())
        }

        async fn session_task_put(
            &self,
            _ctx: &TenantContext,
            task: &SessionTask,
        ) -> anyhow::Result<()> {
            let mut tasks = self.session_tasks.lock().await;
            if let Some(existing) = tasks
                .iter_mut()
                .find(|t| t.session_id == task.session_id && t.task_id == task.task_id)
            {
                *existing = task.clone();
            } else {
                tasks.push(task.clone());
            }
            Ok(())
        }

        async fn session_task_get(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            task_id: Uuid,
        ) -> anyhow::Result<Option<SessionTask>> {
            let tasks = self.session_tasks.lock().await;
            Ok(tasks
                .iter()
                .find(|t| t.session_id == session_id && t.task_id == task_id)
                .cloned())
        }

        async fn session_task_list(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            status: Option<SessionTaskStatus>,
        ) -> anyhow::Result<Vec<SessionTask>> {
            let tasks = self.session_tasks.lock().await;
            let mut tasks: Vec<_> = tasks
                .iter()
                .filter(|t| {
                    t.session_id == session_id
                        && status.as_ref().is_none_or(|expected| &t.status == expected)
                })
                .cloned()
                .collect();
            tasks.sort_by(|a, b| {
                a.focus_rank
                    .cmp(&b.focus_rank)
                    .then(a.priority.cmp(&b.priority))
                    .then(b.updated_at.cmp(&a.updated_at))
                    .then(a.task_id.cmp(&b.task_id))
            });
            Ok(tasks)
        }

        async fn session_task_list_by_workspace(
            &self,
            _ctx: &TenantContext,
            workspace: &str,
            status: SessionTaskStatus,
        ) -> anyhow::Result<Vec<SessionTask>> {
            let workspace = workspace.trim();
            if workspace.is_empty() {
                return Ok(Vec::new());
            }
            let tasks = self.session_tasks.lock().await;
            let mut tasks: Vec<_> = tasks
                .iter()
                .filter(|task| {
                    task.status == status
                        && task
                            .client
                            .workspace
                            .as_deref()
                            .is_some_and(|candidate| candidate.trim() == workspace)
                })
                .cloned()
                .collect();
            tasks.sort_by(|a, b| {
                a.focus_rank
                    .cmp(&b.focus_rank)
                    .then(a.priority.cmp(&b.priority))
                    .then(b.updated_at.cmp(&a.updated_at))
                    .then(a.session_id.cmp(&b.session_id))
                    .then(a.task_id.cmp(&b.task_id))
            });
            Ok(tasks)
        }

        async fn session_task_alias_put(
            &self,
            _ctx: &TenantContext,
            alias: &SessionTaskAlias,
        ) -> anyhow::Result<()> {
            let mut aliases = self.session_task_aliases.lock().await;
            if let Some(existing) = aliases.iter_mut().find(|a| {
                a.session_id == alias.session_id
                    && a.alias_scope == alias.alias_scope
                    && a.alias == alias.alias
            }) {
                *existing = alias.clone();
            } else {
                aliases.push(alias.clone());
            }
            Ok(())
        }

        async fn session_task_alias_get(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            alias_scope: &str,
            alias: &str,
        ) -> anyhow::Result<Option<SessionTaskAlias>> {
            let aliases = self.session_task_aliases.lock().await;
            Ok(aliases
                .iter()
                .find(|a| {
                    a.session_id == session_id && a.alias_scope == alias_scope && a.alias == alias
                })
                .cloned())
        }

        async fn session_task_focus_set(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            entries: &[SessionTaskFocusEntry],
        ) -> anyhow::Result<()> {
            let mut focus = self.session_task_focus.lock().await;
            focus.retain(|entry| entry.session_id != session_id);
            focus.extend(entries.iter().cloned());
            focus.sort_by(|a, b| {
                a.session_id
                    .cmp(&b.session_id)
                    .then(a.stack_index.cmp(&b.stack_index))
            });
            Ok(())
        }

        async fn session_task_focus_get(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<Vec<SessionTaskFocusEntry>> {
            let focus = self.session_task_focus.lock().await;
            let mut entries: Vec<_> = focus
                .iter()
                .filter(|entry| entry.session_id == session_id)
                .cloned()
                .collect();
            entries.sort_by_key(|entry| entry.stack_index);
            Ok(entries)
        }

        async fn session_task_event_put(
            &self,
            _ctx: &TenantContext,
            event: &SessionTaskEvent,
        ) -> anyhow::Result<()> {
            self.session_task_events.lock().await.push(event.clone());
            Ok(())
        }

        async fn session_task_policy_get(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<Option<SessionTaskPolicy>> {
            let policies = self.session_task_policies.lock().await;
            Ok(policies
                .iter()
                .find(|policy| policy.session_id == session_id)
                .cloned())
        }

        async fn session_task_policy_put(
            &self,
            _ctx: &TenantContext,
            policy: &SessionTaskPolicy,
        ) -> anyhow::Result<()> {
            let mut policies = self.session_task_policies.lock().await;
            if let Some(existing) = policies
                .iter_mut()
                .find(|existing| existing.session_id == policy.session_id)
            {
                *existing = policy.clone();
            } else {
                policies.push(policy.clone());
            }
            Ok(())
        }

        // --- Fold operations ---

        async fn fold_put(&self, _ctx: &TenantContext, entry: &FoldEntry) -> anyhow::Result<()> {
            self.folds.lock().await.push(entry.clone());
            Ok(())
        }

        async fn fold_get(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            fold_id: Uuid,
        ) -> anyhow::Result<Option<FoldEntry>> {
            let folds = self.folds.lock().await;
            Ok(folds
                .iter()
                .find(|f| f.session_id == session_id && f.fold_id == fold_id)
                .cloned())
        }

        async fn fold_append(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            fold_id: Uuid,
            text: &str,
        ) -> anyhow::Result<()> {
            let mut folds = self.folds.lock().await;
            if let Some(f) = folds
                .iter_mut()
                .find(|f| f.session_id == session_id && f.fold_id == fold_id)
            {
                f.raw_trajectory.push('\n');
                f.raw_trajectory.push_str(text);
                f.token_count = f.raw_trajectory.split_whitespace().count() as i32;
            }
            Ok(())
        }

        async fn fold_complete(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            fold_id: Uuid,
            summary: &str,
            embedding: Vec<f32>,
            compression_ratio: f64,
        ) -> anyhow::Result<()> {
            let mut folds = self.folds.lock().await;
            if let Some(f) = folds
                .iter_mut()
                .find(|f| f.session_id == session_id && f.fold_id == fold_id)
            {
                f.status = FoldStatus::Folded;
                f.fold_summary = Some(summary.to_string());
                f.fold_embedding = Some(embedding);
                f.compression_ratio = Some(compression_ratio);
                f.folded_at = Some(jiff::Timestamp::now());
            }
            Ok(())
        }

        async fn fold_search(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            _query_embedding: &[f32],
            k: usize,
            include_raw: bool,
        ) -> anyhow::Result<Vec<FoldSummary>> {
            let folds = self.folds.lock().await;
            Ok(folds
                .iter()
                .filter(|f| f.session_id == session_id && f.fold_summary.is_some())
                .take(k)
                .map(|f| FoldSummary {
                    fold_id: f.fold_id,
                    depth: f.depth,
                    fold_summary: f.fold_summary.clone().unwrap_or_default(),
                    token_count: f.token_count,
                    similarity: Some(0.9), // mock similarity
                    raw_trajectory: if include_raw {
                        Some(f.raw_trajectory.clone())
                    } else {
                        None
                    },
                })
                .collect())
        }

        // --- Entity operations ---

        async fn entity_put(
            &self,
            _ctx: &TenantContext,
            entry: &EntityEntry,
        ) -> anyhow::Result<()> {
            if let Some((target_type, msg)) = self.force_entity_put_error.lock().await.as_ref()
                && entry.entity_type == *target_type
            {
                anyhow::bail!("{msg}");
            }
            if self
                .silently_drop_entity_put_types
                .lock()
                .await
                .iter()
                .any(|target_type| target_type == &entry.entity_type)
            {
                return Ok(());
            }
            let mut entities = self.entities.lock().await;
            // Upsert by (session_id, entity_id) — CQL INSERT on the same
            // primary key replaces the row, so the mock should mirror that.
            // Previously this pushed unconditionally, leaving stale entries
            // behind after updates and causing `entity_get_by_id` to
            // return the pre-update value.
            if let Some(pos) = entities
                .iter()
                .position(|e| e.session_id == entry.session_id && e.entity_id == entry.entity_id)
            {
                entities[pos] = entry.clone();
            } else {
                entities.push(entry.clone());
            }
            Ok(())
        }

        async fn entity_find_phonetic(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            name: &str,
        ) -> anyhow::Result<Vec<EntityEntry>> {
            if let Some(msg) = self.force_phonetic_error.lock().await.as_ref() {
                anyhow::bail!("{msg}");
            }
            let entities = self.entities.lock().await;
            let lower = name.to_lowercase();
            let mut scored: Vec<(u8, &EntityEntry)> = entities
                .iter()
                .filter(|e| e.session_id == session_id)
                // Exclude retracted (Unavailable) entities from recall.
                .filter(|e| e.state.is_retrievable())
                .filter_map(|e| {
                    let en = e.entity_name.to_lowercase();
                    if en == lower {
                        Some((0, e)) // exact match
                    } else if en.split("::").any(|seg| seg == lower) {
                        Some((1, e)) // segment match
                    } else if en.contains(&lower) {
                        Some((2, e)) // substring match
                    } else {
                        None
                    }
                })
                .collect();
            scored.sort_by_key(|(rank, _)| *rank);
            Ok(scored.into_iter().map(|(_, e)| e.clone()).collect())
        }

        async fn entity_find_by_exact_name(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            name: &str,
            entity_type: &str,
        ) -> anyhow::Result<Option<EntityEntry>> {
            if let Some(msg) = self.force_exact_name_error.lock().await.as_ref() {
                anyhow::bail!("{msg}");
            }
            let entities = self.entities.lock().await;
            Ok(entities
                .iter()
                .find(|e| {
                    e.session_id == session_id
                        && e.entity_name == name
                        && e.entity_type == entity_type
                })
                .cloned())
        }

        async fn entity_get_by_id(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            entity_id: Uuid,
        ) -> anyhow::Result<Option<EntityEntry>> {
            let entities = self.entities.lock().await;
            Ok(entities
                .iter()
                .find(|e| e.session_id == session_id && e.entity_id == entity_id)
                .cloned())
        }

        async fn entity_get_batch(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            entity_ids: &[Uuid],
        ) -> anyhow::Result<Vec<EntityEntry>> {
            let entities = self.entities.lock().await;
            Ok(entities
                .iter()
                .filter(|e| e.session_id == session_id && entity_ids.contains(&e.entity_id))
                .cloned()
                .collect())
        }

        async fn entity_search_ann(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            _query_embedding: &[f32],
            k: usize,
        ) -> anyhow::Result<Vec<EntityEntry>> {
            let entities = self.entities.lock().await;
            Ok(entities
                .iter()
                .filter(|e| e.session_id == session_id)
                // Exclude retracted (Unavailable) entities from recall.
                .filter(|e| e.state.is_retrievable())
                .take(k)
                .cloned()
                .collect())
        }

        async fn entity_count(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<usize> {
            let entities = self.entities.lock().await;
            Ok(entities
                .iter()
                .filter(|e| e.session_id == session_id)
                .count())
        }

        async fn entity_count_matching(
            &self,
            ctx: &TenantContext,
            query: EntityListQuery,
        ) -> anyhow::Result<usize> {
            let entities = self.entities.lock().await;
            Ok(entities
                .iter()
                .filter(|entry| {
                    let in_scope = if let Some(sessions) =
                        entity_list_sessions(ctx.tenant_id, query.session_id, query.scope)
                    {
                        sessions.contains(&entry.session_id)
                    } else {
                        true
                    };
                    in_scope && entity_matches_list_query(entry, ctx, &query)
                })
                .count())
        }

        async fn fold_count(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<usize> {
            let folds = self.folds.lock().await;
            Ok(folds.iter().filter(|f| f.session_id == session_id).count())
        }

        async fn memo_count(&self, _ctx: &TenantContext) -> anyhow::Result<usize> {
            let memos = self.memos.lock().await;
            Ok(memos.len())
        }

        async fn entity_list_session(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<Vec<EntityEntry>> {
            let entities = self.entities.lock().await;
            Ok(entities
                .iter()
                .filter(|e| e.tenant_id == ctx.tenant_id && e.session_id == session_id)
                // Exclude retracted (Unavailable) entities from recall. Mirrors
                // CqlStorage::entity_list_session; bulk paths (entity_list_all)
                // intentionally keep all states.
                .filter(|e| e.state.is_retrievable())
                .cloned()
                .collect())
        }

        async fn scene_put(
            &self,
            ctx: &TenantContext,
            scene: &crate::types::MemScene,
        ) -> anyhow::Result<()> {
            let mut scenes = self.scenes.lock().await;
            scenes.retain(|s| !(s.tenant_id == ctx.tenant_id && s.scene_id == scene.scene_id));
            scenes.push(scene.clone());
            Ok(())
        }

        async fn scene_list_session(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<Vec<crate::types::MemScene>> {
            let scenes = self.scenes.lock().await;
            Ok(scenes
                .iter()
                .filter(|s| s.tenant_id == ctx.tenant_id && s.session_id == session_id)
                .cloned()
                .collect())
        }

        async fn profile_put(
            &self,
            ctx: &TenantContext,
            profile: &crate::types::MemProfile,
        ) -> anyhow::Result<()> {
            let mut profiles = self.profiles.lock().await;
            profiles
                .retain(|p| !(p.tenant_id == ctx.tenant_id && p.session_id == profile.session_id));
            profiles.push(profile.clone());
            Ok(())
        }

        async fn profile_get(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<Option<crate::types::MemProfile>> {
            let profiles = self.profiles.lock().await;
            Ok(profiles
                .iter()
                .find(|p| p.tenant_id == ctx.tenant_id && p.session_id == session_id)
                .cloned())
        }

        async fn trace_put(
            &self,
            _ctx: &TenantContext,
            trace: &crate::types::RetrievalTrace,
        ) -> anyhow::Result<()> {
            self.traces.lock().await.push(trace.clone());
            Ok(())
        }

        async fn trace_list_session(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            limit: usize,
        ) -> anyhow::Result<Vec<crate::types::RetrievalTrace>> {
            let traces = self.traces.lock().await;
            let mut out: Vec<_> = traces
                .iter()
                .filter(|t| t.tenant_id == ctx.tenant_id && t.session_id == session_id)
                .cloned()
                .collect();
            out.sort_by_key(|t| std::cmp::Reverse(t.created_at));
            out.truncate(limit);
            Ok(out)
        }

        async fn foresight_put(
            &self,
            ctx: &TenantContext,
            fact: &crate::types::ForesightFact,
        ) -> anyhow::Result<()> {
            let mut facts = self.foresight.lock().await;
            facts.retain(|f| !(f.tenant_id == ctx.tenant_id && f.fact_id == fact.fact_id));
            facts.push(fact.clone());
            Ok(())
        }

        async fn foresight_list_session(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<Vec<crate::types::ForesightFact>> {
            let facts = self.foresight.lock().await;
            Ok(facts
                .iter()
                .filter(|f| f.tenant_id == ctx.tenant_id && f.session_id == session_id)
                .cloned()
                .collect())
        }

        async fn entity_counts_by_type_and_state(
            &self,
            ctx: &TenantContext,
            query: EntityListQuery,
        ) -> anyhow::Result<Vec<EntityTypeStateCount>> {
            let entities = self.entities.lock().await;
            let mut counts: std::collections::BTreeMap<(String, String), usize> =
                std::collections::BTreeMap::new();
            let scoped_sessions =
                entity_list_sessions(ctx.tenant_id, query.session_id, query.scope);
            for entity in entities.iter().filter(|entity| {
                entity.tenant_id == ctx.tenant_id
                    && match &scoped_sessions {
                        Some(sessions) => sessions.contains(&entity.session_id),
                        None => true,
                    }
            }) {
                *counts
                    .entry((entity.entity_type.clone(), entity.state.to_string()))
                    .or_insert(0) += 1;
            }
            Ok(counts
                .into_iter()
                .map(|((entity_type, state), count)| EntityTypeStateCount {
                    entity_type,
                    state: serde_json::from_str(&format!("\"{state}\""))
                        .expect("known MemoryState string"),
                    count,
                })
                .collect())
        }

        async fn document_chunk_put(
            &self,
            ctx: &TenantContext,
            chunk: &DocumentChunk,
        ) -> anyhow::Result<()> {
            let mut chunks = self.document_chunks.lock().await;
            let mut chunk = chunk.clone();
            chunk.tenant_id = ctx.tenant_id;
            if let Some(pos) = chunks
                .iter()
                .position(|existing| existing.chunk_id == chunk.chunk_id)
            {
                chunks[pos] = chunk;
            } else {
                chunks.push(chunk);
            }
            Ok(())
        }

        async fn document_chunk_get(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            chunk_id: Uuid,
        ) -> anyhow::Result<Option<DocumentChunk>> {
            let chunks = self.document_chunks.lock().await;
            Ok(chunks
                .iter()
                .find(|chunk| {
                    chunk.tenant_id == ctx.tenant_id
                        && chunk.session_id == session_id
                        && chunk.chunk_id == chunk_id
                })
                .cloned())
        }

        async fn document_chunk_search_bm25(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            query: &str,
            k: usize,
        ) -> anyhow::Result<Vec<DocumentChunk>> {
            let terms: Vec<String> = query
                .split(|c: char| !c.is_alphanumeric())
                .filter_map(|part| {
                    let term = part.trim().to_ascii_lowercase();
                    (term.len() >= 3).then_some(term)
                })
                .collect();
            let chunks = self.document_chunks.lock().await;
            let mut scored: Vec<(usize, DocumentChunk)> = chunks
                .iter()
                .filter(|chunk| chunk.tenant_id == ctx.tenant_id && chunk.session_id == session_id)
                .filter_map(|chunk| {
                    let text = chunk.bm25_text.to_ascii_lowercase();
                    let score = terms
                        .iter()
                        .filter(|term| text.contains(term.as_str()))
                        .count();
                    (score > 0).then(|| (score, chunk.clone()))
                })
                .collect();
            scored.sort_by(|left, right| {
                right
                    .0
                    .cmp(&left.0)
                    .then_with(|| left.1.ordinal.cmp(&right.1.ordinal))
            });
            Ok(scored.into_iter().take(k).map(|(_, chunk)| chunk).collect())
        }

        async fn document_chunk_search_phonetic(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            query: &str,
            k: usize,
        ) -> anyhow::Result<Vec<DocumentChunk>> {
            self.document_chunk_search_bm25(ctx, session_id, query, k)
                .await
        }

        async fn document_chunk_search_ann(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            _query_embedding: &[f32],
            k: usize,
        ) -> anyhow::Result<Vec<DocumentChunk>> {
            let chunks = self.document_chunks.lock().await;
            Ok(chunks
                .iter()
                .filter(|chunk| {
                    chunk.tenant_id == ctx.tenant_id
                        && chunk.session_id == session_id
                        && chunk.chunk_embedding.is_some()
                })
                .take(k)
                .cloned()
                .collect())
        }

        async fn document_chunk_count(
            &self,
            ctx: &TenantContext,
            session_id: Option<Uuid>,
        ) -> anyhow::Result<usize> {
            let chunks = self.document_chunks.lock().await;
            Ok(chunks
                .iter()
                .filter(|chunk| {
                    chunk.tenant_id == ctx.tenant_id
                        && session_id.is_none_or(|sid| chunk.session_id == sid)
                })
                .count())
        }

        async fn entity_list_all(&self, _ctx: &TenantContext) -> anyhow::Result<Vec<EntityEntry>> {
            if let Some(message) = self.force_entity_list_all_error.lock().await.clone() {
                anyhow::bail!(message);
            }
            let entities = self.entities.lock().await;
            Ok(entities.clone())
        }

        async fn fold_list_all(&self, _ctx: &TenantContext) -> anyhow::Result<Vec<FoldEntry>> {
            let folds = self.folds.lock().await;
            Ok(folds.clone())
        }

        async fn temporal_list_all(
            &self,
            _ctx: &TenantContext,
        ) -> anyhow::Result<Vec<TemporalEvent>> {
            let events = self.temporal_events.lock().await;
            Ok(events.clone())
        }

        async fn entity_update_state(
            &self,
            _ctx: &TenantContext,
            entity_id: Uuid,
            state: MemoryState,
        ) -> anyhow::Result<()> {
            let mut entities = self.entities.lock().await;
            if let Some(e) = entities.iter_mut().find(|e| e.entity_id == entity_id) {
                e.state = state;
                Ok(())
            } else {
                anyhow::bail!("entity not found: {entity_id}")
            }
        }

        // --- Retraction records ---

        async fn retraction_put(
            &self,
            _ctx: &TenantContext,
            rec: &RetractionRecord,
        ) -> anyhow::Result<()> {
            self.retractions.lock().await.push(rec.clone());
            Ok(())
        }

        async fn retraction_get_latest(
            &self,
            _ctx: &TenantContext,
            object_id: Uuid,
        ) -> anyhow::Result<Option<RetractionRecord>> {
            let retractions = self.retractions.lock().await;
            Ok(retractions
                .iter()
                .filter(|r| r.object_id == object_id)
                .max_by_key(|r| r.retracted_at)
                .cloned())
        }

        async fn retraction_list_purgeable(
            &self,
            _ctx: &TenantContext,
            now: jiff::Timestamp,
        ) -> anyhow::Result<Vec<RetractionRecord>> {
            let retractions = self.retractions.lock().await;
            Ok(retractions
                .iter()
                .filter(|r| r.restorable_until < now)
                .cloned()
                .collect())
        }

        async fn retraction_delete(
            &self,
            _ctx: &TenantContext,
            object_id: Uuid,
            retracted_at: jiff::Timestamp,
        ) -> anyhow::Result<()> {
            let mut retractions = self.retractions.lock().await;
            retractions.retain(|r| !(r.object_id == object_id && r.retracted_at == retracted_at));
            Ok(())
        }

        // --- Forget journal ---

        async fn forget_journal_put(
            &self,
            _ctx: &TenantContext,
            entry: &ForgetJournalEntry,
        ) -> anyhow::Result<()> {
            self.forget_journal.lock().await.push(entry.clone());
            Ok(())
        }

        async fn forget_journal_update_status(
            &self,
            ctx: &TenantContext,
            forget_id: Uuid,
            status: &str,
            step_states_json: &str,
            updated_at: jiff::Timestamp,
        ) -> anyhow::Result<()> {
            let mut journal = self.forget_journal.lock().await;
            if let Some(entry) = journal
                .iter_mut()
                .find(|e| e.tenant_id == ctx.tenant_id && e.forget_id == forget_id)
            {
                entry.status = status.to_string();
                entry.step_states = step_states_json.to_string();
                entry.updated_at = updated_at;
            }
            Ok(())
        }

        async fn forget_journal_get(
            &self,
            ctx: &TenantContext,
            forget_id: Uuid,
        ) -> anyhow::Result<Option<ForgetJournalEntry>> {
            let journal = self.forget_journal.lock().await;
            Ok(journal
                .iter()
                .find(|e| e.tenant_id == ctx.tenant_id && e.forget_id == forget_id)
                .cloned())
        }

        async fn forget_journal_list_unfinished(
            &self,
            ctx: &TenantContext,
        ) -> anyhow::Result<Vec<ForgetJournalEntry>> {
            let journal = self.forget_journal.lock().await;
            Ok(journal
                .iter()
                .filter(|e| e.tenant_id == ctx.tenant_id && e.status != "completed")
                .cloned()
                .collect())
        }

        // --- Temporal operations ---

        async fn temporal_put(
            &self,
            _ctx: &TenantContext,
            event: &TemporalEvent,
        ) -> anyhow::Result<()> {
            self.temporal_events.lock().await.push(event.clone());
            Ok(())
        }

        async fn temporal_get_current(
            &self,
            _ctx: &TenantContext,
            entity_id: Uuid,
        ) -> anyhow::Result<Option<TemporalEvent>> {
            let events = self.temporal_events.lock().await;
            Ok(events
                .iter()
                .rfind(|e| e.entity_id == entity_id && e.valid_until.is_none())
                .cloned())
        }

        async fn temporal_invalidate(
            &self,
            _ctx: &TenantContext,
            entity_id: Uuid,
            event_id: Uuid,
        ) -> anyhow::Result<()> {
            let mut events = self.temporal_events.lock().await;
            if let Some(e) = events
                .iter_mut()
                .find(|e| e.entity_id == entity_id && e.event_id == event_id)
            {
                e.valid_until = Some(jiff::Timestamp::now());
            }
            Ok(())
        }

        async fn entity_delete(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            entity_id: Uuid,
        ) -> anyhow::Result<bool> {
            let mut entities = self.entities.lock().await;
            let before = entities.len();
            entities.retain(|entry| {
                !(entry.tenant_id == ctx.tenant_id
                    && entry.session_id == session_id
                    && entry.entity_id == entity_id)
            });
            Ok(entities.len() != before)
        }

        // --- Feedback operations ---

        async fn feedback_put(
            &self,
            _ctx: &TenantContext,
            outcome: &FeedbackOutcome,
        ) -> anyhow::Result<()> {
            self.feedback.lock().await.push(outcome.clone());
            Ok(())
        }

        async fn feedback_list_all(&self) -> anyhow::Result<Vec<FeedbackOutcome>> {
            Ok(self.feedback.lock().await.clone())
        }

        async fn delete_session(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<usize> {
            let mut count = 0;
            {
                let mut plans = self.plans.lock().await;
                let before = plans.len();
                plans.retain(|p| p.session_id != session_id);
                count += before - plans.len();
            }
            {
                let mut folds = self.folds.lock().await;
                let before = folds.len();
                folds.retain(|f| f.session_id != session_id);
                count += before - folds.len();
            }
            {
                let mut entities = self.entities.lock().await;
                let before = entities.len();
                entities.retain(|e| e.session_id != session_id);
                count += before - entities.len();
            }
            {
                let mut events = self.temporal_events.lock().await;
                let before = events.len();
                events.retain(|e| e.source_session != session_id);
                count += before - events.len();
            }
            {
                let mut feedback = self.feedback.lock().await;
                let before = feedback.len();
                feedback.retain(|f| f.session_id != session_id);
                count += before - feedback.len();
            }
            Ok(count)
        }

        // --- Edge operations ---

        async fn edge_folded_into(
            &self,
            _ctx: &TenantContext,
            source: Uuid,
            target: Uuid,
            session: Uuid,
        ) -> anyhow::Result<()> {
            self.edges.lock().await.push(MockEdge {
                source,
                target,
                edge_type: "FOLDED_INTO".into(),
                session_id: session,
            });
            Ok(())
        }

        async fn edge_mentioned_in(
            &self,
            _ctx: &TenantContext,
            entity: Uuid,
            fold: Uuid,
            session: Uuid,
        ) -> anyhow::Result<()> {
            self.edges.lock().await.push(MockEdge {
                source: entity,
                target: fold,
                edge_type: "MENTIONED_IN".into(),
                session_id: session,
            });
            Ok(())
        }

        async fn edge_co_occurs(
            &self,
            _ctx: &TenantContext,
            a: Uuid,
            b: Uuid,
            session: Uuid,
            _strength: f32,
        ) -> anyhow::Result<()> {
            self.edges.lock().await.push(MockEdge {
                source: a,
                target: b,
                edge_type: "CO_OCCURS".into(),
                session_id: session,
            });
            Ok(())
        }

        async fn edge_prune_stale(
            &self,
            _ctx: &TenantContext,
            _cutoff: jiff::Timestamp,
        ) -> anyhow::Result<usize> {
            Ok(0)
        }

        async fn edge_decay_weights(
            &self,
            _ctx: &TenantContext,
            _factor: f64,
        ) -> anyhow::Result<usize> {
            Ok(0)
        }

        async fn edge_supersedes(
            &self,
            _ctx: &TenantContext,
            new_id: Uuid,
            old_id: Uuid,
            _entity: Uuid,
        ) -> anyhow::Result<()> {
            // Use new_event_id as source, old_event_id as target
            // (entity_id is context, not an edge endpoint for the viz graph)
            self.edges.lock().await.push(MockEdge {
                source: new_id,
                target: old_id,
                edge_type: "SUPERSEDES".into(),
                session_id: Uuid::nil(), // supersedes edges aren't session-scoped
            });
            Ok(())
        }

        async fn edge_list_session(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<Vec<(Uuid, Uuid, String)>> {
            self.edge_list_session_calls.fetch_add(1, Ordering::Relaxed);
            let edges = self.edges.lock().await;
            Ok(edges
                .iter()
                .filter(|e| e.session_id == session_id)
                .map(|e| (e.source, e.target, e.edge_type.clone()))
                .collect())
        }

        async fn edge_list_all(
            &self,
            _ctx: &TenantContext,
        ) -> anyhow::Result<Vec<(Uuid, Uuid, String)>> {
            self.edge_list_all_calls.fetch_add(1, Ordering::Relaxed);
            let edges = self.edges.lock().await;
            Ok(edges
                .iter()
                .map(|e| (e.source, e.target, e.edge_type.clone()))
                .collect())
        }

        async fn edge_list_for_entity(
            &self,
            _ctx: &TenantContext,
            entity_id: Uuid,
        ) -> anyhow::Result<Vec<(Uuid, String)>> {
            self.edge_list_for_entity_calls
                .fetch_add(1, Ordering::Relaxed);
            let edges = self.edges.lock().await;
            let mut neighbors = Vec::new();
            for e in edges.iter() {
                if e.source == entity_id {
                    neighbors.push((e.target, e.edge_type.clone()));
                } else if e.target == entity_id {
                    neighbors.push((e.source, e.edge_type.clone()));
                }
            }
            drop(edges);

            let typed_edges = self.typed_edges.lock().await;
            for e in typed_edges.iter() {
                if e.src_id == entity_id {
                    neighbors.push((e.dst_id, e.edge_type.clone()));
                } else if e.dst_id == entity_id {
                    neighbors.push((e.src_id, e.edge_type.clone()));
                }
            }
            Ok(neighbors)
        }

        // --- Observability operations ---

        async fn memo_total_hits(&self, _ctx: &TenantContext) -> anyhow::Result<i64> {
            let memos = self.memos.lock().await;
            Ok(memos.iter().map(|m| m.hit_count).sum())
        }

        async fn fold_count_by_status(
            &self,
            ctx: &TenantContext,
            status: FoldStatus,
        ) -> anyhow::Result<usize> {
            let folds = self.folds.lock().await;
            Ok(folds
                .iter()
                .filter(|f| f.tenant_id == ctx.tenant_id && f.status == status)
                .count())
        }

        async fn temporal_count(&self, ctx: &TenantContext) -> anyhow::Result<usize> {
            let events = self.temporal_events.lock().await;
            Ok(events
                .iter()
                .filter(|event| event.tenant_id == ctx.tenant_id)
                .count())
        }

        async fn edge_count(&self, ctx: &TenantContext) -> anyhow::Result<usize> {
            let bucket_counts = self.edge_counts_by_bucket(ctx).await?;
            Ok(bucket_counts.values().sum())
        }

        async fn edge_counts_by_bucket(
            &self,
            ctx: &TenantContext,
        ) -> anyhow::Result<std::collections::BTreeMap<String, usize>> {
            let mut counts = std::collections::BTreeMap::new();
            {
                let edges = self.edges.lock().await;
                for edge in edges.iter() {
                    *counts
                        .entry(edge.edge_type.to_ascii_lowercase())
                        .or_insert(0) += 1;
                }
            }
            {
                let typed_edges = self.typed_edges.lock().await;
                for edge in typed_edges
                    .iter()
                    .filter(|edge| edge.tenant_id == ctx.tenant_id)
                {
                    *counts
                        .entry(format!("typed:{}", edge.edge_type.to_ascii_lowercase()))
                        .or_insert(0) += 1;
                }
            }
            let temporal_links = self.temporal_edge_count(ctx, None).await?;
            if temporal_links > 0 {
                counts.insert("temporal_links".to_string(), temporal_links);
            }
            Ok(counts)
        }

        // --- Intention operations ---

        async fn intention_put(
            &self,
            _ctx: &TenantContext,
            intention: &crate::intention::Intention,
        ) -> anyhow::Result<()> {
            self.intentions.lock().await.push(intention.clone());
            Ok(())
        }

        async fn intention_list(
            &self,
            _ctx: &TenantContext,
            repo: &str,
        ) -> anyhow::Result<Vec<crate::intention::Intention>> {
            Ok(self
                .intentions
                .lock()
                .await
                .iter()
                .filter(|i| i.repo == repo)
                .cloned()
                .collect())
        }

        async fn intention_list_all(
            &self,
            _ctx: &TenantContext,
        ) -> anyhow::Result<Vec<crate::intention::Intention>> {
            Ok(self.intentions.lock().await.clone())
        }

        async fn intention_update_status(
            &self,
            _ctx: &TenantContext,
            _repo: &str,
            id: Uuid,
            status: &str,
            triggered_at: Option<jiff::Timestamp>,
            completed_at: Option<jiff::Timestamp>,
        ) -> anyhow::Result<()> {
            let mut intentions = self.intentions.lock().await;
            if let Some(i) = intentions.iter_mut().find(|i| i.id == id) {
                i.status = serde_json::from_str(&format!("\"{status}\""))
                    .unwrap_or(crate::intention::IntentionStatus::Pending);
                i.triggered_at = triggered_at;
                i.completed_at = completed_at;
            }
            Ok(())
        }

        // --- Audit log operations ---

        async fn audit_put(&self, _ctx: &TenantContext, entry: &AuditEntry) -> anyhow::Result<()> {
            self.audit_entries.lock().await.push(entry.clone());
            Ok(())
        }

        async fn tool_usage_put(
            &self,
            _ctx: &TenantContext,
            _tool_name: &str,
            _repo: &str,
            _input_bytes: i32,
            _output_bytes: i32,
            _estimated_tokens: i32,
            _latency_ms: i32,
            _error: bool,
        ) -> anyhow::Result<()> {
            Ok(()) // no-op in tests
        }

        async fn tool_usage_query(
            &self,
            _ctx: &TenantContext,
            _day: &str,
        ) -> anyhow::Result<Vec<ToolUsageRow>> {
            Ok(vec![])
        }

        // --- Warmth operations ---

        async fn warmth_get(
            &self,
            ctx: &TenantContext,
            entity_id: Uuid,
        ) -> anyhow::Result<Option<WarmthEntry>> {
            let entries = self.warmth_entries.lock().await;
            Ok(entries
                .iter()
                .find(|e| e.tenant_id == ctx.tenant_id && e.entity_id == entity_id)
                .cloned())
        }

        async fn warmth_put(
            &self,
            _ctx: &TenantContext,
            entry: &WarmthEntry,
        ) -> anyhow::Result<()> {
            let mut entries = self.warmth_entries.lock().await;
            if let Some(existing) = entries
                .iter_mut()
                .find(|e| e.tenant_id == entry.tenant_id && e.entity_id == entry.entity_id)
            {
                *existing = entry.clone();
            } else {
                entries.push(entry.clone());
            }
            Ok(())
        }

        async fn warmth_boost(
            &self,
            ctx: &TenantContext,
            entity_id: Uuid,
            amount: f64,
            session_id: Uuid,
        ) -> anyhow::Result<()> {
            let mut entries = self.warmth_entries.lock().await;
            if let Some(existing) = entries
                .iter_mut()
                .find(|e| e.tenant_id == ctx.tenant_id && e.entity_id == entity_id)
            {
                existing.warmth += amount;
                existing.access_count += 1;
                existing.last_accessed_at = jiff::Timestamp::now();
                existing.updated_at = jiff::Timestamp::now();
            } else {
                entries.push(WarmthEntry {
                    tenant_id: ctx.tenant_id,
                    entity_id,
                    session_id,
                    warmth: amount,
                    pagerank: 0.0,
                    reputation: 0.0,
                    last_accessed_at: jiff::Timestamp::now(),
                    access_count: 1,
                    decay_zone: DecayZone::Knowledge,
                    updated_at: jiff::Timestamp::now(),
                });
            }
            Ok(())
        }

        async fn warmth_list_session(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<Vec<WarmthEntry>> {
            let entries = self.warmth_entries.lock().await;
            Ok(entries
                .iter()
                .filter(|e| e.tenant_id == ctx.tenant_id && e.session_id == session_id)
                .cloned()
                .collect())
        }

        async fn warmth_delete(&self, ctx: &TenantContext, entity_id: Uuid) -> anyhow::Result<()> {
            let mut entries = self.warmth_entries.lock().await;
            entries.retain(|e| !(e.tenant_id == ctx.tenant_id && e.entity_id == entity_id));
            Ok(())
        }

        async fn warmth_decay_all(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            elapsed_hours: f64,
        ) -> anyhow::Result<usize> {
            let mut entries = self.warmth_entries.lock().await;
            for entry in entries.iter_mut().filter(|e| e.session_id == session_id) {
                entry.warmth *=
                    (-elapsed_hours * entry.decay_zone.decay_multiplier() * 0.1_f64).exp();
            }
            let before = entries.len();
            entries.retain(|e| e.session_id != session_id || e.warmth >= 0.01);
            Ok(before - entries.len())
        }

        // --- Rule registry operations ---

        async fn rule_put(&self, _ctx: &TenantContext, entry: &RuleEntry) -> anyhow::Result<()> {
            self.rules.lock().await.push(entry.clone());
            Ok(())
        }

        async fn rule_list_family(
            &self,
            _ctx: &TenantContext,
            family: &str,
            state: RuleState,
        ) -> anyhow::Result<Vec<RuleEntry>> {
            let rules = self.rules.lock().await;
            let mut matched: Vec<RuleEntry> = rules
                .iter()
                .filter(|r| r.family == family && r.state == state)
                .cloned()
                .collect();
            matched.sort_by_key(|r| std::cmp::Reverse(r.version));
            Ok(matched)
        }

        async fn rule_list_active(
            &self,
            _ctx: &TenantContext,
            state: RuleState,
        ) -> anyhow::Result<Vec<RuleEntry>> {
            let rules = self.rules.lock().await;
            let mut matched: Vec<RuleEntry> =
                rules.iter().filter(|r| r.state == state).cloned().collect();
            matched.sort_by(|a, b| {
                a.family
                    .cmp(&b.family)
                    .then_with(|| b.version.cmp(&a.version))
                    .then_with(|| a.rule_id.cmp(&b.rule_id))
            });
            Ok(matched)
        }

        async fn rule_get(
            &self,
            _ctx: &TenantContext,
            rule_id: &str,
        ) -> anyhow::Result<Option<RuleEntry>> {
            let rules = self.rules.lock().await;
            let mut matched: Vec<&RuleEntry> =
                rules.iter().filter(|r| r.rule_id == rule_id).collect();
            matched.sort_by_key(|r| std::cmp::Reverse(r.version));
            Ok(matched.first().cloned().cloned())
        }

        async fn approval_append(
            &self,
            _ctx: &TenantContext,
            entry: &ApprovalEntry,
        ) -> anyhow::Result<()> {
            self.approvals.lock().await.push(entry.clone());
            Ok(())
        }

        async fn approval_list(
            &self,
            _ctx: &TenantContext,
            artifact_kind: &str,
            artifact_ref: &str,
        ) -> anyhow::Result<Vec<ApprovalEntry>> {
            let approvals = self.approvals.lock().await;
            let mut matched: Vec<ApprovalEntry> = approvals
                .iter()
                .filter(|entry| {
                    entry.artifact_kind.to_string() == artifact_kind
                        && entry.artifact_ref == artifact_ref
                })
                .cloned()
                .collect();
            matched.sort_by(|left, right| {
                right
                    .created_at
                    .cmp(&left.created_at)
                    .then_with(|| right.approval_id.cmp(&left.approval_id))
            });
            Ok(matched)
        }

        async fn approval_latest(
            &self,
            ctx: &TenantContext,
            artifact_kind: &str,
            artifact_ref: &str,
        ) -> anyhow::Result<Option<ApprovalEntry>> {
            Ok(self
                .approval_list(ctx, artifact_kind, artifact_ref)
                .await?
                .into_iter()
                .next())
        }

        async fn alias_put(&self, _ctx: &TenantContext, entry: &AliasEntry) -> anyhow::Result<()> {
            let mut aliases = self.aliases.lock().await;
            if let Some(pos) = aliases.iter().position(|existing| {
                existing.alias_name == entry.alias_name
                    && existing.scope_kind == entry.scope_kind
                    && existing.scope_ref == entry.scope_ref
            }) {
                aliases[pos] = entry.clone();
            } else {
                aliases.push(entry.clone());
            }
            Ok(())
        }

        async fn alias_list(
            &self,
            _ctx: &TenantContext,
            alias_name: &str,
        ) -> anyhow::Result<Vec<AliasEntry>> {
            let aliases = self.aliases.lock().await;
            let mut matched: Vec<AliasEntry> = aliases
                .iter()
                .filter(|entry| entry.alias_name == alias_name)
                .cloned()
                .collect();
            matched.sort_by_key(|entry| std::cmp::Reverse(entry.updated_at));
            Ok(matched)
        }

        // --- Derived cache operations ---

        async fn derived_cache_get(
            &self,
            _ctx: &TenantContext,
            cache_key: &str,
        ) -> anyhow::Result<Vec<DerivedFact>> {
            self.derived_cache_get_calls.fetch_add(1, Ordering::Relaxed);
            let cache = self.derived_cache.lock().await;
            Ok(cache.get(cache_key).cloned().unwrap_or_default())
        }

        async fn derived_cache_get_limited(
            &self,
            _ctx: &TenantContext,
            cache_key: &str,
            limit: usize,
        ) -> anyhow::Result<Vec<DerivedFact>> {
            self.derived_cache_get_limited_calls
                .fetch_add(1, Ordering::Relaxed);
            self.derived_cache_get_limited_last_limit
                .store(limit, Ordering::Relaxed);
            let cache = self.derived_cache.lock().await;
            Ok(cache
                .get(cache_key)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .take(limit)
                .collect())
        }

        async fn derived_cache_put(
            &self,
            _ctx: &TenantContext,
            cache_key: &str,
            facts: &[DerivedFact],
        ) -> anyhow::Result<()> {
            let mut cache = self.derived_cache.lock().await;
            cache.insert(cache_key.to_string(), facts.to_vec());
            Ok(())
        }

        async fn derived_cache_clear(
            &self,
            _ctx: &TenantContext,
            pred: &str,
        ) -> anyhow::Result<()> {
            let mut cache = self.derived_cache.lock().await;
            cache.retain(|k, _| !k.starts_with(pred));
            Ok(())
        }

        async fn derived_cache_list_all(
            &self,
            _ctx: &TenantContext,
            limit: usize,
        ) -> anyhow::Result<Vec<crate::types::DerivedFactRow>> {
            let cache = self.derived_cache.lock().await;
            let mut all_rows: Vec<crate::types::DerivedFactRow> = Vec::new();
            for (cache_key, facts) in cache.iter() {
                for fact in facts.iter() {
                    all_rows.push(crate::types::DerivedFactRow {
                        source_id: fact.src_id.clone(),
                        predicate: fact.pred.clone(),
                        target_id: fact.dst_id.clone(),
                        confidence: fact.confidence,
                        rule_id: fact.rule_id.clone(),
                        cache_key: Some(cache_key.clone()),
                        computed_at: jiff::Timestamp::now().to_string(),
                    });
                }
            }
            all_rows.truncate(limit);
            Ok(all_rows)
        }

        async fn derived_cache_count(&self, _ctx: &TenantContext) -> anyhow::Result<usize> {
            let cache = self.derived_cache.lock().await;
            Ok(cache.values().map(Vec::len).sum())
        }

        async fn derived_cache_ttl_track_put(
            &self,
            _ctx: &TenantContext,
            cache_key: &str,
            facts: &[crate::types::TtlTrackEntry],
        ) -> anyhow::Result<()> {
            let mut track = self.ttl_track.lock().await;
            track.insert(cache_key.to_string(), facts.to_vec());
            Ok(())
        }

        async fn derived_cache_ttl_track_get(
            &self,
            _ctx: &TenantContext,
            cache_key: &str,
        ) -> anyhow::Result<Vec<(i32, i32)>> {
            let track = self.ttl_track.lock().await;
            Ok(track
                .get(cache_key)
                .map(|entries| entries.iter().map(|e| (e.seq, e.ttl_seconds)).collect())
                .unwrap_or_default())
        }

        // --- Provenance operations ---

        async fn provenance_put(
            &self,
            _ctx: &TenantContext,
            derived_edge_id: &str,
            steps: &[ProvenanceStep],
        ) -> anyhow::Result<()> {
            let mut prov = self.provenance.lock().await;
            prov.insert(derived_edge_id.to_string(), steps.to_vec());
            Ok(())
        }

        async fn provenance_get(
            &self,
            _ctx: &TenantContext,
            derived_edge_id: &str,
        ) -> anyhow::Result<Vec<ProvenanceStep>> {
            let prov = self.provenance.lock().await;
            Ok(prov.get(derived_edge_id).cloned().unwrap_or_default())
        }

        // --- Heat telemetry operations ---

        async fn heat_record(
            &self,
            _ctx: &TenantContext,
            pred: &str,
            hit: bool,
            compute_ms: Option<i64>,
        ) -> anyhow::Result<()> {
            self.heat_records
                .lock()
                .await
                .push((pred.to_string(), hit, compute_ms));
            Ok(())
        }

        async fn heat_get(
            &self,
            _ctx: &TenantContext,
            pred: &str,
            _days: u32,
        ) -> anyhow::Result<(i64, i64)> {
            let records = self.heat_records.lock().await;
            let mut hit_count: i64 = 0;
            let mut compute_sum: i64 = 0;
            for (p, hit, ms) in records.iter() {
                if p == pred {
                    if *hit {
                        hit_count += 1;
                    }
                    if let Some(val) = ms {
                        compute_sum += val;
                    }
                }
            }
            Ok((hit_count, compute_sum))
        }

        // --- Durable materialization operations (B10) ---

        async fn materialized_edge_put(
            &self,
            _ctx: &TenantContext,
            edge: &MaterializedEdge,
        ) -> anyhow::Result<()> {
            self.materialized_edges.lock().await.push(edge.clone());
            Ok(())
        }

        async fn materialized_edges_by_src(
            &self,
            ctx: &TenantContext,
            src_id: &str,
            pred: Option<&str>,
        ) -> anyhow::Result<Vec<MaterializedEdge>> {
            let edges = self.materialized_edges.lock().await;
            Ok(edges
                .iter()
                .filter(|e| {
                    e.tenant_id == ctx.tenant_id
                        && e.src_id == src_id
                        && pred.is_none_or(|p| e.pred == p)
                })
                .cloned()
                .collect())
        }

        async fn materialized_edges_by_pred(
            &self,
            ctx: &TenantContext,
            pred: &str,
        ) -> anyhow::Result<Vec<MaterializedEdge>> {
            let edges = self.materialized_edges.lock().await;
            Ok(edges
                .iter()
                .filter(|e| e.tenant_id == ctx.tenant_id && e.pred == pred)
                .cloned()
                .collect())
        }

        async fn materialized_edges_clear(
            &self,
            ctx: &TenantContext,
            pred: &str,
        ) -> anyhow::Result<()> {
            let mut edges = self.materialized_edges.lock().await;
            edges.retain(|e| !(e.tenant_id == ctx.tenant_id && e.pred == pred));
            Ok(())
        }

        // --- Promotion registry operations (B10) ---

        async fn promoted_predicate_get(
            &self,
            ctx: &TenantContext,
            pred: &str,
        ) -> anyhow::Result<Option<PromotedPredicate>> {
            let entries = self.promoted_predicates.lock().await;
            Ok(entries
                .iter()
                .find(|e| e.tenant_id == ctx.tenant_id && e.pred == pred)
                .cloned())
        }

        async fn promoted_predicate_put(
            &self,
            _ctx: &TenantContext,
            entry: &PromotedPredicate,
        ) -> anyhow::Result<()> {
            let mut entries = self.promoted_predicates.lock().await;
            entries.retain(|e| !(e.tenant_id == entry.tenant_id && e.pred == entry.pred));
            entries.push(entry.clone());
            Ok(())
        }

        async fn promoted_predicate_list(
            &self,
            ctx: &TenantContext,
        ) -> anyhow::Result<Vec<PromotedPredicate>> {
            let entries = self.promoted_predicates.lock().await;
            Ok(entries
                .iter()
                .filter(|e| e.tenant_id == ctx.tenant_id)
                .cloned()
                .collect())
        }

        // --- Typed edge operations ---

        async fn typed_edge_put(
            &self,
            _ctx: &TenantContext,
            edge: &TypedEdge,
        ) -> anyhow::Result<()> {
            let mut edges = self.typed_edges.lock().await;
            edges.push(edge.clone());
            Ok(())
        }

        async fn typed_edge_list_session(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<Vec<TypedEdge>> {
            let edges = self.typed_edges.lock().await;
            Ok(edges
                .iter()
                .filter(|e| e.tenant_id == ctx.tenant_id && e.session_id == session_id)
                .cloned()
                .collect())
        }

        async fn typed_edge_list_all(&self, ctx: &TenantContext) -> anyhow::Result<Vec<TypedEdge>> {
            let edges = self.typed_edges.lock().await;
            Ok(edges
                .iter()
                .filter(|e| e.tenant_id == ctx.tenant_id)
                .cloned()
                .collect())
        }

        async fn typed_edge_list_from(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            src_id: Uuid,
        ) -> anyhow::Result<Vec<TypedEdge>> {
            let edges = self.typed_edges.lock().await;
            Ok(edges
                .iter()
                .filter(|e| {
                    e.tenant_id == ctx.tenant_id && e.session_id == session_id && e.src_id == src_id
                })
                .cloned()
                .collect())
        }

        async fn typed_edge_list_to(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            dst_id: Uuid,
        ) -> anyhow::Result<Vec<TypedEdge>> {
            let edges = self.typed_edges.lock().await;
            Ok(edges
                .iter()
                .filter(|e| {
                    e.tenant_id == ctx.tenant_id && e.session_id == session_id && e.dst_id == dst_id
                })
                .cloned()
                .collect())
        }

        async fn typed_edge_delete(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            src_id: Uuid,
            edge_type: &str,
            dst_id: Uuid,
        ) -> anyhow::Result<bool> {
            let mut edges = self.typed_edges.lock().await;
            let before = edges.len();
            edges.retain(|edge| {
                !(edge.tenant_id == ctx.tenant_id
                    && edge.session_id == session_id
                    && edge.src_id == src_id
                    && edge.edge_type == edge_type
                    && edge.dst_id == dst_id)
            });
            Ok(edges.len() != before)
        }

        async fn context_segment_put(
            &self,
            ctx: &TenantContext,
            segment: &ContextSegment,
        ) -> anyhow::Result<()> {
            let mut segments = self.context_segments.lock().await;
            if let Some(existing) = segments.iter_mut().find(|s| {
                s.tenant_id == ctx.tenant_id
                    && s.session_id == segment.session_id
                    && s.segment_id == segment.segment_id
            }) {
                *existing = segment.clone();
            } else {
                segments.push(segment.clone());
            }
            Ok(())
        }

        async fn context_segment_get(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            segment_id: Uuid,
        ) -> anyhow::Result<Option<ContextSegment>> {
            let segments = self.context_segments.lock().await;
            Ok(segments
                .iter()
                .find(|s| {
                    s.tenant_id == ctx.tenant_id
                        && s.session_id == session_id
                        && s.segment_id == segment_id
                })
                .cloned())
        }

        async fn context_segment_get_by_hash(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            content_hash: &str,
        ) -> anyhow::Result<Option<ContextSegment>> {
            let segments = self.context_segments.lock().await;
            Ok(segments
                .iter()
                .find(|s| {
                    s.tenant_id == ctx.tenant_id
                        && s.session_id == session_id
                        && s.content_hash == content_hash
                })
                .cloned())
        }

        async fn context_segment_search_bm25(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            query: &str,
            k: usize,
        ) -> anyhow::Result<Vec<ContextSegment>> {
            let q_terms: Vec<String> = query
                .split_whitespace()
                .map(|s| s.to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            let segments = self.context_segments.lock().await;
            let mut scored: Vec<(usize, ContextSegment)> = segments
                .iter()
                .filter(|s| s.tenant_id == ctx.tenant_id && s.session_id == session_id)
                .filter_map(|s| {
                    let text = s.bm25_text.to_lowercase();
                    let score = q_terms
                        .iter()
                        .filter(|term| text.contains(term.as_str()))
                        .count();
                    (score > 0).then(|| (score, s.clone()))
                })
                .collect();
            scored.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| a.1.segment_index.cmp(&b.1.segment_index))
            });
            Ok(scored.into_iter().take(k).map(|(_, s)| s).collect())
        }

        async fn context_segment_search_ann(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            query_embedding: &[f32],
            k: usize,
        ) -> anyhow::Result<Vec<ContextSegment>> {
            let segments = self.context_segments.lock().await;
            let mut scored: Vec<(ordered_float::OrderedFloat<f64>, ContextSegment)> = segments
                .iter()
                .filter(|s| s.tenant_id == ctx.tenant_id && s.session_id == session_id)
                .filter_map(|s| {
                    s.segment_embedding.as_ref().map(|embedding| {
                        (
                            ordered_float::OrderedFloat(crate::context_segment::cosine(
                                query_embedding,
                                embedding,
                            )),
                            s.clone(),
                        )
                    })
                })
                .collect();
            scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
            Ok(scored.into_iter().take(k).map(|(_, s)| s).collect())
        }

        async fn context_segment_count(
            &self,
            ctx: &TenantContext,
            session_id: Option<Uuid>,
        ) -> anyhow::Result<usize> {
            let segments = self.context_segments.lock().await;
            Ok(segments
                .iter()
                .filter(|segment| {
                    segment.tenant_id == ctx.tenant_id
                        && session_id.is_none_or(|sid| segment.session_id == sid)
                })
                .count())
        }

        async fn temporal_edge_put(
            &self,
            ctx: &TenantContext,
            edge: &TemporalEdge,
        ) -> anyhow::Result<()> {
            let mut edges = self.temporal_edges.lock().await;
            if !edges.iter().any(|e| {
                e.tenant_id == ctx.tenant_id
                    && e.session_id == edge.session_id
                    && e.src_id == edge.src_id
                    && e.edge_type == edge.edge_type
                    && e.dst_id == edge.dst_id
            }) {
                edges.push(edge.clone());
            }
            Ok(())
        }

        async fn temporal_edge_list_from(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            src_id: Uuid,
            edge_type: &str,
        ) -> anyhow::Result<Vec<TemporalEdge>> {
            let edges = self.temporal_edges.lock().await;
            let mut found: Vec<_> = edges
                .iter()
                .filter(|e| {
                    e.tenant_id == ctx.tenant_id
                        && e.session_id == session_id
                        && e.src_id == src_id
                        && e.edge_type == edge_type
                })
                .cloned()
                .collect();
            found.sort_by_key(|e| e.ordinal);
            Ok(found)
        }

        async fn temporal_edge_stream_session(
            &self,
            ctx: TenantContext,
            session_id: Uuid,
            chunk_size: usize,
            tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TemporalEdge>>>,
        ) {
            let chunk_size = chunk_size.max(1);
            // Collect then drop the lock before awaiting sends (no lock held
            // across .await); bounded test data, so this is fine for the mock.
            let matching: Vec<TemporalEdge> = {
                let edges = self.temporal_edges.lock().await;
                edges
                    .iter()
                    .filter(|e| e.tenant_id == ctx.tenant_id && e.session_id == session_id)
                    .cloned()
                    .collect()
            };
            for chunk in matching.chunks(chunk_size) {
                if tx.send(Ok(chunk.to_vec())).await.is_err() {
                    break;
                }
            }
        }

        async fn temporal_edge_stream_all(
            &self,
            ctx: TenantContext,
            chunk_size: usize,
            tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TemporalEdge>>>,
        ) {
            let chunk_size = chunk_size.max(1);
            let matching: Vec<TemporalEdge> = {
                let edges = self.temporal_edges.lock().await;
                edges
                    .iter()
                    .filter(|e| e.tenant_id == ctx.tenant_id)
                    .cloned()
                    .collect()
            };
            for chunk in matching.chunks(chunk_size) {
                if tx.send(Ok(chunk.to_vec())).await.is_err() {
                    break;
                }
            }
        }

        async fn temporal_edge_count(
            &self,
            ctx: &TenantContext,
            session_id: Option<Uuid>,
        ) -> anyhow::Result<usize> {
            let edges = self.temporal_edges.lock().await;
            Ok(edges
                .iter()
                .filter(|edge| {
                    edge.tenant_id == ctx.tenant_id
                        && session_id.is_none_or(|sid| edge.session_id == sid)
                })
                .count())
        }

        async fn confidence_put(
            &self,
            _ctx: &TenantContext,
            score: &ConfidenceScore,
        ) -> anyhow::Result<()> {
            let mut scores = self.confidence_scores.lock().await;
            if let Some(existing) = scores
                .iter_mut()
                .find(|s| s.entity_id == score.entity_id && s.fact_hash == score.fact_hash)
            {
                *existing = score.clone();
            } else {
                scores.push(score.clone());
            }
            Ok(())
        }

        async fn confidence_get(
            &self,
            _ctx: &TenantContext,
            entity_id: Uuid,
            fact_hash: &str,
        ) -> anyhow::Result<Option<ConfidenceScore>> {
            let scores = self.confidence_scores.lock().await;
            Ok(scores
                .iter()
                .find(|s| s.entity_id == entity_id && s.fact_hash == fact_hash)
                .cloned())
        }

        // --- Forget / cascade-cleanup operations ---

        async fn confidence_delete_by_entity(
            &self,
            _ctx: &TenantContext,
            entity_id: Uuid,
        ) -> anyhow::Result<()> {
            let mut scores = self.confidence_scores.lock().await;
            scores.retain(|s| s.entity_id != entity_id);
            Ok(())
        }

        async fn temporal_delete_by_entity(
            &self,
            ctx: &TenantContext,
            entity_id: Uuid,
        ) -> anyhow::Result<usize> {
            let mut events = self.temporal_events.lock().await;
            let before = events.len();
            events.retain(|e| !(e.tenant_id == ctx.tenant_id && e.entity_id == entity_id));
            Ok(before - events.len())
        }

        async fn derived_cache_delete_by_entity(
            &self,
            _ctx: &TenantContext,
            entity_id: Uuid,
        ) -> anyhow::Result<usize> {
            let target = entity_id.to_string();
            let mut cache = self.derived_cache.lock().await;
            let mut removed = 0usize;
            for facts in cache.values_mut() {
                let before = facts.len();
                facts.retain(|f| f.src_id != target && f.dst_id != target);
                removed += before - facts.len();
            }
            cache.retain(|_, facts| !facts.is_empty());
            Ok(removed)
        }

        async fn consolidation_request_upsert(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<()> {
            let mut requests = self.consolidation_requests.lock().await;
            if requests
                .iter()
                .any(|r| r.tenant_id == ctx.tenant_id && r.session_id == session_id)
            {
                return Ok(());
            }

            requests.push(ConsolidationRequest {
                tenant_id: ctx.tenant_id,
                session_id,
                state: ConsolidationRequestState::Pending,
                requested_at: jiff::Timestamp::now(),
                lease_owner: None,
                lease_expires_at: None,
                attempt_count: 0,
                last_error: None,
                completed_at: None,
            });
            Ok(())
        }

        async fn consolidation_request_claim(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            lease_owner: &str,
            lease_expires_at: jiff::Timestamp,
        ) -> anyhow::Result<bool> {
            let now = jiff::Timestamp::now();
            let mut requests = self.consolidation_requests.lock().await;
            let Some(request) = requests
                .iter_mut()
                .find(|r| r.tenant_id == ctx.tenant_id && r.session_id == session_id)
            else {
                return Ok(false);
            };

            let claimable = match request.state {
                ConsolidationRequestState::Pending => true,
                ConsolidationRequestState::Leased => request
                    .lease_expires_at
                    .is_some_and(|expires_at| expires_at <= now),
                ConsolidationRequestState::Completed | ConsolidationRequestState::Failed => false,
            };

            if !claimable {
                return Ok(false);
            }

            request.state = ConsolidationRequestState::Leased;
            request.lease_owner = Some(lease_owner.to_string());
            request.lease_expires_at = Some(lease_expires_at);
            request.attempt_count += 1;
            Ok(true)
        }

        async fn consolidation_request_renew(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            lease_owner: &str,
            lease_expires_at: jiff::Timestamp,
        ) -> anyhow::Result<bool> {
            let mut requests = self.consolidation_requests.lock().await;
            let Some(request) = requests
                .iter_mut()
                .find(|r| r.tenant_id == ctx.tenant_id && r.session_id == session_id)
            else {
                return Ok(false);
            };

            if request.state == ConsolidationRequestState::Leased
                && request.lease_owner.as_deref() == Some(lease_owner)
            {
                request.lease_expires_at = Some(lease_expires_at);
                Ok(true)
            } else {
                Ok(false)
            }
        }

        async fn consolidation_request_complete(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            lease_owner: &str,
            result: ConsolidationResult,
        ) -> anyhow::Result<()> {
            let now = jiff::Timestamp::now();
            let mut requests = self.consolidation_requests.lock().await;
            let Some(request) = requests
                .iter_mut()
                .find(|r| r.tenant_id == ctx.tenant_id && r.session_id == session_id)
            else {
                return Ok(());
            };

            if request.state != ConsolidationRequestState::Leased
                || request.lease_owner.as_deref() != Some(lease_owner)
            {
                return Ok(());
            }

            let status = result.status.clone();
            request.state = if status == "success" {
                ConsolidationRequestState::Completed
            } else {
                ConsolidationRequestState::Failed
            };
            request.lease_owner = None;
            request.lease_expires_at = None;
            request.completed_at = Some(now);
            request.last_error = result.error.clone();

            drop(requests);
            self.consolidation_runs.lock().await.push(ConsolidationRun {
                tenant_id: ctx.tenant_id,
                session_id,
                run_id: Uuid::new_v4(),
                lease_owner: Some(lease_owner.to_string()),
                started_at: now,
                finished_at: Some(now),
                status,
                entities_processed: result.entities_processed,
                connections_created: result.connections_created,
                error: result.error,
            });
            Ok(())
        }

        async fn consolidation_request_get(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<Option<ConsolidationRequest>> {
            Ok(self
                .consolidation_requests
                .lock()
                .await
                .iter()
                .find(|r| r.tenant_id == ctx.tenant_id && r.session_id == session_id)
                .cloned())
        }

        async fn consolidation_request_stream_pending(
            &self,
            ctx: TenantContext,
            tx: tokio::sync::mpsc::Sender<anyhow::Result<Uuid>>,
        ) {
            let now = jiff::Timestamp::now();
            let outstanding: Vec<Uuid> = self
                .consolidation_requests
                .lock()
                .await
                .iter()
                .filter(|r| {
                    r.tenant_id == ctx.tenant_id
                        && (r.state == ConsolidationRequestState::Pending
                            || (r.state == ConsolidationRequestState::Leased
                                && r.lease_expires_at
                                    .is_some_and(|expires_at| expires_at <= now)))
                })
                .map(|r| r.session_id)
                .collect();

            // The mock's rows already live in memory behind a lock, so the
            // copy here is of the in-memory set, not of a query result — and
            // the lock is released before sending so a slow consumer cannot
            // block writers. The CQL implementation streams from the driver
            // and holds nothing.
            for session_id in outstanding {
                if tx.send(Ok(session_id)).await.is_err() {
                    return; // consumer went away
                }
            }
        }

        async fn consolidation_run_insert(
            &self,
            _ctx: &TenantContext,
            run: &ConsolidationRun,
        ) -> anyhow::Result<()> {
            self.consolidation_runs.lock().await.push(run.clone());
            Ok(())
        }

        async fn consolidation_run_get_latest(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<Option<ConsolidationRun>> {
            Ok(self
                .consolidation_runs
                .lock()
                .await
                .iter()
                .filter(|r| r.tenant_id == ctx.tenant_id && r.session_id == session_id)
                .max_by_key(|r| {
                    (
                        r.finished_at.unwrap_or(r.started_at),
                        r.started_at,
                        r.run_id,
                    )
                })
                .cloned())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn test_ctx() -> TenantContext {
            TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: "test".into(),
            }
        }

        #[tokio::test]
        async fn consolidation_claim_wins_on_pending_row() {
            let storage = MockStorage::new();
            let ctx = test_ctx();
            let session_id = Uuid::new_v4();
            let expires_at = jiff::Timestamp::now()
                .checked_add(jiff::Span::new().minutes(5))
                .expect("timestamp arithmetic stays in range");

            storage
                .consolidation_request_upsert(&ctx, session_id)
                .await
                .unwrap();
            assert!(
                storage
                    .consolidation_request_claim(&ctx, session_id, "replica-a", expires_at)
                    .await
                    .unwrap()
            );

            let request = storage
                .consolidation_request_get(&ctx, session_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(request.state, ConsolidationRequestState::Leased);
            assert_eq!(request.lease_owner.as_deref(), Some("replica-a"));
            assert_eq!(request.lease_expires_at, Some(expires_at));
            assert_eq!(request.attempt_count, 1);
        }

        #[tokio::test]
        async fn consolidation_second_claim_loses() {
            let storage = MockStorage::new();
            let ctx = test_ctx();
            let session_id = Uuid::new_v4();
            let first_expires = jiff::Timestamp::now()
                .checked_add(jiff::Span::new().minutes(5))
                .expect("timestamp arithmetic stays in range");
            let second_expires = jiff::Timestamp::now()
                .checked_add(jiff::Span::new().minutes(10))
                .expect("timestamp arithmetic stays in range");

            storage
                .consolidation_request_upsert(&ctx, session_id)
                .await
                .unwrap();
            assert!(
                storage
                    .consolidation_request_claim(&ctx, session_id, "replica-a", first_expires)
                    .await
                    .unwrap()
            );
            assert!(
                !storage
                    .consolidation_request_claim(&ctx, session_id, "replica-b", second_expires)
                    .await
                    .unwrap()
            );

            let request = storage
                .consolidation_request_get(&ctx, session_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(request.lease_owner.as_deref(), Some("replica-a"));
            assert_eq!(request.lease_expires_at, Some(first_expires));
            assert_eq!(request.attempt_count, 1);
        }

        #[tokio::test]
        async fn consolidation_claim_wins_after_lease_expires() {
            let storage = MockStorage::new();
            let ctx = test_ctx();
            let session_id = Uuid::new_v4();
            let expired_at = jiff::Timestamp::now()
                .checked_sub(jiff::Span::new().minutes(1))
                .expect("timestamp arithmetic stays in range");
            let renewed_until = jiff::Timestamp::now()
                .checked_add(jiff::Span::new().minutes(5))
                .expect("timestamp arithmetic stays in range");

            storage
                .consolidation_request_upsert(&ctx, session_id)
                .await
                .unwrap();
            assert!(
                storage
                    .consolidation_request_claim(&ctx, session_id, "replica-a", expired_at)
                    .await
                    .unwrap()
            );
            assert!(
                storage
                    .consolidation_request_claim(&ctx, session_id, "replica-b", renewed_until)
                    .await
                    .unwrap()
            );

            let request = storage
                .consolidation_request_get(&ctx, session_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(request.lease_owner.as_deref(), Some("replica-b"));
            assert_eq!(request.lease_expires_at, Some(renewed_until));
            assert_eq!(request.attempt_count, 2);
        }

        #[tokio::test]
        async fn consolidation_renew_extends_lease() {
            let storage = MockStorage::new();
            let ctx = test_ctx();
            let session_id = Uuid::new_v4();
            let first_expires = jiff::Timestamp::now() + jiff::SignedDuration::from_mins(5);
            let extended_expires = jiff::Timestamp::now() + jiff::SignedDuration::from_mins(20);

            storage
                .consolidation_request_upsert(&ctx, session_id)
                .await
                .unwrap();
            storage
                .consolidation_request_claim(&ctx, session_id, "replica-a", first_expires)
                .await
                .unwrap();

            assert!(
                storage
                    .consolidation_request_renew(&ctx, session_id, "replica-a", extended_expires)
                    .await
                    .unwrap()
            );
            assert!(
                !storage
                    .consolidation_request_renew(&ctx, session_id, "replica-b", first_expires)
                    .await
                    .unwrap()
            );

            let request = storage
                .consolidation_request_get(&ctx, session_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(request.lease_owner.as_deref(), Some("replica-a"));
            assert_eq!(request.lease_expires_at, Some(extended_expires));
        }

        #[tokio::test]
        async fn consolidation_complete_releases_lease_and_writes_run() {
            let storage = MockStorage::new();
            let ctx = test_ctx();
            let session_id = Uuid::new_v4();

            storage
                .consolidation_request_upsert(&ctx, session_id)
                .await
                .unwrap();
            storage
                .consolidation_request_claim(
                    &ctx,
                    session_id,
                    "replica-a",
                    jiff::Timestamp::now()
                        .checked_add(jiff::Span::new().minutes(5))
                        .expect("timestamp arithmetic stays in range"),
                )
                .await
                .unwrap();
            storage
                .consolidation_request_complete(
                    &ctx,
                    session_id,
                    "replica-a",
                    ConsolidationResult {
                        status: "success".into(),
                        entities_processed: 7,
                        connections_created: 3,
                        error: None,
                    },
                )
                .await
                .unwrap();

            let request = storage
                .consolidation_request_get(&ctx, session_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(request.state, ConsolidationRequestState::Completed);
            assert_eq!(request.lease_owner, None);
            assert_eq!(request.lease_expires_at, None);
            assert!(request.completed_at.is_some());

            let run = storage
                .consolidation_run_get_latest(&ctx, session_id)
                .await
                .unwrap()
                .expect("completion should write a run");
            assert_eq!(run.status, "success");
            assert_eq!(run.lease_owner.as_deref(), Some("replica-a"));
            assert_eq!(run.entities_processed, 7);
            assert_eq!(run.connections_created, 3);
            assert!(run.finished_at.is_some());
        }

        #[tokio::test]
        async fn consolidation_list_pending_returns_stale_leased_rows() {
            let storage = MockStorage::new();
            let ctx = test_ctx();
            let stale_session = Uuid::new_v4();
            let fresh_session = Uuid::new_v4();
            let pending_session = Uuid::new_v4();

            storage
                .consolidation_request_upsert(&ctx, stale_session)
                .await
                .unwrap();
            storage
                .consolidation_request_claim(
                    &ctx,
                    stale_session,
                    "replica-a",
                    jiff::Timestamp::now()
                        .checked_sub(jiff::Span::new().minutes(1))
                        .expect("timestamp arithmetic stays in range"),
                )
                .await
                .unwrap();

            storage
                .consolidation_request_upsert(&ctx, fresh_session)
                .await
                .unwrap();
            storage
                .consolidation_request_claim(
                    &ctx,
                    fresh_session,
                    "replica-a",
                    jiff::Timestamp::now()
                        .checked_add(jiff::Span::new().minutes(5))
                        .expect("timestamp arithmetic stays in range"),
                )
                .await
                .unwrap();

            storage
                .consolidation_request_upsert(&ctx, pending_session)
                .await
                .unwrap();

            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let produce = storage.consolidation_request_stream_pending(ctx.clone(), tx);
            let consume = async {
                let mut seen = std::collections::HashSet::new();
                while let Some(item) = rx.recv().await {
                    seen.insert(item.unwrap());
                }
                seen
            };
            let (_, pending) = tokio::join!(produce, consume);
            assert!(pending.contains(&stale_session));
            assert!(pending.contains(&pending_session));
            assert!(!pending.contains(&fresh_session));
            assert_eq!(pending.len(), 2);
        }

        /// Every outstanding session is delivered — there is no limit to take
        /// a slice with.
        ///
        /// The previous `consolidation_request_list_pending(ctx, limit)` asked
        /// for N items, which forced a decision about WHICH N, which forced an
        /// ordering, which forced buffering the candidates to sort them. The
        /// limit manufactured the materialisation. With the whole set streamed
        /// there is no selection, so no ordering requirement, so nothing to
        /// buffer: rows flow from the driver page straight to the consumer.
        #[tokio::test]
        async fn consolidation_stream_delivers_every_outstanding_session() {
            let storage = MockStorage::default();
            let ctx = test_ctx();

            // Far more than any batch size the old code used (it took 64).
            let mut expected = std::collections::HashSet::new();
            let mut n = 0;
            while n < 200 {
                let session = Uuid::new_v4();
                storage
                    .consolidation_request_upsert(&ctx, session)
                    .await
                    .unwrap();
                expected.insert(session);
                n += 1;
            }

            // A small channel relative to the number of rows, so the producer
            // cannot finish without the consumer keeping up — backpressure,
            // not buffering.
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let produce = storage.consolidation_request_stream_pending(ctx.clone(), tx);
            let consume = async {
                let mut seen = std::collections::HashSet::new();
                while let Some(item) = rx.recv().await {
                    seen.insert(item.unwrap());
                }
                seen
            };
            let (_, seen) = tokio::join!(produce, consume);

            assert_eq!(
                seen, expected,
                "every outstanding session must be delivered, not a slice"
            );
        }

        /// A lease that has NOT expired is still owned by another replica and
        /// must not be handed out again; an expired one must be reclaimable.
        #[tokio::test]
        async fn consolidation_stream_yields_expired_leases_but_not_live_ones() {
            let storage = MockStorage::default();
            let ctx = test_ctx();

            let pending_session = Uuid::new_v4();
            let stale_session = Uuid::new_v4();
            let fresh_session = Uuid::new_v4();

            storage
                .consolidation_request_upsert(&ctx, pending_session)
                .await
                .unwrap();

            storage
                .consolidation_request_upsert(&ctx, stale_session)
                .await
                .unwrap();
            storage
                .consolidation_request_claim(
                    &ctx,
                    stale_session,
                    "replica-a",
                    jiff::Timestamp::now()
                        .checked_sub(jiff::Span::new().minutes(5))
                        .expect("timestamp arithmetic stays in range"),
                )
                .await
                .unwrap();

            storage
                .consolidation_request_upsert(&ctx, fresh_session)
                .await
                .unwrap();
            storage
                .consolidation_request_claim(
                    &ctx,
                    fresh_session,
                    "replica-a",
                    jiff::Timestamp::now()
                        .checked_add(jiff::Span::new().minutes(5))
                        .expect("timestamp arithmetic stays in range"),
                )
                .await
                .unwrap();

            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let produce = storage.consolidation_request_stream_pending(ctx.clone(), tx);
            let consume = async {
                let mut seen = std::collections::HashSet::new();
                while let Some(item) = rx.recv().await {
                    seen.insert(item.unwrap());
                }
                seen
            };
            let (_, seen) = tokio::join!(produce, consume);

            assert!(seen.contains(&pending_session), "pending must be delivered");
            assert!(
                seen.contains(&stale_session),
                "an expired lease must be reclaimable"
            );
            assert!(
                !seen.contains(&fresh_session),
                "a live lease belongs to another replica"
            );
            assert_eq!(seen.len(), 2);
        }

        /// The consumer decides when it has had enough — that is what replaces
        /// the limit. Dropping the receiver must stop the producer rather than
        /// leave it blocked forever trying to send into a closed channel.
        #[tokio::test]
        async fn consolidation_stream_stops_when_the_consumer_goes_away() {
            let storage = MockStorage::default();
            let ctx = test_ctx();

            let mut n = 0;
            while n < 50 {
                storage
                    .consolidation_request_upsert(&ctx, Uuid::new_v4())
                    .await
                    .unwrap();
                n += 1;
            }

            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            let produce = storage.consolidation_request_stream_pending(ctx.clone(), tx);
            let consume = async move {
                // Take one, then walk away.
                //
                // The drop must be EXPLICIT: `tokio::join!` holds both futures
                // until both finish, so `rx` would otherwise stay alive until
                // the producer completed — and the producer is precisely what
                // is waiting on it. Dropping here mid-poll is what releases it.
                let _first = rx.recv().await.expect("at least one item").unwrap();
                drop(rx);
            };

            // Must terminate promptly rather than block forever on send.
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(produce, consume)
            })
            .await
            .expect("producer must stop once the receiver is dropped");
        }

        #[tokio::test]
        async fn test_warmth_crud() {
            let storage = MockStorage::new();
            let ctx = TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: "test".into(),
            };
            let eid = Uuid::new_v4();
            let sid = Uuid::new_v4();

            // Initially empty
            assert!(storage.warmth_get(&ctx, eid).await.unwrap().is_none());

            // Boost creates entry
            storage.warmth_boost(&ctx, eid, 0.3, sid).await.unwrap();
            let entry = storage.warmth_get(&ctx, eid).await.unwrap().unwrap();
            assert!((entry.warmth - 0.3).abs() < f64::EPSILON);
            assert_eq!(entry.access_count, 1);

            // Second boost increments
            storage.warmth_boost(&ctx, eid, 0.3, sid).await.unwrap();
            let entry = storage.warmth_get(&ctx, eid).await.unwrap().unwrap();
            assert!((entry.warmth - 0.6).abs() < f64::EPSILON);
            assert_eq!(entry.access_count, 2);

            // List session
            let entries = storage.warmth_list_session(&ctx, sid).await.unwrap();
            assert_eq!(entries.len(), 1);
        }

        #[tokio::test]
        async fn test_warmth_decay() {
            let storage = MockStorage::new();
            let ctx = TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: "test".into(),
            };
            let sid = Uuid::new_v4();

            // Create entry with high warmth
            storage
                .warmth_boost(&ctx, Uuid::new_v4(), 5.0, sid)
                .await
                .unwrap();

            // Decay should reduce warmth but not prune
            let pruned = storage.warmth_decay_all(&ctx, sid, 10.0).await.unwrap();
            assert_eq!(pruned, 0); // 5.0 * exp(-0.1 * 10 * 1.0) ~ 1.84 > 0.01

            // Heavy decay should prune
            let pruned = storage.warmth_decay_all(&ctx, sid, 100.0).await.unwrap();
            assert_eq!(pruned, 1);
        }

        #[tokio::test]
        async fn test_rule_registry() {
            let storage = MockStorage::new();
            let ctx = TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: "test".into(),
            };

            let rule = RuleEntry {
                tenant_id: ctx.tenant_id,
                rule_id: "test_rule".into(),
                version: 1,
                name: "Test".into(),
                family: "test_family".into(),
                state: RuleState::Active,
                rule_body: "related(X, Y) :- co_occurs(X, Y).".into(),
                rule_weight: 1.0,
                incremental: false,
                created_at: jiff::Timestamp::now(),
                updated_at: jiff::Timestamp::now(),
            };
            storage.rule_put(&ctx, &rule).await.unwrap();

            let found = storage.rule_get(&ctx, "test_rule").await.unwrap();
            assert!(found.is_some());
            assert_eq!(found.unwrap().version, 1);

            let family = storage
                .rule_list_family(&ctx, "test_family", RuleState::Active)
                .await
                .unwrap();
            assert_eq!(family.len(), 1);
        }

        #[tokio::test]
        async fn test_derived_cache() {
            let storage = MockStorage::new();
            let ctx = TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: "test".into(),
            };

            let facts = vec![DerivedFact {
                src_id: "a".into(),
                pred: "related".into(),
                dst_id: "b".into(),
                confidence: 0.9,
                rule_id: "r1".into(),
                support_count: 1,
                provenance: vec![],
            }];

            // Miss
            assert!(
                storage
                    .derived_cache_get(&ctx, "key1")
                    .await
                    .unwrap()
                    .is_empty()
            );

            // Put + hit
            storage
                .derived_cache_put(&ctx, "key1", &facts)
                .await
                .unwrap();
            let cached = storage.derived_cache_get(&ctx, "key1").await.unwrap();
            assert_eq!(cached.len(), 1);

            // Clear by prefix
            storage.derived_cache_clear(&ctx, "key").await.unwrap();
            assert!(
                storage
                    .derived_cache_get(&ctx, "key1")
                    .await
                    .unwrap()
                    .is_empty()
            );
        }

        #[tokio::test]
        async fn test_provenance() {
            let storage = MockStorage::new();
            let ctx = TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: "test".into(),
            };

            let steps = vec![ProvenanceStep {
                parent_src: "a".into(),
                parent_pred: "co_occurs".into(),
                parent_dst: "b".into(),
                parent_kind: "base".into(),
            }];

            storage.provenance_put(&ctx, "edge1", &steps).await.unwrap();
            let got = storage.provenance_get(&ctx, "edge1").await.unwrap();
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].parent_pred, "co_occurs");
        }

        #[tokio::test]
        async fn test_heat_telemetry() {
            let storage = MockStorage::new();
            let ctx = TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: "test".into(),
            };

            storage
                .heat_record(&ctx, "co_occurs", true, Some(50))
                .await
                .unwrap();
            storage
                .heat_record(&ctx, "co_occurs", true, Some(30))
                .await
                .unwrap();
            storage
                .heat_record(&ctx, "co_occurs", false, Some(10))
                .await
                .unwrap();

            let (hits, compute) = storage.heat_get(&ctx, "co_occurs", 7).await.unwrap();
            assert_eq!(hits, 2);
            assert_eq!(compute, 90);
        }

        #[tokio::test]
        async fn test_materialized_edge_crud() {
            use crate::types::MaterializedEdge;

            let storage = MockStorage::new();
            let ctx = TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: "test".into(),
            };

            let edge = MaterializedEdge {
                tenant_id: ctx.tenant_id,
                src_id: "entity_a".into(),
                shard: 0,
                pred: "related_to".into(),
                dst_id: "entity_b".into(),
                rule_id: "r1".into(),
                support_count: 2,
                confidence: 0.85,
                batch_id: "batch_001".into(),
                materialized_at: jiff::Timestamp::now(),
            };

            // Initially empty
            let results = storage
                .materialized_edges_by_src(&ctx, "entity_a", None)
                .await
                .unwrap();
            assert!(results.is_empty());

            // Put + query by src
            storage.materialized_edge_put(&ctx, &edge).await.unwrap();
            let results = storage
                .materialized_edges_by_src(&ctx, "entity_a", None)
                .await
                .unwrap();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].dst_id, "entity_b");

            // Query by src + pred filter
            let results = storage
                .materialized_edges_by_src(&ctx, "entity_a", Some("related_to"))
                .await
                .unwrap();
            assert_eq!(results.len(), 1);
            let results = storage
                .materialized_edges_by_src(&ctx, "entity_a", Some("other_pred"))
                .await
                .unwrap();
            assert!(results.is_empty());

            // Query by pred
            let results = storage
                .materialized_edges_by_pred(&ctx, "related_to")
                .await
                .unwrap();
            assert_eq!(results.len(), 1);

            // Clear
            storage
                .materialized_edges_clear(&ctx, "related_to")
                .await
                .unwrap();
            let results = storage
                .materialized_edges_by_pred(&ctx, "related_to")
                .await
                .unwrap();
            assert!(results.is_empty());
        }

        #[tokio::test]
        async fn test_promoted_predicate_crud() {
            use crate::types::{PromotedPredicate, PromotionStatus};

            let storage = MockStorage::new();
            let ctx = TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: "test".into(),
            };

            // Initially empty
            let result = storage
                .promoted_predicate_get(&ctx, "related_to")
                .await
                .unwrap();
            assert!(result.is_none());

            let entry = PromotedPredicate {
                tenant_id: ctx.tenant_id,
                pred: "related_to".into(),
                promotion_score: 1500.0,
                estimated_rows: 500,
                materialized_at: None,
                batch_id: None,
                status: PromotionStatus::Candidate,
            };

            // Put + get
            storage.promoted_predicate_put(&ctx, &entry).await.unwrap();
            let result = storage
                .promoted_predicate_get(&ctx, "related_to")
                .await
                .unwrap();
            assert!(result.is_some());
            assert_eq!(result.unwrap().status, PromotionStatus::Candidate);

            // List
            let list = storage.promoted_predicate_list(&ctx).await.unwrap();
            assert_eq!(list.len(), 1);

            // Upsert (update status)
            let updated = PromotedPredicate {
                status: PromotionStatus::Promoted,
                materialized_at: Some(jiff::Timestamp::now()),
                batch_id: Some("batch_001".into()),
                ..entry.clone()
            };
            storage
                .promoted_predicate_put(&ctx, &updated)
                .await
                .unwrap();
            let list = storage.promoted_predicate_list(&ctx).await.unwrap();
            assert_eq!(list.len(), 1);
            assert_eq!(list[0].status, PromotionStatus::Promoted);
            assert!(list[0].batch_id.is_some());
        }

        // --- entity_find_by_exact_name ---
        //
        // Regression for bug-ingest-skill-bulk-nondeterminism: the phonetic
        // scan did substring/type-blind matching, which meant
        // `ingest_skill` could allocate a duplicate entity_id when the
        // existing row's name collided with another entity type or when
        // the scan's filtering view was stale. The exact-name path takes
        // `entity_type` as part of the key so no tag/skill crosstalk can
        // happen, and keeps the lookup to a single logical row.
        async fn put_named_entity(
            storage: &MockStorage,
            ctx: &TenantContext,
            session_id: Uuid,
            name: &str,
            entity_type: &str,
        ) -> Uuid {
            let entity_id = Uuid::new_v4();
            let entry = EntityEntry {
                tenant_id: ctx.tenant_id,
                entity_id,
                session_id,
                entity_name: name.into(),
                entity_type: entity_type.into(),
                source_fold_id: None,
                context_snippet: String::new(),
                entity_embedding: None,
                confidence: 1.0,
                state: crate::types::MemoryState::default(),
                created_at: jiff::Timestamp::now(),
                description: None,
                description_embedding: None,
                tags: Vec::new(),
                properties: serde_json::json!({}),
                content_hash: None,
                updated_at: None,
                scope: crate::types::EntityScope::Global,
                ingested_by_session: None,
            };
            storage.entity_put(ctx, &entry).await.unwrap();
            entity_id
        }

        #[tokio::test]
        async fn entity_find_by_exact_name_returns_hit() {
            let storage = MockStorage::new();
            let ctx = TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: "test".into(),
            };
            let session_id = Uuid::new_v4();
            let id = put_named_entity(&storage, &ctx, session_id, "tdd", "skill").await;

            let found = storage
                .entity_find_by_exact_name(&ctx, session_id, "tdd", "skill")
                .await
                .unwrap()
                .expect("skill must be returned");
            assert_eq!(found.entity_id, id);
        }

        #[tokio::test]
        async fn entity_find_by_exact_name_returns_none_on_miss() {
            let storage = MockStorage::new();
            let ctx = TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: "test".into(),
            };
            let session_id = Uuid::new_v4();
            let found = storage
                .entity_find_by_exact_name(&ctx, session_id, "never-ingested", "skill")
                .await
                .unwrap();
            assert!(found.is_none());
        }

        #[tokio::test]
        async fn entity_find_by_exact_name_filters_by_entity_type() {
            // Same name, two types. Exact lookup must not cross types;
            // otherwise the skill/tag auto-created by ingest_skill can be
            // confused for the skill itself.
            let storage = MockStorage::new();
            let ctx = TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: "test".into(),
            };
            let session_id = Uuid::new_v4();
            let tag_id = put_named_entity(&storage, &ctx, session_id, "refactor", "tag").await;
            let skill_id = put_named_entity(&storage, &ctx, session_id, "refactor", "skill").await;

            let as_skill = storage
                .entity_find_by_exact_name(&ctx, session_id, "refactor", "skill")
                .await
                .unwrap()
                .expect("skill row");
            let as_tag = storage
                .entity_find_by_exact_name(&ctx, session_id, "refactor", "tag")
                .await
                .unwrap()
                .expect("tag row");
            assert_eq!(as_skill.entity_id, skill_id);
            assert_eq!(as_tag.entity_id, tag_id);
        }

        #[tokio::test]
        async fn entity_find_by_exact_name_ignores_substring_matches() {
            // Phonetic scan matched on substring, which could return the
            // wrong entity under bulk load. Exact match must be exact.
            let storage = MockStorage::new();
            let ctx = TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: "test".into(),
            };
            let session_id = Uuid::new_v4();
            put_named_entity(&storage, &ctx, session_id, "tdd-extended", "skill").await;

            let miss = storage
                .entity_find_by_exact_name(&ctx, session_id, "tdd", "skill")
                .await
                .unwrap();
            assert!(miss.is_none(), "substring match must not count as exact");
        }
    }
}
