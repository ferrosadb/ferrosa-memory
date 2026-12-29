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
use crate::shared_copies::{NoteShareRow, Page, PageCursor};
use crate::types::{
    AliasEntry, ApprovalEntry, AuditEntry, ConfidenceScore, ConsolidationRequest,
    ConsolidationResult, ConsolidationRun, DerivedFact, DocumentChunk, EntityEntry,
    EntityListQuery, EntityListScope, EntityTypeStateCount, FeedbackOutcome, FoldEntry,
    FoldSummary, ForgetJournalEntry, ItemLocation, MaterializedEdge, MemoEntry, MemoryState,
    PlanNode, PlanStatus, PromotedPredicate, ProvenanceStep, RetractionRecord, RuleEntry,
    RuleState, SessionTask, SessionTaskAlias, SessionTaskEvent, SessionTaskFocusEntry,
    SessionTaskPolicy, SessionTaskStatus, TemporalEvent, TenantContext, ToolUsageRow, TypedEdge,
    WarmthEntry,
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

/// What the bounded lexical fallback may spend on one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextScanBudget {
    /// Most rows to read from the session partition.
    pub max_rows: usize,
    /// Stop reading at this instant, even mid-page.
    pub deadline: tokio::time::Instant,
}

/// Why a fallback scan stopped before it had read the whole session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextScanStop {
    RowBudget,
    Deadline,
}

/// Outcome of a bounded enumeration of one tenant's entity partitions.
#[derive(Debug, Default, Clone)]
pub struct SessionPartitionScan {
    /// Session ids this tenant has entity rows under.
    pub sessions: std::collections::BTreeSet<Uuid>,
    /// Partition keys read: the cost of the scan.
    pub partitions_scanned: usize,
    /// `Some` when the scan stopped on its budget with partitions unread.
    pub stopped: Option<TextScanStop>,
}

/// Outcome of a bounded lexical fallback scan of one session.
#[derive(Debug, Default)]
pub struct TextScan {
    /// Retrievable entities whose name or snippet contains a query token.
    pub hits: Vec<EntityEntry>,
    /// Rows read, matching or not.
    pub rows_scanned: usize,
    /// `Some` when the scan stopped on its budget with rows left unread.
    /// Reaching `cap` hits is not a stop: the scan found what it was for.
    pub stopped: Option<TextScanStop>,
}

/// Scan a session's rows for query tokens within a budget.
///
/// Reads `rows` in order and keeps retrievable entities matching a token,
/// stopping at the first of: `cap` hits (done, not truncated), the end of the
/// rows (done), `budget.max_rows` rows read with more remaining (truncated),
/// or `budget.deadline` (truncated; enforced while a page is still being
/// fetched, not only between rows). A row that fails to read fails the scan.
///
/// Used by every [`Storage::entity_text_scan_bounded`], so the CQL backend's
/// paged scan and the default whole-session scan stop by the same rules.
pub async fn scan_rows_for_text<R>(
    rows: R,
    tokens: &[String],
    cap: usize,
    budget: TextScanBudget,
) -> anyhow::Result<TextScan>
where
    R: futures_util::Stream<Item = anyhow::Result<EntityEntry>>,
{
    use futures_util::StreamExt;
    let mut rows = std::pin::pin!(rows);
    let mut scan = TextScan::default();
    if tokens.is_empty() || cap == 0 {
        return Ok(scan);
    }
    // Bounded by max_rows: each pass reads one row or returns.
    loop {
        let next = match tokio::time::timeout_at(budget.deadline, rows.next()).await {
            Ok(next) => next,
            Err(_) => {
                scan.stopped = Some(TextScanStop::Deadline);
                return Ok(scan);
            }
        };
        let Some(entry) = next else {
            return Ok(scan);
        };
        if scan.rows_scanned >= budget.max_rows {
            // A row exists past the budget: the session was not read in full.
            scan.stopped = Some(TextScanStop::RowBudget);
            return Ok(scan);
        }
        let entry = entry?;
        scan.rows_scanned += 1;
        if entry.state.is_retrievable() && entity_matches_query_tokens(&entry, tokens) {
            scan.hits.push(entry);
            if scan.hits.len() >= cap {
                return Ok(scan);
            }
        }
    }
}

#[cfg(test)]
mod text_scan_tests {
    use super::*;
    use futures_util::StreamExt;
    use std::time::Duration;

    fn row(name: &str, snippet: &str) -> anyhow::Result<EntityEntry> {
        Ok(EntityEntry {
            entity_id: Uuid::new_v4(),
            entity_name: name.into(),
            context_snippet: snippet.into(),
            state: crate::types::MemoryState::Active,
            ..Default::default()
        })
    }

    fn budget(max_rows: usize) -> TextScanBudget {
        TextScanBudget {
            max_rows,
            deadline: tokio::time::Instant::now() + Duration::from_secs(3600),
        }
    }

    fn tokens() -> Vec<String> {
        lexical_query_tokens("quartz lattice")
    }

    #[tokio::test]
    async fn scan_stops_reading_once_it_has_cap_matches() {
        let rows = futures_util::stream::iter(
            (0..10_000).map(|i| row("n", if i % 10 == 0 { "quartz" } else { "other" })),
        );
        let scan = scan_rows_for_text(rows, &tokens(), 3, budget(100_000))
            .await
            .unwrap();
        assert_eq!(scan.hits.len(), 3);
        assert_eq!(
            scan.rows_scanned, 21,
            "the third match is row 20; nothing after it should be read"
        );
        assert_eq!(scan.stopped, None, "finding cap matches is not truncation");
    }

    #[tokio::test]
    async fn scan_stops_at_its_row_budget_and_says_so() {
        let rows = futures_util::stream::iter(
            (0..10_000).map(|i| row("n", if i == 9_999 { "quartz" } else { "other" })),
        );
        let scan = scan_rows_for_text(rows, &tokens(), 3, budget(500))
            .await
            .unwrap();
        assert_eq!(scan.rows_scanned, 500);
        assert!(scan.hits.is_empty());
        assert_eq!(scan.stopped, Some(TextScanStop::RowBudget));
    }

    #[tokio::test]
    async fn scan_that_reads_the_whole_session_is_not_truncated() {
        let rows = futures_util::stream::iter((0..50).map(|_| row("n", "other")));
        let scan = scan_rows_for_text(rows, &tokens(), 3, budget(50))
            .await
            .unwrap();
        assert_eq!(scan.rows_scanned, 50);
        assert_eq!(
            scan.stopped, None,
            "a session of exactly max_rows rows was read in full"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn scan_stops_at_its_deadline_even_while_a_page_is_blocked() {
        let first_page = futures_util::stream::iter((0..5).map(|_| row("n", "other")));
        let blocked_page = futures_util::stream::once(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            row("n", "quartz")
        });
        let started = tokio::time::Instant::now();
        let scan = scan_rows_for_text(
            first_page.chain(blocked_page),
            &tokens(),
            3,
            TextScanBudget {
                max_rows: 100_000,
                deadline: started + Duration::from_millis(1_500),
            },
        )
        .await
        .unwrap();
        assert_eq!(started.elapsed(), Duration::from_millis(1_500));
        assert_eq!(scan.rows_scanned, 5);
        assert_eq!(scan.stopped, Some(TextScanStop::Deadline));
    }

    #[tokio::test]
    async fn scan_skips_retracted_rows_and_propagates_read_errors() {
        let mut retracted = row("quartz", "quartz").unwrap();
        retracted.state = crate::types::MemoryState::Unavailable;
        let rows = futures_util::stream::iter(vec![Ok(retracted), row("n", "lattice")]);
        let scan = scan_rows_for_text(rows, &tokens(), 3, budget(10))
            .await
            .unwrap();
        assert_eq!(scan.hits.len(), 1);
        assert_eq!(scan.hits[0].context_snippet, "lattice");

        let failing = futures_util::stream::iter(vec![
            row("n", "other"),
            Err(anyhow::anyhow!("page read failed")),
        ]);
        let err = scan_rows_for_text(failing, &tokens(), 3, budget(10))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("page read failed"));
    }
}

/// An edge-count sample used in stats responses.
///
/// `count` is absent until a first refresh succeeds. `as_of` records when a
/// sample completed; `stale` and `refreshing` describe cache freshness and
/// refresh state. This type contains no tenant or session identity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[doc(hidden)]
pub struct EdgeCountSnapshot {
    pub count: Option<usize>,
    pub as_of: Option<std::time::SystemTime>,
    pub stale: bool,
    pub refreshing: bool,
}

/// A retrieval hit paired with the source's native relevance score.
///
/// The score is used to order candidates within that source before RRF; it is
/// not the final fused `SearchResult.score` scale.
#[derive(Debug, Clone)]
pub struct Scored<T> {
    pub item: T,
    pub score: f64,
}

impl<T> Scored<T> {
    pub fn new(item: T, score: f64) -> Self {
        Self { item, score }
    }
}

/// Report a failed read to the reader of its stream. A reader that has left
/// cannot be told, so the error is logged instead.
pub(crate) async fn send_stream_error<T>(
    tx: &tokio::sync::mpsc::Sender<anyhow::Result<T>>,
    error: anyhow::Error,
) {
    if let Err(unsent) = tx.send(Err(error)).await
        && let Err(error) = unsent.0
    {
        tracing::warn!(error = %format!("{error:#}"), "a stream's reader left before its read failed");
    }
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

    /// Whether the engine is known to lack `fts_score()` (ferrosa older than
    /// 0.40), so the scored full-text legs are answering from the unscored
    /// fallback. `hybrid_search` reports it in `retrieval_notes`. Only the CQL
    /// backend can be in this state; the default is `false`.
    fn fts_score_unavailable(&self) -> impl std::future::Future<Output = bool> + Send {
        async { false }
    }

    /// Scored form of [`Storage::entity_find_content_fts`]. The default
    /// preserves the unscored method's order with rank-derived scores; the CQL
    /// backend overrides this with native BM25 scores.
    fn entity_find_content_fts_scored(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<Scored<EntityEntry>>>> + Send {
        async move {
            Ok(self
                .entity_find_content_fts(ctx, session_id, query, k)
                .await?
                .into_iter()
                .enumerate()
                .map(|(rank, item)| Scored::new(item, 1.0 / (rank as f64 + 1.0)))
                .collect())
        }
    }

    /// Bounded lexical fallback: a session's entities whose name or context
    /// snippet contains a query token.
    ///
    /// This exists so stored text stays reachable when the native content
    /// index is missing, rebuilding or failing, or when no indexed leg found
    /// anything. It is NOT a general retrieval path: `hybrid_search` calls it
    /// only in those cases and labels the results `entity_store_fallback`.
    ///
    /// Stops by the rules of [`scan_rows_for_text`]: `cap` hits, or `budget`
    /// (rows read, wall clock), reporting a budget stop in
    /// [`TextScan::stopped`] so the caller can disclose it.
    ///
    /// The default composes [`Storage::entity_list_session`], which loads the
    /// whole session before the budget applies; fine for small in-memory
    /// stores. The CQL backend overrides it with a paged scan of only the
    /// columns the match needs.
    fn entity_text_scan_bounded(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        cap: usize,
        budget: TextScanBudget,
    ) -> impl std::future::Future<Output = anyhow::Result<TextScan>> + Send {
        async move {
            let tokens = lexical_query_tokens(query);
            if tokens.is_empty() || cap == 0 {
                return Ok(TextScan::default());
            }
            let rows = self.entity_list_session(ctx, session_id).await?;
            scan_rows_for_text(
                futures_util::stream::iter(rows.into_iter().map(Ok)),
                &tokens,
                cap,
                budget,
            )
            .await
        }
    }

    /// This tenant's entity partitions — the distinct session ids its
    /// entity rows live under — reading one entry per PARTITION rather than
    /// one per entity row, and reporting the set so far to `progress` every
    /// `progress_every` partitions.
    ///
    /// Used to find partitions earlier server processes stranded
    /// ([`crate::legacy_sessions`]). The CQL backend reads `SELECT DISTINCT`
    /// over the full partition key, filtered to the tenant. The default derives the set from
    /// [`Storage::entity_list_all`], which is per row: fine for in-memory
    /// stores only.
    fn entity_session_partitions(
        &self,
        ctx: &TenantContext,
        budget: TextScanBudget,
        progress_every: usize,
        progress: &mut (dyn FnMut(&SessionPartitionScan) + Send),
    ) -> impl std::future::Future<Output = anyhow::Result<SessionPartitionScan>> + Send {
        async move {
            anyhow::ensure!(progress_every > 0, "progress_every must be positive");
            let mut scan = SessionPartitionScan::default();
            let partitions: std::collections::BTreeSet<Uuid> = self
                .entity_list_all(ctx)
                .await?
                .into_iter()
                .filter(|entry| entry.tenant_id == ctx.tenant_id)
                .map(|entry| entry.session_id)
                .collect();
            for session_id in partitions {
                if scan.partitions_scanned >= budget.max_rows {
                    scan.stopped = Some(TextScanStop::RowBudget);
                    break;
                }
                scan.partitions_scanned += 1;
                scan.sessions.insert(session_id);
                if scan.partitions_scanned % progress_every == 0 {
                    progress(&scan);
                }
            }
            Ok(scan)
        }
    }

    /// Exact `(entity_name, entity_type)` lookup inside a session. Returns
    /// the fully-populated entity or `None`. Used as the idempotency key for
    /// by-name writers like `ingest_skill`: a substring/fuzzy scan cannot
    /// distinguish a skill from a like-named tag and must not be used to
    /// decide create-vs-update.
    ///
    /// A forgotten entry is returned only when no other has the name; check its
    /// state before writing to it.
    fn entity_find_by_exact_name(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        name: &str,
        entity_type: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<EntityEntry>>> + Send;

    /// Exact `(entity_name, entity_type)` lookup across every session in the
    /// tenant. Used for conservative cross-session duplicate suppression. A
    /// forgotten entry is returned only when no other has the name.
    fn entity_find_by_exact_name_any_session(
        &self,
        ctx: &TenantContext,
        name: &str,
        entity_type: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<EntityEntry>>> + Send {
        async move {
            Ok(self
                .entity_list_all(ctx)
                .await?
                .into_iter()
                .filter(|entry| {
                    entry.tenant_id == ctx.tenant_id
                        && entry.entity_name == name
                        && entry.entity_type == entity_type
                })
                .min_by_key(|entry| !entry.state.is_retrievable()))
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

    /// Dashboard only. Quotas and session-scoped reads require live counts.
    fn stats_entity_count(
        &self,
        ctx: &TenantContext,
    ) -> impl std::future::Future<Output = crate::stats_health::CountOutcome> + Send {
        async move {
            let query = EntityListQuery {
                session_id: Uuid::nil(),
                entity_type: None,
                filters: serde_json::Map::new(),
                scope: crate::types::EntityListScope::All,
                limit: 0,
            };
            crate::stats_health::classify_count(self.entity_count_matching(ctx, query).await)
        }
    }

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

    /// Optional fingerprint of the visible turn and passage rows. None disables retention.
    fn turn_revision(
        &self,
        _ctx: &TenantContext,
        _session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<[u8; 32]>>> + Send {
        async { Ok(None) }
    }

    /// List all entities for a session (for consolidation).
    fn entity_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<EntityEntry>>> + Send;

    /// List every entity in a session, including internal/unavailable rows.
    ///
    /// `entity_list_session` deliberately hides `Unavailable` rows because it
    /// serves recall. Internal bookkeeping (checkpoints, dream run stats) needs
    /// the same partition without that filter. The default is correct for
    /// in-memory backends; CQL overrides it with a paged query.
    fn entity_list_session_all_states(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<EntityEntry>>> + Send {
        async move {
            Ok(self
                .entity_list_all(ctx)
                .await?
                .into_iter()
                .filter(|entry| entry.session_id == session_id)
                .collect())
        }
    }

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

    /// Retrieve board tasks whose own fields answer `query`, best first.
    ///
    /// `agent_memory.tasks` is forge-owned and carries no embedding column and
    /// no ANN or native-FTS index, so the vector legs that serve the entity and
    /// document corpus cannot serve the board. What it has is one tenant
    /// partition that is cheap to read whole, which makes this a lexical leg
    /// scored by [`crate::task_board_search`] — the same fold-and-coverage
    /// analysis the fused reranker applies to every other candidate. An
    /// implementation whose cluster has no board table returns an empty list
    /// rather than an error: the table is optional.
    fn search_task_board(
        &self,
        ctx: &TenantContext,
        query: &str,
        k: usize,
    ) -> impl std::future::Future<
        Output = anyhow::Result<Vec<crate::task_board_search::TaskBoardHit>>,
    > + Send;

    /// One board task by the board's own id (`t_…`): a single-row read of the
    /// board partition. `None` when the board has no such task; an error when
    /// the board cannot be read.
    fn board_task_get(
        &self,
        ctx: &TenantContext,
        task_id: &str,
    ) -> impl std::future::Future<
        Output = anyhow::Result<Option<crate::task_board_search::BoardTask>>,
    > + Send;

    /// Upsert an extracted entity proposal. Idempotent by `proposal_id`, which is
    /// derived from the evidence, so re-running extraction does not duplicate or
    /// re-open a decided item. Implementations must call [`preserve_decision`].
    fn proposal_put(
        &self,
        ctx: &TenantContext,
        proposal: &crate::types::EntityProposal,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Read one proposal, so a write can carry forward an existing decision.
    fn proposal_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        proposal_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<crate::types::EntityProposal>>> + Send;

    /// List proposals for a session, optionally filtered by status.
    fn proposal_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        status: Option<&str>,
        limit: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<crate::types::EntityProposal>>> + Send;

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

    // --- Item locator ---

    /// Every (session, table) `item_id` is stored under in this tenant, read
    /// from the item locator in a single partition. Empty when the id is
    /// unknown. This is what lets a caller holding only an id — from `search`,
    /// from `fmem search` — read the item without knowing its session.
    fn item_locate(
        &self,
        ctx: &TenantContext,
        item_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<ItemLocation>>> + Send;

    /// Whether an entity is stored at exactly this key, retracted or not. Unlike
    /// [`Self::entity_get_by_id`], a row too incomplete to be read as an entity
    /// counts: what is left of it is still the user's. A row that holds none of
    /// the entity's text does not. A late update to a deleted entity leaves such
    /// a row behind.
    fn entity_row_exists(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<bool>> + Send;

    /// Whether every entity row has its locator row, so that no location means
    /// no entity. False until the backfill of rows older than the locator has
    /// completed.
    fn entity_locator_complete(
        &self,
    ) -> impl std::future::Future<Output = anyhow::Result<bool>> + Send;

    // --- Document chunk retrieval plane ---

    /// Store one semantic document chunk plus its retrieval indexes.
    fn document_chunk_put(
        &self,
        ctx: &TenantContext,
        chunk: &DocumentChunk,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Stream chunk keys. Production uses a paged session cursor. The
    /// compatibility implementation is for in-memory test stores.
    fn document_chunk_id_stream(
        &self,
        ctx: TenantContext,
        session: Uuid,
        document: Uuid,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<Uuid>>>,
    ) -> impl std::future::Future<Output = ()> + Send {
        async move {
            match self
                .document_chunk_ids_for_document(&ctx, session, document)
                .await
            {
                Ok(ids) => {
                    for page in ids.chunks(128) {
                        if tx.send(Ok(page.to_vec())).await.is_err() {
                            break;
                        }
                    }
                }
                Err(e) => {
                    send_stream_error(&tx, e).await;
                }
            }
        }
    }

    /// Ids of one document's chunks in a session. Reads ids only, over a
    /// paged cursor on the session partition.
    fn document_chunk_ids_for_document(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        document_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<Uuid>>> + Send;

    /// Delete one chunk with its lexical and phonetic term rows and its
    /// locator. Deleting a chunk that does not exist is not an error.
    fn document_chunk_delete(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        chunk_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Get a document chunk by ID.
    fn document_chunk_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        chunk_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<DocumentChunk>>> + Send;

    /// Set one stored chunk's vector and nothing else: no other column and
    /// no term row is rewritten, so a chunk the writer has since grown keeps
    /// its newer content.
    fn document_chunk_set_embedding(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        chunk_id: Uuid,
        embedding: &[f32],
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Search document chunks by lexical/BM25-style term index.
    fn document_chunk_search_bm25(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<DocumentChunk>>> + Send;

    /// Scored form of [`Storage::document_chunk_search_bm25`]. The default
    /// preserves the unscored method's order; the CQL backend overrides this
    /// with native BM25 scores.
    fn document_chunk_search_bm25_scored(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<Scored<DocumentChunk>>>> + Send {
        async move {
            Ok(self
                .document_chunk_search_bm25(ctx, session_id, query, k)
                .await?
                .into_iter()
                .enumerate()
                .map(|(rank, item)| Scored::new(item, 1.0 / (rank as f64 + 1.0)))
                .collect())
        }
    }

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

    // --- Monitored folders (crate::folder_monitor) ---

    /// Store one row of a monitored folder in `document_chunks`, replacing the
    /// row with the same id. A vector already stored stays when `row` has none.
    ///
    /// `locatable` rows are items: `get` finds them by id. The folder's own
    /// bookkeeping rows are not.
    fn folder_row_put(
        &self,
        ctx: &TenantContext,
        row: &DocumentChunk,
        locatable: bool,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Delete one row of a monitored folder. Deleting an absent row succeeds.
    fn folder_row_delete(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        row_id: Uuid,
        locatable: bool,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// One page of a folder partition, without vectors.
    fn folder_rows_page(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        cursor: Option<PageCursor>,
    ) -> impl std::future::Future<Output = anyhow::Result<Page<DocumentChunk>>> + Send;

    /// The `k` rows of a folder partition whose text best matches ANY telling
    /// word of `query`, best first, without vectors.
    fn folder_text_search(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<DocumentChunk>>> + Send;

    /// The `k` rows of a folder partition nearest to `embedding`, nearest
    /// first, without vectors.
    fn folder_vector_search(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        embedding: &[f32],
        k: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<DocumentChunk>>> + Send;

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

    /// The ids of one session's folds: a single-partition read, ids only, since
    /// a consolidation fold carries its whole session's text.
    fn fold_ids_in_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<Uuid>>> + Send;

    /// Empty a fold: its trajectory, summary and embedding go, and it is
    /// `active` again so a later consolidation may fill it. The row stays, so
    /// the edges and child folds that name it still resolve.
    fn fold_clear(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        fold_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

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
    /// The session an entity actually lives in, or `None` if the tenant has
    /// no such entity. Stored in several, the tenant's global one wins; a row
    /// without a name, such as an old edge left behind, never wins over the
    /// entity itself.
    ///
    /// `entity_get_by_id` needs the session because it is the partition key,
    /// and a caller holding only an id cannot supply it. Every path that had
    /// this problem solved it privately — `entity_update_state` does the scan
    /// inline — which is why `forget` could propose a candidate and then fail
    /// to resolve the very id it proposed.
    fn entity_find_session(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<Uuid>>> + Send;

    /// Set an entity's state. `session_id` is the partition key and must be
    /// the session the entity actually lives in — see [`Self::entity_find_session`]
    /// if the caller genuinely has only an id.
    fn entity_update_state(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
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

    /// Insert a journal entry only if no row exists at its key
    /// (`tenant_id`, `created_at`, `forget_id`): `INSERT ... IF NOT EXISTS`.
    /// Returns whether this call wrote it. This is how a forget token is
    /// spent: the row is keyed by the token, so a second confirm finds it.
    fn forget_journal_insert_if_absent(
        &self,
        ctx: &TenantContext,
        entry: &ForgetJournalEntry,
    ) -> impl std::future::Future<Output = anyhow::Result<bool>> + Send;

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

    /// Take or renew the lease on a journal row: set `lease_version` to
    /// `next_version` and `lease_expires_at` to `expires_at`, only if
    /// `lease_version` still holds `observed` (`UPDATE ... IF lease_version =
    /// ?`; `None` matches a row from before the lease). Returns whether this
    /// call won. A row that does not exist is not claimed. The forget workflow
    /// uses this so one actor at a time works a journal (see `forget`'s module
    /// docs).
    fn forget_journal_claim(
        &self,
        ctx: &TenantContext,
        created_at: jiff::Timestamp,
        forget_id: Uuid,
        observed: Option<i32>,
        next_version: i32,
        expires_at: jiff::Timestamp,
    ) -> impl std::future::Future<Output = anyhow::Result<bool>> + Send;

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

    /// One page of the tenant's whole journal, finished forgets included.
    fn forget_journal_page(
        &self,
        ctx: &TenantContext,
        cursor: Option<PageCursor>,
    ) -> impl std::future::Future<Output = anyhow::Result<Page<ForgetJournalEntry>>> + Send;

    /// The tenants whose journal has a hard forget that is not finished,
    /// registered or not.
    fn unfinished_hard_forget_tenants(
        &self,
    ) -> impl std::future::Future<Output = anyhow::Result<std::collections::BTreeSet<Uuid>>> + Send;

    // --- Stored note shares (the feature is gone, its rows are not) ---

    /// One page of every tenant's stored note shares, ids only. A keyspace
    /// without the table has none, which is an empty page; any other failure
    /// is an error.
    fn note_share_page(
        &self,
        cursor: Option<PageCursor>,
    ) -> impl std::future::Future<Output = anyhow::Result<Page<NoteShareRow>>> + Send;

    /// Delete one stored note share, and fail unless its text is gone.
    fn note_share_delete(
        &self,
        share_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    // --- Temporal event operations (Sprint 3) ---

    /// Store a temporal event.
    fn temporal_put(
        &self,
        ctx: &TenantContext,
        event: &TemporalEvent,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Store a temporal event unless one with its key exists. Returns the
    /// `valid_until` of the one that is stored now, so callers that race to
    /// store it go on with the same time.
    fn temporal_put_if_absent(
        &self,
        ctx: &TenantContext,
        event: &TemporalEvent,
    ) -> impl std::future::Future<Output = anyhow::Result<Option<jiff::Timestamp>>> + Send;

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

    /// The tenant's feedback on `query_ids` in one session, recorded at or
    /// after `since`. Reads one tenant partition from `since` on and keeps
    /// only the matching rows.
    fn feedback_for_queries(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        since: jiff::Timestamp,
        query_ids: &std::collections::HashSet<Uuid>,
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

    /// Decay the tenant's CO_OCCURS edge weights by `factor` per `period_secs`
    /// of time since each edge was last reinforced or decayed, and record
    /// `as_of` as its decay time (see
    /// [`crate::graph::decayed_co_occurs_strength`]). Decays compose, so
    /// overlapping consolidation runs decay an edge once, not once per run.
    /// Returns the number of edges decayed.
    fn edge_decay_weights(
        &self,
        ctx: &TenantContext,
        factor: f64,
        period_secs: u64,
        as_of: jiff::Timestamp,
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

    /// Return the latest inexpensive graph-count snapshot for stats callers.
    /// Backends with slow exact counts should override this and refresh in the
    /// background; `as_of` makes any cached result's age explicit. A failed
    /// count is unknown (`None`), never a fabricated zero.
    fn stats_edge_count_snapshot(
        &self,
        ctx: &TenantContext,
        session_id: Option<Uuid>,
    ) -> impl std::future::Future<Output = EdgeCountSnapshot> + Send {
        async move {
            let result = if let Some(session_id) = session_id {
                async {
                    let legacy = self.edge_list_session(ctx, session_id).await?.len();
                    let typed = self.typed_edge_list_session(ctx, session_id).await?.len();
                    let temporal = self.temporal_edge_count(ctx, Some(session_id)).await?;
                    Ok::<_, anyhow::Error>(legacy + typed + temporal)
                }
                .await
            } else {
                self.edge_count(ctx).await
            };
            match result {
                Ok(count) => EdgeCountSnapshot {
                    count: Some(count),
                    as_of: Some(std::time::SystemTime::now()),
                    stale: false,
                    refreshing: false,
                },
                Err(_) => EdgeCountSnapshot {
                    count: None,
                    as_of: None,
                    stale: true,
                    refreshing: false,
                },
            }
        }
    }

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

    /// Decay every warmth entry in a session to its value at `as_of` (see
    /// [`crate::warmth::decayed_warmth`]) and stamp it `decayed_at = as_of`,
    /// so the next pass measures only the time since this one.
    /// Returns the number of entries pruned (dropped below threshold).
    fn warmth_decay_all(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        as_of: jiff::Timestamp,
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

    /// Display-only tenant snapshot. Exact callers use derived_cache_count.
    fn stats_derived_count_snapshot(
        &self,
        ctx: &TenantContext,
    ) -> impl std::future::Future<Output = EdgeCountSnapshot> + Send {
        async move {
            let count = match self.derived_cache_count(ctx).await {
                Ok(count) => Some(count),
                Err(error) => {
                    tracing::warn!(%error, "derived fact count unavailable");
                    None
                }
            };
            EdgeCountSnapshot {
                count,
                as_of: count.map(|_| std::time::SystemTime::now()),
                stale: count.is_none(),
                refreshing: false,
            }
        }
    }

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

    /// Visit visible temporal arcs from packet sources. The caller verifies
    /// both endpoints against the live packet before exposing a link.
    fn visit_temporal_links(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        ids: &[Uuid],
        visit: &mut (dyn FnMut(Uuid, Uuid, f64) + Send),
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send {
        async move {
            for &src in ids {
                for edge in self.typed_edge_list_from(ctx, session_id, src).await? {
                    if edge.tenant_id == ctx.tenant_id
                        && edge.session_id == session_id
                        && edge.src_id == src
                        && edge.edge_type == "happened_before"
                    {
                        visit(src, edge.dst_id, edge.weight);
                    }
                }
            }
            Ok(())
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

    /// Delete what finds an entity by its name or id: its row in the name
    /// index and its locator. Call it before [`Self::delete_entity_node`]: only
    /// the entity's own row says under which name it is indexed, and that row
    /// goes with the node. Idempotent.
    fn entity_index_delete(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Hard-delete an entity's graph node and ALL its incident edges via the
    /// graph engine's `DETACH DELETE` (typed + legacy, both directions, atomic).
    /// The node is the entity's stored row, so that is deleted with it.
    ///
    /// No default: the edge tables live in every keyspace, so a backend that
    /// cannot reach the graph API must fail here rather than report a delete
    /// that left the edges. `CqlStorage` does it through the client given by
    /// `with_graph_client` and fails without one.
    fn delete_entity_node(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    // --- Retracting an entity (soft marks, migration 78) ---
    //
    // A retract does not delete an item's edges or facts: it marks them, and
    // every read path skips a marked row, so a restore that clears the marks
    // gives back exactly what was there (MEM-04, Q-RET-01). Each edge carries
    // one mark per endpoint (`src_`/`dst_retracted_by` on typed edges,
    // `a_`/`b_retracted_by` on co-occurrences), so retracting two neighbours
    // writes different columns and restoring one cannot reveal an edge the
    // other still hides. An edge is visible only while all its marks are null.

    /// Mark (`Some(forget_id)`) or unmark (`None`) `entity_id`'s side of every
    /// edge on it: typed edges in its session in both directions, its
    /// `MENTIONED_IN` edges, and `CO_OCCURS_WITH` on either side. A graph
    /// write: it goes through the graph API.
    fn entity_edges_set_retracted(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
        mark: Option<Uuid>,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Mark or unmark every `SUPERSEDES` edge between `entity_id`'s facts.
    /// A graph write: it goes through the graph API.
    fn supersedes_set_retracted(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
        mark: Option<Uuid>,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// Mark or unmark every temporal fact of `entity_id` (`temporal_events`,
    /// an app-owned table, so this is a CQL write).
    fn temporal_set_retracted(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
        mark: Option<Uuid>,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    /// The `(new_event_id, old_event_id)` of every `SUPERSEDES` edge between
    /// `entity_id`'s facts, marked or not: the hard-delete path removes them
    /// all.
    fn edge_supersedes_list_for_entity(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<(Uuid, Uuid)>>> + Send;

    /// Delete one `SUPERSEDES` edge through the graph API.
    fn edge_supersedes_delete(
        &self,
        ctx: &TenantContext,
        new_event_id: Uuid,
        old_event_id: Uuid,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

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

    /// Scored form of [`Storage::context_segment_search_bm25`]. The default
    /// preserves the unscored method's order; the CQL backend overrides this
    /// with native BM25 scores.
    fn context_segment_search_bm25_scored(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<Scored<ContextSegment>>>> + Send {
        async move {
            Ok(self
                .context_segment_search_bm25(ctx, session_id, query, k)
                .await?
                .into_iter()
                .enumerate()
                .map(|(rank, item)| Scored::new(item, 1.0 / (rank as f64 + 1.0)))
                .collect())
        }
    }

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

    /// Delete one temporal edge by its full primary key. Deleting an edge that
    /// does not exist is not an error.
    fn temporal_edge_delete(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        src_id: Uuid,
        edge_type: &str,
        dst_id: Uuid,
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
    ///
    /// `open_run` is the run row the caller already opened; completion closes
    /// THAT row. `None` writes a standalone terminal row, for callers that
    /// never opened one.
    fn consolidation_request_complete(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        lease_owner: &str,
        result: ConsolidationResult,
        open_run: Option<crate::types::OpenRun>,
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

    // --- Tenant registry (ddl/073_tenant_registry.cql) ---
    //
    // Cross-tenant by design: the registry is the list of tenants, so these
    // take no TenantContext. No defaults: every backend states what it does.

    /// Insert a registration unless the tenant already has one; never
    /// overwrites. Returns whether this call created the row and the row as it
    /// now stands.
    fn tenant_registry_insert_if_absent(
        &self,
        entry: &crate::tenant_registry::TenantRegistration,
    ) -> impl std::future::Future<Output = anyhow::Result<crate::tenant_registry::RegistryInsert>> + Send;

    /// One tenant's registration, if it has one.
    fn tenant_registry_get(
        &self,
        tenant_id: Uuid,
    ) -> impl std::future::Future<
        Output = anyhow::Result<Option<crate::tenant_registry::TenantRegistration>>,
    > + Send;

    /// Every registration, active or not.
    fn tenant_registry_list(
        &self,
    ) -> impl std::future::Future<
        Output = anyhow::Result<Vec<crate::tenant_registry::TenantRegistration>>,
    > + Send;

    /// One bounded page. Backends must implement paging explicitly; the default
    /// reports unavailable instead of collecting the complete registry.
    fn tenant_registry_page(
        &self,
        _cursor: Option<crate::tenant_registry::RegistryCursor>,
        _page_size: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<crate::tenant_registry::RegistryPage>> + Send
    {
        async { anyhow::bail!("bounded tenant registry paging is unavailable") }
    }

    /// Record that an adoption pass completed.
    fn tenant_registry_mark_adoption(
        &self,
        adoption: &str,
        tenants_seen: usize,
        now: jiff::Timestamp,
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;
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
/// Carry an existing decision onto an incoming proposal for the same identity.
///
/// The proposal id is derived from the evidence, so re-running extraction produces
/// the SAME id. A blanket upsert would therefore overwrite the row and reset
/// `status` to `proposed`, silently erasing a human's acceptance and making the
/// proposal reappear for review. The decision fields are carried forward; the
/// evidence fields are refreshed, because a re-run may legitimately have better
/// text than a truncated earlier one.
///
/// Shared by every backend rather than reimplemented, so the two cannot disagree
/// about whether a decision survives.
pub fn preserve_decision(
    incoming: &crate::types::EntityProposal,
    existing: Option<&crate::types::EntityProposal>,
) -> crate::types::EntityProposal {
    let mut merged = incoming.clone();
    if let Some(previous) = existing {
        merged.status = previous.status.clone();
        merged.decided_by = previous.decided_by;
        merged.decided_at = previous.decided_at;
        merged.decision_reason = previous.decision_reason.clone();
        // The decision time is the earlier one: a re-run did not decide anything.
        merged.created_at = previous.created_at;
    }
    merged
}

/// Stores data in `Vec`s behind a `tokio::sync::Mutex`. Not for production use.
#[cfg(any(test, feature = "mock-storage"))]
pub mod mock {
    use super::*;
    use crate::types::{ConsolidationRequestState, DecayZone, FoldStatus};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex;

    /// An edge stored in mock storage: (source, target, edge_type, session_id).
    #[derive(Clone, Debug, PartialEq)]
    pub struct MockEdge {
        pub source: Uuid,
        pub target: Uuid,
        pub edge_type: String,
        pub session_id: Uuid,
        /// `SUPERSEDES`: the entity whose facts the edge links.
        pub entity_id: Option<Uuid>,
    }

    /// Which side of an edge a retract mark is on.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum MockMarkSide {
        Source,
        Target,
    }

    /// The row (and, for an edge, the side) a mock retract mark is on. The
    /// mock keeps marks beside its rows, as the real tables keep them in
    /// columns of the same row.
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    pub enum MockMarkKey {
        Typed {
            session_id: Uuid,
            src_id: Uuid,
            edge_type: String,
            dst_id: Uuid,
            side: MockMarkSide,
        },
        Edge {
            edge_type: String,
            source: Uuid,
            target: Uuid,
            side: MockMarkSide,
        },
        Fact(Uuid),
    }

    impl MockMarkKey {
        fn typed(e: &TypedEdge, side: MockMarkSide) -> Self {
            Self::Typed {
                session_id: e.session_id,
                src_id: e.src_id,
                edge_type: e.edge_type.clone(),
                dst_id: e.dst_id,
                side,
            }
        }

        fn edge(e: &MockEdge, side: MockMarkSide) -> Self {
            Self::Edge {
                edge_type: e.edge_type.clone(),
                source: e.source,
                target: e.target,
                side,
            }
        }
    }

    /// Whether a typed edge is visible: no mark on either side.
    fn mock_typed_visible(
        marks: &std::collections::HashMap<MockMarkKey, Uuid>,
        e: &TypedEdge,
    ) -> bool {
        !marks.contains_key(&MockMarkKey::typed(e, MockMarkSide::Source))
            && !marks.contains_key(&MockMarkKey::typed(e, MockMarkSide::Target))
    }

    /// Whether a legacy edge is visible: no mark on either side.
    fn mock_edge_visible(
        marks: &std::collections::HashMap<MockMarkKey, Uuid>,
        e: &MockEdge,
    ) -> bool {
        !marks.contains_key(&MockMarkKey::edge(e, MockMarkSide::Source))
            && !marks.contains_key(&MockMarkKey::edge(e, MockMarkSide::Target))
    }

    /// Set (`Some`) or clear (`None`) one mock mark.
    fn mock_set_mark(
        marks: &mut std::collections::HashMap<MockMarkKey, Uuid>,
        key: MockMarkKey,
        mark: Option<Uuid>,
    ) {
        match mark {
            Some(forget_id) => {
                marks.insert(key, forget_id);
            }
            None => {
                marks.remove(&key);
            }
        }
    }

    /// The weight-bearing properties of a CO_OCCURS edge, as the graph keeps
    /// them on the relationship.
    #[derive(Clone, Debug, PartialEq)]
    pub struct MockCoOccurs {
        pub tenant_id: Uuid,
        pub row: crate::graph::CoOccursEdgeRow,
    }

    impl MockStorage {
        /// Graph edge writes are `MERGE`s: writing an edge that exists leaves
        /// one edge, not two.
        async fn merge_edge(&self, edge: MockEdge) {
            let mut edges = self.edges.lock().await;
            if !edges.contains(&edge) {
                edges.push(edge);
            }
        }
    }

    /// One `entity_name_index` row in the mock (migration 108's shape):
    /// `(tenant, name, type)` keys the row, `(session, id)` locates it.
    #[derive(Clone)]
    pub struct MockNameIndexRow {
        pub tenant_id: Uuid,
        pub entity_name: String,
        pub entity_type: String,
        pub session_id: Uuid,
        pub entity_id: Uuid,
    }
    impl MockStorage {
        /// CQL counts every row it reads against the cap, retracted ones too.
        fn check_session_list_cap(&self, session_id: Uuid, rows: usize) -> anyhow::Result<()> {
            let cap = self
                .session_list_cap
                .load(std::sync::atomic::Ordering::SeqCst);
            if cap > 0 && rows > cap {
                anyhow::bail!(
                    "entity_list_session exceeded {cap} rows for session {session_id}; \
                     use entity_stream_session for unbounded scans"
                );
            }
            Ok(())
        }
    }

    /// Spend one injected failure from a test-hook counter: true while any
    /// remain, decrementing it each time.
    fn take_one(counter: &std::sync::atomic::AtomicUsize) -> bool {
        counter
            .fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |left| left.checked_sub(1),
            )
            .is_ok()
    }

    #[derive(Default)]
    pub struct MockStorage {
        pub mock_revision: std::sync::atomic::AtomicU8,
        pub session_streams: std::sync::atomic::AtomicUsize,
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
        /// Board rows for `board_task_get`. The board search leg stays empty in
        /// the mock (see `search_task_board`).
        pub board_tasks: Mutex<Vec<crate::task_board_search::BoardTask>>,
        pub proposals: Mutex<Vec<crate::types::EntityProposal>>,
        /// `retraction` rows with the tenant they were written under, which
        /// the CQL table partitions by.
        pub retractions: Mutex<Vec<(Uuid, RetractionRecord)>>,
        /// Retract marks (migration 78), by the row and side they are on.
        pub retract_marks: Mutex<std::collections::HashMap<MockMarkKey, Uuid>>,
        pub forget_journal: Mutex<Vec<ForgetJournalEntry>>,
        /// `note_share_entitlements`, keyed by share id, with the stored text.
        pub note_shares: Mutex<std::collections::BTreeMap<Uuid, MockNoteShare>>,
        /// Pages read of `note_shares`.
        pub note_share_pages: AtomicUsize,
        /// Pages read of `forget_journal` by `forget_journal_page`.
        pub forget_journal_pages: AtomicUsize,
        /// Test hook: when Some, reading `note_shares` fails with this message.
        pub force_note_share_error: Mutex<Option<String>>,
        /// Test hook: the locator backfill has not run yet, so no entity row
        /// has a location.
        pub entity_locator_incomplete: std::sync::atomic::AtomicBool,
        pub temporal_events: Mutex<Vec<TemporalEvent>>,
        pub feedback: Mutex<Vec<FeedbackOutcome>>,
        pub intentions: Mutex<Vec<crate::intention::Intention>>,
        pub edges: Mutex<Vec<MockEdge>>,
        /// Strength and timestamps of each CO_OCCURS edge in `edges`.
        pub co_occurs: Mutex<Vec<MockCoOccurs>>,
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
        /// Calls to the tenant `edge_count`, the full-table scan `get_stats`
        /// caches.
        pub edge_count_calls: AtomicUsize,
        pub derived_cache_get_limited_calls: AtomicUsize,
        pub derived_cache_get_limited_last_limit: AtomicUsize,
        /// Test hook: when Some, `entity_find_phonetic` returns Err with
        /// this message. Used to verify callers propagate phonetic-scan
        /// errors instead of fail-quieting them into empty results, and
        /// to verify that read paths which shouldn't depend on the fuzzy
        /// scan don't route through it.
        pub force_phonetic_error: Mutex<Option<String>>,
        /// Test hook: when true, `entity_find_content_fts` behaves like a
        /// populated native content index (token match on the snippet).
        /// When false it keeps the trait default: an index that exists and
        /// matches nothing.
        pub content_fts_indexed: std::sync::atomic::AtomicBool,
        /// Test hook: when Some, `entity_find_content_fts` returns Err with
        /// this message, as the CQL backend does when the native content
        /// index is missing or the query fails.
        pub force_content_fts_error: Mutex<Option<String>>,
        /// When set, the tenant edge count fails with this message, as the
        /// live count did when its full-table scan outran the driver timeout.
        pub force_edge_count_error: Mutex<Option<String>>,
        /// Simulate a declined tenant temporal-events count.
        pub force_temporal_count_error: Mutex<Option<String>>,
        /// Simulate a declined derived cache count.
        pub force_derived_count_error: Mutex<Option<String>>,
        /// When set, every `edge_co_occurs` write fails with this message,
        /// as graph writes do while the graph engine is unreachable.
        pub force_edge_co_occurs_error: Mutex<Option<String>>,
        /// Test hook: when Some, `entity_find_by_exact_name` returns Err
        /// with this message. Parallel to `force_phonetic_error` so a
        /// test can target one lookup path without disabling the other.
        pub force_exact_name_error: Mutex<Option<String>>,
        /// Counts calls to `entity_find_by_exact_name_any_session`, the
        /// cross-session dedup lookup that the CQL layer answers with a
        /// tenant-wide scan. Tests that a caller avoids the scan read this.
        pub dedup_any_session_lookups: std::sync::atomic::AtomicU64,
        /// The name index (migration 108): (tenant, name, type) -> the
        /// (session, id) the row lives under. The mock's stand-in for the
        /// point-read tier; the CQL layer answers the same lookup from its
        /// table. `entity_put` maintains it, so a test that writes rows gets
        /// the index for free.
        pub entity_name_index: Mutex<Vec<MockNameIndexRow>>,
        /// Stand-in for the backfill marker: false (the default) keeps the
        /// scan fallback for rows a test pushes straight into `entities`;
        /// true makes an unconfirmed name a definite miss, as in CQL.
        pub name_index_backfilled: std::sync::atomic::AtomicBool,
        /// Test hook: when Some, `entity_list_all` returns Err with this
        /// message. Used to verify operator endpoints surface list-scan
        /// backpressure instead of converting it into empty successful state.
        pub force_entity_list_all_error: Mutex<Option<String>>,
        /// Folder rows that may still be written or deleted before every
        /// further write fails, as in a crash. `None` means no limit.
        pub folder_writes_left: std::sync::Mutex<Option<usize>>,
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
        /// Test hook: entity type -> how many more `entity_put` calls of that
        /// type fail before writes of it succeed again. Models a commit-log
        /// stall: writes refused for a moment, then accepted.
        pub transient_entity_put_failures: Mutex<HashMap<String, usize>>,
        /// Test hook: how many more `entity_list_session` calls fail before
        /// they succeed again. Models a read refused during a stall.
        pub failing_session_lists: std::sync::atomic::AtomicUsize,
        /// How many times a whole session was materialized in one call
        /// (`entity_list_session`, `entity_list_session_all_states`).
        /// `entity_stream_session` is not counted: it hands the partition
        /// over in bounded chunks.
        pub session_list_calls: std::sync::atomic::AtomicUsize,
        /// When nonzero, a whole-session listing of more rows than this
        /// fails, as CQL's does past `CQL_ENTITY_LIST_MAX_ROWS`. The stream
        /// has no cap.
        pub session_list_cap: std::sync::atomic::AtomicUsize,
        /// Test hook: how many more feedback reads (`feedback_list_all`,
        /// `feedback_for_queries`) fail before they succeed again.
        pub failing_feedback_reads: std::sync::atomic::AtomicUsize,
        /// Test hook: fulltext legs that HANG, keyed by leg name
        /// (`entity_content_fts`, `entity_phonetic`, `context_bm25`,
        /// `document_bm25`). A hung leg blocks for the given duration and
        /// then fails the way Ferrosa's coordinated fulltext search does when
        /// a replica does not answer (`Bulk lane timeout`). Use with a paused
        /// tokio clock so the hang costs virtual time only.
        pub fulltext_hang: std::sync::Mutex<HashMap<&'static str, std::time::Duration>>,
        /// How many fulltext queries each leg SENT to the (simulated) engine,
        /// keyed as above. A query the guard skipped is not counted, so a
        /// test can see a leg being skipped.
        pub fulltext_calls: std::sync::Mutex<HashMap<&'static str, usize>>,
        /// Test hook: the simulated engine lacks `fts_score()`, as ferrosa
        /// older than 0.40 does, so the scored legs are on the fallback.
        pub fts_score_missing: std::sync::atomic::AtomicBool,
        /// The deadline and breaker every fulltext leg runs under.
        pub fulltext_guard: crate::fulltext_guard::FulltextGuard,
        /// Test hook: storage calls that are SLOW but succeed, keyed by leg
        /// (`entity_ann`, `context_ann`, `document_ann`). Lets a test check that a search's timing
        /// breakdown attributes the delay to the leg that caused it. Use with
        /// a paused tokio clock so the delay costs virtual time only.
        pub leg_delay: std::sync::Mutex<HashMap<&'static str, std::time::Duration>>,
        /// Test hook: when Some, `entity_session_partitions` returns Err with
        /// this message.
        pub force_session_partitions_error: Mutex<Option<String>>,
        /// Calls to `entity_list_all`, which reads every entity row.
        pub entity_list_all_calls: AtomicUsize,
        /// `tenant_registry`, keyed like the CQL table.
        pub tenant_registry: Mutex<HashMap<Uuid, crate::tenant_registry::TenantRegistration>>,
        /// `tenant_registry_adoption` marker rows.
        pub tenant_registry_adoptions: Mutex<HashMap<String, MockAdoptionMarker>>,
        /// Calls to `tenant_registry_insert_if_absent`.
        pub tenant_registry_insert_calls: AtomicUsize,
        /// Calls to the complete-registry materialization API.
        pub tenant_registry_list_calls: AtomicUsize,
        /// Test hook: when Some, every tenant-registry call fails with this
        /// message, as the CQL backend does while the table is missing.
        pub force_tenant_registry_error: Mutex<Option<String>>,
        /// Test hook for adoption-marker write denial with registry reads intact.
        pub force_tenant_registry_marker_error: Mutex<Option<String>>,
        /// A typed storage denial, retained so callers can classify its cause.
        pub force_tenant_registration_query_error:
            Mutex<Option<scylla::transport::errors::QueryError>>,
        /// Test hook: only a resumed page fails, as after a backend cursor expires.
        pub force_tenant_registry_resume_error: Mutex<Option<String>>,
        pub tenant_registry_last_page_started: std::sync::atomic::AtomicBool,
        /// Test hook: a simulated crash on the forget path. While armed, each
        /// forget-path write spends one of `forget_writes_before_crash`; the
        /// write that finds none left fails without applying, and so does
        /// every write after it, as a process that died writes nothing more.
        pub forget_crash_armed: std::sync::atomic::AtomicBool,
        pub forget_writes_before_crash: AtomicUsize,
        /// Test hook: see [`MockStorage::pause_forget_before`].
        pub forget_pause: std::sync::Mutex<Option<(usize, std::sync::Arc<MockForgetPause>)>>,
        /// Test hook: when Some, `consolidation_request_upsert` fails with
        /// this message, as the CQL backend does when its LWT cannot reach a
        /// quorum.
        pub force_consolidation_request_error: Mutex<Option<String>>,
    }

    /// Cut `rows` to one page; `key` names a row, for the cursor to resume after.
    fn mock_page<T>(mut rows: Vec<T>, key: impl Fn(&T) -> Uuid) -> Page<T> {
        let more = rows.len() > MOCK_PAGE_ROWS;
        rows.truncate(MOCK_PAGE_ROWS);
        let next = rows
            .last()
            .filter(|_| more)
            .map(|row| PageCursor(std::sync::Arc::from(key(row).as_bytes().as_slice())));
        Page { rows, next }
    }

    impl MockStorage {
        /// Crash the forget path before its `writes`-th write (0-based).
        pub fn arm_forget_crash(&self, writes: usize) {
            self.forget_writes_before_crash
                .store(writes, std::sync::atomic::Ordering::SeqCst);
            self.forget_crash_armed
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        /// Let forget-path writes through again (the process restarted).
        pub fn disarm_forget_crash(&self) {
            self.forget_crash_armed
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }

        /// Spend one forget-path write, or fail as the crash.
        fn forget_crash_point(&self) -> anyhow::Result<()> {
            use std::sync::atomic::Ordering::SeqCst;
            if !self.forget_crash_armed.load(SeqCst) {
                return Ok(());
            }
            self.forget_writes_before_crash
                .fetch_update(SeqCst, SeqCst, |left| left.checked_sub(1))
                .map(|_| ())
                .map_err(|_| anyhow::anyhow!("simulated crash on the forget path"))
        }

        /// Pause the forget path before its `writes`-th write (0-based): the
        /// writer signals [`MockForgetPause::reached`] and waits on
        /// [`MockForgetPause::resume`]. Writes made while it waits do not
        /// count, so another operation can run in the gap. A test seam for
        /// interleaving a live operation with another, in place of a sleep.
        pub fn pause_forget_before(&self, writes: usize) -> std::sync::Arc<MockForgetPause> {
            let pause = std::sync::Arc::new(MockForgetPause::default());
            *self
                .forget_pause
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((writes, pause.clone()));
            pause
        }

        /// Wait at the armed pause point if this write is the one.
        async fn forget_pause_point(&self) {
            let fire = {
                let mut armed = self
                    .forget_pause
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match armed.as_mut() {
                    Some((0, _)) => armed.take().map(|(_, pause)| pause),
                    Some((left, _)) => {
                        *left -= 1;
                        None
                    }
                    None => None,
                }
            };
            if let Some(pause) = fire {
                pause.fired.store(true, std::sync::atomic::Ordering::SeqCst);
                pause.reached.notify_one();
                pause.resume.notified().await;
            }
        }

        /// One forget-path write: the pause point, then the crash point.
        async fn forget_write_point(&self) -> anyhow::Result<()> {
            self.forget_pause_point().await;
            self.forget_crash_point()
        }
    }

    /// An armed pause on the forget path (see
    /// [`MockStorage::pause_forget_before`]).
    #[derive(Debug, Default)]
    pub struct MockForgetPause {
        /// Signalled when a writer stops at the pause point.
        pub reached: tokio::sync::Notify,
        /// Notify once to let the paused writer go on.
        pub resume: tokio::sync::Notify,
        /// Whether a writer stopped here at all.
        pub fired: std::sync::atomic::AtomicBool,
    }

    /// One `note_share_entitlements` row in mock storage.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct MockNoteShare {
        pub owner: Option<Uuid>,
        pub note_id: Option<Uuid>,
        pub entitlement_json: String,
    }

    /// Rows per page of the mock's paged forget reads: small, so tests page.
    const MOCK_PAGE_ROWS: usize = 2;

    /// One `tenant_registry_adoption` row in mock storage.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct MockAdoptionMarker {
        pub tenants_seen: usize,
        pub completed_at: jiff::Timestamp,
    }

    impl MockStorage {
        /// Spend one folder write, or fail once none is left.
        fn fail_folder_write(&self) -> anyhow::Result<()> {
            let mut left = self.folder_writes_left.lock().expect("mock lock");
            match left.as_mut() {
                Some(0) => anyhow::bail!("the storage went away (mock)"),
                Some(n) => *n -= 1,
                None => {}
            }
            Ok(())
        }

        async fn tenant_registry_fault(&self) -> anyhow::Result<()> {
            match self.force_tenant_registry_error.lock().await.as_ref() {
                Some(message) => Err(anyhow::anyhow!("{message}")),
                None => Ok(()),
            }
        }
    }

    impl MockStorage {
        /// Record a fulltext leg call and run it through the production
        /// [`crate::fulltext_guard::FulltextGuard`], as the CQL backend does
        /// around its `fts_match` query. If the leg is set to hang, the
        /// simulated engine query blocks for the hang and then fails like the
        /// engine does.
        async fn simulate_fulltext_leg(
            &self,
            leg: crate::fulltext_guard::FulltextLeg,
        ) -> anyhow::Result<()> {
            let name = leg.source_name();
            self.fulltext_guard
                .run(leg, async {
                    let hang = {
                        let mut calls = self
                            .fulltext_calls
                            .lock()
                            .map_err(|_| anyhow::anyhow!("fulltext_calls lock poisoned"))?;
                        *calls.entry(name).or_insert(0) += 1;
                        self.fulltext_hang
                            .lock()
                            .map_err(|_| anyhow::anyhow!("fulltext_hang lock poisoned"))?
                            .get(name)
                            .copied()
                    };
                    if let Some(hang) = hang {
                        tokio::time::sleep(hang).await;
                        anyhow::bail!(
                            "fts_match search failed: internal: fulltext search from node 1 via \
                             127.0.0.1:17002: net: timeout: Bulk lane timeout ({name})"
                        );
                    }
                    Ok(())
                })
                .await
        }

        /// Sleep for the delay `leg_delay` sets for `leg`, if any.
        async fn simulate_leg_delay(&self, leg: &'static str) -> anyhow::Result<()> {
            let delay = self
                .leg_delay
                .lock()
                .map_err(|_| anyhow::anyhow!("leg_delay lock poisoned"))?
                .get(leg)
                .copied();
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            Ok(())
        }

        /// Chunks of one session holding any word of `query`, most words first.
        async fn rank_chunks(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            query: &str,
            k: usize,
        ) -> Vec<DocumentChunk> {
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
            scored.into_iter().take(k).map(|(_, chunk)| chunk).collect()
        }

        /// Calls made so far to one fulltext leg.
        pub fn fulltext_call_count(&self, leg: &str) -> usize {
            self.fulltext_calls
                .lock()
                .expect("fulltext_calls lock poisoned")
                .get(leg)
                .copied()
                .unwrap_or(0)
        }
    }

    impl MockStorage {
        pub fn new() -> Self {
            Self::default()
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
            // An upsert on (session_id, fold_id), as the CQL table is keyed.
            let mut folds = self.folds.lock().await;
            folds.retain(|f| !(f.session_id == entry.session_id && f.fold_id == entry.fold_id));
            folds.push(entry.clone());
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

        async fn entity_put(&self, ctx: &TenantContext, entry: &EntityEntry) -> anyhow::Result<()> {
            if let Some((target_type, msg)) = self.force_entity_put_error.lock().await.as_ref()
                && entry.entity_type == *target_type
            {
                anyhow::bail!("{msg}");
            }
            if let Some(remaining) = self
                .transient_entity_put_failures
                .lock()
                .await
                .get_mut(&entry.entity_type)
                .filter(|remaining| **remaining > 0)
            {
                *remaining -= 1;
                anyhow::bail!("commit log not durable, write not acknowledged (injected)");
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
            drop(entities);
            // The name index follows the row (migration 108), keyed as the
            // table is: (tenant, name, type, session, entity_id). Any row this
            // entity holds under another name or type is a rename or retype
            // leftover and goes, as the CQL put deletes the old key.
            let mut index = self.entity_name_index.lock().await;
            index.retain(|row| {
                !(row.tenant_id == ctx.tenant_id
                    && row.session_id == entry.session_id
                    && row.entity_id == entry.entity_id)
            });
            index.push(MockNameIndexRow {
                tenant_id: ctx.tenant_id,
                entity_name: entry.entity_name.clone(),
                entity_type: entry.entity_type.clone(),
                session_id: entry.session_id,
                entity_id: entry.entity_id,
            });
            Ok(())
        }

        async fn fts_score_unavailable(&self) -> bool {
            self.fts_score_missing
                .load(std::sync::atomic::Ordering::Relaxed)
        }

        async fn entity_find_content_fts(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            query: &str,
            k: usize,
        ) -> anyhow::Result<Vec<EntityEntry>> {
            self.simulate_fulltext_leg(crate::fulltext_guard::FulltextLeg::EntityContent)
                .await?;
            if let Some(msg) = self.force_content_fts_error.lock().await.as_ref() {
                anyhow::bail!("{msg}");
            }
            if !self
                .content_fts_indexed
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                return Ok(Vec::new());
            }
            let tokens = lexical_query_tokens(query);
            let entities = self.entities.lock().await;
            Ok(entities
                .iter()
                .filter(|e| e.session_id == session_id && e.state.is_retrievable())
                .filter(|e| {
                    let snippet = e.context_snippet.to_lowercase();
                    tokens.iter().any(|t| snippet.contains(t.as_str()))
                })
                .take(k)
                .cloned()
                .collect())
        }

        async fn entity_find_phonetic(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
            name: &str,
        ) -> anyhow::Result<Vec<EntityEntry>> {
            self.simulate_fulltext_leg(crate::fulltext_guard::FulltextLeg::EntityName)
                .await?;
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
                .filter(|e| {
                    e.session_id == session_id
                        && e.entity_name == name
                        && e.entity_type == entity_type
                })
                .min_by_key(|e| !e.state.is_retrievable())
                .cloned())
        }

        /// Counts every call, then answers from the name index (the mock's
        /// stand-in for migration 108's point read). The scan is the fallback
        /// only when the index row is missing — a hit must never depend on
        /// the tenant-wide path the CQL layer can least afford.
        async fn entity_find_by_exact_name_any_session(
            &self,
            ctx: &TenantContext,
            name: &str,
            entity_type: &str,
        ) -> anyhow::Result<Option<EntityEntry>> {
            self.dedup_any_session_lookups
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let hits: Vec<crate::entity_name_index::NameIndexHit> = self
                .entity_name_index
                .lock()
                .await
                .iter()
                .filter(|row| {
                    row.tenant_id == ctx.tenant_id
                        && row.entity_name == name
                        && row.entity_type == entity_type
                })
                .map(|row| crate::entity_name_index::NameIndexHit {
                    session_id: row.session_id,
                    entity_id: row.entity_id,
                })
                .collect();
            let coverage = if self
                .name_index_backfilled
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                crate::entity_name_index::IndexCoverage::Complete
            } else {
                crate::entity_name_index::IndexCoverage::Pending
            };
            // The same resolver the CQL layer runs: confirm every hit, scan
            // only while the index is incomplete.
            let resolution = crate::entity_name_index::resolve(
                ctx.tenant_id,
                name,
                entity_type,
                hits,
                coverage,
                |hit| async move {
                    Ok(self
                        .entities
                        .lock()
                        .await
                        .iter()
                        .find(|e| {
                            e.tenant_id == ctx.tenant_id
                                && e.session_id == hit.session_id
                                && e.entity_id == hit.entity_id
                        })
                        .cloned())
                },
                || async {
                    if let Some(msg) = self.force_entity_list_all_error.lock().await.as_ref() {
                        anyhow::bail!("{msg}");
                    }
                    Ok(self
                        .entities
                        .lock()
                        .await
                        .iter()
                        .filter(|e| e.tenant_id == ctx.tenant_id)
                        .cloned()
                        .collect())
                },
            )
            .await?;
            Ok(resolution.entry)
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
            self.simulate_leg_delay("entity_ann").await?;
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

        async fn turn_revision(
            &self,
            _: &TenantContext,
            _: Uuid,
        ) -> anyhow::Result<Option<[u8; 32]>> {
            let n = self
                .mock_revision
                .load(std::sync::atomic::Ordering::Relaxed);
            Ok((n != 0).then_some([n; 32]))
        }

        async fn entity_list_session(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<Vec<EntityEntry>> {
            self.session_list_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if take_one(&self.failing_session_lists) {
                anyhow::bail!("injected entity_list_session failure for session {session_id}");
            }
            let entities = self.entities.lock().await;
            let rows: Vec<EntityEntry> = entities
                .iter()
                .filter(|e| e.tenant_id == ctx.tenant_id && e.session_id == session_id)
                .cloned()
                .collect();
            self.check_session_list_cap(session_id, rows.len())?;
            // Exclude retracted (Unavailable) entities from recall. Mirrors
            // CqlStorage::entity_list_session; bulk paths (entity_list_all)
            // intentionally keep all states.
            Ok(rows
                .into_iter()
                .filter(|e| e.state.is_retrievable())
                .collect())
        }

        async fn entity_list_session_all_states(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<Vec<EntityEntry>> {
            self.session_list_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let entities = self.entities.lock().await;
            let rows: Vec<EntityEntry> = entities
                .iter()
                .filter(|e| e.tenant_id == ctx.tenant_id && e.session_id == session_id)
                .cloned()
                .collect();
            self.check_session_list_cap(session_id, rows.len())?;
            Ok(rows)
        }

        /// Every state, like the CQL stream, in chunks of `chunk_size`. Shares
        /// `failing_session_lists` with the listing: both are session reads.
        async fn entity_stream_session(
            &self,
            ctx: TenantContext,
            session_id: Uuid,
            chunk_size: usize,
            tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<EntityEntry>>>,
        ) {
            self.session_streams
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if take_one(&self.failing_session_lists) {
                let refused = anyhow::anyhow!(
                    "injected entity_stream_session failure for session {session_id}"
                );
                if tx.send(Err(refused)).await.is_err() {
                    tracing::debug!(%session_id, "stream receiver gone before the injected failure");
                }
                return;
            }
            let rows: Vec<EntityEntry> = self
                .entities
                .lock()
                .await
                .iter()
                .filter(|e| e.tenant_id == ctx.tenant_id && e.session_id == session_id)
                .cloned()
                .collect();
            for chunk in rows.chunks(chunk_size.max(1)) {
                if tx.send(Ok(chunk.to_vec())).await.is_err() {
                    return;
                }
            }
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

        async fn search_task_board(
            &self,
            _ctx: &TenantContext,
            _query: &str,
            _k: usize,
        ) -> anyhow::Result<Vec<crate::task_board_search::TaskBoardHit>> {
            // The mock has no board table. The leg is exercised against a real
            // store by the live CQL tests, and against the pure scorer by
            // `task_board_search`'s own unit tests.
            Ok(Vec::new())
        }

        async fn board_task_get(
            &self,
            _ctx: &TenantContext,
            task_id: &str,
        ) -> anyhow::Result<Option<crate::task_board_search::BoardTask>> {
            Ok(self
                .board_tasks
                .lock()
                .await
                .iter()
                .find(|t| t.task_id == task_id)
                .cloned())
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

        async fn proposal_put(
            &self,
            ctx: &TenantContext,
            proposal: &crate::types::EntityProposal,
        ) -> anyhow::Result<()> {
            let mut proposals = self.proposals.lock().await;
            let incoming = crate::storage::preserve_decision(
                proposal,
                proposals.iter().find(|p| {
                    p.tenant_id == ctx.tenant_id
                        && p.session_id == proposal.session_id
                        && p.proposal_id == proposal.proposal_id
                }),
            );
            // Upsert by identity, matching the CQL primary key: re-running
            // extraction lands on the same row rather than duplicating.
            proposals.retain(|p| {
                !(p.tenant_id == ctx.tenant_id
                    && p.session_id == proposal.session_id
                    && p.proposal_id == proposal.proposal_id)
            });
            proposals.push(incoming);
            Ok(())
        }

        async fn proposal_get(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            proposal_id: Uuid,
        ) -> anyhow::Result<Option<crate::types::EntityProposal>> {
            let proposals = self.proposals.lock().await;
            Ok(proposals
                .iter()
                .find(|p| {
                    p.tenant_id == ctx.tenant_id
                        && p.session_id == session_id
                        && p.proposal_id == proposal_id
                })
                .cloned())
        }

        async fn proposal_list_session(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            status: Option<&str>,
            limit: usize,
        ) -> anyhow::Result<Vec<crate::types::EntityProposal>> {
            let proposals = self.proposals.lock().await;
            Ok(proposals
                .iter()
                .filter(|p| {
                    p.tenant_id == ctx.tenant_id
                        && p.session_id == session_id
                        && status.is_none_or(|wanted| p.status == wanted)
                })
                .take(limit)
                .cloned()
                .collect())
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

        async fn entity_row_exists(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            entity_id: Uuid,
        ) -> anyhow::Result<bool> {
            Ok(self.entities.lock().await.iter().any(|e| {
                e.tenant_id == ctx.tenant_id
                    && e.session_id == session_id
                    && e.entity_id == entity_id
            }))
        }

        async fn document_chunk_ids_for_document(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            document_id: Uuid,
        ) -> anyhow::Result<Vec<Uuid>> {
            Ok(self
                .document_chunks
                .lock()
                .await
                .iter()
                .filter(|c| {
                    c.tenant_id == ctx.tenant_id
                        && c.session_id == session_id
                        && c.document_id == document_id
                })
                .map(|c| c.chunk_id)
                .collect())
        }

        async fn document_chunk_delete(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            chunk_id: Uuid,
        ) -> anyhow::Result<()> {
            self.document_chunks.lock().await.retain(|c| {
                !(c.tenant_id == ctx.tenant_id
                    && c.session_id == session_id
                    && c.chunk_id == chunk_id)
            });
            Ok(())
        }

        async fn entity_locator_complete(&self) -> anyhow::Result<bool> {
            Ok(!self.entity_locator_incomplete.load(Ordering::SeqCst))
        }

        async fn item_locate(
            &self,
            ctx: &TenantContext,
            item_id: Uuid,
        ) -> anyhow::Result<Vec<ItemLocation>> {
            // The mock holds every row in memory, so the locator is derived from
            // the rows themselves rather than maintained beside them. Before the
            // backfill, entity rows older than the locator have no location.
            let unlocated = self.entity_locator_incomplete.load(Ordering::SeqCst);
            let mut found: Vec<ItemLocation> = Vec::new();
            found.extend(
                self.entities
                    .lock()
                    .await
                    .iter()
                    .filter(|e| {
                        !unlocated && e.tenant_id == ctx.tenant_id && e.entity_id == item_id
                    })
                    .map(|e| ItemLocation {
                        session_id: e.session_id,
                        kind: crate::types::ItemKind::Entity,
                    }),
            );
            found.extend(
                self.document_chunks
                    .lock()
                    .await
                    .iter()
                    .filter(|c| c.tenant_id == ctx.tenant_id && c.chunk_id == item_id)
                    .map(|c| ItemLocation {
                        session_id: c.session_id,
                        kind: crate::types::ItemKind::DocumentChunk,
                    }),
            );
            found.extend(
                self.context_segments
                    .lock()
                    .await
                    .iter()
                    .filter(|s| s.tenant_id == ctx.tenant_id && s.segment_id == item_id)
                    .map(|s| ItemLocation {
                        session_id: s.session_id,
                        kind: crate::types::ItemKind::ContextSegment,
                    }),
            );
            found.extend(
                self.folds
                    .lock()
                    .await
                    .iter()
                    .filter(|f| f.tenant_id == ctx.tenant_id && f.fold_id == item_id)
                    .map(|f| ItemLocation {
                        session_id: f.session_id,
                        kind: crate::types::ItemKind::Fold,
                    }),
            );
            found.extend(
                self.scenes
                    .lock()
                    .await
                    .iter()
                    .filter(|s| s.tenant_id == ctx.tenant_id && s.scene_id == item_id)
                    .map(|s| ItemLocation {
                        session_id: s.session_id,
                        kind: crate::types::ItemKind::Scene,
                    }),
            );
            found.extend(
                self.foresight
                    .lock()
                    .await
                    .iter()
                    .filter(|f| f.tenant_id == ctx.tenant_id && f.fact_id == item_id)
                    .map(|f| ItemLocation {
                        session_id: f.session_id,
                        kind: crate::types::ItemKind::Foresight,
                    }),
            );
            found.extend(
                self.profiles
                    .lock()
                    .await
                    .iter()
                    .filter(|p| {
                        p.tenant_id == ctx.tenant_id
                            && crate::item_locator::profile_item_id(p.session_id) == item_id
                    })
                    .map(|p| ItemLocation {
                        session_id: p.session_id,
                        kind: crate::types::ItemKind::Profile,
                    }),
            );
            Ok(found)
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

        async fn document_chunk_set_embedding(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            chunk_id: Uuid,
            embedding: &[f32],
        ) -> anyhow::Result<()> {
            let mut chunks = self.document_chunks.lock().await;
            let chunk = chunks
                .iter_mut()
                .find(|chunk| {
                    chunk.tenant_id == ctx.tenant_id
                        && chunk.session_id == session_id
                        && chunk.chunk_id == chunk_id
                })
                .ok_or_else(|| anyhow::anyhow!("no document chunk {chunk_id} in {session_id}"))?;
            chunk.chunk_embedding = Some(embedding.to_vec());
            Ok(())
        }

        async fn document_chunk_search_bm25(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            query: &str,
            k: usize,
        ) -> anyhow::Result<Vec<DocumentChunk>> {
            self.simulate_fulltext_leg(crate::fulltext_guard::FulltextLeg::DocumentBm25)
                .await?;
            Ok(self.rank_chunks(ctx, session_id, query, k).await)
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
            self.simulate_leg_delay("document_ann").await?;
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

        async fn folder_row_put(
            &self,
            ctx: &TenantContext,
            row: &DocumentChunk,
            _locatable: bool,
        ) -> anyhow::Result<()> {
            self.fail_folder_write()?;
            let mut rows = self.document_chunks.lock().await;
            // A write takes time, and others wait for it.
            tokio::task::yield_now().await;
            let mut row = row.clone();
            row.tenant_id = ctx.tenant_id;
            let same = |old: &DocumentChunk| {
                old.chunk_id == row.chunk_id && old.session_id == row.session_id
            };
            match rows.iter().position(same) {
                Some(at) => {
                    if row.chunk_embedding.is_none() {
                        row.chunk_embedding = rows[at].chunk_embedding.clone();
                    }
                    rows[at] = row;
                }
                None => rows.push(row),
            }
            Ok(())
        }

        async fn folder_row_delete(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            row_id: Uuid,
            _locatable: bool,
        ) -> anyhow::Result<()> {
            self.fail_folder_write()?;
            self.document_chunks.lock().await.retain(|row| {
                (row.tenant_id, row.session_id, row.chunk_id) != (ctx.tenant_id, session_id, row_id)
            });
            Ok(())
        }

        async fn folder_rows_page(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            cursor: Option<PageCursor>,
        ) -> anyhow::Result<Page<DocumentChunk>> {
            let after = cursor
                .map(|cursor| Uuid::from_slice(&cursor.0))
                .transpose()?;
            let mut rows: Vec<DocumentChunk> = self
                .document_chunks
                .lock()
                .await
                .iter()
                .filter(|row| row.tenant_id == ctx.tenant_id && row.session_id == session_id)
                .filter(|row| after.is_none_or(|after| row.chunk_id > after))
                .map(|row| DocumentChunk {
                    chunk_embedding: None,
                    ..row.clone()
                })
                .collect();
            rows.sort_by_key(|row| row.chunk_id);
            Ok(mock_page(rows, |row| row.chunk_id))
        }

        async fn folder_text_search(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            query: &str,
            k: usize,
        ) -> anyhow::Result<Vec<DocumentChunk>> {
            self.simulate_leg_delay("folder_text").await?;
            Ok(self.rank_chunks(ctx, session_id, query, k).await)
        }

        async fn folder_vector_search(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            embedding: &[f32],
            k: usize,
        ) -> anyhow::Result<Vec<DocumentChunk>> {
            self.document_chunk_search_ann(ctx, session_id, embedding, k)
                .await
        }

        async fn entity_list_all(&self, _ctx: &TenantContext) -> anyhow::Result<Vec<EntityEntry>> {
            self.entity_list_all_calls.fetch_add(1, Ordering::Relaxed);
            if let Some(message) = self.force_entity_list_all_error.lock().await.clone() {
                anyhow::bail!(message);
            }
            let entities = self.entities.lock().await;
            Ok(entities.clone())
        }

        /// One entry per (tenant, session) partition, as the CQL backend's
        /// `SELECT DISTINCT` reads them, after any `leg_delay` set for
        /// `entity_session_partitions`. Does not go through
        /// `entity_list_all`, so `entity_list_all_calls` shows a caller that
        /// still reads every row.
        async fn entity_session_partitions(
            &self,
            ctx: &TenantContext,
            budget: TextScanBudget,
            progress_every: usize,
            progress: &mut (dyn FnMut(&SessionPartitionScan) + Send),
        ) -> anyhow::Result<SessionPartitionScan> {
            anyhow::ensure!(progress_every > 0, "progress_every must be positive");
            self.simulate_leg_delay("entity_session_partitions").await?;
            if let Some(message) = self.force_session_partitions_error.lock().await.clone() {
                anyhow::bail!(message);
            }
            let partitions: std::collections::BTreeSet<Uuid> = self
                .entities
                .lock()
                .await
                .iter()
                .filter(|e| e.tenant_id == ctx.tenant_id)
                .map(|e| e.session_id)
                .collect();
            let mut scan = SessionPartitionScan::default();
            for session_id in partitions {
                if scan.partitions_scanned >= budget.max_rows {
                    scan.stopped = Some(TextScanStop::RowBudget);
                    break;
                }
                scan.partitions_scanned += 1;
                scan.sessions.insert(session_id);
                if scan.partitions_scanned % progress_every == 0 {
                    progress(&scan);
                }
            }
            Ok(scan)
        }

        async fn fold_ids_in_session(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<Vec<Uuid>> {
            let folds = self.folds.lock().await;
            Ok(folds
                .iter()
                .filter(|f| f.tenant_id == ctx.tenant_id && f.session_id == session_id)
                .map(|f| f.fold_id)
                .collect())
        }

        async fn fold_clear(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            fold_id: Uuid,
        ) -> anyhow::Result<()> {
            let mut folds = self.folds.lock().await;
            if let Some(f) = folds.iter_mut().find(|f| {
                f.tenant_id == ctx.tenant_id && f.session_id == session_id && f.fold_id == fold_id
            }) {
                f.status = FoldStatus::Active;
                f.raw_trajectory.clear();
                f.token_count = 0;
                f.fold_summary = None;
                f.fold_embedding = None;
                f.compression_ratio = None;
                f.folded_at = None;
            }
            Ok(())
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
            let marks = self.retract_marks.lock().await;
            Ok(events
                .iter()
                .filter(|e| !marks.contains_key(&MockMarkKey::Fact(e.event_id)))
                .cloned()
                .collect())
        }

        async fn entity_find_session(
            &self,
            ctx: &TenantContext,
            entity_id: Uuid,
        ) -> anyhow::Result<Option<Uuid>> {
            let global = crate::scope::tenant_global_session_uuid(ctx.tenant_id);
            let entities = self.entities.lock().await;
            // The empty row of an edge's end has no name, and is not the entity.
            Ok(entities
                .iter()
                .filter(|e| e.tenant_id == ctx.tenant_id && e.entity_id == entity_id)
                .min_by_key(|e| (e.entity_name.is_empty(), e.session_id != global))
                .map(|e| e.session_id))
        }

        async fn entity_update_state(
            &self,
            _ctx: &TenantContext,
            _session_id: Uuid,
            entity_id: Uuid,
            state: MemoryState,
        ) -> anyhow::Result<()> {
            self.forget_write_point().await?;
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
            ctx: &TenantContext,
            rec: &RetractionRecord,
        ) -> anyhow::Result<()> {
            self.forget_write_point().await?;
            self.retractions
                .lock()
                .await
                .push((ctx.tenant_id, rec.clone()));
            Ok(())
        }

        async fn retraction_get_latest(
            &self,
            ctx: &TenantContext,
            object_id: Uuid,
        ) -> anyhow::Result<Option<RetractionRecord>> {
            let retractions = self.retractions.lock().await;
            Ok(retractions
                .iter()
                .filter(|(t, r)| *t == ctx.tenant_id && r.object_id == object_id)
                .map(|(_, r)| r)
                .max_by_key(|r| r.retracted_at)
                .cloned())
        }

        async fn retraction_list_purgeable(
            &self,
            ctx: &TenantContext,
            now: jiff::Timestamp,
        ) -> anyhow::Result<Vec<RetractionRecord>> {
            let retractions = self.retractions.lock().await;
            Ok(retractions
                .iter()
                .filter(|(t, r)| *t == ctx.tenant_id && r.restorable_until < now)
                .map(|(_, r)| r.clone())
                .collect())
        }

        async fn retraction_delete(
            &self,
            ctx: &TenantContext,
            object_id: Uuid,
            retracted_at: jiff::Timestamp,
        ) -> anyhow::Result<()> {
            self.forget_write_point().await?;
            let mut retractions = self.retractions.lock().await;
            retractions.retain(|(t, r)| {
                !(*t == ctx.tenant_id && r.object_id == object_id && r.retracted_at == retracted_at)
            });
            Ok(())
        }

        // --- Forget journal ---

        async fn forget_journal_put(
            &self,
            _ctx: &TenantContext,
            entry: &ForgetJournalEntry,
        ) -> anyhow::Result<()> {
            self.forget_write_point().await?;
            self.forget_journal.lock().await.push(entry.clone());
            Ok(())
        }

        async fn forget_journal_insert_if_absent(
            &self,
            ctx: &TenantContext,
            entry: &ForgetJournalEntry,
        ) -> anyhow::Result<bool> {
            self.forget_write_point().await?;
            let mut journal = self.forget_journal.lock().await;
            let taken = journal.iter().any(|e| {
                e.tenant_id == ctx.tenant_id
                    && e.created_at == entry.created_at
                    && e.forget_id == entry.forget_id
            });
            if !taken {
                journal.push(entry.clone());
            }
            Ok(!taken)
        }

        async fn forget_journal_update_status(
            &self,
            ctx: &TenantContext,
            forget_id: Uuid,
            status: &str,
            step_states_json: &str,
            updated_at: jiff::Timestamp,
        ) -> anyhow::Result<()> {
            self.forget_write_point().await?;
            let mut journal = self.forget_journal.lock().await;
            // Missing is an error, as in the CQL backend.
            let Some(entry) = journal
                .iter_mut()
                .find(|e| e.tenant_id == ctx.tenant_id && e.forget_id == forget_id)
            else {
                anyhow::bail!("forget_journal entry not found: {forget_id}");
            };
            entry.status = status.to_string();
            entry.step_states = step_states_json.to_string();
            entry.updated_at = updated_at;
            Ok(())
        }

        async fn forget_journal_claim(
            &self,
            ctx: &TenantContext,
            created_at: jiff::Timestamp,
            forget_id: Uuid,
            observed: Option<i32>,
            next_version: i32,
            expires_at: jiff::Timestamp,
        ) -> anyhow::Result<bool> {
            self.forget_write_point().await?;
            let mut journal = self.forget_journal.lock().await;
            let Some(entry) = journal.iter_mut().find(|e| {
                e.tenant_id == ctx.tenant_id
                    && e.created_at == created_at
                    && e.forget_id == forget_id
            }) else {
                return Ok(false);
            };
            if entry.lease_version != observed {
                return Ok(false);
            }
            entry.lease_version = Some(next_version);
            entry.lease_expires_at = Some(expires_at);
            Ok(true)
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

        async fn forget_journal_page(
            &self,
            ctx: &TenantContext,
            cursor: Option<PageCursor>,
        ) -> anyhow::Result<Page<ForgetJournalEntry>> {
            self.forget_journal_pages.fetch_add(1, Ordering::SeqCst);
            let after = cursor.map(|c| Uuid::from_slice(&c.0)).transpose()?;
            let journal = self.forget_journal.lock().await;
            let mut rows: Vec<ForgetJournalEntry> = journal
                .iter()
                .filter(|e| e.tenant_id == ctx.tenant_id && after.is_none_or(|a| e.forget_id > a))
                .cloned()
                .collect();
            rows.sort_by_key(|e| e.forget_id);
            Ok(mock_page(rows, |e| e.forget_id))
        }

        async fn unfinished_hard_forget_tenants(
            &self,
        ) -> anyhow::Result<std::collections::BTreeSet<Uuid>> {
            let journal = self.forget_journal.lock().await;
            Ok(journal
                .iter()
                .filter(|e| e.status != "completed" && e.mode != "retract")
                .map(|e| e.tenant_id)
                .collect())
        }

        // --- Stored note shares ---

        async fn note_share_page(
            &self,
            cursor: Option<PageCursor>,
        ) -> anyhow::Result<Page<NoteShareRow>> {
            self.note_share_pages.fetch_add(1, Ordering::SeqCst);
            if let Some(error) = self.force_note_share_error.lock().await.as_ref() {
                anyhow::bail!("{error}");
            }
            let after = cursor.map(|c| Uuid::from_slice(&c.0)).transpose()?;
            let rows = self
                .note_shares
                .lock()
                .await
                .iter()
                .filter(|(id, _)| after.is_none_or(|a| **id > a))
                .map(|(id, share)| NoteShareRow {
                    share_id: *id,
                    owner: share.owner,
                    note_id: share.note_id,
                })
                .collect();
            Ok(mock_page(rows, |row| row.share_id))
        }

        async fn note_share_delete(&self, share_id: Uuid) -> anyhow::Result<()> {
            self.forget_write_point().await?;
            self.note_shares.lock().await.remove(&share_id);
            Ok(())
        }

        // --- Temporal operations ---

        async fn temporal_put(
            &self,
            _ctx: &TenantContext,
            event: &TemporalEvent,
        ) -> anyhow::Result<()> {
            let mut events = self.temporal_events.lock().await;
            // Upsert on the primary key, as the table does.
            events.retain(|e| {
                !(e.tenant_id == event.tenant_id
                    && e.entity_id == event.entity_id
                    && e.event_time == event.event_time
                    && e.event_id == event.event_id)
            });
            events.push(event.clone());
            Ok(())
        }

        async fn temporal_put_if_absent(
            &self,
            _ctx: &TenantContext,
            event: &TemporalEvent,
        ) -> anyhow::Result<Option<jiff::Timestamp>> {
            let mut events = self.temporal_events.lock().await;
            let stored = events.iter().find(|e| {
                e.tenant_id == event.tenant_id
                    && e.entity_id == event.entity_id
                    && e.event_time == event.event_time
                    && e.event_id == event.event_id
            });
            if let Some(stored) = stored {
                return Ok(stored.valid_until);
            }
            events.push(event.clone());
            Ok(event.valid_until)
        }

        async fn temporal_get_current(
            &self,
            _ctx: &TenantContext,
            entity_id: Uuid,
        ) -> anyhow::Result<Option<TemporalEvent>> {
            let events = self.temporal_events.lock().await;
            let marks = self.retract_marks.lock().await;
            Ok(events
                .iter()
                .rfind(|e| {
                    e.entity_id == entity_id
                        && e.valid_until.is_none()
                        && !marks.contains_key(&MockMarkKey::Fact(e.event_id))
                })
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
            self.forget_write_point().await?;
            let mut entities = self.entities.lock().await;
            let before = entities.len();
            entities.retain(|entry| {
                !(entry.tenant_id == ctx.tenant_id
                    && entry.session_id == session_id
                    && entry.entity_id == entity_id)
            });
            let removed = entities.len() != before;
            drop(entities);
            if removed {
                // The name index follows the row out (migration 108).
                let mut index = self.entity_name_index.lock().await;
                index.retain(|row| {
                    !(row.tenant_id == ctx.tenant_id
                        && row.session_id == session_id
                        && row.entity_id == entity_id)
                });
            }
            Ok(removed)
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
            if take_one(&self.failing_feedback_reads) {
                anyhow::bail!("injected feedback read failure");
            }
            Ok(self.feedback.lock().await.clone())
        }

        async fn feedback_for_queries(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            since: jiff::Timestamp,
            query_ids: &std::collections::HashSet<Uuid>,
        ) -> anyhow::Result<Vec<FeedbackOutcome>> {
            if take_one(&self.failing_feedback_reads) {
                anyhow::bail!("injected feedback read failure");
            }
            Ok(self
                .feedback
                .lock()
                .await
                .iter()
                .filter(|f| {
                    f.tenant_id == ctx.tenant_id
                        && f.session_id == session_id
                        && f.created_at >= since
                        && query_ids.contains(&f.query_id)
                })
                .cloned()
                .collect())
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
            self.merge_edge(MockEdge {
                source,
                target,
                edge_type: "FOLDED_INTO".into(),
                session_id: session,
                entity_id: None,
            })
            .await;
            Ok(())
        }

        async fn edge_mentioned_in(
            &self,
            _ctx: &TenantContext,
            entity: Uuid,
            fold: Uuid,
            session: Uuid,
        ) -> anyhow::Result<()> {
            self.merge_edge(MockEdge {
                source: entity,
                target: fold,
                edge_type: "MENTIONED_IN".into(),
                session_id: session,
                entity_id: None,
            })
            .await;
            Ok(())
        }

        async fn edge_co_occurs(
            &self,
            ctx: &TenantContext,
            a: Uuid,
            b: Uuid,
            session: Uuid,
            strength: f32,
        ) -> anyhow::Result<()> {
            if let Some(msg) = self.force_edge_co_occurs_error.lock().await.as_ref() {
                anyhow::bail!("{msg}");
            }
            self.merge_edge(MockEdge {
                source: a,
                target: b,
                edge_type: "CO_OCCURS".into(),
                session_id: session,
                entity_id: None,
            })
            .await;
            // The graph's MERGE sets the strength and reinforcement time and
            // leaves the decay time alone.
            let now = jiff::Timestamp::now();
            let mut weights = self.co_occurs.lock().await;
            match weights
                .iter_mut()
                .find(|w| w.tenant_id == ctx.tenant_id && w.row.src_id == a && w.row.dst_id == b)
            {
                Some(existing) => {
                    existing.row.strength = strength;
                    existing.row.last_reinforced = Some(now);
                }
                None => weights.push(MockCoOccurs {
                    tenant_id: ctx.tenant_id,
                    row: crate::graph::CoOccursEdgeRow {
                        src_id: a,
                        dst_id: b,
                        strength,
                        last_reinforced: Some(now),
                        last_decayed: None,
                    },
                }),
            }
            Ok(())
        }

        async fn edge_prune_stale(
            &self,
            ctx: &TenantContext,
            cutoff: jiff::Timestamp,
        ) -> anyhow::Result<usize> {
            let mut weights = self.co_occurs.lock().await;
            let (stale, kept): (Vec<_>, Vec<_>) = weights.drain(..).partition(|w| {
                w.tenant_id == ctx.tenant_id && w.row.last_reinforced.is_none_or(|ts| ts < cutoff)
            });
            *weights = kept;
            self.edges.lock().await.retain(|e| {
                e.edge_type != "CO_OCCURS"
                    || !stale
                        .iter()
                        .any(|w| w.row.src_id == e.source && w.row.dst_id == e.target)
            });
            Ok(stale.len())
        }

        async fn edge_decay_weights(
            &self,
            ctx: &TenantContext,
            factor: f64,
            period_secs: u64,
            as_of: jiff::Timestamp,
        ) -> anyhow::Result<usize> {
            let mut weights = self.co_occurs.lock().await;
            let mut decayed = 0;
            for weight in weights.iter_mut().filter(|w| w.tenant_id == ctx.tenant_id) {
                if let Some(strength) = crate::graph::decayed_co_occurs_strength(
                    &weight.row,
                    as_of,
                    factor,
                    period_secs,
                )? {
                    weight.row.strength = strength;
                    decayed += 1;
                }
                weight.row.last_decayed = Some(as_of);
            }
            Ok(decayed)
        }

        async fn edge_supersedes(
            &self,
            ctx: &TenantContext,
            new_id: Uuid,
            old_id: Uuid,
            entity: Uuid,
        ) -> anyhow::Result<()> {
            // The graph links facts that are stored under `entity`, and refuses
            // any other id (`GraphClient::put_supersedes_edge`).
            let events = self.temporal_events.lock().await;
            let is_fact = |id: Uuid| {
                events.iter().any(|e| {
                    e.tenant_id == ctx.tenant_id && e.entity_id == entity && e.event_id == id
                })
            };
            anyhow::ensure!(
                is_fact(new_id) && is_fact(old_id),
                "SUPERSEDES requires both persisted Fact endpoints in the requested \
                 tenant/entity scope"
            );
            drop(events);
            // Use new_event_id as source, old_event_id as target
            // (entity_id is context, not an edge endpoint for the viz graph)
            self.merge_edge(MockEdge {
                source: new_id,
                target: old_id,
                edge_type: "SUPERSEDES".into(),
                session_id: Uuid::nil(), // supersedes edges aren't session-scoped
                entity_id: Some(entity),
            })
            .await;
            Ok(())
        }

        async fn edge_list_session(
            &self,
            _ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<Vec<(Uuid, Uuid, String)>> {
            self.edge_list_session_calls.fetch_add(1, Ordering::Relaxed);
            let edges = self.edges.lock().await;
            let marks = self.retract_marks.lock().await;
            Ok(edges
                .iter()
                .filter(|e| e.session_id == session_id && mock_edge_visible(&marks, e))
                .map(|e| (e.source, e.target, e.edge_type.clone()))
                .collect())
        }

        async fn edge_list_all(
            &self,
            _ctx: &TenantContext,
        ) -> anyhow::Result<Vec<(Uuid, Uuid, String)>> {
            self.edge_list_all_calls.fetch_add(1, Ordering::Relaxed);
            let edges = self.edges.lock().await;
            let marks = self.retract_marks.lock().await;
            Ok(edges
                .iter()
                .filter(|e| mock_edge_visible(&marks, e))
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
            // Typed rows, legacy rows, then marks: the mock's one lock order.
            let typed_edges = self.typed_edges.lock().await;
            let edges = self.edges.lock().await;
            let marks = self.retract_marks.lock().await;
            let mut neighbors = Vec::new();
            for e in edges.iter().filter(|e| mock_edge_visible(&marks, e)) {
                if e.source == entity_id {
                    neighbors.push((e.target, e.edge_type.clone()));
                } else if e.target == entity_id {
                    neighbors.push((e.source, e.edge_type.clone()));
                }
            }
            drop(edges);

            for e in typed_edges.iter().filter(|e| mock_typed_visible(&marks, e)) {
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
            if let Some(msg) = self.force_temporal_count_error.lock().await.as_ref() {
                anyhow::bail!("{msg}");
            }
            let events = self.temporal_events.lock().await;
            Ok(events
                .iter()
                .filter(|event| event.tenant_id == ctx.tenant_id)
                .count())
        }

        async fn edge_count(&self, ctx: &TenantContext) -> anyhow::Result<usize> {
            self.edge_count_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(msg) = self.force_edge_count_error.lock().await.as_ref() {
                anyhow::bail!("{msg}");
            }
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
            self.forget_write_point().await?;
            self.audit_entries.lock().await.push(entry.clone());
            Ok(())
        }

        // --- Tenant registry ---

        async fn tenant_registry_insert_if_absent(
            &self,
            entry: &crate::tenant_registry::TenantRegistration,
        ) -> anyhow::Result<crate::tenant_registry::RegistryInsert> {
            self.tenant_registry_insert_calls
                .fetch_add(1, Ordering::SeqCst);
            if let Some(error) = self
                .force_tenant_registration_query_error
                .lock()
                .await
                .clone()
            {
                return Err(error.into());
            }
            self.tenant_registry_fault().await?;
            let mut registry = self.tenant_registry.lock().await;
            // IF NOT EXISTS: an existing row wins and is returned unchanged.
            if let Some(existing) = registry.get(&entry.tenant_id) {
                return Ok(crate::tenant_registry::RegistryInsert {
                    applied: false,
                    current: existing.clone(),
                });
            }
            registry.insert(entry.tenant_id, entry.clone());
            Ok(crate::tenant_registry::RegistryInsert {
                applied: true,
                current: entry.clone(),
            })
        }

        async fn tenant_registry_get(
            &self,
            tenant_id: Uuid,
        ) -> anyhow::Result<Option<crate::tenant_registry::TenantRegistration>> {
            self.tenant_registry_fault().await?;
            Ok(self.tenant_registry.lock().await.get(&tenant_id).cloned())
        }

        async fn tenant_registry_list(
            &self,
        ) -> anyhow::Result<Vec<crate::tenant_registry::TenantRegistration>> {
            self.tenant_registry_list_calls
                .fetch_add(1, Ordering::SeqCst);
            self.tenant_registry_fault().await?;
            Ok(self
                .tenant_registry
                .lock()
                .await
                .values()
                .cloned()
                .collect())
        }

        async fn tenant_registry_page(
            &self,
            cursor: Option<crate::tenant_registry::RegistryCursor>,
            page_size: usize,
        ) -> anyhow::Result<crate::tenant_registry::RegistryPage> {
            use crate::tenant_registry::{MAX_REGISTRY_PAGE_SIZE, RegistryCursor, RegistryPage};
            anyhow::ensure!(
                (1..=MAX_REGISTRY_PAGE_SIZE).contains(&page_size),
                "invalid registry page size"
            );
            self.tenant_registry_fault().await?;
            let after = cursor
                .map(|cursor| Uuid::from_slice(&cursor.0))
                .transpose()?;
            self.tenant_registry_last_page_started
                .store(after.is_none(), Ordering::SeqCst);
            if after.is_some()
                && let Some(error) = self
                    .force_tenant_registry_resume_error
                    .lock()
                    .await
                    .as_ref()
            {
                anyhow::bail!("{error}");
            }
            let registry = self.tenant_registry.lock().await;
            // Select only page_size+1 borrowed rows; do not build a complete
            // sorted registry merely to emulate paging in this backend.
            let mut selected = std::collections::BTreeMap::new();
            for (id, row) in registry.iter() {
                if after.is_some_and(|after| *id <= after) {
                    continue;
                }
                selected.insert(*id, row);
                if selected.len() > page_size + 1 {
                    selected.pop_last();
                }
            }
            let more = selected.len() > page_size;
            if more {
                selected.pop_last();
            }
            let next = if more {
                selected
                    .last_key_value()
                    .map(|(id, _)| RegistryCursor(std::sync::Arc::from(id.as_bytes().as_slice())))
            } else {
                None
            };
            Ok(RegistryPage {
                rows: selected.into_values().cloned().collect(),
                next,
            })
        }

        async fn tenant_registry_mark_adoption(
            &self,
            adoption: &str,
            tenants_seen: usize,
            now: jiff::Timestamp,
        ) -> anyhow::Result<()> {
            self.tenant_registry_fault().await?;
            if let Some(error) = self
                .force_tenant_registry_marker_error
                .lock()
                .await
                .as_ref()
            {
                anyhow::bail!("{error}");
            }
            self.tenant_registry_adoptions.lock().await.insert(
                adoption.to_string(),
                MockAdoptionMarker {
                    tenants_seen,
                    completed_at: now,
                },
            );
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
                    decayed_at: None,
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
            as_of: jiff::Timestamp,
        ) -> anyhow::Result<usize> {
            let mut entries = self.warmth_entries.lock().await;
            for entry in entries.iter_mut().filter(|e| e.session_id == session_id) {
                entry.warmth = crate::warmth::decayed_warmth(entry, as_of);
                entry.decayed_at = Some(as_of);
                entry.updated_at = as_of;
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
            if let Some(msg) = self.force_derived_count_error.lock().await.as_ref() {
                anyhow::bail!("{msg}");
            }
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
            // Upsert on the CQL primary key, ((tenant_id, session_id), src_id,
            // edge_type, dst_id), so a repeat write is idempotent here exactly as it is
            // in CQL. Pushing instead would let the mock report duplicates the real
            // store cannot produce, and a test asserting idempotency would then be
            // testing the mock's bug.
            edges.retain(|existing| {
                !(existing.tenant_id == edge.tenant_id
                    && existing.session_id == edge.session_id
                    && existing.src_id == edge.src_id
                    && existing.edge_type == edge.edge_type
                    && existing.dst_id == edge.dst_id)
            });
            edges.push(edge.clone());
            Ok(())
        }

        async fn typed_edge_list_session(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
        ) -> anyhow::Result<Vec<TypedEdge>> {
            let edges = self.typed_edges.lock().await;
            let marks = self.retract_marks.lock().await;
            Ok(edges
                .iter()
                .filter(|e| {
                    e.tenant_id == ctx.tenant_id
                        && e.session_id == session_id
                        && mock_typed_visible(&marks, e)
                })
                .cloned()
                .collect())
        }

        async fn typed_edge_list_all(&self, ctx: &TenantContext) -> anyhow::Result<Vec<TypedEdge>> {
            let edges = self.typed_edges.lock().await;
            let marks = self.retract_marks.lock().await;
            Ok(edges
                .iter()
                .filter(|e| e.tenant_id == ctx.tenant_id && mock_typed_visible(&marks, e))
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
            let marks = self.retract_marks.lock().await;
            Ok(edges
                .iter()
                .filter(|e| {
                    e.tenant_id == ctx.tenant_id
                        && e.session_id == session_id
                        && e.src_id == src_id
                        && mock_typed_visible(&marks, e)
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
            let marks = self.retract_marks.lock().await;
            Ok(edges
                .iter()
                .filter(|e| {
                    e.tenant_id == ctx.tenant_id
                        && e.session_id == session_id
                        && e.dst_id == dst_id
                        && mock_typed_visible(&marks, e)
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
            self.forget_write_point().await?;
            let mut edges = self.typed_edges.lock().await;
            let mut marks = self.retract_marks.lock().await;
            let before = edges.len();
            edges.retain(|edge| {
                let gone = edge.tenant_id == ctx.tenant_id
                    && edge.session_id == session_id
                    && edge.src_id == src_id
                    && edge.edge_type == edge_type
                    && edge.dst_id == dst_id;
                if gone {
                    marks.remove(&MockMarkKey::typed(edge, MockMarkSide::Source));
                    marks.remove(&MockMarkKey::typed(edge, MockMarkSide::Target));
                }
                !gone
            });
            Ok(edges.len() != before)
        }

        async fn entity_index_delete(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            entity_id: Uuid,
        ) -> anyhow::Result<()> {
            self.forget_write_point().await?;
            // As in CQL, the entity's row gives the key of its index row.
            let named = self.entities.lock().await.iter().any(|e| {
                e.tenant_id == ctx.tenant_id
                    && e.session_id == session_id
                    && e.entity_id == entity_id
            });
            if named {
                self.entity_name_index.lock().await.retain(|row| {
                    !(row.tenant_id == ctx.tenant_id
                        && row.session_id == session_id
                        && row.entity_id == entity_id)
                });
            }
            Ok(())
        }

        /// Models the graph backend's `DETACH DELETE` of the `:Entity` node:
        /// the node is the entity's row, so the row goes, but not its name
        /// index row, which is a table of its own. Also
        /// every typed edge in the node's session and every legacy edge on
        /// the node (`MENTIONED_IN`, `CO_OCCURS`) goes with it. `SUPERSEDES`
        /// links `:Fact` nodes, not the entity's node, so it stays.
        async fn delete_entity_node(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            entity_id: Uuid,
        ) -> anyhow::Result<()> {
            self.forget_write_point().await?;
            self.entities.lock().await.retain(|e| {
                !(e.tenant_id == ctx.tenant_id
                    && e.session_id == session_id
                    && e.entity_id == entity_id)
            });
            // Rows before marks, the order every mock reader takes them in.
            let mut typed = self.typed_edges.lock().await;
            let mut edges = self.edges.lock().await;
            let mut marks = self.retract_marks.lock().await;
            typed.retain(|e| {
                let gone = e.tenant_id == ctx.tenant_id
                    && e.session_id == session_id
                    && (e.src_id == entity_id || e.dst_id == entity_id);
                if gone {
                    marks.remove(&MockMarkKey::typed(e, MockMarkSide::Source));
                    marks.remove(&MockMarkKey::typed(e, MockMarkSide::Target));
                }
                !gone
            });
            edges.retain(|e| {
                let gone = matches!(e.edge_type.as_str(), "MENTIONED_IN" | "CO_OCCURS")
                    && (e.source == entity_id || e.target == entity_id);
                if gone {
                    marks.remove(&MockMarkKey::edge(e, MockMarkSide::Source));
                    marks.remove(&MockMarkKey::edge(e, MockMarkSide::Target));
                }
                !gone
            });
            // The co-occurrence weights live on the deleted relationships.
            // Released first: `edge_prune_stale` takes the weights before the
            // edges, so holding both here in the other order could deadlock.
            drop((typed, edges, marks));
            self.co_occurs.lock().await.retain(|w| {
                !(w.tenant_id == ctx.tenant_id
                    && (w.row.src_id == entity_id || w.row.dst_id == entity_id))
            });
            Ok(())
        }

        /// One forget write per family, as the graph backend issues one
        /// statement per family.
        async fn entity_edges_set_retracted(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            entity_id: Uuid,
            mark: Option<Uuid>,
        ) -> anyhow::Result<()> {
            for side in [MockMarkSide::Source, MockMarkSide::Target] {
                self.forget_write_point().await?;
                let edges = self.typed_edges.lock().await;
                let mut marks = self.retract_marks.lock().await;
                for e in edges.iter().filter(|e| {
                    e.tenant_id == ctx.tenant_id
                        && e.session_id == session_id
                        && match side {
                            MockMarkSide::Source => e.src_id == entity_id,
                            MockMarkSide::Target => e.dst_id == entity_id,
                        }
                }) {
                    mock_set_mark(&mut marks, MockMarkKey::typed(e, side), mark);
                }
            }
            for (edge_type, side) in [
                ("MENTIONED_IN", MockMarkSide::Source),
                ("CO_OCCURS", MockMarkSide::Source),
                ("CO_OCCURS", MockMarkSide::Target),
            ] {
                self.forget_write_point().await?;
                let edges = self.edges.lock().await;
                let mut marks = self.retract_marks.lock().await;
                for e in edges.iter().filter(|e| {
                    e.edge_type == edge_type
                        && match side {
                            MockMarkSide::Source => e.source == entity_id,
                            MockMarkSide::Target => e.target == entity_id,
                        }
                }) {
                    mock_set_mark(&mut marks, MockMarkKey::edge(e, side), mark);
                }
            }
            Ok(())
        }

        async fn supersedes_set_retracted(
            &self,
            _ctx: &TenantContext,
            entity_id: Uuid,
            mark: Option<Uuid>,
        ) -> anyhow::Result<()> {
            self.forget_write_point().await?;
            let edges = self.edges.lock().await;
            let mut marks = self.retract_marks.lock().await;
            for e in edges
                .iter()
                .filter(|e| e.edge_type == "SUPERSEDES" && e.entity_id == Some(entity_id))
            {
                mock_set_mark(&mut marks, MockMarkKey::edge(e, MockMarkSide::Source), mark);
            }
            Ok(())
        }

        async fn temporal_set_retracted(
            &self,
            _ctx: &TenantContext,
            entity_id: Uuid,
            mark: Option<Uuid>,
        ) -> anyhow::Result<()> {
            self.forget_write_point().await?;
            let events = self.temporal_events.lock().await;
            let mut marks = self.retract_marks.lock().await;
            for e in events.iter().filter(|e| e.entity_id == entity_id) {
                mock_set_mark(&mut marks, MockMarkKey::Fact(e.event_id), mark);
            }
            Ok(())
        }

        async fn edge_supersedes_list_for_entity(
            &self,
            _ctx: &TenantContext,
            entity_id: Uuid,
        ) -> anyhow::Result<Vec<(Uuid, Uuid)>> {
            let edges = self.edges.lock().await;
            Ok(edges
                .iter()
                .filter(|e| e.edge_type == "SUPERSEDES" && e.entity_id == Some(entity_id))
                .map(|e| (e.source, e.target))
                .collect())
        }

        async fn edge_supersedes_delete(
            &self,
            _ctx: &TenantContext,
            new_event_id: Uuid,
            old_event_id: Uuid,
        ) -> anyhow::Result<()> {
            self.forget_write_point().await?;
            let mut edges = self.edges.lock().await;
            let mut marks = self.retract_marks.lock().await;
            edges.retain(|e| {
                let gone = e.edge_type == "SUPERSEDES"
                    && e.source == new_event_id
                    && e.target == old_event_id;
                if gone {
                    marks.remove(&MockMarkKey::edge(e, MockMarkSide::Source));
                }
                !gone
            });
            Ok(())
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
            self.simulate_fulltext_leg(crate::fulltext_guard::FulltextLeg::ContextBm25)
                .await?;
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
            self.simulate_leg_delay("context_ann").await?;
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

        async fn temporal_edge_delete(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            src_id: Uuid,
            edge_type: &str,
            dst_id: Uuid,
        ) -> anyhow::Result<()> {
            self.temporal_edges.lock().await.retain(|e| {
                !(e.tenant_id == ctx.tenant_id
                    && e.session_id == session_id
                    && e.src_id == src_id
                    && e.edge_type == edge_type
                    && e.dst_id == dst_id)
            });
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
            self.forget_write_point().await?;
            let mut scores = self.confidence_scores.lock().await;
            scores.retain(|s| s.entity_id != entity_id);
            Ok(())
        }

        async fn temporal_delete_by_entity(
            &self,
            ctx: &TenantContext,
            entity_id: Uuid,
        ) -> anyhow::Result<usize> {
            self.forget_write_point().await?;
            let mut events = self.temporal_events.lock().await;
            let mut marks = self.retract_marks.lock().await;
            let before = events.len();
            events.retain(|e| {
                let gone = e.tenant_id == ctx.tenant_id && e.entity_id == entity_id;
                if gone {
                    marks.remove(&MockMarkKey::Fact(e.event_id));
                }
                !gone
            });
            Ok(before - events.len())
        }

        async fn derived_cache_delete_by_entity(
            &self,
            _ctx: &TenantContext,
            entity_id: Uuid,
        ) -> anyhow::Result<usize> {
            self.forget_write_point().await?;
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
            if let Some(message) = self.force_consolidation_request_error.lock().await.as_ref() {
                anyhow::bail!("{message}");
            }
            let mut requests = self.consolidation_requests.lock().await;
            if let Some(request) = requests
                .iter_mut()
                .find(|r| r.tenant_id == ctx.tenant_id && r.session_id == session_id)
            {
                // A terminal request must be REOPENED, not left closed: the row
                // is created by a session's first write and a `Completed`/`Failed`
                // state is otherwise permanent (`claim` refuses both). Without
                // this, new content in an already-consolidated session is never
                // consolidated again and a failed run is never retried — the
                // request row becomes a tombstone.
                //
                // Every write bumps the generation, as one step. A `Pending`
                // request keeps its `requested_at` (restamping it would keep
                // resetting the row the worker is about to claim). A `Leased`
                // one keeps its lease (a write must not steal a live lease);
                // the bump is what makes its completion re-queue it.
                request.generation = Some(
                    request
                        .generation
                        .unwrap_or(0)
                        .checked_add(1)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "consolidation generation overflow for session {session_id}"
                            )
                        })?,
                );
                match request.state {
                    ConsolidationRequestState::Pending | ConsolidationRequestState::Leased => {
                        return Ok(());
                    }
                    ConsolidationRequestState::Completed | ConsolidationRequestState::Failed => {
                        request.state = ConsolidationRequestState::Pending;
                        request.requested_at = jiff::Timestamp::now();
                        request.completed_at = None;
                        request.last_error = None;
                        request.lease_owner = None;
                        request.lease_expires_at = None;
                    }
                }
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
                generation: Some(1),
                claimed_generation: None,
                lease_version: None,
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
                ConsolidationRequestState::Leased => {
                    crate::types::consolidation_lease_takeover_due(request.lease_expires_at, now)
                }
                ConsolidationRequestState::Completed | ConsolidationRequestState::Failed => false,
            };

            if !claimable {
                return Ok(false);
            }

            request.state = ConsolidationRequestState::Leased;
            request.lease_owner = Some(lease_owner.to_string());
            request.lease_expires_at = Some(lease_expires_at);
            request.attempt_count += 1;
            request.claimed_generation = request.generation;
            request.lease_version = Some(request.lease_version.unwrap_or(0).saturating_add(1));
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
                request.lease_version = Some(request.lease_version.unwrap_or(0).saturating_add(1));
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
            open_run: Option<crate::types::OpenRun>,
        ) -> anyhow::Result<()> {
            let now = jiff::Timestamp::now();
            let mut requests = self.consolidation_requests.lock().await;
            let Some(request) = requests
                .iter_mut()
                .find(|r| r.tenant_id == ctx.tenant_id && r.session_id == session_id)
            else {
                anyhow::bail!("consolidation request not found for session {session_id}");
            };

            // As the CQL backend: only the holder completes. A run that lost
            // its lease finished its work, but the request is not its to close.
            if request.state != ConsolidationRequestState::Leased
                || request.lease_owner.as_deref() != Some(lease_owner)
            {
                anyhow::bail!(
                    "consolidation lease for session {session_id} is not owned by {lease_owner}"
                );
            }

            let status = result.status.clone();
            if request.rerun_requested() {
                // A write landed mid-run: re-queue rather than close.
                request.state = ConsolidationRequestState::Pending;
                request.requested_at = now;
                request.completed_at = None;
            } else {
                request.state = if status == "success" {
                    ConsolidationRequestState::Completed
                } else {
                    ConsolidationRequestState::Failed
                };
                request.completed_at = Some(now);
            }
            request.lease_owner = None;
            request.lease_expires_at = None;
            request.last_error = result.error.clone();

            drop(requests);
            let (run_id, started_at) = match open_run {
                Some(open) => (open.run_id, open.started_at),
                None => (Uuid::new_v4(), now),
            };
            self.consolidation_run_insert(
                ctx,
                &ConsolidationRun {
                    tenant_id: ctx.tenant_id,
                    session_id,
                    run_id,
                    lease_owner: Some(lease_owner.to_string()),
                    started_at,
                    finished_at: Some(now),
                    status,
                    entities_processed: result.entities_processed,
                    connections_created: result.connections_created,
                    error: result.error,
                },
            )
            .await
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
                                && r.lease_expires_at.is_some()
                                && crate::types::consolidation_lease_takeover_due(
                                    r.lease_expires_at,
                                    now,
                                )))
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
            // UPSERT, matching the real table. `consolidation_runs` is keyed
            // ((tenant_id, session_id), run_id), so an INSERT reusing a run_id
            // replaces that row rather than adding one. A mock that pushes
            // unconditionally can never fail a test about duplicate run rows,
            // which is exactly the class of bug this storage has.
            let mut runs = self.consolidation_runs.lock().await;
            match runs.iter_mut().find(|existing| {
                existing.tenant_id == run.tenant_id
                    && existing.session_id == run.session_id
                    && existing.run_id == run.run_id
            }) {
                Some(existing) => *existing = run.clone(),
                None => runs.push(run.clone()),
            }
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
    pub(crate) mod tests {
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

        /// GAP-23: a lease is taken over only once it is expired by more than
        /// the clock-skew margin, as judged by the claimer.
        #[tokio::test]
        async fn a_lease_just_past_expiry_is_not_taken_over() {
            // REGRESSION. Expiry was judged by the claimer's clock with no
            // margin: a holder whose clock ran a few seconds behind the
            // claimer's was overtaken while it still believed — correctly, by
            // its own clock — that it held the lease.
            let storage = MockStorage::new();
            let ctx = test_ctx();
            let session_id = Uuid::new_v4();
            let just_lapsed = jiff::Timestamp::now()
                .checked_sub(jiff::Span::new().seconds(5))
                .expect("timestamp arithmetic stays in range");
            storage
                .consolidation_request_upsert(&ctx, session_id)
                .await
                .unwrap();
            assert!(
                storage
                    .consolidation_request_claim(&ctx, session_id, "replica-a", just_lapsed)
                    .await
                    .unwrap()
            );
            assert!(
                !storage
                    .consolidation_request_claim(
                        &ctx,
                        session_id,
                        "replica-b",
                        jiff::Timestamp::now()
                            .checked_add(jiff::Span::new().minutes(5))
                            .expect("timestamp arithmetic stays in range"),
                    )
                    .await
                    .unwrap(),
                "a lease 5s past expiry is inside the skew margin and still the holder's"
            );
        }

        /// GAP-25: a write that lands during a leased run is consolidated.
        #[tokio::test]
        async fn a_write_during_a_leased_run_requeues_the_request() {
            // REGRESSION. The reopen only touched `completed`/`failed` rows, so
            // a write that arrived while a run held the lease changed nothing:
            // the run (which may already have read the session) completed the
            // row, and the write was never consolidated unless another came.
            let storage = MockStorage::new();
            let ctx = test_ctx();
            let session_id = Uuid::new_v4();
            let expires = jiff::Timestamp::now()
                .checked_add(jiff::Span::new().minutes(5))
                .expect("timestamp arithmetic stays in range");
            storage
                .consolidation_request_upsert(&ctx, session_id)
                .await
                .unwrap();
            assert!(
                storage
                    .consolidation_request_claim(&ctx, session_id, "replica-a", expires)
                    .await
                    .unwrap()
            );

            // A write arrives mid-run.
            storage
                .consolidation_request_upsert(&ctx, session_id)
                .await
                .unwrap();

            storage
                .consolidation_request_complete(
                    &ctx,
                    session_id,
                    "replica-a",
                    ConsolidationResult {
                        status: "success".to_string(),
                        entities_processed: 1,
                        connections_created: 0,
                        error: None,
                    },
                    None,
                )
                .await
                .unwrap();

            let request = storage
                .consolidation_request_get(&ctx, session_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                request.state,
                ConsolidationRequestState::Pending,
                "the mid-run write must leave the request pending, not completed"
            );
            assert_eq!(request.lease_owner, None);
            // And the next run claims it like any pending row.
            assert!(
                storage
                    .consolidation_request_claim(&ctx, session_id, "replica-b", expires)
                    .await
                    .unwrap()
            );
        }

        /// GAP-25: without a mid-run write, completion still completes.
        #[tokio::test]
        async fn a_run_with_no_concurrent_write_completes() {
            let storage = MockStorage::new();
            let ctx = test_ctx();
            let session_id = Uuid::new_v4();
            let expires = jiff::Timestamp::now()
                .checked_add(jiff::Span::new().minutes(5))
                .expect("timestamp arithmetic stays in range");
            storage
                .consolidation_request_upsert(&ctx, session_id)
                .await
                .unwrap();
            // A write BEFORE the claim is part of what the run reads.
            storage
                .consolidation_request_upsert(&ctx, session_id)
                .await
                .unwrap();
            assert!(
                storage
                    .consolidation_request_claim(&ctx, session_id, "replica-a", expires)
                    .await
                    .unwrap()
            );
            storage
                .consolidation_request_complete(
                    &ctx,
                    session_id,
                    "replica-a",
                    ConsolidationResult {
                        status: "success".to_string(),
                        entities_processed: 1,
                        connections_created: 0,
                        error: None,
                    },
                    None,
                )
                .await
                .unwrap();
            let request = storage
                .consolidation_request_get(&ctx, session_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(request.state, ConsolidationRequestState::Completed);
        }

        #[tokio::test]
        async fn consolidation_renew_extends_lease() {
            let storage = MockStorage::new();
            let ctx = test_ctx();
            let session_id = Uuid::new_v4();
            let first_expires = jiff::Timestamp::now()
                .checked_add(jiff::Span::new().minutes(5))
                .expect("timestamp arithmetic stays in range");
            let extended_expires = jiff::Timestamp::now()
                .checked_add(jiff::Span::new().minutes(20))
                .expect("timestamp arithmetic stays in range");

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
        async fn consolidation_write_after_completion_reopens_the_request() {
            // A session's consolidation request is TERMINAL once the worker
            // completes it (or fails it), because `consolidation_request_upsert`
            // is `IF NOT EXISTS`: the row is created by the FIRST write and never
            // reopened. So new content in an already-consolidated session can
            // never be consolidated again, and a failed run can never be
            // retried — the request row is a permanent tombstone.
            //
            // This is the shape that failed on the live cluster: the readiness
            // probes create the row, the worker consumes it, and the session's
            // real write afterwards finds a terminal row and never becomes
            // claimable.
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
                        entities_processed: 1,
                        connections_created: 0,
                        error: None,
                    },
                    None,
                )
                .await
                .unwrap();
            assert_eq!(
                storage
                    .consolidation_request_get(&ctx, session_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                ConsolidationRequestState::Completed
            );

            // New content arrives in the same session.
            storage
                .consolidation_request_upsert(&ctx, session_id)
                .await
                .unwrap();

            let request = storage
                .consolidation_request_get(&ctx, session_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                request.state,
                ConsolidationRequestState::Pending,
                "a write after a completed consolidation must reopen the request, \
                 otherwise new content is never consolidated again"
            );
            assert!(
                request.completed_at.is_none(),
                "reopening must clear the completion stamp: {request:?}"
            );

            // And it must be claimable again.
            assert!(
                storage
                    .consolidation_request_claim(
                        &ctx,
                        session_id,
                        "replica-b",
                        jiff::Timestamp::now()
                            .checked_add(jiff::Span::new().minutes(5))
                            .expect("timestamp arithmetic stays in range"),
                    )
                    .await
                    .unwrap(),
                "the reopened request must be claimable"
            );
        }

        #[tokio::test]
        async fn consolidation_write_after_failure_reopens_the_request() {
            // A failed consolidation must be retryable by the next write; a
            // `Failed` row is currently terminal, so one transient failure makes
            // the session permanently unconsolidatable.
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
                        status: "failed".into(),
                        entities_processed: 0,
                        connections_created: 0,
                        error: Some("transient".into()),
                    },
                    None,
                )
                .await
                .unwrap();
            assert_eq!(
                storage
                    .consolidation_request_get(&ctx, session_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                ConsolidationRequestState::Failed
            );

            storage
                .consolidation_request_upsert(&ctx, session_id)
                .await
                .unwrap();

            let request = storage
                .consolidation_request_get(&ctx, session_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                request.state,
                ConsolidationRequestState::Pending,
                "a write after a failed consolidation must make it retryable"
            );
            assert!(
                request.last_error.is_none(),
                "reopening must clear the previous error: {request:?}"
            );
        }

        #[tokio::test]
        async fn consolidation_write_does_not_steal_a_live_lease() {
            // Reopening must not disturb a run that is in flight: a write during
            // consolidation may not hand the lease to another replica mid-run.
            let storage = MockStorage::new();
            let ctx = test_ctx();
            let session_id = Uuid::new_v4();
            let expires = jiff::Timestamp::now()
                .checked_add(jiff::Span::new().minutes(5))
                .expect("timestamp arithmetic stays in range");

            storage
                .consolidation_request_upsert(&ctx, session_id)
                .await
                .unwrap();
            storage
                .consolidation_request_claim(&ctx, session_id, "replica-a", expires)
                .await
                .unwrap();

            storage
                .consolidation_request_upsert(&ctx, session_id)
                .await
                .unwrap();

            let request = storage
                .consolidation_request_get(&ctx, session_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                request.state,
                ConsolidationRequestState::Leased,
                "a write must not release a live lease"
            );
            assert_eq!(request.lease_owner.as_deref(), Some("replica-a"));
            assert_eq!(request.lease_expires_at, Some(expires));
        }

        #[tokio::test]
        async fn consolidation_upsert_is_idempotent_while_pending() {
            let storage = MockStorage::new();
            let ctx = test_ctx();
            let session_id = Uuid::new_v4();

            storage
                .consolidation_request_upsert(&ctx, session_id)
                .await
                .unwrap();
            let first = storage
                .consolidation_request_get(&ctx, session_id)
                .await
                .unwrap()
                .unwrap();

            storage
                .consolidation_request_upsert(&ctx, session_id)
                .await
                .unwrap();
            let second = storage
                .consolidation_request_get(&ctx, session_id)
                .await
                .unwrap()
                .unwrap();

            assert_eq!(second.state, ConsolidationRequestState::Pending);
            assert_eq!(
                first.requested_at, second.requested_at,
                "a repeated write while a request is already pending must not \
                 restamp it (it would starve a claimable request forever)"
            );
            assert_eq!(second.attempt_count, 0);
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
                    // This test never opens a run, so completion writes a
                    // standalone terminal row.
                    None,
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

        /// One consolidation run must leave ONE row, and it must be terminal.
        ///
        /// The worker opens a run by inserting a row with `status: "running"`
        /// and its own `run_id` (ferrosa-memory-mcp/src/main.rs), then calls
        /// `consolidation_request_complete`. Completion mints a FRESH
        /// `run_id` and inserts a second row, so the first is never closed and
        /// stays "running" for the life of the table.
        ///
        /// Measured on the live cluster 2026-09-14: 3,759 rows, 1,921
        /// "running" and 1,838 "success", and 646 of 657 sessions had exactly
        /// equal counts of each — start and finish records of the same runs,
        /// not stalled work. It reads as a worker hanging half the time. It
        /// cost a wrong diagnosis on this very investigation before the
        /// pairing was checked, which is the strongest argument that the
        /// current shape is not merely untidy.
        ///
        /// Two consequences beyond the miscount: the table grows at twice the
        /// rate it should, and no reader can correlate a start with its finish
        /// because the two rows share no identifier.
        #[tokio::test]
        async fn a_completed_run_leaves_one_terminal_row_not_a_stranded_running_one() {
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

            // What the worker does first: open the run so an operator can see
            // it in flight.
            let run_id = Uuid::now_v7();
            let started_at = jiff::Timestamp::now()
                .checked_sub(jiff::Span::new().seconds(30))
                .expect("timestamp arithmetic stays in range");
            storage
                .consolidation_run_insert(
                    &ctx,
                    &ConsolidationRun {
                        tenant_id: ctx.tenant_id,
                        session_id,
                        run_id,
                        lease_owner: Some("replica-a".into()),
                        started_at,
                        finished_at: None,
                        status: "running".into(),
                        entities_processed: 0,
                        connections_created: 0,
                        error: None,
                    },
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
                    Some(crate::types::OpenRun { run_id, started_at }),
                )
                .await
                .unwrap();

            let runs = storage.consolidation_runs.lock().await.clone();
            let mine: Vec<_> = runs
                .iter()
                .filter(|r| r.tenant_id == ctx.tenant_id && r.session_id == session_id)
                .collect();

            assert_eq!(
                mine.len(),
                1,
                "one run must leave one row; found {} — statuses {:?}",
                mine.len(),
                mine.iter().map(|r| r.status.as_str()).collect::<Vec<_>>()
            );
            let run = mine[0];
            assert_eq!(run.status, "success");
            assert!(
                run.finished_at.is_some(),
                "the surviving row must be terminal"
            );
            assert_eq!(
                run.run_id, run_id,
                "completion must close the run the worker opened, not mint a new id"
            );
            assert_eq!(
                run.started_at, started_at,
                "closing a run must keep when it STARTED — an upsert rewrites every \
                 column, so a completion that supplies its own start silently turns \
                 every duration into the wrong number"
            );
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
            let pruned = storage
                .warmth_decay_all(
                    &ctx,
                    sid,
                    jiff::Timestamp::now()
                        .checked_add(jiff::Span::new().hours(10))
                        .expect("timestamp arithmetic stays in range"),
                )
                .await
                .unwrap();
            assert_eq!(pruned, 0); // 5.0 * exp(-0.1 * 10 * 1.0) ~ 1.84 > 0.01

            // Heavy decay should prune
            let pruned = storage
                .warmth_decay_all(
                    &ctx,
                    sid,
                    jiff::Timestamp::now()
                        .checked_add(jiff::Span::new().hours(110))
                        .expect("timestamp arithmetic stays in range"),
                )
                .await
                .unwrap();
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

#[cfg(test)]
pub(crate) use mock::MockStorage;
