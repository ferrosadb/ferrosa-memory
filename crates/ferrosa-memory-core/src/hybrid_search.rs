//! Hybrid search — multi-strategy retrieval with Reciprocal Rank Fusion.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::importance::{DerivedImportanceInput, compute_derived_importance};
use crate::storage::{Scored, Storage};
use crate::types::{EntityEntry, TenantContext};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpandedChunkContext {
    pub chunk_id: Uuid,
    pub document_id: Uuid,
    pub ordinal: i32,
    pub position: String,
    pub distance: usize,
    pub token_count: i32,
    pub section_path: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub id: Uuid,
    pub source: String,
    pub memory_kind: String,
    pub content: String,
    pub score: f64,
    pub result_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev_chunk_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_chunk_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expanded_context: Vec<ExpandedChunkContext>,
    /// The id `get` takes for this result, when it is not `id`. Set for board
    /// tasks: `id` is a one-way hash of the board id, used only for fusion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetch_id: Option<String>,
}

/// A board task hit as a fused search result at `rank` within its leg.
fn task_result(hit: crate::task_board_search::TaskBoardHit, rank: usize) -> SearchResult {
    SearchResult {
        id: crate::task_board_search::result_id(&hit.task_id),
        source: "task_board".to_owned(),
        memory_kind: classify_memory_kind("task", "task_board", None).to_owned(),
        content: crate::task_board_search::result_content(&hit),
        // Positional decay, like every other leg: RRF reads the position, and
        // the leg already ordered by folded-term coverage.
        score: 1.0 - (rank as f64 * 0.05).min(0.5),
        result_type: "task".to_owned(),
        document_id: None,
        prev_chunk_id: None,
        next_chunk_id: None,
        hint: None,
        expanded_context: Vec::new(),
        fetch_id: Some(hit.task_id),
    }
}

/// Deterministic descending-score ordering. Score ties fall back to stable
/// result identity so retrieval does not vary with `HashMap` iteration order
/// across processes.
pub(crate) fn cmp_search_results(a: &SearchResult, b: &SearchResult) -> std::cmp::Ordering {
    b.score
        .total_cmp(&a.score)
        .then_with(|| a.result_type.cmp(&b.result_type))
        .then_with(|| a.source.cmp(&b.source))
        .then_with(|| a.id.cmp(&b.id))
}

/// Order source hits by native relevance before RRF. Ties fall back to the
/// item's stable UUID so equal BM25 scores cannot depend on engine/arrival
/// order. The final fused score remains RRF-scaled; only the rank within this
/// source is affected.
fn order_scored<T, F>(hits: Vec<Scored<T>>, id: F) -> Vec<Scored<T>>
where
    F: Fn(&T) -> Uuid,
{
    let mut hits = hits;
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| id(&a.item).cmp(&id(&b.item)))
    });
    hits
}

pub fn classify_memory_kind(
    result_type: &str,
    source: &str,
    entity_type: Option<&str>,
) -> &'static str {
    match result_type {
        "context_segment" | "fold" => "episodic",
        "task" => "procedural",
        "entity" => match entity_type.unwrap_or_default() {
            "procedure" | "policy_preference" | "decision" | "pattern" | "skill" => "procedural",
            "conversation" | "message" | "turn" => "episodic",
            _ => "semantic",
        },
        "document_chunk" if source.contains("procedure") => "procedural",
        "document_chunk" => "semantic",
        _ => "semantic",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateSourceStats {
    pub source: String,
    pub candidates: usize,
    pub unique_candidates: usize,
    pub weight: f64,
    /// Wall-clock time the leg that produced this source spent, summed over
    /// every session partition it read. A leg read for several partitions
    /// appears once per partition here, each entry carrying the same total.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// Wall-clock time each step of one search spent, keyed by step name.
///
/// A step that runs once per session partition accumulates. Every step that
/// ran is present, including a leg that answered with nothing, which is
/// exactly the leg `sources` cannot show. Measured with the tokio clock so a
/// paused-clock test sees simulated delays.
#[derive(Debug, Clone, Default)]
pub struct LegTimings {
    totals: std::collections::BTreeMap<&'static str, std::time::Duration>,
}

impl LegTimings {
    /// Add `elapsed` to `leg`'s total.
    pub fn add(&mut self, leg: &'static str, elapsed: std::time::Duration) {
        *self.totals.entry(leg).or_default() += elapsed;
    }

    /// Run `step` and charge its wall-clock time to `leg`.
    pub async fn time<T>(
        &mut self,
        leg: &'static str,
        step: impl std::future::Future<Output = T>,
    ) -> T {
        let started = tokio::time::Instant::now();
        let out = step.await;
        self.add(leg, started.elapsed());
        out
    }

    /// The breakdown in whole milliseconds.
    pub fn to_ms(&self) -> std::collections::BTreeMap<String, u64> {
        self.totals
            .iter()
            .map(|(leg, elapsed)| ((*leg).to_owned(), elapsed.as_millis() as u64))
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchDiagnostics {
    pub requested_limit: usize,
    pub source_limit: usize,
    pub total_candidates: usize,
    pub unique_candidates: usize,
    pub sources: Vec<CandidateSourceStats>,
    /// How many retrieval round trips this search issued: one per (session
    /// partition x enabled leg). The legs run sequentially today, so this is a
    /// direct multiplier on latency and explains a slow search far better than
    /// any single leg's timing — `scope=both` with the default profile is 27.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub retrieval_fanout: usize,
    /// Actionable, non-fatal conditions encountered while assembling results.
    /// These are part of the response so a degraded result cannot look like a
    /// healthy miss to a client.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Wall-clock milliseconds per search step ([`LegTimings`]): every leg
    /// that ran, plus `datalog_frontier`, `workspace`, the bounded fallback
    /// scan, `fusion` and `retrieval_trace`.
    #[serde(default)]
    pub timings_ms: std::collections::BTreeMap<String, u64>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchOutput {
    pub results: Vec<SearchResult>,
    pub diagnostics: SearchDiagnostics,
}

/// Weights for the RRF fusion, one per candidate source.
///
/// There are 17 weighted channels, in six families:
///
/// | family                 | channels                                          |
/// |------------------------|---------------------------------------------------|
/// | vector / ANN           | `ann`, `context_ann`, `document_ann`              |
/// | lexical BM25 / FTS     | `entity_content_fts`, `context_bm25`, `document_bm25` |
/// | phonetic               | `phonetic`, `document_phonetic`                   |
/// | graph                  | `pagerank`, `datalog_frontier`, `reputation`      |
/// | workspace / recency    | `workspace`, `warmth`                             |
/// | memory-type structural | `scene`, `profile`, `foresight`, `fold`           |
///
/// Defaults are NOT uniform: they span 0.5 (`reputation`) to 4.0
/// (`datalog_frontier`), so a derived-fact hit outranks a reputation hit by 8x
/// at equal rank. Treat the defaults as a tuned ranking, not a neutral one.
///
/// Set a weight to 0.0 to disable that source: `source_enabled` skips the query
/// and `rrf_merge` drops the list, so a disabled channel costs nothing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FusionConfig {
    pub phonetic_weight: f64,
    /// Weight for entity CONTENT-body lexical hits (native FTS on
    /// context_snippet) — the embeddings-free content recall path.
    pub entity_content_fts_weight: f64,
    /// Weight for consolidation SCENE hits (coherent multi-entity clusters
    /// surfaced as semantic units). Slightly above entity weights so a strongly
    /// matching scene ranks ahead of its individual member entities.
    pub scene_weight: f64,
    /// Weight for the per-session workspace PROFILE (durable session gist,
    /// injected as always-on context). Modest so it informs but doesn't crowd
    /// out query-specific hits.
    pub profile_weight: f64,
    /// Weight for time-bounded FORESIGHT facts (surfaced only while valid at
    /// the query's as-of time). Above entity weights — an active deadline or
    /// constraint should rank prominently when it matches the query.
    pub foresight_weight: f64,
    pub ann_weight: f64,
    pub fold_weight: f64,
    pub context_bm25_weight: f64,
    pub context_ann_weight: f64,
    pub document_bm25_weight: f64,
    pub document_ann_weight: f64,
    pub document_phonetic_weight: f64,
    pub datalog_frontier_weight: f64,
    pub warmth_weight: f64,
    pub pagerank_weight: f64,
    /// Reputation signal weight. Moderate (0.5) to demote bad entities
    /// without a single negative event burying good information.
    pub reputation_weight: f64,
    /// Workspace affinity signal weight. Boosts entities learned in or near
    /// the caller's working directory without filtering out global knowledge.
    pub workspace_weight: f64,
    /// Weight for the board-task leg.
    ///
    /// Deliberately outside the fusion profiles' tuning surface: the board is a
    /// separate tenant-scoped store, not part of the entity/document corpus the
    /// profiles (and `zero_all`) shape, so a profile choice cannot silently
    /// disable it. Set it to 0.0 explicitly to search the corpus alone.
    ///
    /// `#[serde(default)]` keeps every config already on disk deserializing.
    #[serde(default = "default_task_board_weight")]
    pub task_board_weight: f64,
}

/// Default board-task leg weight: above the entity channels, because a board
/// row is a statement somebody made about the same work the query is about.
fn default_task_board_weight() -> f64 {
    2.0
}

/// Entity content-body lexical weight, shared by the default and every lexical
/// profile so they cannot drift apart.
const CONTENT_FTS_WEIGHT: f64 = 1.5;

impl Default for FusionConfig {
    fn default() -> Self {
        Self {
            phonetic_weight: 1.0,
            entity_content_fts_weight: CONTENT_FTS_WEIGHT,
            scene_weight: 1.8,
            profile_weight: 1.0,
            foresight_weight: 1.6,
            ann_weight: 1.0,
            fold_weight: 1.0,
            context_bm25_weight: 1.5,
            context_ann_weight: 1.0,
            document_bm25_weight: 2.5,
            document_ann_weight: 1.5,
            document_phonetic_weight: 1.0,
            datalog_frontier_weight: 4.0,
            warmth_weight: 1.0,
            pagerank_weight: 1.0,
            reputation_weight: 0.5,
            workspace_weight: 2.0,
            task_board_weight: default_task_board_weight(),
        }
    }
}

impl FusionConfig {
    pub fn requires_query_embedding(&self) -> bool {
        source_enabled(self.ann_weight)
            || source_enabled(self.fold_weight)
            || source_enabled(self.context_ann_weight)
            || source_enabled(self.document_ann_weight)
            || source_enabled(self.scene_weight)
    }

    pub fn profile(name: &str) -> Option<Self> {
        let mut config = Self::default();
        match name {
            "default" | "all" => Some(config),
            // Every profile with a lexical leg also searches entity CONTENT.
            // `zero_all` clears entity_content_fts_weight, and until this was
            // restored per profile no profile the auto-selector could choose
            // searched the text `ingest` stores -- only its name (phonetic).
            // `every_auto_selectable_profile_searches_entity_content` in
            // dispatch.rs holds that line. `semantic-only` stays vector-only
            // by definition.
            "auto" => {
                config.zero_all();
                config.entity_content_fts_weight = CONTENT_FTS_WEIGHT;
                config.context_bm25_weight = 1.5;
                config.document_bm25_weight = 2.5;
                config.phonetic_weight = 1.0;
                config.ann_weight = 1.0;
                config.fold_weight = 1.0;
                config.context_ann_weight = 1.0;
                config.document_ann_weight = 1.5;
                Some(config)
            }
            "bm25-only" => {
                config.zero_all();
                config.entity_content_fts_weight = CONTENT_FTS_WEIGHT;
                config.context_bm25_weight = 1.5;
                config.document_bm25_weight = 2.5;
                Some(config)
            }
            "semantic-only" => {
                config.zero_all();
                config.ann_weight = 1.0;
                config.fold_weight = 1.0;
                config.context_ann_weight = 1.0;
                config.document_ann_weight = 1.5;
                Some(config)
            }
            // Session-memory intent: conversational/temporal recall of recent
            // work. Weight session context (segments + folds) and warmth up and
            // leave document_* at zero — the target is the current trajectory,
            // not the document corpus.
            "session-semantic" => {
                config.zero_all();
                config.entity_content_fts_weight = CONTENT_FTS_WEIGHT;
                config.context_bm25_weight = 2.0;
                config.context_ann_weight = 1.5;
                config.phonetic_weight = 1.0;
                config.ann_weight = 1.0;
                config.fold_weight = 1.5;
                config.warmth_weight = 2.0;
                config.workspace_weight = 1.0;
                Some(config)
            }
            // Corpus-reference intent: the query points at the document corpus
            // (papers, citations). Boost document sources; keep a little entity
            // context so a referenced concept's entity can still surface.
            "corpus-reference" => {
                config.zero_all();
                config.entity_content_fts_weight = 1.0;
                config.document_bm25_weight = 3.0;
                config.document_ann_weight = 2.0;
                config.context_bm25_weight = 1.0;
                config.context_ann_weight = 1.0;
                config.ann_weight = 1.0;
                config.fold_weight = 0.5;
                Some(config)
            }
            "bm25-semantic" => {
                config.zero_all();
                config.entity_content_fts_weight = CONTENT_FTS_WEIGHT;
                config.context_bm25_weight = 1.5;
                config.document_bm25_weight = 2.5;
                config.ann_weight = 1.0;
                config.fold_weight = 1.0;
                config.context_ann_weight = 1.0;
                config.document_ann_weight = 1.5;
                Some(config)
            }
            "bm25-semantic-workspace" => {
                config.zero_all();
                config.entity_content_fts_weight = CONTENT_FTS_WEIGHT;
                config.context_bm25_weight = 1.5;
                config.document_bm25_weight = 2.5;
                config.ann_weight = 1.0;
                config.fold_weight = 1.0;
                config.context_ann_weight = 1.0;
                config.document_ann_weight = 1.5;
                config.workspace_weight = 2.0;
                config.datalog_frontier_weight = 4.0;
                Some(config)
            }
            "bm25-semantic-phonetic" => {
                config.zero_all();
                config.entity_content_fts_weight = CONTENT_FTS_WEIGHT;
                config.context_bm25_weight = 1.5;
                config.document_bm25_weight = 2.5;
                config.ann_weight = 1.0;
                config.fold_weight = 1.0;
                config.context_ann_weight = 1.0;
                config.document_ann_weight = 1.5;
                config.phonetic_weight = 1.0;
                config.document_phonetic_weight = 1.0;
                config.datalog_frontier_weight = 4.0;
                Some(config)
            }
            "bm25-semantic-phonetic-workspace" => {
                config.zero_all();
                config.entity_content_fts_weight = CONTENT_FTS_WEIGHT;
                config.context_bm25_weight = 1.5;
                config.document_bm25_weight = 2.5;
                config.ann_weight = 1.0;
                config.fold_weight = 1.0;
                config.context_ann_weight = 1.0;
                config.document_ann_weight = 1.5;
                config.phonetic_weight = 1.0;
                config.document_phonetic_weight = 1.0;
                config.workspace_weight = 2.0;
                config.datalog_frontier_weight = 4.0;
                Some(config)
            }
            _ => None,
        }
    }

    fn zero_all(&mut self) {
        self.phonetic_weight = 0.0;
        self.entity_content_fts_weight = 0.0;
        self.scene_weight = 0.0;
        self.profile_weight = 0.0;
        self.foresight_weight = 0.0;
        self.ann_weight = 0.0;
        self.fold_weight = 0.0;
        self.context_bm25_weight = 0.0;
        self.context_ann_weight = 0.0;
        self.document_bm25_weight = 0.0;
        self.document_ann_weight = 0.0;
        self.document_phonetic_weight = 0.0;
        self.datalog_frontier_weight = 0.0;
        self.warmth_weight = 0.0;
        self.pagerank_weight = 0.0;
        self.reputation_weight = 0.0;
        self.workspace_weight = 0.0;
    }

    pub fn set_weight(&mut self, key: &str, weight: f64) -> bool {
        match key {
            "phonetic" | "entity_phonetic" | "phonetic_weight" => {
                self.phonetic_weight = weight;
                true
            }
            "entity_content_fts" | "content_fts" | "entity_content_fts_weight" => {
                self.entity_content_fts_weight = weight;
                true
            }
            "ann" | "entity_ann" | "ann_weight" => {
                self.ann_weight = weight;
                true
            }
            "fold" | "fold_ann" | "fold_weight" => {
                self.fold_weight = weight;
                true
            }
            "context_bm25" | "context_bm25_weight" => {
                self.context_bm25_weight = weight;
                true
            }
            "context_ann" | "context_ann_weight" => {
                self.context_ann_weight = weight;
                true
            }
            "document_bm25" | "document_bm25_weight" => {
                self.document_bm25_weight = weight;
                true
            }
            "document_ann" | "document_ann_weight" => {
                self.document_ann_weight = weight;
                true
            }
            "document_phonetic" | "document_phonetic_weight" => {
                self.document_phonetic_weight = weight;
                true
            }
            "datalog_frontier" | "datalog" | "datalog_frontier_weight" => {
                self.datalog_frontier_weight = weight;
                true
            }
            "warmth" | "warmth_weight" => {
                self.warmth_weight = weight;
                true
            }
            "pagerank" | "graph" | "pagerank_weight" => {
                self.pagerank_weight = weight;
                true
            }
            "reputation" | "reputation_weight" => {
                self.reputation_weight = weight;
                true
            }
            "workspace" | "workspace_weight" => {
                self.workspace_weight = weight;
                true
            }
            "task_board" | "board" | "task_board_weight" => {
                self.task_board_weight = weight;
                true
            }
            _ => false,
        }
    }
}

fn source_enabled(weight: f64) -> bool {
    weight > 0.0
}

/// Reciprocal Rank Fusion: merge ranked lists with per-signal weights.
///
/// Each item's RRF score is `sum(weight_i / (k + rank + 1))` across all lists
/// where it appears. The `k` parameter (typically 60) controls how much
/// lower-ranked items are penalized. Each list's contribution is scaled by
/// the corresponding entry in `weights` (defaults to 1.0 if not provided).
fn rrf_merge(lists: Vec<Vec<SearchResult>>, k: f64, weights: &[f64]) -> Vec<SearchResult> {
    assert!(k >= 0.0, "RRF k parameter must be non-negative");

    let mut scores: HashMap<Uuid, (f64, SearchResult)> = HashMap::new();
    for (list_idx, list) in lists.into_iter().enumerate() {
        let weight = weights.get(list_idx).copied().unwrap_or(1.0);
        if weight <= 0.0 {
            continue;
        }
        for (rank, item) in list.into_iter().enumerate() {
            let rrf_score = weight / (k + rank as f64 + 1.0);
            scores
                .entry(item.id)
                .and_modify(|(s, _)| *s += rrf_score)
                .or_insert((rrf_score, item));
        }
    }
    let mut merged: Vec<SearchResult> = scores
        .into_values()
        .map(|(score, mut r)| {
            r.score = score;
            r
        })
        .collect();
    merged.sort_by(cmp_search_results);
    merged
}

fn prune_disabled_source_lists(
    lists: Vec<Vec<SearchResult>>,
    weights: Vec<f64>,
) -> (Vec<Vec<SearchResult>>, Vec<f64>) {
    lists
        .into_iter()
        .zip(weights)
        .filter(|(_, weight)| *weight > 0.0)
        .unzip()
}

fn metadata_stub(content: &str) -> bool {
    content.trim_start().starts_with("BOOK METADATA |")
}

fn bibliographic_query(query_terms: &HashSet<String>) -> bool {
    query_terms.iter().any(|term| {
        matches!(
            term.as_str(),
            "book"
                | "books"
                | "author"
                | "authors"
                | "metadata"
                | "publisher"
                | "published"
                | "edition"
                | "title"
                | "titles"
                | "corpus"
        )
    })
}

fn collapse_duplicate_document_chunks(results: Vec<SearchResult>) -> Vec<SearchResult> {
    dedup_source_spans(results)
}

/// Collapse an entity's full-content projection into its context-fetchable chunk.
/// Runtime projections use the parent entity UUID as `document_id`; exact-UUID
/// fusion has already made entity IDs unique. Full content must also match:
/// partial chunks do not supersede their entity, and distinct chunk UUIDs remain
/// distinct spans even when their text is identical. No storage lookup is needed.
pub(crate) fn dedup_source_spans(results: Vec<SearchResult>) -> Vec<SearchResult> {
    let entity_slots: HashMap<Uuid, usize> = results
        .iter()
        .enumerate()
        .filter(|(_, result)| result.result_type == "entity")
        .map(|(slot, result)| (result.id, slot))
        .collect();
    let mut dropped = vec![false; results.len()];
    let mut scores = vec![None; results.len()];
    for (slot, result) in results.iter().enumerate() {
        if result.result_type == "document_chunk"
            && let Some(document_id) = result.document_id
            && let Some(&entity_slot) = entity_slots.get(&document_id)
            && result.content == results[entity_slot].content
        {
            dropped[entity_slot] = true;
            scores[slot] = Some(result.score.max(results[entity_slot].score));
        }
    }

    // Decisions borrow the original text above; survivors retain every owned
    // payload allocation. Only the score changes, without a representation bonus.
    let mut collapsed: Vec<_> = results
        .into_iter()
        .enumerate()
        .filter_map(|(slot, mut result)| {
            if dropped[slot] {
                return None;
            }
            if let Some(score) = scores[slot] {
                result.score = score;
            }
            Some(result)
        })
        .collect();
    collapsed.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.id.cmp(&b.id))
    });
    collapsed
}

/// Which partitions to query. Defaults to `SessionOnly` for backward compat
/// with existing callers that pass `None` for the filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchScope {
    #[default]
    SessionOnly,
    GlobalOnly,
    Both,
}

/// Optional filter applied to hybrid search.
///
/// - `scope`: which partitions to query (session, global, or both)
/// - `entity_types`: reserved for post-filter; to be applied by callers that
///   also enrich candidates with entity metadata (Sprint 2 work will add
///   automatic enrichment + filtering inside hybrid_search)
/// - `tags`: reserved for post-filter, same treatment
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchFilter {
    #[serde(default)]
    pub scope: SearchScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_types: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_kinds: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datalog_frontier: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datalog_frontier_seed_limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datalog_frontier_edge_limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datalog_frontier_max_hops: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datalog_frontier_min_confidence: Option<f64>,
    /// Partitions read as part of the caller's own session: the ones earlier
    /// server processes stranded, adopted by the server-owned session
    /// ([`crate::legacy_sessions`]). Set by the server, never by a client, and
    /// ignored for `GlobalOnly`.
    #[serde(skip)]
    pub adopted_sessions: Vec<Uuid>,
}

/// The partitions a search reads: [`sessions_to_query`], plus any adopted
/// partitions when the scope includes the caller's session.
pub(crate) fn sessions_for_filter(
    caller_session: Uuid,
    tenant_id: Uuid,
    filter: Option<&SearchFilter>,
) -> Vec<Uuid> {
    let scope = filter.map(|f| f.scope).unwrap_or_default();
    let mut sessions = sessions_to_query(caller_session, tenant_id, scope);
    let Some(filter) = filter else {
        return sessions;
    };
    if scope != SearchScope::GlobalOnly {
        sessions.extend(filter.adopted_sessions.iter().copied());
    }
    sessions.sort_unstable();
    sessions.dedup();
    sessions
}

pub(crate) const MAX_TURN_CANDIDATES: usize = 400;

fn source_limit(limit: usize, filter: Option<&SearchFilter>) -> usize {
    let Some(f) = filter.filter(|f| f.candidate_limit.is_some()) else {
        return limit.saturating_mul(2).min(50);
    };
    let ceiling = if f.scope == SearchScope::SessionOnly {
        MAX_TURN_CANDIDATES
    } else {
        50
    };
    f.candidate_limit.unwrap_or(limit).clamp(limit, ceiling)
}

fn candidate_source_stats(
    lists: &[Vec<SearchResult>],
    weights: &[f64],
    requested_limit: usize,
    source_limit: usize,
) -> SearchDiagnostics {
    let mut sources = Vec::new();
    let mut all_unique = HashSet::new();
    let mut total_candidates = 0usize;
    for (idx, list) in lists.iter().enumerate() {
        let source = list
            .first()
            .map(|result| result.source.clone())
            .unwrap_or_else(|| format!("source_{idx}"));
        let unique_candidates = list
            .iter()
            .map(|result| result.id)
            .collect::<HashSet<_>>()
            .len();
        total_candidates += list.len();
        all_unique.extend(list.iter().map(|result| result.id));
        sources.push(CandidateSourceStats {
            source,
            candidates: list.len(),
            unique_candidates,
            weight: weights.get(idx).copied().unwrap_or(1.0),
            // Filled in by the caller from its leg timings.
            duration_ms: None,
        });
    }
    SearchDiagnostics {
        requested_limit,
        source_limit,
        total_candidates,
        unique_candidates: all_unique.len(),
        sources,
        // Filled in by the caller, which knows the sessions and weights.
        retrieval_fanout: 0,
        notes: Vec::new(),
        timings_ms: std::collections::BTreeMap::new(),
    }
}

fn relevance_stopword(token: &str) -> bool {
    matches!(
        token,
        "about"
            | "after"
            | "again"
            | "also"
            | "and"
            | "are"
            | "because"
            | "been"
            | "before"
            | "but"
            | "can"
            | "did"
            | "does"
            | "for"
            | "from"
            | "get"
            | "had"
            | "has"
            | "have"
            | "how"
            | "into"
            | "its"
            | "just"
            | "like"
            | "now"
            | "our"
            | "out"
            | "should"
            | "that"
            | "the"
            | "then"
            | "there"
            | "these"
            | "this"
            | "those"
            | "through"
            | "was"
            | "were"
            | "what"
            | "when"
            | "where"
            | "with"
            | "would"
            | "you"
            | "your"
    )
}

fn relevance_terms(text: &str) -> HashSet<String> {
    text.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-')
        .filter_map(|part| {
            let token = part.trim().to_ascii_lowercase();
            (token.len() >= 3 && !relevance_stopword(&token)).then_some(token)
        })
        .collect()
}

/// Sources whose candidates matched the query TEXT (as opposed to a vector or
/// a graph signal). The entity content legs are lexical: they match terms in
/// the stored body. Without them here a content hit earned no lexical bonus
/// and could not corroborate or veto ANN-only candidates.
fn source_is_lexical(source: &str) -> bool {
    source.contains("bm25")
        || source.contains("phonetic")
        || source == "entity_content_fts"
        || source == "entity_store_fallback"
        || source == "task_board"
}

/// Fraction of query tokens that appear in a scene summary (case-insensitive).
/// Cheap lexical relevance for ranking consolidation scenes against a query.
/// `q_tokens` are already lowercased by `lexical_query_tokens`.
fn scene_match_score(q_tokens: &[String], summary: &str) -> f64 {
    if q_tokens.is_empty() {
        return 0.0;
    }
    let lc = summary.to_lowercase();
    let matched = q_tokens.iter().filter(|t| lc.contains(t.as_str())).count();
    matched as f64 / q_tokens.len() as f64
}

fn source_is_ann(source: &str) -> bool {
    source.contains("ann")
}

fn source_is_datalog_frontier(source: &str) -> bool {
    source.starts_with("datalog_frontier:")
}

fn source_family_prior(result: &SearchResult) -> f64 {
    match result.source.as_str() {
        source if source_is_datalog_frontier(source) => 0.08,
        "context_bm25" => 0.07,
        "context_ann" => 0.04,
        "entity_phonetic" => 0.04,
        "entity_ann" => 0.03,
        "fold_ann" => 0.03,
        "document_bm25" => 0.0,
        "document_ann" => -0.01,
        "document_phonetic" => -0.07,
        _ => 0.0,
    }
}

#[derive(Debug, Clone, Default)]
struct CandidateEvidence {
    sources: HashSet<String>,
    lexical_sources: usize,
    ann_sources: usize,
    datalog_frontier_sources: usize,
    lexical_hits: usize,
    lexical_coverage: f64,
}

impl CandidateEvidence {
    fn source_count(&self) -> usize {
        self.sources.len()
    }

    fn ann_only_without_terms(&self) -> bool {
        self.ann_sources > 0
            && self.lexical_sources == 0
            && self.datalog_frontier_sources == 0
            && self.lexical_hits == 0
    }
}

fn collect_candidate_evidence(
    query: &str,
    lists: &[Vec<SearchResult>],
) -> HashMap<Uuid, CandidateEvidence> {
    let query_terms = relevance_terms(query);
    let query_term_count = query_terms.len().max(1);
    let mut evidence: HashMap<Uuid, CandidateEvidence> = HashMap::new();
    for result in lists.iter().flatten() {
        let result_terms = relevance_terms(&result.content);
        let lexical_hits = query_terms.intersection(&result_terms).count();
        let entry = evidence.entry(result.id).or_default();
        entry.sources.insert(result.source.clone());
        if source_is_lexical(&result.source) {
            entry.lexical_sources += 1;
        }
        if source_is_ann(&result.source) {
            entry.ann_sources += 1;
        }
        if source_is_datalog_frontier(&result.source) {
            entry.datalog_frontier_sources += 1;
        }
        entry.lexical_hits = entry.lexical_hits.max(lexical_hits);
        entry.lexical_coverage = entry
            .lexical_coverage
            .max(lexical_hits as f64 / query_term_count as f64);
    }
    evidence
}

fn apply_source_aware_scoring(
    query: &str,
    results: Vec<SearchResult>,
    evidence: &HashMap<Uuid, CandidateEvidence>,
) -> Vec<SearchResult> {
    let query_terms = relevance_terms(query);
    if query_terms.is_empty() {
        return results;
    }
    let bibliographic = bibliographic_query(&query_terms);
    // Dropping an ANN-only candidate is a statement that a lexical source looked
    // at this query and did NOT corroborate it. When no lexical source produced a
    // single candidate for the whole query there is no such statement to make --
    // the lexical channel is absent, not dissenting. Applying the drop anyway
    // discards every candidate and turns a healthy fan-out into an empty result
    // (seen as 20 candidates from entity_ann/document_ann, 0 results, on an
    // install whose embedding index was correctly stamped). Demote instead: the
    // ann_only_penalty below still ranks these last if anything else shows up.
    let lexical_corroboration_available = evidence.values().any(|ev| ev.lexical_sources > 0);
    let mut scored = Vec::with_capacity(results.len());
    for mut result in results {
        let Some(ev) = evidence.get(&result.id) else {
            scored.push(result);
            continue;
        };
        if lexical_corroboration_available && ev.ann_only_without_terms() {
            continue;
        }
        let source_bonus = (ev.source_count().saturating_sub(1) as f64 * 0.035).min(0.14);
        let lexical_bonus = ev.lexical_coverage * 0.30;
        let lexical_source_bonus = if ev.lexical_sources > 0 { 0.04 } else { 0.0 };
        let ann_only_penalty =
            if ev.ann_sources > 0 && ev.lexical_sources == 0 && ev.datalog_frontier_sources == 0 {
                0.04
            } else {
                0.0
            };
        let metadata_penalty = if result.result_type == "document_chunk"
            && metadata_stub(&result.content)
            && !bibliographic
        {
            0.18
        } else {
            0.0
        };
        result.score = (result.score
            + source_bonus
            + lexical_bonus
            + lexical_source_bonus
            + source_family_prior(&result)
            - ann_only_penalty
            - metadata_penalty)
            .max(0.0);
        scored.push(result);
    }
    scored.sort_by(cmp_search_results);
    scored
}

fn apply_authority_adjustments(
    results: Vec<SearchResult>,
    pagerank_scores: Option<&HashMap<Uuid, f64>>,
    reputation_scores: Option<&HashMap<Uuid, f64>>,
) -> Vec<SearchResult> {
    if pagerank_scores.is_none() && reputation_scores.is_none() {
        return results;
    }

    let mut adjusted = Vec::with_capacity(results.len());
    for mut result in results {
        if let Some(score) = pagerank_scores.and_then(|scores| scores.get(&result.id)) {
            result.score += score.clamp(0.0, 1.0) * 0.20;
        }
        if let Some(score) = reputation_scores.and_then(|scores| scores.get(&result.id)) {
            let score = score.clamp(-1.0, 1.0);
            if score <= -1.0 {
                continue;
            }
            result.score = (result.score + score * 0.45).max(0.0);
        }
        adjusted.push(result);
    }
    adjusted.sort_by(cmp_search_results);
    adjusted
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct DerivedSearchSignals {
    derived_confidence: f64,
    support_count: usize,
    path_distance: usize,
    predicate_weight: f64,
    scope_guard: bool,
}

impl DerivedSearchSignals {
    fn importance(self) -> f64 {
        compute_derived_importance(DerivedImportanceInput {
            derived_confidence: self.derived_confidence,
            support_count: self.support_count,
            path_distance: self.path_distance,
            predicate_weight: self.predicate_weight,
            scope_guard: self.scope_guard,
        })
    }
}

fn predicate_weight(predicate: &str) -> f64 {
    match predicate {
        "remembered" | "authoritative" | "curated" | "implements" | "depends_on" => 1.0,
        "uses" | "references" | "part_of" | "contains" | "current" | "task_relevant" => 0.85,
        "related_to" | "bridge_memory" | "reachable" => 0.65,
        "co_occurs" | "co_occurs_with" | "CO_OCCURS" | "CO_OCCURS_WITH" => 0.25,
        "supersedes" | "contradicts" | "stale" => 0.0,
        _ => 0.55,
    }
}

fn derived_metadata_usize(metadata: Option<&str>, key: &str) -> Option<usize> {
    let value = serde_json::from_str::<serde_json::Value>(metadata?).ok()?;
    value
        .get(key)
        .and_then(serde_json::Value::as_u64)
        .map(|n| n as usize)
}

fn derived_metadata_f64(metadata: Option<&str>, key: &str) -> Option<f64> {
    let value = serde_json::from_str::<serde_json::Value>(metadata?).ok()?;
    value.get(key).and_then(serde_json::Value::as_f64)
}

/// Whether Dream wrote this link because two items are alike, share a name or
/// follow each other in time. Dream writes these for a whole session at once,
/// so as search neighbours they would crowd out the links someone made.
fn is_dream_link(metadata: Option<&str>) -> bool {
    metadata
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .is_some_and(|value| {
            matches!(
                value["method"].as_str(),
                Some("shared_entity" | "embedding_similarity" | "temporal_assertion")
            )
        })
}

fn should_suppress_derived_predicate(predicate: &str) -> bool {
    matches!(
        predicate,
        "supersedes" | "contradicts" | "stale" | "wrong_workspace" | "negative_reputation"
    )
}

fn apply_derived_importance_adjustments(
    results: Vec<SearchResult>,
    derived_signals: &HashMap<Uuid, DerivedSearchSignals>,
) -> Vec<SearchResult> {
    if derived_signals.is_empty() {
        return results;
    }
    let mut adjusted = Vec::with_capacity(results.len());
    for mut result in results {
        if let Some(signals) = derived_signals.get(&result.id) {
            result.score += signals.importance() * 0.08;
        }
        adjusted.push(result);
    }
    adjusted.sort_by(cmp_search_results);
    adjusted
}

fn filter_relevant_results(
    results: Vec<SearchResult>,
    min_score: Option<f64>,
    memory_kinds: Option<&[String]>,
) -> Vec<SearchResult> {
    let allowed_kinds = memory_kinds.map(|kinds| {
        kinds
            .iter()
            .map(|kind| kind.to_ascii_lowercase())
            .collect::<HashSet<_>>()
    });
    results
        .into_iter()
        .filter(|result| min_score.is_none_or(|threshold| result.score >= threshold))
        .filter(|result| {
            allowed_kinds
                .as_ref()
                .is_none_or(|kinds| kinds.contains(&result.memory_kind.to_ascii_lowercase()))
        })
        .collect()
}

fn normalize_workspace_path(path: &str) -> String {
    let mut normalized = path.trim().trim_end_matches('/').to_string();
    if normalized.is_empty() {
        return String::new();
    }
    while normalized.contains("//") {
        normalized = normalized.replace("//", "/");
    }
    normalized
}

fn workspace_affinity_score(query_cwd: &str, candidate_cwd: &str) -> Option<f64> {
    let query = normalize_workspace_path(query_cwd);
    let candidate = normalize_workspace_path(candidate_cwd);
    if query.is_empty() || candidate.is_empty() {
        return None;
    }
    if query == candidate {
        return Some(3.0);
    }
    let query_child = query
        .strip_prefix(&candidate)
        .is_some_and(|rest| rest.starts_with('/'));
    let candidate_child = candidate
        .strip_prefix(&query)
        .is_some_and(|rest| rest.starts_with('/'));
    if query_child || candidate_child {
        Some(2.0)
    } else {
        None
    }
}

fn workspace_candidate_paths(properties: &serde_json::Value) -> Vec<&str> {
    [
        "cwd",
        "workspace",
        "working_directory",
        "repo",
        "repository",
    ]
    .iter()
    .filter_map(|key| properties.get(*key).and_then(|v| v.as_str()))
    .collect()
}

/// The entity at the other end of an edge in `sid`. An entity of a shared type
/// is stored in the tenant's global session, so that one is read too when the
/// search covers it.
async fn linked_entity<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    sessions: &[Uuid],
    sid: Uuid,
    id: Uuid,
) -> anyhow::Result<Option<EntityEntry>> {
    let found = storage.entity_get_by_id(ctx, sid, id).await?;
    let global = crate::scope::tenant_global_session_uuid(ctx.tenant_id);
    if found.is_some() || sid == global || !sessions.contains(&global) {
        return Ok(found);
    }
    storage.entity_get_by_id(ctx, global, id).await
}

#[allow(clippy::too_many_arguments)]
async fn datalog_frontier_candidates<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    sessions: &[Uuid],
    seed_candidates: &[SearchResult],
    source_limit: usize,
    filter: Option<&SearchFilter>,
) -> anyhow::Result<(Vec<SearchResult>, HashMap<Uuid, DerivedSearchSignals>)> {
    if filter.and_then(|f| f.datalog_frontier) == Some(false) {
        return Ok((Vec::new(), HashMap::new()));
    }

    let seed_limit = filter
        .and_then(|f| f.datalog_frontier_seed_limit)
        .unwrap_or(source_limit)
        .clamp(1, 50);
    let edge_limit = filter
        .and_then(|f| f.datalog_frontier_edge_limit)
        .unwrap_or(12)
        .clamp(1, 50);
    let max_hops = filter
        .and_then(|f| f.datalog_frontier_max_hops)
        .unwrap_or(2)
        .clamp(1, 3);
    let min_confidence = filter
        .and_then(|f| f.datalog_frontier_min_confidence)
        .unwrap_or(0.30)
        .clamp(0.0, 1.0);

    let seeds = seed_candidates
        .iter()
        .filter(|candidate| candidate.result_type == "entity")
        .map(|candidate| candidate.id)
        .take(seed_limit)
        .collect::<Vec<_>>();
    if seeds.is_empty() {
        return Ok((Vec::new(), HashMap::new()));
    }

    let mut best: HashMap<Uuid, (SearchResult, DerivedSearchSignals)> = HashMap::new();
    for &sid in sessions {
        let mut frontier = seeds
            .iter()
            .copied()
            .map(|id| (id, 0usize))
            .collect::<Vec<_>>();
        let mut visited = seeds.iter().copied().collect::<HashSet<_>>();
        let mut offset = 0usize;
        while offset < frontier.len() {
            let (current, depth) = frontier[offset];
            offset += 1;
            if depth >= max_hops {
                continue;
            }

            let mut edges = storage.typed_edge_list_from(ctx, sid, current).await?;
            edges.extend(storage.typed_edge_list_to(ctx, sid, current).await?);
            edges.retain(|edge| !is_dream_link(edge.metadata.as_deref()));
            edges.sort_by(|left, right| {
                right
                    .weight
                    .partial_cmp(&left.weight)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            edges.truncate(edge_limit);

            for edge in edges {
                if should_suppress_derived_predicate(&edge.edge_type) {
                    continue;
                }
                let neighbor = if edge.src_id == current {
                    edge.dst_id
                } else {
                    edge.src_id
                };
                if neighbor == current {
                    continue;
                }
                let path_distance = depth + 1;
                let derived_confidence =
                    derived_metadata_f64(edge.metadata.as_deref(), "confidence")
                        .unwrap_or(edge.weight)
                        .clamp(0.0, 1.0);
                if derived_confidence < min_confidence {
                    continue;
                }
                let support_count =
                    derived_metadata_usize(edge.metadata.as_deref(), "support_count").unwrap_or(1);
                let signals = DerivedSearchSignals {
                    derived_confidence,
                    support_count,
                    path_distance,
                    predicate_weight: derived_metadata_f64(
                        edge.metadata.as_deref(),
                        "predicate_weight",
                    )
                    .unwrap_or_else(|| predicate_weight(&edge.edge_type)),
                    scope_guard: edge.session_id == sid,
                };
                if signals.importance() <= 0.0 {
                    continue;
                }

                let Some(entity) = linked_entity(storage, ctx, sessions, sid, neighbor).await?
                else {
                    continue;
                };
                if !entity.state.is_retrievable() {
                    continue;
                }
                if !visited.contains(&neighbor) && path_distance < max_hops {
                    visited.insert(neighbor);
                    frontier.push((neighbor, path_distance));
                }

                let content = if entity.context_snippet.trim().is_empty() {
                    entity.entity_name.clone()
                } else {
                    entity.context_snippet.clone()
                };
                let candidate = SearchResult {
                    fetch_id: None,
                    id: entity.entity_id,
                    source: format!("datalog_frontier:{}", edge.edge_type),
                    memory_kind: classify_memory_kind(
                        "entity",
                        "datalog_frontier",
                        Some(&entity.entity_type),
                    )
                    .into(),
                    content,
                    score: signals.importance(),
                    result_type: "entity".into(),
                    document_id: None,
                    prev_chunk_id: None,
                    next_chunk_id: None,
                    hint: Some(format!(
                        "Derived via {} at {} hop(s), confidence {:.2}, support {}.",
                        edge.edge_type, path_distance, derived_confidence, support_count
                    )),
                    expanded_context: Vec::new(),
                };

                best.entry(entity.entity_id)
                    .and_modify(|(existing, existing_signals)| {
                        let combined = DerivedSearchSignals {
                            derived_confidence: existing_signals
                                .derived_confidence
                                .max(signals.derived_confidence),
                            support_count: existing_signals
                                .support_count
                                .saturating_add(signals.support_count),
                            path_distance: existing_signals
                                .path_distance
                                .min(signals.path_distance),
                            predicate_weight: existing_signals
                                .predicate_weight
                                .max(signals.predicate_weight),
                            scope_guard: existing_signals.scope_guard && signals.scope_guard,
                        };
                        if combined.importance() > existing_signals.importance() {
                            *existing = candidate.clone();
                        }
                        *existing_signals = combined;
                    })
                    .or_insert((candidate, signals));
            }
        }
    }

    let mut candidates = best
        .values()
        .map(|(candidate, signals)| {
            let mut candidate = candidate.clone();
            candidate.score = signals.importance();
            candidate
        })
        .collect::<Vec<_>>();
    candidates.sort_by(cmp_search_results);
    candidates.truncate(source_limit);
    let signals = best
        .into_iter()
        .map(|(id, (_candidate, signals))| (id, signals))
        .collect();
    Ok((candidates, signals))
}

fn context_segment_workspace(segment: &crate::context_segment::ContextSegment) -> Option<&str> {
    // Hook-ingested context uses "<harness>:<session_id>:<cwd>". Preserve
    // compatibility with existing rows by deriving workspace from that stable
    // conversation id until context segments carry structured metadata.
    segment
        .conversation_id
        .rsplit_once(':')
        .map(|(_, workspace)| workspace)
        .filter(|workspace| !workspace.trim().is_empty())
}

fn context_segment_allowed_for_workspace(
    caller_session: Uuid,
    queried_session: Uuid,
    filter: Option<&SearchFilter>,
    segment: &crate::context_segment::ContextSegment,
) -> bool {
    if segment.session_id == caller_session || segment.source_session == caller_session {
        return true;
    }
    if queried_session == caller_session {
        return true;
    }
    let Some(workspace_cwd) = filter.and_then(|f| f.workspace_cwd.as_deref()) else {
        return true;
    };
    if workspace_cwd.trim().is_empty() {
        return true;
    }
    context_segment_workspace(segment)
        .and_then(|workspace| workspace_affinity_score(workspace_cwd, workspace))
        .is_some()
}

fn workspace_feedback_adjustment(query_cwd: &str, properties: &serde_json::Value) -> f64 {
    let Some(feedback) = properties
        .get("workspace_feedback")
        .and_then(|value| value.as_object())
    else {
        return 0.0;
    };
    let mut total = 0.0;
    for entry in feedback.values() {
        let Some(cwd) = entry.get("cwd").and_then(|value| value.as_str()) else {
            continue;
        };
        let Some(affinity) = workspace_affinity_score(query_cwd, cwd) else {
            continue;
        };
        let factor = if affinity >= 3.0 { 1.0 } else { 0.67 };
        if let Some(score) = entry.get("score").and_then(|value| value.as_f64()) {
            total += score * factor;
        }
        if let Some(mechanisms) = entry.get("mechanisms").and_then(|value| value.as_object()) {
            for mechanism in mechanisms.values() {
                if let Some(score) = mechanism.get("score").and_then(|value| value.as_f64()) {
                    total += score * factor;
                }
            }
        }
    }
    total.clamp(-1.0, 1.0)
}

/// Most rows the bounded lexical fallback reads from one session.
///
/// The scan only runs when indexed recall failed, and exists so stored text
/// stays reachable, not to replace the index. Past this the scan stops and
/// says so rather than reading a large tenant-global session in full.
pub const FALLBACK_SCAN_MAX_ROWS: usize = 20_000;

/// Wall-clock allowance for the bounded lexical fallback across every
/// session of one search.
///
/// Measured 2026-09-15: a full scan of the nil and tenant-global sessions on
/// the installed service took 2.26 s, reading every column including
/// embeddings. The recall hook allows 8 s; with fulltext skipped, the rest of
/// a degraded search measured 0.9 s. 1.5 s keeps a degraded search near 2.4 s
/// and the search that discovers the failure (plus one 3 s fulltext deadline)
/// near 5.4 s.
pub const FALLBACK_SCAN_DEADLINE: std::time::Duration = std::time::Duration::from_millis(1_500);

/// Keep a leg's answer, or record why it had none.
///
/// Search degrades rather than aborts when one leg fails, but the failure is
/// carried to `retrieval_notes` instead of being mistaken for "no match".
fn leg_answer<T>(
    failures: &mut std::collections::BTreeMap<&'static str, String>,
    leg: &'static str,
    result: anyhow::Result<T>,
) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(e) => {
            record_leg_failure(failures, leg, &e);
            None
        }
    }
}
/// What an empty result means, as far as this search can tell.
///
/// It names embeddings only when they are the reason something was not looked at:
/// a search that failed, or that ran in full and matched nothing, is neither.
fn no_match_note(failed_legs: usize, searched_by_meaning: bool) -> &'static str {
    match (failed_legs, searched_by_meaning) {
        (0, true) => "Nothing matched.",
        (0, false) => {
            "Nothing matched by words. Search by meaning did not run, because no embedding \
             server answered; see [embeddings] in the config."
        }
        _ => {
            "Part of this search failed, so an entry that matches may exist. Check that the \
             database is reachable: `fmem doctor`."
        }
    }
}

fn record_leg_failure(
    failures: &mut std::collections::BTreeMap<&'static str, String>,
    leg: &'static str,
    error: &anyhow::Error,
) {
    tracing::debug!(leg, error = %format!("{error:#}"), "hybrid_search leg failed");
    failures.entry(leg).or_insert_with(|| format!("{error:#}"));
}

/// Resolve the list of session partitions to query given the caller's session
/// and the filter scope.
pub(crate) fn sessions_to_query(
    caller_session: Uuid,
    tenant_id: Uuid,
    scope: SearchScope,
) -> Vec<Uuid> {
    let global = crate::scope::tenant_global_session_uuid(tenant_id);
    let nil = Uuid::nil();
    let mut sessions = match scope {
        SearchScope::SessionOnly => vec![caller_session],
        SearchScope::GlobalOnly => vec![global, nil],
        SearchScope::Both => vec![caller_session, global, nil],
    };
    sessions.sort_unstable();
    sessions.dedup();
    sessions
}

/// Run a hybrid search combining up to 6 signals: phonetic entity lookup,
/// ANN entity search, ANN fold search, warmth scores, pagerank scores,
/// and reputation scores.
/// Results are fused via weighted Reciprocal Rank Fusion.
///
/// The optional `filter` argument controls partition scope (session vs
/// global vs both) and reserves fields for downstream entity-type / tag
/// filtering. When `None`, behavior matches the pre-filter API: query the
/// caller's session only.
#[allow(clippy::too_many_arguments)]
pub async fn hybrid_search(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    query: &str,
    embedding: Option<&[f32]>,
    limit: usize,
    warmth_scores: Option<&HashMap<Uuid, f64>>,
    pagerank_scores: Option<&HashMap<Uuid, f64>>,
    reputation_scores: Option<&HashMap<Uuid, f64>>,
    config: &FusionConfig,
    filter: Option<&SearchFilter>,
) -> anyhow::Result<Vec<SearchResult>> {
    hybrid_search_with_diagnostics(
        storage,
        ctx,
        session_id,
        query,
        embedding,
        limit,
        warmth_scores,
        pagerank_scores,
        reputation_scores,
        config,
        filter,
    )
    .await
    .map(|output| output.results)
}

#[allow(clippy::too_many_arguments)]
pub async fn hybrid_search_with_diagnostics(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    query: &str,
    embedding: Option<&[f32]>,
    limit: usize,
    warmth_scores: Option<&HashMap<Uuid, f64>>,
    pagerank_scores: Option<&HashMap<Uuid, f64>>,
    reputation_scores: Option<&HashMap<Uuid, f64>>,
    config: &FusionConfig,
    filter: Option<&SearchFilter>,
) -> anyhow::Result<SearchOutput> {
    let variant = Variant {
        session_id,
        query,
        embedding,
        limit,
        warmth_scores,
        pagerank_scores,
        reputation_scores,
        config,
        filter,
        shared: None,
    };
    search_variant(storage, ctx, variant).await
}

// A single request owns this cell. Only variants using its original vector
// and one session share it. Cache the ranked projections, never source vectors.
pub(crate) type VariantAnn = tokio::sync::OnceCell<Vec<SearchResult>>;

async fn shared_ann<F, Fut>(
    shared: Option<&VariantAnn>,
    search: F,
) -> anyhow::Result<Vec<SearchResult>>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Vec<SearchResult>>>,
{
    match shared {
        Some(cell) => Ok(cell.get_or_try_init(search).await?.clone()),
        None => search().await,
    }
}

/// Four futures per variant, never detached. Consume in the original order
/// so completion order cannot affect fusion, leg failures or tie breaking.
async fn join_reads<A: Future, B: Future, C: Future, D: Future>(
    parallel: bool,
    a: A,
    b: B,
    c: C,
    d: D,
) -> (A::Output, B::Output, C::Output, D::Output) {
    if parallel {
        tokio::join!(a, b, c, d)
    } else {
        (a.await, b.await, c.await, d.await)
    }
}

async fn timed_read<T>(
    enabled: bool,
    read: impl Future<Output = T>,
) -> Option<(std::time::Duration, T)> {
    if !enabled {
        return None;
    }
    let start = tokio::time::Instant::now();
    let value = read.await;
    Some((start.elapsed(), value))
}

fn record_read<T>(
    times: &mut LegTimings,
    name: &'static str,
    result: Option<(std::time::Duration, T)>,
) -> Option<T> {
    result.map(|(elapsed, value)| {
        times.add(name, elapsed);
        value
    })
}

/// One wording of a search, with the scores that order its results.
pub(crate) struct Variant<'a> {
    pub session_id: Uuid,
    pub query: &'a str,
    pub embedding: Option<&'a [f32]>,
    pub limit: usize,
    pub warmth_scores: Option<&'a HashMap<Uuid, f64>>,
    pub pagerank_scores: Option<&'a HashMap<Uuid, f64>>,
    pub reputation_scores: Option<&'a HashMap<Uuid, f64>>,
    pub config: &'a FusionConfig,
    pub filter: Option<&'a SearchFilter>,
    /// Vector hits shared by the wordings of one request.
    pub shared: Option<&'a VariantAnn>,
}

pub(crate) async fn search_variant(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    variant: Variant<'_>,
) -> anyhow::Result<SearchOutput> {
    let Variant {
        session_id,
        query,
        embedding,
        limit,
        warmth_scores,
        pagerank_scores,
        reputation_scores,
        config,
        filter,
        shared,
    } = variant;
    anyhow::ensure!(!query.is_empty(), "query must not be empty");
    anyhow::ensure!(limit > 0 && limit <= 50, "limit must be between 1 and 50");

    let sessions = sessions_for_filter(session_id, ctx.tenant_id, filter);
    let source_limit = source_limit(limit, filter);

    let mut lists: Vec<Vec<SearchResult>> = Vec::new();
    let mut weights: Vec<f64> = Vec::new();
    let mut content_index_failed = false;
    // First failure per leg, across sessions, for retrieval_notes. A leg that
    // errored contributes nothing; it must not look like a leg that matched
    // nothing.
    let mut leg_failures: std::collections::BTreeMap<&'static str, String> =
        std::collections::BTreeMap::new();
    let mut timings = LegTimings::default();

    for &sid in &sessions {
        let parallel = crate::settings::current().search.parallel_reads;
        let (names, contents, vectors, documents) = Box::pin(join_reads(
            parallel,
            timed_read(source_enabled(config.phonetic_weight), async {
                storage.entity_find_phonetic(ctx, sid, query).await
            }),
            timed_read(source_enabled(config.entity_content_fts_weight), async {
                storage
                    .entity_find_content_fts_scored(ctx, sid, query, source_limit)
                    .await
            }),
            timed_read(
                source_enabled(config.ann_weight) && embedding.is_some(),
                async {
                    let Some(emb) = embedding else {
                        return Ok(Vec::new());
                    };
                    shared_ann(if sessions.len() == 1 { shared } else { None }, || async {
                        let entities = storage
                            .entity_search_ann(ctx, sid, emb, source_limit)
                            .await?;
                        Ok(entities
                            .into_iter()
                            .map(|e| SearchResult {
                                fetch_id: None,
                                id: e.entity_id,
                                source: "entity_ann".into(),
                                memory_kind: classify_memory_kind(
                                    "entity",
                                    "entity_ann",
                                    Some(&e.entity_type),
                                )
                                .into(),
                                content: e.context_snippet,
                                score: 1.0,
                                result_type: "entity".into(),
                                document_id: None,
                                prev_chunk_id: None,
                                next_chunk_id: None,
                                hint: None,
                                expanded_context: Vec::new(),
                            })
                            .collect())
                    })
                    .await
                },
            ),
            timed_read(source_enabled(config.document_phonetic_weight), async {
                storage
                    .document_chunk_search_phonetic(ctx, sid, query, source_limit)
                    .await
            }),
        ))
        .await;
        // Strategy 1: Phonetic entity search (ranked by match quality)
        if let Some(result) = record_read(&mut timings, "entity_phonetic", names)
            && let Some(entities) = leg_answer(&mut leg_failures, "entity_phonetic", result)
            && !entities.is_empty()
        {
            lists.push(
                entities
                    .into_iter()
                    .take(source_limit)
                    .enumerate()
                    .map(|(i, e)| SearchResult {
                        fetch_id: None,
                        id: e.entity_id,
                        source: "entity_phonetic".into(),
                        memory_kind: classify_memory_kind(
                            "entity",
                            "entity_phonetic",
                            Some(&e.entity_type),
                        )
                        .into(),
                        content: if e.context_snippet.trim().is_empty() {
                            e.entity_name.clone()
                        } else {
                            e.context_snippet.clone()
                        },
                        score: 1.0 - (i as f64 * 0.1), // rank decay
                        result_type: "entity".into(),
                        document_id: None,
                        prev_chunk_id: None,
                        next_chunk_id: None,
                        hint: None,
                        expanded_context: Vec::new(),
                    })
                    .collect(),
            );
            weights.push(config.phonetic_weight);
        }

        // Strategy 1b: Entity CONTENT-body lexical search via native FTS.
        // Embeddings-free: makes a content-term `search` return a plain-ingested
        // entity even with no ANN — the gap that entity_text_scan_bounded only
        // patched as a labeled last-resort scan. Needs idx_entity_context_snippet_fts
        // (ddl/043); no-op against clusters/older schema where the index is absent.
        //
        // A FAILED content query is not "no match": it means stored text is
        // unreachable through the index, so it arms the bounded scan below
        // even when other legs found candidates. The backend reports the
        // failure's edges in its own log; the response carries a note.
        let content_fts = if let Some(result) =
            record_read(&mut timings, "entity_content_fts", contents)
        {
            match result {
                Ok(entities) => order_scored(entities, |entity| entity.entity_id),
                Err(e) => {
                    tracing::debug!(error = %e, session_id = %sid, "entity content FTS failed; bounded scan will stand in");
                    record_leg_failure(&mut leg_failures, "entity_content_fts", &e);
                    content_index_failed = true;
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        if !content_fts.is_empty() {
            let entities = content_fts;
            lists.push(
                entities
                    .into_iter()
                    // Defense in depth: verify the native partition metadata
                    // before these rows consume the leg's rank budget.
                    .filter(|e| e.item.tenant_id == ctx.tenant_id && e.item.session_id == sid)
                    .take(source_limit)
                    .enumerate()
                    .map(|(i, e)| SearchResult {
                        fetch_id: None,
                        id: e.item.entity_id,
                        source: "entity_content_fts".into(),
                        memory_kind: classify_memory_kind(
                            "entity",
                            "entity_content_fts",
                            Some(&e.item.entity_type),
                        )
                        .into(),
                        content: if e.item.context_snippet.trim().is_empty() {
                            e.item.entity_name.clone()
                        } else {
                            e.item.context_snippet.clone()
                        },
                        score: 1.0 - (i as f64 * 0.1), // rank decay
                        result_type: "entity".into(),
                        document_id: None,
                        prev_chunk_id: None,
                        next_chunk_id: None,
                        hint: None,
                        expanded_context: Vec::new(),
                    })
                    .collect(),
            );
            weights.push(config.entity_content_fts_weight);
        }

        // Strategy 1c: Consolidation SCENES — coherent multi-entity clusters
        // built by dream consolidation (ddl/044). Scenes are scored two ways and
        // the stronger wins: lexically (token overlap on the summary, which lists
        // member names) and SEMANTICALLY (cosine of the query embedding vs the
        // scene's member-centroid embedding, ddl/048) — so a scene whose wording
        // differs from the query still surfaces. `hint` carries member_ids so a
        // caller can expand a scene; a no-op until the session is consolidated.
        if source_enabled(config.scene_weight)
            && let Some(scenes) = leg_answer(
                &mut leg_failures,
                "scene",
                timings
                    .time("scene", storage.scene_list_session(ctx, sid))
                    .await,
            )
            && !scenes.is_empty()
        {
            let q_tokens = crate::storage::lexical_query_tokens(query);
            if !q_tokens.is_empty() || embedding.is_some() {
                let mut scored: Vec<(f64, &crate::types::MemScene)> = scenes
                    .iter()
                    .filter_map(|s| {
                        let lex = scene_match_score(&q_tokens, &s.summary);
                        let sem = match (embedding, s.scene_embedding.as_deref()) {
                            (Some(qe), Some(se)) => crate::context_segment::cosine(qe, se).max(0.0),
                            _ => 0.0,
                        };
                        // Require a meaningful cosine before a purely-semantic hit
                        // counts, so weak vector noise can't surface a scene.
                        let sc = if sem > 0.5 { lex.max(sem) } else { lex };
                        (sc > 0.0).then_some((sc, s))
                    })
                    .collect();
                scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
                if !scored.is_empty() {
                    // Capture the best scenes' members before `scored` is consumed,
                    // so we can expand the coherent cluster (Strategy 1c-expand below).
                    let expand: Vec<(f64, Vec<Uuid>)> = scored
                        .iter()
                        .take(3)
                        .map(|(sc, s)| (*sc, s.member_ids.clone()))
                        .collect();
                    lists.push(
                        scored
                            .into_iter()
                            .take(source_limit)
                            .enumerate()
                            .map(|(i, (sc, s))| SearchResult {
                                fetch_id: None,
                                id: s.scene_id,
                                source: "scene".into(),
                                memory_kind: "semantic".into(),
                                content: s.summary.clone(),
                                score: sc * (1.0 - (i as f64 * 0.05)),
                                result_type: "scene".into(),
                                document_id: None,
                                prev_chunk_id: None,
                                next_chunk_id: None,
                                hint: Some(format!(
                                    "scene of {} entities: {}",
                                    s.member_ids.len(),
                                    s.member_ids
                                        .iter()
                                        .map(|id| id.to_string())
                                        .collect::<Vec<_>>()
                                        .join(",")
                                )),
                                expanded_context: Vec::new(),
                            })
                            .collect(),
                    );
                    weights.push(config.scene_weight);

                    // Strategy 1c-expand: inline member expansion. Pull the member
                    // entities of the best-matching scenes so the coherent cluster
                    // surfaces together — including members that didn't match the
                    // query individually. Bounded (top scenes, capped members,
                    // deduped); fusion later merges any overlap with entity hits.
                    let mut members = Vec::new();
                    let mut seen = std::collections::HashSet::new();
                    for (scene_score, member_ids) in &expand {
                        for mid in member_ids.iter().take(12) {
                            if !seen.insert(*mid) {
                                continue;
                            }
                            let member = leg_answer(
                                &mut leg_failures,
                                "scene_member",
                                timings
                                    .time("scene_member", storage.entity_get_by_id(ctx, sid, *mid))
                                    .await,
                            );
                            if let Some(Some(e)) = member {
                                members.push(SearchResult {
                                    fetch_id: None,
                                    id: e.entity_id,
                                    source: "scene_member".into(),
                                    memory_kind: "semantic".into(),
                                    content: if e.context_snippet.trim().is_empty() {
                                        e.entity_name.clone()
                                    } else {
                                        e.context_snippet.clone()
                                    },
                                    score: scene_score * 0.7,
                                    result_type: "entity".into(),
                                    document_id: None,
                                    prev_chunk_id: None,
                                    next_chunk_id: None,
                                    hint: Some("surfaced via its scene".into()),
                                    expanded_context: Vec::new(),
                                });
                            }
                        }
                    }
                    if !members.is_empty() {
                        lists.push(members);
                        weights.push(config.scene_weight * 0.6);
                    }
                }
            }
        }

        // Strategy 1d: per-session PROFILE — the durable session gist (active
        // entities, repo/branch/task context) built by consolidation, injected
        // as always-on context so the agent has the session's frame regardless
        // of the specific query. No-op until a profile has been consolidated.
        if source_enabled(config.profile_weight)
            && let Some(Some(profile)) = leg_answer(
                &mut leg_failures,
                "profile",
                timings.time("profile", storage.profile_get(ctx, sid)).await,
            )
            && !profile.summary.trim().is_empty()
        {
            lists.push(vec![SearchResult {
                fetch_id: None,
                id: crate::item_locator::profile_item_id(sid),
                source: "profile".into(),
                memory_kind: "semantic".into(),
                content: profile.summary.clone(),
                score: 1.0,
                result_type: "profile".into(),
                document_id: None,
                prev_chunk_id: None,
                next_chunk_id: None,
                hint: Some(format!(
                    "session profile from {} scene(s)",
                    profile.scene_count
                )),
                expanded_context: Vec::new(),
            }]);
            weights.push(config.profile_weight);
        }

        // Strategy 1e: time-bounded FORESIGHT facts. The key recall behavior is
        // the validity filter — a fact is surfaced only while valid at NOW, so
        // expired facts and not-yet-active plans never pollute context. Valid
        // facts are then scored lexically against the query.
        if source_enabled(config.foresight_weight)
            && let Some(facts) = leg_answer(
                &mut leg_failures,
                "foresight",
                timings
                    .time("foresight", storage.foresight_list_session(ctx, sid))
                    .await,
            )
            && !facts.is_empty()
        {
            let now = jiff::Timestamp::now();
            let q_tokens = crate::storage::lexical_query_tokens(query);
            let mut scored: Vec<(f64, &crate::types::ForesightFact)> = facts
                .iter()
                .filter(|f| f.is_valid_at(now))
                .filter_map(|f| {
                    let sc = scene_match_score(&q_tokens, &f.content);
                    (sc > 0.0).then_some((sc, f))
                })
                .collect();
            scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
            if !scored.is_empty() {
                lists.push(
                    scored
                        .into_iter()
                        .take(source_limit)
                        .enumerate()
                        .map(|(i, (sc, f))| SearchResult {
                            fetch_id: None,
                            id: f.fact_id,
                            source: "foresight".into(),
                            memory_kind: "semantic".into(),
                            content: f.content.clone(),
                            score: sc * (1.0 - (i as f64 * 0.05)),
                            result_type: "foresight".into(),
                            document_id: None,
                            prev_chunk_id: None,
                            next_chunk_id: None,
                            hint: f.valid_until.map(|u| format!("valid until {}", u)),
                            expanded_context: Vec::new(),
                        })
                        .collect(),
                );
                weights.push(config.foresight_weight);
            }
        }

        // Strategy 2: ANN entity search
        if let Some(result) = record_read(&mut timings, "entity_ann", vectors)
            && let Some(entities) = leg_answer(&mut leg_failures, "entity_ann", result)
            && !entities.is_empty()
        {
            lists.push(entities);
            weights.push(config.ann_weight);
        }

        // Strategy 3: ANN fold search
        if source_enabled(config.fold_weight)
            && let Some(emb) = embedding
            && let Some(folds) = leg_answer(
                &mut leg_failures,
                "fold_ann",
                timings
                    .time(
                        "fold_ann",
                        storage.fold_search(ctx, sid, emb, source_limit, false),
                    )
                    .await,
            )
            && !folds.is_empty()
        {
            lists.push(
                folds
                    .into_iter()
                    .map(|f| SearchResult {
                        fetch_id: None,
                        id: f.fold_id,
                        source: "fold_ann".into(),
                        memory_kind: classify_memory_kind("fold", "fold_ann", None).into(),
                        content: f.fold_summary,
                        score: f.similarity.unwrap_or(0.0),
                        result_type: "fold".into(),
                        document_id: None,
                        prev_chunk_id: None,
                        next_chunk_id: None,
                        hint: None,
                        expanded_context: Vec::new(),
                    })
                    .collect(),
            );
            weights.push(config.fold_weight);
        }

        // Strategy 4: raw context lexical/BM25 search over semantic segments.
        if source_enabled(config.context_bm25_weight)
            && let Some(segments) = leg_answer(
                &mut leg_failures,
                "context_bm25",
                timings
                    .time(
                        "context_bm25",
                        storage.context_segment_search_bm25_scored(ctx, sid, query, source_limit),
                    )
                    .await,
            )
            && !segments.is_empty()
        {
            lists.push(
                order_scored(segments, |segment| segment.segment_id)
                    .into_iter()
                    .filter(|segment| {
                        context_segment_allowed_for_workspace(
                            session_id,
                            sid,
                            filter,
                            &segment.item,
                        )
                    })
                    .enumerate()
                    .map(|(i, segment)| SearchResult {
                        fetch_id: None,
                        id: segment.item.segment_id,
                        source: "context_bm25".into(),
                        memory_kind: classify_memory_kind("context_segment", "context_bm25", None).into(),
                        content: segment.item.segment_text,
                        score: 1.0 - (i as f64 * 0.1),
                        result_type: "context_segment".into(),
                        document_id: None,
                        prev_chunk_id: None,
                        next_chunk_id: None,
                        hint: Some("This is a raw context segment. Use ctx_window with this segment_id when adjacent turns may contain the rest of the answer.".into()),
                        expanded_context: Vec::new(),
                    })
                    .collect(),
            );
            weights.push(config.context_bm25_weight);
        }

        // Strategy 5: raw context ANN search over semantic segment embeddings.
        if source_enabled(config.context_ann_weight)
            && let Some(emb) = embedding
            && let Some(segments) = leg_answer(
                &mut leg_failures,
                "context_ann",
                timings
                    .time(
                        "context_ann",
                        storage.context_segment_search_ann(ctx, sid, emb, source_limit),
                    )
                    .await,
            )
            && !segments.is_empty()
        {
            lists.push(
                segments
                    .into_iter()
                    .filter(|segment| {
                        context_segment_allowed_for_workspace(session_id, sid, filter, segment)
                    })
                    .map(|segment| SearchResult {
                        fetch_id: None,
                        id: segment.segment_id,
                        source: "context_ann".into(),
                        memory_kind: classify_memory_kind("context_segment", "context_ann", None).into(),
                        content: segment.segment_text,
                        score: 1.0,
                        result_type: "context_segment".into(),
                        document_id: None,
                        prev_chunk_id: None,
                        next_chunk_id: None,
                        hint: Some("This vector-matched context segment has temporal neighbors. Use ctx_window for bounded prev/next expansion.".into()),
                        expanded_context: Vec::new(),
                    })
                    .collect(),
            );
            weights.push(config.context_ann_weight);
        }

        // Strategy 6: document lexical/BM25 search over semantic chunks.
        if source_enabled(config.document_bm25_weight)
            && let Some(chunks) = leg_answer(
                &mut leg_failures,
                "document_bm25",
                timings
                    .time(
                        "document_bm25",
                        storage.document_chunk_search_bm25_scored(ctx, sid, query, source_limit),
                    )
                    .await,
            )
            && !chunks.is_empty()
        {
            lists.push(
                order_scored(chunks, |chunk| chunk.chunk_id)
                    .into_iter()
                    .enumerate()
                    .map(|(i, chunk)| SearchResult {
                        fetch_id: None,
                        id: chunk.item.chunk_id,
                        source: "document_bm25".into(),
                        memory_kind: classify_memory_kind("document_chunk", "document_bm25", None).into(),
                        content: chunk.item.content,
                        score: 1.0 - (i as f64 * 0.1),
                        result_type: "document_chunk".into(),
                        document_id: Some(chunk.item.document_id),
                        prev_chunk_id: chunk.item.prev_chunk_id,
                        next_chunk_id: chunk.item.next_chunk_id,
                        hint: Some("This is a semantic document chunk. If surrounding list items or adjacent context may matter, call chunk_ctx with prev/next expansion.".into()),
                        expanded_context: Vec::new(),
                    })
                    .collect(),
            );
            weights.push(config.document_bm25_weight);
        }

        // Strategy 7: document phonetic term search. This helps doc IDs,
        // titles, and spelling variants contribute candidates before RRF.
        if let Some(result) = record_read(&mut timings, "document_phonetic", documents)
            && let Some(chunks) = leg_answer(&mut leg_failures, "document_phonetic", result)
            && !chunks.is_empty()
        {
            lists.push(
                chunks
                    .into_iter()
                    .enumerate()
                    .map(|(i, chunk)| SearchResult {
                        fetch_id: None,
                        id: chunk.chunk_id,
                        source: "document_phonetic".into(),
                        memory_kind: classify_memory_kind("document_chunk", "document_phonetic", None)
                            .into(),
                        content: chunk.content,
                        score: 1.0 - (i as f64 * 0.1),
                        result_type: "document_chunk".into(),
                        document_id: Some(chunk.document_id),
                        prev_chunk_id: chunk.prev_chunk_id,
                        next_chunk_id: chunk.next_chunk_id,
                        hint: Some("This document chunk has linked neighbors. Use chunk_ctx when the answer depends on adjacent context.".into()),
                        expanded_context: Vec::new(),
                    })
                    .collect(),
            );
            weights.push(config.document_phonetic_weight);
        }

        // Strategy 8: document ANN search over chunk embeddings.
        if source_enabled(config.document_ann_weight)
            && let Some(emb) = embedding
            && let Some(chunks) = leg_answer(
                &mut leg_failures,
                "document_ann",
                timings
                    .time(
                        "document_ann",
                        storage.document_chunk_search_ann(ctx, sid, emb, source_limit),
                    )
                    .await,
            )
            && !chunks.is_empty()
        {
            lists.push(
                chunks
                    .into_iter()
                    .map(|chunk| SearchResult {
                        fetch_id: None,
                        id: chunk.chunk_id,
                        source: "document_ann".into(),
                        memory_kind: classify_memory_kind("document_chunk", "document_ann", None).into(),
                        content: chunk.content,
                        score: 1.0,
                        result_type: "document_chunk".into(),
                        document_id: Some(chunk.document_id),
                        prev_chunk_id: chunk.prev_chunk_id,
                        next_chunk_id: chunk.next_chunk_id,
                        hint: Some("This is a vector-matched semantic document chunk. Use chunk_ctx for neighboring context.".into()),
                        expanded_context: Vec::new(),
                    })
                    .collect(),
            );
            weights.push(config.document_ann_weight);
        }
    }

    let mut derived_signals = HashMap::new();
    if config.datalog_frontier_weight > 0.0 {
        let mut seen_seed = HashSet::new();
        let seed_candidates = lists
            .iter()
            .flatten()
            .filter(|candidate| candidate.result_type == "entity")
            .filter(|candidate| seen_seed.insert(candidate.id))
            .cloned()
            .collect::<Vec<_>>();
        let (frontier, signals) = timings
            .time(
                "datalog_frontier",
                datalog_frontier_candidates(
                    storage,
                    ctx,
                    &sessions,
                    &seed_candidates,
                    source_limit,
                    filter,
                ),
            )
            .await?;
        if !frontier.is_empty() {
            lists.push(frontier);
            weights.push(config.datalog_frontier_weight);
            derived_signals = signals;
        }
    }

    // Strategy 4: Warmth signal — rank existing candidates by warmth score
    if source_enabled(config.warmth_weight)
        && let Some(warmth) = warmth_scores
    {
        let mut warmth_ranked: Vec<SearchResult> = lists
            .iter()
            .flatten()
            .filter_map(|r: &SearchResult| {
                warmth.get(&r.id).map(|score| SearchResult {
                    fetch_id: None,
                    id: r.id,
                    source: "warmth".to_string(),
                    memory_kind: r.memory_kind.clone(),
                    content: r.content.clone(),
                    score: *score,
                    result_type: r.result_type.clone(),
                    document_id: r.document_id,
                    prev_chunk_id: r.prev_chunk_id,
                    next_chunk_id: r.next_chunk_id,
                    hint: r.hint.clone(),
                    expanded_context: r.expanded_context.clone(),
                })
            })
            .collect();
        warmth_ranked.sort_by(cmp_search_results);
        warmth_ranked.dedup_by_key(|r| r.id);
        lists.push(warmth_ranked);
        weights.push(config.warmth_weight);
    }

    // Strategy 5: PageRank signal — same approach
    if source_enabled(config.pagerank_weight)
        && let Some(pagerank) = pagerank_scores
    {
        let mut pr_ranked: Vec<SearchResult> = lists
            .iter()
            .flatten()
            .filter_map(|r| {
                pagerank.get(&r.id).map(|score| SearchResult {
                    fetch_id: None,
                    id: r.id,
                    source: "pagerank".to_string(),
                    memory_kind: r.memory_kind.clone(),
                    content: r.content.clone(),
                    score: *score,
                    result_type: r.result_type.clone(),
                    document_id: r.document_id,
                    prev_chunk_id: r.prev_chunk_id,
                    next_chunk_id: r.next_chunk_id,
                    hint: r.hint.clone(),
                    expanded_context: r.expanded_context.clone(),
                })
            })
            .collect();
        pr_ranked.sort_by(cmp_search_results);
        pr_ranked.dedup_by_key(|r| r.id);
        lists.push(pr_ranked);
        weights.push(config.pagerank_weight);
    }

    // Strategy 6: Reputation signal — boost trusted entities, demote penalized ones.
    // Reputation ranges [-1.0, 1.0]. We shift to [0.0, 2.0] for RRF ranking so
    // that negative reputation maps to low rank and positive to high rank.
    if source_enabled(config.reputation_weight)
        && let Some(reputation) = reputation_scores
    {
        let mut rep_ranked: Vec<SearchResult> = lists
            .iter()
            .flatten()
            .filter_map(|r| {
                reputation.get(&r.id).map(|score| SearchResult {
                    fetch_id: None,
                    id: r.id,
                    source: "reputation".to_string(),
                    memory_kind: r.memory_kind.clone(),
                    content: r.content.clone(),
                    score: score + 1.0, // shift [-1,1] to [0,2] for ranking
                    result_type: r.result_type.clone(),
                    document_id: r.document_id,
                    prev_chunk_id: r.prev_chunk_id,
                    next_chunk_id: r.next_chunk_id,
                    hint: r.hint.clone(),
                    expanded_context: r.expanded_context.clone(),
                })
            })
            .collect();
        rep_ranked.sort_by(cmp_search_results);
        rep_ranked.dedup_by_key(|r| r.id);
        lists.push(rep_ranked);
        weights.push(config.reputation_weight);
    }

    // Strategy 7: Workspace affinity — if the caller supplies cwd/repo context,
    // rank candidates learned in that same tree higher. This is intentionally
    // a boost rather than a filter because cross-repo facts can still be useful.
    if source_enabled(config.workspace_weight)
        && let Some(workspace_cwd) = filter.and_then(|f| f.workspace_cwd.as_deref())
        && !workspace_cwd.trim().is_empty()
    {
        let mut workspace_ranked = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for candidate in lists.iter().flatten().filter(|r| r.result_type == "entity") {
            if !seen.insert(candidate.id) {
                continue;
            }
            for sid in &sessions {
                let found = leg_answer(
                    &mut leg_failures,
                    "workspace",
                    timings
                        .time(
                            "workspace",
                            storage.entity_get_by_id(ctx, *sid, candidate.id),
                        )
                        .await,
                );
                if let Some(Some(entity)) = found {
                    let score = workspace_candidate_paths(&entity.properties)
                        .into_iter()
                        .filter_map(|path| workspace_affinity_score(workspace_cwd, path))
                        .fold(None, |best: Option<f64>, score| {
                            Some(best.map_or(score, |b| b.max(score)))
                        });
                    if let Some(score) = score {
                        workspace_ranked.push(SearchResult {
                            fetch_id: None,
                            id: candidate.id,
                            source: "workspace".to_string(),
                            memory_kind: candidate.memory_kind.clone(),
                            content: candidate.content.clone(),
                            score,
                            result_type: candidate.result_type.clone(),
                            document_id: candidate.document_id,
                            prev_chunk_id: candidate.prev_chunk_id,
                            next_chunk_id: candidate.next_chunk_id,
                            hint: candidate.hint.clone(),
                            expanded_context: candidate.expanded_context.clone(),
                        });
                    }
                    break;
                }
            }
        }
        workspace_ranked.sort_by(cmp_search_results);
        if !workspace_ranked.is_empty() {
            lists.push(workspace_ranked);
            weights.push(config.workspace_weight);
        }
    }

    // A small local memory database needs a read-your-writes path when the
    // native content index is absent or still rebuilding. This is intentionally
    // last-resort: indexed legs always win, and the storage seam caps returned
    // candidates so a missing index cannot turn into a result dump.
    //
    // It runs when either
    //  - the content index FAILED: other legs (ANN always returns neighbours)
    //    may have candidates, but none of them can stand in for the stored
    //    text, so this is the only way to reach it; or
    //  - no leg produced a single candidate. Checked per item, not per list:
    //    the pagerank/reputation/warmth legs append a list even when there
    //    was nothing to re-rank, and `lists.is_empty()` treated that empty
    //    list as a hit and skipped the scan.
    let no_candidates = lists.iter().all(Vec::is_empty);
    let mut fallback_used = false;
    let mut scan_notes: Vec<String> = Vec::new();
    if (content_index_failed || no_candidates) && source_enabled(config.entity_content_fts_weight) {
        let mut fallback = Vec::new();
        let budget = crate::storage::TextScanBudget {
            max_rows: FALLBACK_SCAN_MAX_ROWS,
            // One deadline for the whole search, not per session.
            deadline: tokio::time::Instant::now() + FALLBACK_SCAN_DEADLINE,
        };
        for sid in &sessions {
            let scan = timings
                .time(
                    "entity_store_fallback",
                    storage.entity_text_scan_bounded(ctx, *sid, query, source_limit, budget),
                )
                .await?;
            if let Some(stop) = scan.stopped {
                let limit = match stop {
                    crate::storage::TextScanStop::RowBudget => {
                        format!("{FALLBACK_SCAN_MAX_ROWS}-row budget")
                    }
                    crate::storage::TextScanStop::Deadline => {
                        format!("{} ms deadline", FALLBACK_SCAN_DEADLINE.as_millis())
                    }
                };
                scan_notes.push(format!(
                    "The bounded lexical scan stopped at its {limit} after reading {} rows of \
                     session {sid}; stored text past that point was not searched.",
                    scan.rows_scanned
                ));
            }
            fallback.extend(scan.hits.into_iter().map(|entity| {
                SearchResult {
                    fetch_id: None,
                    id: entity.entity_id,
                    source: "entity_store_fallback".to_owned(),
                    memory_kind: classify_memory_kind(
                        "entity",
                        "entity_store_fallback",
                        Some(&entity.entity_type),
                    )
                    .into(),
                    content: if entity.context_snippet.trim().is_empty() {
                        entity.entity_name
                    } else {
                        entity.context_snippet
                    },
                    score: 1.0,
                    result_type: "entity".to_owned(),
                    document_id: None,
                    prev_chunk_id: None,
                    next_chunk_id: None,
                    hint: Some(
                        "indexed recall unavailable; returned from bounded lexical fallback"
                            .to_owned(),
                    ),
                    expanded_context: Vec::new(),
                }
            }));
        }
        if !fallback.is_empty() {
            fallback_used = true;
            lists.push(fallback);
            weights.push(config.entity_content_fts_weight);
        }
    }

    // Strategy: the board. One tenant-scoped partition, issued ONCE per search
    // rather than once per session partition: a task is not session-scoped, so
    // running it inside the session loop would enter the same row several times
    // and let RRF reward it for being duplicated. It is absent from
    // `search_fanout::LEGS` for the same reason — that table counts
    // session x leg work, and this leg has no session dimension.
    //
    if source_enabled(config.task_board_weight) {
        match timings
            .time(
                "task_board",
                storage.search_task_board(ctx, query, source_limit),
            )
            .await
        {
            Ok(hits) if !hits.is_empty() => {
                lists.push(
                    hits.into_iter()
                        .enumerate()
                        .map(|(rank, hit)| task_result(hit, rank))
                        .collect(),
                );
                weights.push(config.task_board_weight);
            }
            Ok(_) => {}
            Err(error) => record_leg_failure(&mut leg_failures, "task_board", &error),
        }
    }

    let (lists, weights) = prune_disabled_source_lists(lists, weights);
    let mut diagnostics = candidate_source_stats(&lists, &weights, limit, source_limit);
    // What this search actually issued: one round trip per (session x enabled
    // leg). The legs run sequentially, so this is a direct multiplier on
    // latency — reporting it turns "search is slow" into a number a caller can
    // act on, and narrowing `scope` or the fusion profile is the lever.
    diagnostics.retrieval_fanout =
        crate::search_fanout::fanout_width(&crate::search_fanout::plan_legs(
            &sessions,
            &crate::search_fanout::LegWeights {
                phonetic: config.phonetic_weight,
                entity_content_fts: config.entity_content_fts_weight,
                ann: config.ann_weight,
                fold: config.fold_weight,
                context_bm25: config.context_bm25_weight,
                context_ann: config.context_ann_weight,
                document_bm25: config.document_bm25_weight,
                document_phonetic: config.document_phonetic_weight,
                document_ann: config.document_ann_weight,
            },
            embedding.is_some(),
        ));
    for (leg, cause) in &leg_failures {
        diagnostics.notes.push(format!(
            "Search leg {leg} failed and contributed nothing to these results: {cause}"
        ));
    }
    if content_index_failed {
        diagnostics.notes.push(
            "The native content index did not answer; stored text was searched with a bounded lexical scan of the session instead.".to_owned(),
        );
    }
    diagnostics.notes.extend(scan_notes);
    if storage.fts_score_unavailable().await {
        diagnostics
            .notes
            .push(crate::fts_score_support::FTS_SCORE_MISSING_NOTE.to_owned());
    }
    if fallback_used && no_candidates {
        diagnostics.notes.push(
            "Native content indexes were unavailable; results came from a bounded lexical scan."
                .to_owned(),
        );
    } else if diagnostics.sources.is_empty() {
        let note = no_match_note(leg_failures.len(), embedding.is_some());
        diagnostics.notes.push(note.to_owned());
    }
    let fusion_started = tokio::time::Instant::now();
    let evidence = collect_candidate_evidence(query, &lists);
    let mut merged = apply_authority_adjustments(
        apply_derived_importance_adjustments(
            apply_source_aware_scoring(query, rrf_merge(lists, 60.0, &weights), &evidence),
            &derived_signals,
        ),
        pagerank_scores,
        reputation_scores,
    );
    timings.add("fusion", fusion_started.elapsed());
    if let Some(workspace_cwd) = filter.and_then(|f| f.workspace_cwd.as_deref())
        && !workspace_cwd.trim().is_empty()
    {
        let mut feedback_failure: Option<String> = None;
        for result in &mut merged {
            if result.result_type != "entity" {
                continue;
            }
            for sid in &sessions {
                match timings
                    .time(
                        "workspace_feedback",
                        storage.entity_get_by_id(ctx, *sid, result.id),
                    )
                    .await
                {
                    Ok(Some(entity)) => {
                        result.score +=
                            workspace_feedback_adjustment(workspace_cwd, &entity.properties) * 0.02;
                        break;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::debug!(error = %format!("{e:#}"), "workspace feedback lookup failed");
                        feedback_failure.get_or_insert_with(|| format!("{e:#}"));
                    }
                }
            }
        }
        if let Some(cause) = feedback_failure {
            diagnostics.notes.push(format!(
                "Workspace feedback could not be read for every candidate, so some were ranked without it: {cause}"
            ));
        }
        merged.sort_by(cmp_search_results);
    }
    let fusion_started = tokio::time::Instant::now();
    let results: Vec<SearchResult> = filter_relevant_results(
        collapse_duplicate_document_chunks(merged),
        filter.and_then(|f| f.min_score),
        filter.and_then(|f| f.memory_kinds.as_deref()),
    )
    .into_iter()
    .take(limit)
    .collect();
    timings.add("fusion", fusion_started.elapsed());

    // Best-effort retrieval trace for offline learning (tune fusion weights,
    // detect regressions). Never gates the search: trace_put warns on a
    // transient failure and only aborts on a missing grant.
    let source_counts = {
        let mut counts = std::collections::BTreeMap::new();
        for s in &diagnostics.sources {
            *counts.entry(s.source.clone()).or_insert(0) += s.candidates;
        }
        counts
    };
    let trace = crate::types::RetrievalTrace {
        tenant_id: ctx.tenant_id,
        session_id,
        trace_id: Uuid::new_v4(),
        query: query.to_string(),
        source_counts,
        result_ids: results.iter().map(|r| r.id).collect(),
        created_at: jiff::Timestamp::now(),
    };
    if let Err(e) = timings
        .time("retrieval_trace", storage.trace_put(ctx, &trace))
        .await
    {
        tracing::warn!(error = %e, "failed to persist retrieval trace");
    }

    diagnostics.timings_ms = timings.to_ms();
    for source in &mut diagnostics.sources {
        source.duration_ms = diagnostics.timings_ms.get(&source.source).copied();
    }

    Ok(SearchOutput {
        results,
        diagnostics,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_result_blames_embeddings_only_when_they_did_not_run() {
        assert!(!no_match_note(0, true).contains("embedding"));
        assert!(no_match_note(0, false).contains("embedding"));
        for searched_by_meaning in [true, false] {
            let note = no_match_note(1, searched_by_meaning);
            assert!(note.contains("failed") && !note.contains("embedding"));
        }
    }

    /// A task's `id` is a hash used for fusion; `get` cannot reverse it, so the
    /// result must carry the board id for `fmem get` to print.
    #[test]
    fn a_task_hit_carries_its_board_id_for_get() {
        let result = task_result(
            crate::task_board_search::TaskBoardHit {
                task_id: "t_00000001".into(),
                title: "materialize Datalog-derived edges".into(),
                snippet: String::new(),
                status: "triage".into(),
                created_by: "agent".into(),
                assignee: String::new(),
                priority: 70,
                updated_at: 0,
                score: 1.0,
            },
            0,
        );
        assert_eq!(result.fetch_id.as_deref(), Some("t_00000001"));
        assert_eq!(result.id, crate::task_board_search::result_id("t_00000001"));
        let wire = serde_json::to_value(&result).unwrap();
        assert_eq!(wire["fetch_id"], "t_00000001");
    }

    #[test]
    fn scene_match_score_ranks_by_query_token_overlap() {
        let q = crate::storage::lexical_query_tokens("zorblax protocol calibration");
        // 2 of 3 query tokens present.
        let partial = scene_match_score(&q, "Zorblax Protocol, Acme (2 related entities)");
        assert!(partial > 0.6 && partial < 0.7, "got {partial}");
        // All tokens present -> full score.
        let full = scene_match_score(&q, "zorblax protocol calibration sequence");
        assert!((full - 1.0).abs() < 1e-9, "got {full}");
        // No overlap -> zero (the scene is not surfaced).
        assert_eq!(scene_match_score(&q, "completely unrelated summary"), 0.0);
        // Empty query tokens -> zero (no false matches).
        assert_eq!(scene_match_score(&[], "anything"), 0.0);
    }

    mod source_dedup_protocol {
        use super::*;

        // Test list: matching full-content entity/chunk in both score orders;
        // singleton payloads; identical text across parents; distinct and repeated spans.
        fn chunk(id: u128, parent: u128, text: &str, score: f64) -> SearchResult {
            let mut hit = make_result(Uuid::from_u128(id), "document_bm25", score);
            hit.result_type = "document_chunk".into();
            hit.document_id = Some(Uuid::from_u128(parent));
            hit.content = text.into();
            hit.prev_chunk_id = Some(Uuid::from_u128(901));
            hit.next_chunk_id = Some(Uuid::from_u128(902));
            hit.hint = Some("fetch neighboring chunks".into());
            hit
        }

        fn buffers(hit: &SearchResult) -> (usize, usize, usize) {
            (
                hit.content.as_ptr() as usize,
                hit.source.as_ptr() as usize,
                hit.hint.as_ref().unwrap().as_ptr() as usize,
            )
        }

        fn matching_pair(entity_first: bool) {
            let mut entity = make_result(Uuid::from_u128(100), "entity_content_fts", 0.8);
            entity.content = "complete source text".into();
            let mut span = chunk(101, 100, &entity.content, 0.8);
            let inputs = if entity_first {
                entity.score = 0.9;
                vec![entity, span.clone()]
            } else {
                span.score = 0.9;
                vec![span.clone(), entity]
            };
            // Capture the actual moved chunk, not the fixture clone's buffers.
            let input_span = inputs.iter().find(|hit| hit.id == span.id).unwrap();
            let original_buffers = buffers(input_span);
            let mut expected = serde_json::to_value(input_span).unwrap();
            expected["score"] = serde_json::json!(0.9);
            let hits = collapse_duplicate_document_chunks(inputs);
            assert_eq!(hits.len(), 1, "one source must consume one hit slot");
            assert_eq!(
                serde_json::to_value(&hits[0]).unwrap(),
                expected,
                "keep the context-fetchable chunk ID, parent, neighbors and max score"
            );
            assert_eq!(buffers(&hits[0]), original_buffers);
        }

        #[test]
        fn entity_first_keeps_chunk_with_max_score() {
            matching_pair(true);
        }

        #[test]
        fn chunk_first_keeps_chunk_with_max_score() {
            matching_pair(false);
        }

        #[test]
        fn entity_only_and_chunk_only_preserve_payloads_and_buffers() {
            let mut entity = make_result(Uuid::from_u128(100), "entity_content_fts", 0.9);
            entity.hint = Some("fetch entity".into());
            for hit in [entity, chunk(101, 100, "complete source text", 0.8)] {
                let expected = serde_json::to_value(&hit).unwrap();
                let original_buffers = buffers(&hit);
                let hits = collapse_duplicate_document_chunks(vec![hit]);
                assert_eq!(hits.len(), 1);
                assert_eq!(serde_json::to_value(&hits[0]).unwrap(), expected);
                assert_eq!(buffers(&hits[0]), original_buffers);
            }
        }

        #[test]
        fn identical_text_from_different_parents_stays_distinct() {
            let mut entity = make_result(Uuid::from_u128(100), "entity_content_fts", 0.9);
            entity.content = "same text".into();
            let inputs = vec![
                entity,
                chunk(201, 200, "same text", 0.8),
                chunk(301, 300, "same text", 0.7),
            ];
            let expected = serde_json::to_value(&inputs).unwrap();
            let hits = collapse_duplicate_document_chunks(inputs);
            assert_eq!(serde_json::to_value(hits).unwrap(), expected);
        }

        fn distinct_spans(second_text: &str) {
            let mut entity = make_result(Uuid::from_u128(100), "entity_content_fts", 0.9);
            entity.content = format!("first span\n{second_text}");
            let inputs = vec![
                entity,
                chunk(101, 100, "first span", 0.8),
                chunk(102, 100, second_text, 0.7),
            ];
            let expected = serde_json::to_value(&inputs).unwrap();
            let original_buffers: Vec<_> = inputs[1..].iter().map(buffers).collect();
            let hits = collapse_duplicate_document_chunks(inputs);
            assert_eq!(hits.len(), 3, "a parent ID is not a chunk span identity");
            assert_eq!(serde_json::to_value(&hits).unwrap(), expected);
            assert_eq!(
                hits[1..].iter().map(buffers).collect::<Vec<_>>(),
                original_buffers
            );
        }

        #[test]
        fn two_distinct_spans_of_long_document_survive() {
            distinct_spans("second span");
        }

        #[test]
        fn repeated_text_at_distinct_chunk_uuids_survives() {
            distinct_spans("first span");
        }
    }

    fn make_result(id: Uuid, source: &str, score: f64) -> SearchResult {
        SearchResult {
            fetch_id: None,
            id,
            source: source.into(),
            memory_kind: classify_memory_kind("entity", source, None).into(),
            content: format!("content-{source}"),
            score,
            result_type: "entity".into(),
            document_id: None,
            prev_chunk_id: None,
            next_chunk_id: None,
            hint: None,
            expanded_context: Vec::new(),
        }
    }

    #[test]
    fn classify_memory_kind_maps_recall_categories() {
        assert_eq!(
            classify_memory_kind("context_segment", "context_bm25", None),
            "episodic"
        );
        assert_eq!(classify_memory_kind("fold", "fold_ann", None), "episodic");
        assert_eq!(
            classify_memory_kind("entity", "entity_phonetic", Some("procedure")),
            "procedural"
        );
        assert_eq!(
            classify_memory_kind("entity", "entity_ann", Some("decision")),
            "procedural"
        );
        assert_eq!(
            classify_memory_kind("entity", "entity_ann", Some("turn")),
            "episodic"
        );
        assert_eq!(
            classify_memory_kind("document_chunk", "document_bm25", None),
            "semantic"
        );
    }

    #[test]
    fn workspace_affinity_scores_exact_and_tree_matches() {
        assert_eq!(
            workspace_affinity_score("/repo/project", "/repo/project"),
            Some(3.0)
        );
        assert_eq!(
            workspace_affinity_score("/repo/project/crate", "/repo/project"),
            Some(2.0)
        );
        assert_eq!(
            workspace_affinity_score("/repo/project", "/repo/project/crate"),
            Some(2.0)
        );
        assert_eq!(workspace_affinity_score("/repo/a", "/repo/b"), None);
    }

    #[test]
    fn workspace_candidate_paths_reads_supported_property_names() {
        let properties = serde_json::json!({
            "cwd": "/repo/current",
            "workspace": "/repo/workspace",
            "working_directory": "/repo/wd",
            "repo": "/repo/root",
            "repository": "/repo/name",
            "other": "/ignored"
        });
        let paths = workspace_candidate_paths(&properties);
        assert_eq!(paths.len(), 5);
        assert!(paths.contains(&"/repo/current"));
        assert!(paths.contains(&"/repo/root"));
    }

    #[test]
    fn context_segment_workspace_reads_hook_conversation_id() {
        let segment = crate::context_segment::ContextSegment {
            tenant_id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            segment_id: Uuid::new_v4(),
            source_session: Uuid::new_v4(),
            source_fold_id: None,
            conversation_id: "claude:11111111-1111-1111-1111-111111111111:/home/dev/src/research"
                .into(),
            segment_index: 0,
            start_turn: 0,
            end_turn: 0,
            start_time: None,
            end_time: None,
            segment_text: "marketing context".into(),
            segment_summary: None,
            bm25_text: "marketing context".into(),
            segment_embedding: None,
            token_count: 2,
            content_hash: "hash".into(),
            prev_segment_id: None,
            next_segment_id: None,
            created_at: jiff::Timestamp::now(),
        };

        assert_eq!(
            context_segment_workspace(&segment),
            Some("/home/dev/src/research")
        );
    }

    #[test]
    fn context_segment_workspace_guard_blocks_unrelated_legacy_raw_context() {
        let caller = Uuid::new_v4();
        let segment = crate::context_segment::ContextSegment {
            tenant_id: Uuid::new_v4(),
            session_id: Uuid::nil(),
            segment_id: Uuid::new_v4(),
            source_session: Uuid::nil(),
            source_fold_id: None,
            conversation_id: "claude:11111111-1111-1111-1111-111111111111:/home/dev/src/research"
                .into(),
            segment_index: 0,
            start_turn: 0,
            end_turn: 0,
            start_time: None,
            end_time: None,
            segment_text: "LinkedIn marketing context".into(),
            segment_summary: None,
            bm25_text: "linkedin marketing context".into(),
            segment_embedding: None,
            token_count: 3,
            content_hash: "hash".into(),
            prev_segment_id: None,
            next_segment_id: None,
            created_at: jiff::Timestamp::now(),
        };
        let filter = SearchFilter {
            scope: SearchScope::Both,
            workspace_cwd: Some("/home/dev/src/notes".into()),
            ..SearchFilter::default()
        };

        assert!(!context_segment_allowed_for_workspace(
            caller,
            Uuid::nil(),
            Some(&filter),
            &segment
        ));
    }

    #[test]
    fn context_segment_workspace_guard_allows_same_tree_raw_context() {
        let caller = Uuid::new_v4();
        let segment = crate::context_segment::ContextSegment {
            tenant_id: Uuid::new_v4(),
            session_id: Uuid::nil(),
            segment_id: Uuid::new_v4(),
            source_session: Uuid::nil(),
            source_fold_id: None,
            conversation_id: "claude:11111111-1111-1111-1111-111111111111:/home/dev/src/notes"
                .into(),
            segment_index: 0,
            start_turn: 0,
            end_turn: 0,
            start_time: None,
            end_time: None,
            segment_text: "memory hook context".into(),
            segment_summary: None,
            bm25_text: "memory hook context".into(),
            segment_embedding: None,
            token_count: 3,
            content_hash: "hash".into(),
            prev_segment_id: None,
            next_segment_id: None,
            created_at: jiff::Timestamp::now(),
        };
        let filter = SearchFilter {
            scope: SearchScope::Both,
            workspace_cwd: Some("/home/dev/src/notes/crate".into()),
            ..SearchFilter::default()
        };

        assert!(context_segment_allowed_for_workspace(
            caller,
            Uuid::nil(),
            Some(&filter),
            &segment
        ));
    }

    #[test]
    fn workspace_feedback_adjustment_demotes_current_workspace_only() {
        let properties = serde_json::json!({
            "workspace_feedback": {
                "local": {
                    "cwd": "/repo/project",
                    "score": -0.2,
                    "mechanisms": {
                        "hybrid_search": {"score": -0.4},
                        "phonetic": {"score": 0.1}
                    }
                },
                "other": {
                    "cwd": "/repo/other",
                    "score": -1.0
                }
            }
        });
        let local = workspace_feedback_adjustment("/repo/project", &properties);
        let child = workspace_feedback_adjustment("/repo/project/crate", &properties);
        let other = workspace_feedback_adjustment("/repo/unrelated", &properties);
        assert!(local < -0.49 && local > -0.51);
        assert!(child < -0.32 && child > -0.35);
        assert_eq!(other, 0.0);
    }

    #[test]
    fn sessions_to_query_session_only_returns_caller() {
        let caller = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let sessions = sessions_to_query(caller, tenant, SearchScope::SessionOnly);
        assert_eq!(sessions, vec![caller]);
    }

    #[test]
    fn sessions_to_query_global_only_returns_sentinel() {
        let caller = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let sessions = sessions_to_query(caller, tenant, SearchScope::GlobalOnly);
        assert!(sessions.contains(&crate::scope::tenant_global_session_uuid(tenant)));
        assert!(sessions.contains(&Uuid::nil()));
        assert_eq!(sessions.len(), 2);
    }

    #[test]
    fn sessions_to_query_both_returns_caller_sentinel_and_legacy_nil() {
        let caller = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let sessions = sessions_to_query(caller, tenant, SearchScope::Both);
        assert_eq!(sessions.len(), 3);
        assert!(sessions.contains(&caller));
        assert!(sessions.contains(&crate::scope::tenant_global_session_uuid(tenant)));
        assert!(sessions.contains(&Uuid::nil()));
    }

    #[test]
    fn sessions_to_query_both_dedups_when_caller_is_sentinel() {
        let tenant = Uuid::new_v4();
        let sentinel = crate::scope::tenant_global_session_uuid(tenant);
        let sessions = sessions_to_query(sentinel, tenant, SearchScope::Both);
        assert!(sessions.contains(&sentinel));
        assert!(sessions.contains(&Uuid::nil()));
        assert_eq!(sessions.len(), 2);
    }

    #[test]
    fn search_scope_default_is_session_only() {
        assert_eq!(SearchScope::default(), SearchScope::SessionOnly);
    }

    #[test]
    fn search_filter_serde_round_trip() {
        let filter = SearchFilter {
            scope: SearchScope::Both,
            entity_types: Some(vec!["skill".into()]),
            tags: Some(vec!["testing".into(), "quality".into()]),
            workspace_cwd: Some("/repo/project".into()),
            candidate_limit: Some(25),
            min_score: Some(0.062),
            memory_kinds: Some(vec!["procedural".into(), "semantic".into()]),
            ..SearchFilter::default()
        };
        let json = serde_json::to_string(&filter).unwrap();
        let back: SearchFilter = serde_json::from_str(&json).unwrap();
        assert_eq!(back.scope, SearchScope::Both);
        assert_eq!(back.workspace_cwd.as_deref(), Some("/repo/project"));
        assert_eq!(back.candidate_limit, Some(25));
        assert_eq!(back.min_score, Some(0.062));
        assert_eq!(
            back.memory_kinds,
            Some(vec!["procedural".into(), "semantic".into()])
        );
        assert_eq!(back.entity_types, Some(vec!["skill".into()]));
        assert_eq!(back.tags, Some(vec!["testing".into(), "quality".into()]));
    }

    #[test]
    fn filter_relevant_results_drops_low_score_and_wrong_memory_kind() {
        let keep = Uuid::new_v4();
        let low = Uuid::new_v4();
        let episodic = Uuid::new_v4();
        let mut keep_result = make_result(keep, "document_bm25", 0.08);
        keep_result.memory_kind = "semantic".into();
        let mut low_result = make_result(low, "context_bm25", 0.03);
        low_result.memory_kind = "semantic".into();
        let mut episodic_result = make_result(episodic, "context_ann", 0.09);
        episodic_result.memory_kind = "episodic".into();

        let results = filter_relevant_results(
            vec![low_result, keep_result, episodic_result],
            Some(0.062),
            Some(&["semantic".to_string(), "procedural".to_string()]),
        );

        assert_eq!(
            results.iter().map(|result| result.id).collect::<Vec<_>>(),
            vec![keep]
        );
    }

    #[test]
    fn source_aware_scoring_drops_ann_only_without_lexical_overlap() {
        let ann_id = Uuid::new_v4();
        let lexical_id = Uuid::new_v4();
        let mut ann = make_result(ann_id, "context_ann", 0.07);
        ann.content = "unrelated previous workflow output".into();
        let mut lexical = make_result(lexical_id, "context_bm25", 0.065);
        lexical.content = "memory hook installer search cleanup".into();
        let lists = vec![vec![ann.clone()], vec![lexical.clone()]];
        let evidence = collect_candidate_evidence("memory hook installer", &lists);

        let scored =
            apply_source_aware_scoring("memory hook installer", vec![ann, lexical], &evidence);

        assert_eq!(
            scored.iter().map(|result| result.id).collect::<Vec<_>>(),
            vec![lexical_id]
        );
        assert!(scored[0].score > 0.20);
    }

    #[test]
    fn source_aware_scoring_boosts_bm25_ann_corroboration() {
        let shared = Uuid::new_v4();
        let ann_only = Uuid::new_v4();
        let mut shared_bm25 = make_result(shared, "context_bm25", 0.06);
        shared_bm25.content = "session context sentinel retrieval".into();
        let mut shared_ann = make_result(shared, "context_ann", 0.06);
        shared_ann.content = "session context sentinel retrieval".into();
        let mut weak_ann = make_result(ann_only, "document_ann", 0.07);
        weak_ann.content = "corpus metadata unrelated topic".into();
        let lists = vec![
            vec![shared_bm25.clone()],
            vec![shared_ann.clone()],
            vec![weak_ann.clone()],
        ];
        let evidence = collect_candidate_evidence("session context sentinel", &lists);

        let scored = apply_source_aware_scoring(
            "session context sentinel",
            vec![weak_ann, shared_bm25],
            &evidence,
        );

        assert_eq!(scored.first().map(|result| result.id), Some(shared));
        assert!(scored.iter().all(|result| result.id != ann_only));
    }

    #[test]
    fn source_aware_scoring_keeps_datalog_corroborated_ann_candidate() {
        let candidate_id = Uuid::new_v4();
        let mut ann = make_result(candidate_id, "entity_ann", 0.03);
        ann.content = "graph connected but lexically distant memory".into();
        let mut frontier = make_result(candidate_id, "datalog_frontier:uses", 0.04);
        frontier.content = "graph connected but lexically distant memory".into();
        let lists = vec![vec![ann.clone()], vec![frontier]];
        let evidence = collect_candidate_evidence("lexical seed phrase", &lists);

        let scored = apply_source_aware_scoring("lexical seed phrase", vec![ann], &evidence);

        assert_eq!(scored.first().map(|result| result.id), Some(candidate_id));
        assert!(scored[0].score > 0.03);
    }

    #[test]
    fn source_aware_scoring_demotes_metadata_stubs_for_task_queries() {
        let metadata_id = Uuid::new_v4();
        let content_id = Uuid::new_v4();
        let mut metadata = make_result(metadata_id, "document_bm25", 0.20);
        metadata.result_type = "document_chunk".into();
        metadata.memory_kind = "semantic".into();
        metadata.content =
            "BOOK METADATA | Title: Rust Web Development | Key topics: memory search cleanup"
                .into();
        let mut content = make_result(content_id, "context_bm25", 0.12);
        content.result_type = "context_segment".into();
        content.memory_kind = "episodic".into();
        content.content = "memory search cleanup candidate pool source aware scoring".into();
        let lists = vec![vec![metadata.clone()], vec![content.clone()]];
        let evidence = collect_candidate_evidence("memory search cleanup", &lists);

        let scored =
            apply_source_aware_scoring("memory search cleanup", vec![metadata, content], &evidence);

        assert_eq!(scored.first().map(|result| result.id), Some(content_id));
    }

    #[test]
    fn source_aware_scoring_keeps_metadata_for_bibliographic_queries() {
        let metadata_id = Uuid::new_v4();
        let content_id = Uuid::new_v4();
        let mut metadata = make_result(metadata_id, "document_bm25", 0.20);
        metadata.result_type = "document_chunk".into();
        metadata.content =
            "BOOK METADATA | Title: Rust Web Development | Author: Karuna Murti".into();
        let mut content = make_result(content_id, "context_bm25", 0.12);
        content.content = "notes mention rust web development author reference".into();
        let lists = vec![vec![metadata.clone()], vec![content.clone()]];
        let evidence = collect_candidate_evidence("book author rust web development", &lists);

        let scored = apply_source_aware_scoring(
            "book author rust web development",
            vec![metadata, content],
            &evidence,
        );

        assert_eq!(scored.first().map(|result| result.id), Some(metadata_id));
    }

    #[test]
    fn duplicate_document_collapse_preserves_distinct_metadata_and_content_chunks() {
        let document_id = Uuid::new_v4();
        let metadata_id = Uuid::new_v4();
        let content_id = Uuid::new_v4();
        let mut metadata = make_result(metadata_id, "document_bm25", 0.40);
        metadata.result_type = "document_chunk".into();
        metadata.document_id = Some(document_id);
        metadata.content = "BOOK METADATA | Title: Noisy Metadata".into();
        let mut content = make_result(content_id, "document_bm25", 0.20);
        content.result_type = "document_chunk".into();
        content.document_id = Some(document_id);
        content.content = "actual implementation detail for candidate cleanup".into();

        let expected = serde_json::to_value(vec![&metadata, &content]).unwrap();
        let collapsed = collapse_duplicate_document_chunks(vec![metadata, content]);

        assert_eq!(collapsed.len(), 2);
        assert_eq!(collapsed[0].id, metadata_id);
        assert_eq!(collapsed[1].id, content_id);
        assert_eq!(serde_json::to_value(collapsed).unwrap(), expected);
    }

    #[test]
    fn authority_adjustments_boost_positive_and_penalize_negative_reputation() {
        let trusted = Uuid::new_v4();
        let distrusted = Uuid::new_v4();
        let neutral = Uuid::new_v4();
        let mut reputation = HashMap::new();
        reputation.insert(trusted, 1.0);
        reputation.insert(distrusted, -1.0);

        let scored = apply_authority_adjustments(
            vec![
                make_result(distrusted, "document_bm25", 0.20),
                make_result(neutral, "document_bm25", 0.20),
                make_result(trusted, "document_bm25", 0.20),
            ],
            None,
            Some(&reputation),
        );

        assert_eq!(scored.first().map(|result| result.id), Some(trusted));
        let trusted_score = scored
            .iter()
            .find(|result| result.id == trusted)
            .unwrap()
            .score;
        let neutral_score = scored
            .iter()
            .find(|result| result.id == neutral)
            .unwrap()
            .score;
        assert!(trusted_score > neutral_score);
        assert!(scored.iter().all(|result| result.id != distrusted));
    }

    #[test]
    fn authority_adjustments_boost_pagerank_without_negative_values() {
        let authority = Uuid::new_v4();
        let ordinary = Uuid::new_v4();
        let mut pagerank = HashMap::new();
        pagerank.insert(authority, 1.0);

        let scored = apply_authority_adjustments(
            vec![
                make_result(ordinary, "document_bm25", 0.20),
                make_result(authority, "document_bm25", 0.20),
            ],
            Some(&pagerank),
            None,
        );

        assert_eq!(scored.first().map(|result| result.id), Some(authority));
        assert!(scored[0].score > scored[1].score);
    }

    #[test]
    fn derived_importance_adjustments_promote_confident_scoped_frontier_hits() {
        let inferred = Uuid::new_v4();
        let wrong_scope = Uuid::new_v4();
        let mut signals = HashMap::new();
        signals.insert(
            inferred,
            DerivedSearchSignals {
                derived_confidence: 0.9,
                support_count: 3,
                path_distance: 1,
                predicate_weight: 0.85,
                scope_guard: true,
            },
        );
        signals.insert(
            wrong_scope,
            DerivedSearchSignals {
                derived_confidence: 0.9,
                support_count: 3,
                path_distance: 1,
                predicate_weight: 0.85,
                scope_guard: false,
            },
        );

        let adjusted = apply_derived_importance_adjustments(
            vec![
                make_result(inferred, "datalog_frontier:task_relevant", 0.02),
                make_result(wrong_scope, "datalog_frontier:task_relevant", 0.02),
            ],
            &signals,
        );

        let inferred_score = adjusted.iter().find(|r| r.id == inferred).unwrap().score;
        let wrong_scope_score = adjusted.iter().find(|r| r.id == wrong_scope).unwrap().score;
        assert!(inferred_score > 0.08);
        assert_eq!(wrong_scope_score, 0.02);
    }

    #[test]
    fn rrf_merge_ignores_zero_weight_source_lists() {
        let enabled = Uuid::new_v4();
        let disabled = Uuid::new_v4();
        let merged = rrf_merge(
            vec![
                vec![make_result(disabled, "document_phonetic", 1.0)],
                vec![make_result(enabled, "document_bm25", 1.0)],
            ],
            60.0,
            &[0.0, 1.0],
        );

        assert_eq!(
            merged.iter().map(|result| result.id).collect::<Vec<_>>(),
            vec![enabled]
        );
    }

    #[test]
    fn prune_disabled_source_lists_removes_zero_weight_evidence_sources() {
        let enabled = Uuid::new_v4();
        let disabled = Uuid::new_v4();
        let (lists, weights) = prune_disabled_source_lists(
            vec![
                vec![make_result(disabled, "document_phonetic", 1.0)],
                vec![make_result(enabled, "document_bm25", 1.0)],
            ],
            vec![0.0, 1.0],
        );

        assert_eq!(weights, vec![1.0]);
        assert_eq!(lists.len(), 1);
        assert_eq!(lists[0][0].id, enabled);
    }

    #[tokio::test]
    async fn query_variants_share_one_successful_ann_and_retry_failed_lookups() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let cell = VariantAnn::new();
        let failed = shared_ann(Some(&cell), || async { anyhow::bail!("unavailable") }).await;
        assert!(failed.is_err());
        let calls = AtomicUsize::new(0);
        let search = || async {
            calls.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            Ok(Vec::new())
        };
        let (a, b) = tokio::join!(
            shared_ann(Some(&cell), search),
            shared_ann(Some(&cell), search)
        );
        assert!(a.is_ok() && b.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        shared_ann(None, search).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn source_limit_defaults_to_bounded_double_limit() {
        assert_eq!(source_limit(10, None), 20);
        assert_eq!(source_limit(25, None), 50);
        assert_eq!(source_limit(50, None), 50);
    }

    #[test]
    fn fusion_profiles_select_expected_source_families() {
        let bm25 = FusionConfig::profile("bm25-only").unwrap();
        assert!(bm25.document_bm25_weight > 0.0);
        assert!(bm25.context_bm25_weight > 0.0);
        assert_eq!(bm25.document_ann_weight, 0.0);
        assert_eq!(bm25.document_phonetic_weight, 0.0);
        assert!(
            !bm25.requires_query_embedding(),
            "bm25-only searches must not generate embeddings"
        );

        let auto = FusionConfig::profile("auto").unwrap();
        assert!(auto.document_bm25_weight > 0.0);
        assert!(auto.context_bm25_weight > 0.0);
        assert!(auto.document_ann_weight > 0.0);
        assert!(auto.context_ann_weight > 0.0);
        assert_eq!(auto.document_phonetic_weight, 0.0);
        assert!(auto.requires_query_embedding());

        let workspace = FusionConfig::profile("bm25-semantic-workspace").unwrap();
        assert!(workspace.document_bm25_weight > 0.0);
        assert!(workspace.document_ann_weight > 0.0);
        assert!(workspace.workspace_weight > 0.0);
        assert!(workspace.datalog_frontier_weight > 0.0);
        assert_eq!(workspace.document_phonetic_weight, 0.0);

        let semantic = FusionConfig::profile("semantic-only").unwrap();
        assert!(semantic.document_ann_weight > 0.0);
        assert_eq!(semantic.document_bm25_weight, 0.0);
        assert_eq!(semantic.document_phonetic_weight, 0.0);
        assert!(semantic.requires_query_embedding());

        let combined = FusionConfig::profile("bm25-semantic-phonetic-workspace").unwrap();
        assert!(combined.document_bm25_weight > 0.0);
        assert!(combined.document_ann_weight > 0.0);
        assert!(combined.document_phonetic_weight > 0.0);
        assert!(combined.workspace_weight > 0.0);
        assert!(FusionConfig::profile("not-a-profile").is_none());
    }

    #[test]
    fn fusion_weight_overrides_accept_supported_keys() {
        let mut config = FusionConfig::profile("bm25-only").unwrap();
        assert!(config.set_weight("document_ann", 3.0));
        assert_eq!(config.document_ann_weight, 3.0);
        assert!(config.set_weight("graph", 1.25));
        assert_eq!(config.pagerank_weight, 1.25);
        assert!(!config.set_weight("unknown_source", 1.0));
    }

    #[test]
    fn source_limit_respects_explicit_candidate_limit_floor_and_ceiling() {
        let low = SearchFilter {
            candidate_limit: Some(5),
            ..Default::default()
        };
        let high = SearchFilter {
            candidate_limit: Some(100),
            ..Default::default()
        };
        assert_eq!(source_limit(10, Some(&low)), 10);
        assert_eq!(source_limit(10, Some(&high)), 100);
        let mut wide = SearchFilter {
            candidate_limit: Some(401),
            ..Default::default()
        };
        assert_eq!(source_limit(10, Some(&wide)), 400);
        wide.scope = SearchScope::Both;
        assert_eq!(source_limit(10, Some(&wide)), 50);
    }

    #[test]
    fn candidate_source_stats_reports_source_counts_and_uniques() {
        let shared = Uuid::new_v4();
        let unique = Uuid::new_v4();
        let lists = vec![
            vec![
                make_result(shared, "document_bm25", 1.0),
                make_result(unique, "document_bm25", 0.9),
            ],
            vec![make_result(shared, "document_ann", 1.0)],
        ];

        let stats = candidate_source_stats(&lists, &[2.5, 1.5], 10, 20);

        assert_eq!(stats.requested_limit, 10);
        assert_eq!(stats.source_limit, 20);
        assert_eq!(stats.total_candidates, 3);
        assert_eq!(stats.unique_candidates, 2);
        assert_eq!(stats.sources.len(), 2);
        assert_eq!(stats.sources[0].source, "document_bm25");
        assert_eq!(stats.sources[0].candidates, 2);
        assert_eq!(stats.sources[0].unique_candidates, 2);
        assert_eq!(stats.sources[0].weight, 2.5);
        assert_eq!(stats.sources[1].source, "document_ann");
        assert_eq!(stats.sources[1].candidates, 1);
        assert_eq!(stats.sources[1].unique_candidates, 1);
        assert_eq!(stats.sources[1].weight, 1.5);
    }

    #[test]
    fn rrf_merge_reuses_owned_payload_allocations() {
        fn payload(id: Uuid, label: &str) -> SearchResult {
            SearchResult {
                id,
                source: format!("source-{label}"),
                memory_kind: format!("kind-{label}"),
                content: format!("content-{label}"),
                score: 999.0,
                result_type: format!("type-{label}"),
                document_id: Some(Uuid::from_u128(10)),
                prev_chunk_id: Some(Uuid::from_u128(11)),
                next_chunk_id: Some(Uuid::from_u128(12)),
                hint: Some(format!("hint-{label}")),
                fetch_id: Some(format!("fetch-{label}")),
                expanded_context: vec![ExpandedChunkContext {
                    chunk_id: Uuid::from_u128(13),
                    document_id: Uuid::from_u128(10),
                    ordinal: 3,
                    position: format!("position-{label}"),
                    distance: 2,
                    token_count: 7,
                    section_path: format!("section-{label}"),
                    content: format!("context-{label}"),
                }],
            }
        }

        fn buffer_identities(result: &SearchResult) -> Vec<(&'static str, usize)> {
            let context = &result.expanded_context[0];
            vec![
                ("source", result.source.as_ptr() as usize),
                ("memory_kind", result.memory_kind.as_ptr() as usize),
                ("content", result.content.as_ptr() as usize),
                ("result_type", result.result_type.as_ptr() as usize),
                ("hint", result.hint.as_ref().unwrap().as_ptr() as usize),
                (
                    "fetch_id",
                    result.fetch_id.as_ref().unwrap().as_ptr() as usize,
                ),
                (
                    "expanded_context",
                    result.expanded_context.as_ptr() as usize,
                ),
                ("context.position", context.position.as_ptr() as usize),
                (
                    "context.section_path",
                    context.section_path.as_ptr() as usize,
                ),
                ("context.content", context.content.as_ptr() as usize),
            ]
        }

        let shared_id = Uuid::from_u128(1);
        let unique_id = Uuid::from_u128(2);
        let representative = payload(shared_id, "first-enabled");
        // All captured buffers are nonempty. Capture before moving the input;
        // the baseline clones while these original allocations are still live.
        let original_buffers = buffer_identities(&representative);
        let mut expected_payload = serde_json::to_value(&representative).unwrap();

        let merged = rrf_merge(
            vec![
                vec![payload(shared_id, "disabled-zero")],
                vec![payload(shared_id, "disabled-negative")],
                vec![
                    payload(unique_id, "unique"),
                    representative,
                    payload(shared_id, "later-in-list"),
                ],
                vec![payload(shared_id, "later-list-default-weight")],
            ],
            60.0,
            &[0.0, -1.0, 2.0],
        );

        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, shared_id);
        assert_eq!(merged[1].id, unique_id);
        let expected_shared_score = 2.0 / 62.0 + 2.0 / 63.0 + 1.0 / 61.0;
        assert!((merged[0].score - expected_shared_score).abs() < 1e-10);
        assert!((merged[1].score - 2.0 / 61.0).abs() < 1e-10);
        expected_payload["score"] = serde_json::json!(expected_shared_score);
        assert_eq!(serde_json::to_value(&merged[0]).unwrap(), expected_payload);
        assert_eq!(
            buffer_identities(&merged[0]),
            original_buffers,
            "rrf_merge must retain the first enabled representative's owned buffers"
        );
    }

    #[test]
    fn rrf_merge_empty_lists() {
        let result = rrf_merge(vec![], 60.0, &[]);
        assert!(result.is_empty());
    }

    #[test]
    fn rrf_merge_single_list() {
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();
        let mut first = make_result(id1, "a", 1.0);
        first.content = "first".into();
        let mut second = make_result(id2, "a", 1.0);
        second.content = "second".into();
        let list = vec![first, second];
        let merged = rrf_merge(vec![list], 60.0, &[1.0]);
        assert_eq!(merged.len(), 2);
        // Rank 0 score: 1/(60+0+1) = 1/61
        assert!((merged[0].score - 1.0 / 61.0).abs() < 1e-10);
        // Rank 1 score: 1/(60+1+1) = 1/62
        assert!((merged[1].score - 1.0 / 62.0).abs() < 1e-10);
        assert_eq!(merged[0].id, id1);
        assert_eq!(merged[1].id, id2);
    }

    #[test]
    fn collapse_duplicate_document_chunks_keeps_distinct_uuids_even_with_repeated_text() {
        let doc_a = Uuid::new_v4();
        let doc_b = Uuid::new_v4();
        let mut first_a = make_result(Uuid::new_v4(), "document_bm25", 0.9);
        first_a.result_type = "document_chunk".into();
        first_a.document_id = Some(doc_a);
        let mut second_a = make_result(Uuid::new_v4(), "document_bm25", 0.8);
        second_a.result_type = "document_chunk".into();
        second_a.document_id = Some(doc_a);
        let mut first_b = make_result(Uuid::new_v4(), "document_bm25", 0.7);
        first_b.result_type = "document_chunk".into();
        first_b.document_id = Some(doc_b);

        assert_eq!(first_a.content, second_a.content);
        let expected = serde_json::to_value(vec![&first_a, &second_a, &first_b]).unwrap();
        let second_a_id = second_a.id;
        let collapsed =
            collapse_duplicate_document_chunks(vec![first_a.clone(), second_a, first_b.clone()]);

        assert_eq!(collapsed.len(), 3);
        assert_eq!(collapsed[0].id, first_a.id);
        assert_eq!(collapsed[1].id, second_a_id);
        assert_eq!(collapsed[2].id, first_b.id);
        assert_eq!(serde_json::to_value(collapsed).unwrap(), expected);
    }

    #[test]
    fn rrf_merge_overlapping_lists_boosts_shared_items() {
        let shared_id = Uuid::new_v4();
        let unique_id = Uuid::new_v4();

        let mut shared_a = make_result(shared_id, "a", 1.0);
        shared_a.content = "shared".into();
        let list_a = vec![shared_a];
        let mut unique_b = make_result(unique_id, "b", 1.0);
        unique_b.content = "unique".into();
        unique_b.result_type = "fold".into();
        let mut shared_b = make_result(shared_id, "b", 1.0);
        shared_b.content = "shared".into();
        let list_b = vec![unique_b, shared_b];

        let merged = rrf_merge(vec![list_a, list_b], 60.0, &[1.0, 1.0]);
        assert_eq!(merged.len(), 2);

        // shared_id appears at rank 0 in list_a and rank 1 in list_b
        // score = 1/61 + 1/62
        let expected_shared = 1.0 / 61.0 + 1.0 / 62.0;
        // unique_id appears at rank 0 in list_b only
        let expected_unique = 1.0 / 61.0;

        // Shared item should rank higher due to fusion boost
        assert_eq!(merged[0].id, shared_id);
        assert!((merged[0].score - expected_shared).abs() < 1e-10);
        assert_eq!(merged[1].id, unique_id);
        assert!((merged[1].score - expected_unique).abs() < 1e-10);
    }

    #[test]
    fn rrf_merge_preserves_ordering() {
        let ids: Vec<Uuid> = (0..5).map(|_| Uuid::new_v4()).collect();
        let list: Vec<SearchResult> = ids
            .iter()
            .enumerate()
            .map(|(i, &id)| {
                let mut result = make_result(id, "test", 1.0);
                result.content = format!("item {i}");
                result
            })
            .collect();

        let merged = rrf_merge(vec![list], 60.0, &[1.0]);
        // Should be in descending score order (rank 0 has highest RRF score)
        for i in 0..merged.len() - 1 {
            assert!(merged[i].score >= merged[i + 1].score);
        }
    }

    #[test]
    fn rrf_merge_with_weights_boosts_higher_weighted_list() {
        let uuid1 = Uuid::new_v4();
        let list1 = vec![make_result(uuid1, "a", 1.0)];
        let list2 = vec![make_result(uuid1, "b", 1.0)];

        // Equal weights: score = 1/61 + 1/61 = 2/61
        let merged_equal = rrf_merge(vec![list1.clone(), list2.clone()], 60.0, &[1.0, 1.0]);
        let score_equal = merged_equal[0].score;

        // Higher weight on list2: score = 1/61 + 2/61 = 3/61
        let merged_weighted = rrf_merge(vec![list1, list2], 60.0, &[1.0, 2.0]);
        let score_weighted = merged_weighted[0].score;

        assert!(score_weighted > score_equal);
        // Verify exact values
        assert!((score_equal - 2.0 / 61.0).abs() < 1e-10);
        assert!((score_weighted - 3.0 / 61.0).abs() < 1e-10);
    }

    #[test]
    fn rrf_merge_zero_weight_disables_signal() {
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();

        let list1 = vec![make_result(id1, "a", 1.0)];
        let list2 = vec![make_result(id2, "b", 1.0)];

        // Zero weight on list1 means only list2 contributes; disabled-source
        // candidates must not survive as score-zero rows that later source-aware
        // priors can resurrect.
        let merged = rrf_merge(vec![list1, list2], 60.0, &[0.0, 1.0]);
        assert_eq!(merged.len(), 1);
        assert!(merged.iter().all(|r| r.id != id1));
        assert_eq!(merged[0].id, id2);
        assert!((merged[0].score - 1.0 / 61.0).abs() < 1e-10);
    }

    #[test]
    fn rrf_merge_missing_weights_default_to_one() {
        let id1 = Uuid::new_v4();
        let list1 = vec![make_result(id1, "a", 1.0)];
        let list2 = vec![make_result(id1, "b", 1.0)];

        // Only provide weight for first list; second defaults to 1.0
        let merged = rrf_merge(vec![list1, list2], 60.0, &[1.0]);
        assert_eq!(merged.len(), 1);
        // score = 1.0/61 + 1.0/61 = 2/61
        assert!((merged[0].score - 2.0 / 61.0).abs() < 1e-10);
    }

    #[test]
    fn rrf_merge_five_signal_fusion() {
        let id1 = Uuid::new_v4();
        let lists = vec![
            vec![make_result(id1, "phonetic", 1.0)],
            vec![make_result(id1, "ann", 1.0)],
            vec![make_result(id1, "fold", 1.0)],
            vec![make_result(id1, "warmth", 1.0)],
            vec![make_result(id1, "pagerank", 1.0)],
        ];
        let weights = [1.0, 1.0, 1.0, 1.0, 1.0];

        let merged = rrf_merge(lists, 60.0, &weights);
        assert_eq!(merged.len(), 1);
        // All 5 signals at rank 0: score = 5 * (1/61)
        assert!((merged[0].score - 5.0 / 61.0).abs() < 1e-10);
    }

    #[test]
    fn fusion_config_default_weights() {
        let config = FusionConfig::default();
        assert!((config.phonetic_weight - 1.0).abs() < f64::EPSILON);
        assert!((config.ann_weight - 1.0).abs() < f64::EPSILON);
        assert!((config.fold_weight - 1.0).abs() < f64::EPSILON);
        assert!((config.warmth_weight - 1.0).abs() < f64::EPSILON);
        assert!((config.pagerank_weight - 1.0).abs() < f64::EPSILON);
        assert!((config.reputation_weight - 0.5).abs() < f64::EPSILON);
    }

    #[test]
    fn backward_compatible_three_signals_with_default_config() {
        // Verify that 3 lists with default weights [1.0, 1.0, 1.0]
        // produce identical results to the old unweighted behavior.
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();

        let list1 = vec![make_result(id1, "phonetic", 1.0)];
        let list2 = vec![make_result(id1, "ann", 1.0), make_result(id2, "ann", 0.9)];
        let list3 = vec![make_result(id2, "fold", 0.8)];

        let merged = rrf_merge(vec![list1, list2, list3], 60.0, &[1.0, 1.0, 1.0]);

        // id1: rank 0 in list1 + rank 0 in list2 = 1/61 + 1/61 = 2/61
        let id1_result = merged.iter().find(|r| r.id == id1).unwrap();
        assert!((id1_result.score - 2.0 / 61.0).abs() < 1e-10);

        // id2: rank 1 in list2 + rank 0 in list3 = 1/62 + 1/61
        let id2_result = merged.iter().find(|r| r.id == id2).unwrap();
        assert!((id2_result.score - (1.0 / 62.0 + 1.0 / 61.0)).abs() < 1e-10);
    }

    #[test]
    fn rrf_merge_six_signal_fusion_with_reputation() {
        let id1 = Uuid::new_v4();
        let lists = vec![
            vec![make_result(id1, "phonetic", 1.0)],
            vec![make_result(id1, "ann", 1.0)],
            vec![make_result(id1, "fold", 1.0)],
            vec![make_result(id1, "warmth", 1.0)],
            vec![make_result(id1, "pagerank", 1.0)],
            vec![make_result(id1, "reputation", 1.0)],
        ];
        let weights = [1.0, 1.0, 1.0, 1.0, 1.0, 0.5];

        let merged = rrf_merge(lists, 60.0, &weights);
        assert_eq!(merged.len(), 1);
        // 5 signals at weight 1.0 + reputation at weight 0.5, all rank 0
        // score = 5 * (1/61) + 0.5 * (1/61) = 5.5/61
        assert!((merged[0].score - 5.5 / 61.0).abs() < 1e-10);
    }

    #[test]
    fn reputation_boosts_trusted_entity_in_ranking() {
        let good_id = Uuid::new_v4();
        let bad_id = Uuid::new_v4();

        // Both appear at rank 0 in phonetic (separate lists)
        let phonetic = vec![
            make_result(good_id, "phonetic", 1.0),
            make_result(bad_id, "phonetic", 0.9),
        ];

        // Reputation: good_id has positive (shifted: 1.5), bad_id has negative (shifted: 0.2)
        let mut rep_list = vec![
            make_result(good_id, "reputation", 1.5), // 0.5 + 1.0 shift
            make_result(bad_id, "reputation", 0.2),  // -0.8 + 1.0 shift
        ];
        rep_list.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap());

        let merged = rrf_merge(vec![phonetic, rep_list], 60.0, &[1.0, 0.5]);

        // good_id: rank 0 in phonetic + rank 0 in reputation (it has higher score)
        // bad_id: rank 1 in phonetic + rank 1 in reputation
        // good_id should rank higher
        assert_eq!(merged[0].id, good_id);
        assert!(merged[0].score > merged[1].score);
    }

    #[test]
    fn negative_reputation_demotes_entity() {
        let trusted_id = Uuid::new_v4();
        let penalized_id = Uuid::new_v4();

        // Without reputation, both would tie at rank 0 in their own list
        let list1 = vec![make_result(trusted_id, "ann", 1.0)];
        let list2 = vec![make_result(penalized_id, "ann", 1.0)];

        // Reputation signal: trusted=1.0 (shifted: 2.0), penalized=-0.8 (shifted: 0.2)
        let rep = vec![
            make_result(trusted_id, "rep", 2.0),
            make_result(penalized_id, "rep", 0.2),
        ];

        // Without reputation: both get 1/61
        let merged_no_rep = rrf_merge(vec![list1.clone(), list2.clone()], 60.0, &[1.0, 1.0]);
        let no_rep_trusted = merged_no_rep
            .iter()
            .find(|r| r.id == trusted_id)
            .unwrap()
            .score;
        let no_rep_penalized = merged_no_rep
            .iter()
            .find(|r| r.id == penalized_id)
            .unwrap()
            .score;
        assert!(
            (no_rep_trusted - no_rep_penalized).abs() < 1e-10,
            "without reputation they should tie"
        );

        // With reputation: trusted gets boosted, penalized gets demoted
        let merged_with_rep = rrf_merge(vec![list1, list2, rep], 60.0, &[1.0, 1.0, 0.5]);
        assert_eq!(
            merged_with_rep[0].id, trusted_id,
            "trusted entity should rank first"
        );
        assert!(merged_with_rep[0].score > merged_with_rep[1].score);
    }

    #[tokio::test]
    async fn hybrid_search_uses_reputation_scores() {
        use crate::storage::mock::MockStorage;
        use crate::types::{EntityEntry, MemoryState, TenantContext};

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();

        let good_id = Uuid::new_v4();
        let bad_id = Uuid::new_v4();

        // Insert two entities with similar names
        for (id, name) in [(good_id, "Ferrosa DB"), (bad_id, "Ferrosa Cache")] {
            storage
                .entity_put(
                    &ctx,
                    &EntityEntry {
                        tenant_id: ctx.tenant_id,
                        entity_id: id,
                        session_id: sid,
                        entity_name: name.into(),
                        entity_type: "tool".into(),
                        source_fold_id: None,
                        context_snippet: format!("{name} is a database component"),
                        entity_embedding: None,
                        confidence: 1.0,
                        state: MemoryState::Active,
                        created_at: jiff::Timestamp::now(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }

        // Reputation: good entity is trusted, bad entity is penalized
        let mut reputation = HashMap::new();
        reputation.insert(good_id, 0.8);
        reputation.insert(bad_id, -0.5);

        let config = FusionConfig::default();
        let results = hybrid_search(
            &storage,
            &ctx,
            sid,
            "Ferrosa",
            None,
            10,
            None,
            None,
            Some(&reputation),
            &config,
            None,
        )
        .await
        .unwrap();

        assert!(!results.is_empty());

        // good_id should rank above bad_id due to reputation boost
        let good_pos = results.iter().position(|r| r.id == good_id);
        let bad_pos = results.iter().position(|r| r.id == bad_id);
        if let (Some(gp), Some(bp)) = (good_pos, bad_pos) {
            assert!(
                gp < bp,
                "trusted entity should rank higher than penalized entity"
            );
        }
    }

    /// Search falls back to a bounded session scan when indexed legs are empty.
    /// This is the read-your-writes path for the small local memory database;
    /// it must remain capped and must never become a tenant-wide dump.
    #[tokio::test]
    async fn hybrid_search_falls_back_to_bounded_content_scan_when_indexes_are_empty() {
        use crate::storage::mock::MockStorage;
        use crate::types::{EntityEntry, MemoryState, TenantContext};

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let id = Uuid::new_v4();

        // Name does NOT contain the query terms; the content snippet does.
        // No embedding => ANN is skipped.
        storage
            .entity_put(
                &ctx,
                &EntityEntry {
                    tenant_id: ctx.tenant_id,
                    entity_id: id,
                    session_id: sid,
                    entity_name: "Project Phoenix".into(),
                    entity_type: "note".into(),
                    source_fold_id: None,
                    context_snippet: "the migration runbook for the billing service".into(),
                    entity_embedding: None,
                    confidence: 1.0,
                    state: MemoryState::Active,
                    created_at: jiff::Timestamp::now(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let config = FusionConfig::default();

        // Content-body query (no name overlap, no embedding) must still recall
        // the entity while the native content index is unavailable.
        let output = hybrid_search_with_diagnostics(
            &storage,
            &ctx,
            sid,
            "billing service runbook",
            None,
            10,
            None,
            None,
            None,
            &config,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            output.results.len(),
            1,
            "bounded fallback should recall body text"
        );
        assert_eq!(output.results[0].id, id);
        assert_eq!(output.results[0].source, "entity_store_fallback");
        assert_eq!(
            output.diagnostics.sources[0].source,
            "entity_store_fallback"
        );
        assert!(
            output
                .diagnostics
                .notes
                .iter()
                .any(|note| note.contains("bounded lexical scan"))
        );

        // Negative control remains empty as well.
        let none = hybrid_search(
            &storage,
            &ctx,
            sid,
            "kubernetes networking",
            None,
            10,
            None,
            None,
            None,
            &config,
            None,
        )
        .await
        .unwrap();
        assert!(
            none.is_empty(),
            "irrelevant query must not trigger a blind fallback dump, got {} results",
            none.len()
        );
    }

    fn content_probe_entity(
        ctx: &crate::types::TenantContext,
        sid: Uuid,
    ) -> crate::types::EntityEntry {
        crate::types::EntityEntry {
            tenant_id: ctx.tenant_id,
            entity_id: Uuid::new_v4(),
            session_id: sid,
            entity_name: "QA probe".into(),
            entity_type: "fact".into(),
            context_snippet: "zebracorn quartz lattice".into(),
            confidence: 1.0,
            state: crate::types::MemoryState::Active,
            created_at: jiff::Timestamp::now(),
            ..Default::default()
        }
    }

    fn content_sources(output: &SearchOutput) -> Vec<String> {
        output
            .diagnostics
            .sources
            .iter()
            .map(|s| s.source.clone())
            .filter(|s| s == "entity_content_fts" || s == "entity_store_fallback")
            .collect()
    }

    /// With embeddings working, ANN always returns nearest neighbours, so the
    /// candidate lists are never empty. The fallback ran only when they were,
    /// so a failed content index left stored text unreachable exactly when
    /// the install was otherwise healthy.
    #[tokio::test]
    async fn auto_profile_reaches_content_when_the_content_index_fails_despite_ann_hits() {
        use crate::storage::mock::MockStorage;
        use crate::types::TenantContext;

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let probe = content_probe_entity(&ctx, sid);
        storage.entity_put(&ctx, &probe).await.unwrap();
        *storage.force_content_fts_error.lock().await =
            Some("fts_match: no index on context_snippet".into());

        let output = hybrid_search_with_diagnostics(
            &storage,
            &ctx,
            sid,
            "quartz lattice",
            Some(&[0.1, 0.2, 0.3]),
            10,
            None,
            None,
            None,
            &FusionConfig::profile("auto").unwrap(),
            None,
        )
        .await
        .unwrap();

        assert!(
            output
                .diagnostics
                .sources
                .iter()
                .any(|s| s.source == "entity_ann"),
            "precondition: ANN produced candidates: {:?}",
            output.diagnostics.sources
        );
        assert_eq!(
            content_sources(&output),
            vec!["entity_store_fallback".to_string()],
            "a failed content index must hand over to the bounded scan"
        );
        assert!(output.results.iter().any(|r| r.id == probe.entity_id));
    }

    /// When the content index works, auto uses it directly.
    #[tokio::test]
    async fn auto_profile_uses_the_content_index_when_it_answers() {
        use crate::storage::mock::MockStorage;
        use crate::types::TenantContext;

        let storage = MockStorage::new();
        storage
            .content_fts_indexed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let probe = content_probe_entity(&ctx, sid);
        storage.entity_put(&ctx, &probe).await.unwrap();

        let output = hybrid_search_with_diagnostics(
            &storage,
            &ctx,
            sid,
            "quartz lattice",
            None,
            10,
            None,
            None,
            None,
            &FusionConfig::profile("auto").unwrap(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            content_sources(&output),
            vec!["entity_content_fts".to_string()]
        );
        assert_eq!(output.results[0].id, probe.entity_id);
        assert_eq!(output.results[0].source, "entity_content_fts");
    }

    /// Derived signals (pagerank, reputation, warmth) re-rank candidates other
    /// legs found; they are not candidates. Their lists were appended even
    /// when empty, which made `lists.is_empty()` false and skipped the
    /// fallback although nothing had matched.
    #[tokio::test]
    async fn empty_derived_signal_lists_do_not_suppress_the_fallback() {
        use crate::storage::mock::MockStorage;
        use crate::types::TenantContext;

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let probe = content_probe_entity(&ctx, sid);
        storage.entity_put(&ctx, &probe).await.unwrap();
        let authority = HashMap::from([(Uuid::new_v4(), 0.9)]);

        let output = hybrid_search_with_diagnostics(
            &storage,
            &ctx,
            sid,
            "quartz lattice",
            None,
            10,
            Some(&authority),
            Some(&authority),
            Some(&authority),
            &FusionConfig::default(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            content_sources(&output),
            vec!["entity_store_fallback".to_string()]
        );
        assert!(output.results.iter().any(|r| r.id == probe.entity_id));
    }

    #[test]
    fn content_legs_count_as_lexical_evidence() {
        assert!(source_is_lexical("entity_content_fts"));
        assert!(source_is_lexical("entity_store_fallback"));
        assert!(!source_is_lexical("entity_ann"));
    }

    #[tokio::test]
    async fn hybrid_search_zero_candidate_fallback_does_not_scan_cross_session_memory() {
        use crate::storage::mock::MockStorage;
        use crate::types::{EntityEntry, MemoryState, TenantContext};

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let caller_session = Uuid::new_v4();
        let global_session = crate::scope::tenant_global_session_uuid(ctx.tenant_id);
        let global_id = Uuid::new_v4();

        storage
            .entity_put(
                &ctx,
                &EntityEntry {
                    tenant_id: ctx.tenant_id,
                    entity_id: global_id,
                    session_id: global_session,
                    entity_name: "Project Phoenix".into(),
                    entity_type: "note".into(),
                    source_fold_id: None,
                    context_snippet: "the migration runbook for the billing service".into(),
                    entity_embedding: None,
                    confidence: 1.0,
                    state: MemoryState::Active,
                    created_at: jiff::Timestamp::now(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let filter = SearchFilter {
            scope: SearchScope::Both,
            ..Default::default()
        };
        let results = hybrid_search(
            &storage,
            &ctx,
            caller_session,
            "billing service runbook",
            None,
            10,
            None,
            None,
            None,
            &FusionConfig::default(),
            Some(&filter),
        )
        .await
        .unwrap();

        assert_eq!(
            results.len(),
            1,
            "global scope should search each bounded session"
        );
        assert_eq!(results[0].id, global_id);
        assert_eq!(results[0].source, "entity_store_fallback");
    }

    #[tokio::test]
    async fn hybrid_search_writes_a_retrieval_trace() {
        use crate::storage::mock::MockStorage;
        use crate::types::{EntityEntry, MemoryState, TenantContext};

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let id = Uuid::new_v4();
        storage
            .entity_put(
                &ctx,
                &EntityEntry {
                    tenant_id: ctx.tenant_id,
                    entity_id: id,
                    session_id: sid,
                    entity_name: "Billing Runbook".into(),
                    entity_type: "note".into(),
                    source_fold_id: None,
                    context_snippet: "billing service migration runbook".into(),
                    entity_embedding: None,
                    confidence: 1.0,
                    state: MemoryState::Active,
                    created_at: jiff::Timestamp::now(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let config = FusionConfig::default();
        let results = hybrid_search(
            &storage,
            &ctx,
            sid,
            "billing runbook",
            None,
            10,
            None,
            None,
            None,
            &config,
            None,
        )
        .await
        .unwrap();
        assert!(results.iter().any(|r| r.id == id));

        let traces = storage.trace_list_session(&ctx, sid, 10).await.unwrap();
        assert_eq!(traces.len(), 1, "each search writes exactly one trace");
        let trace = &traces[0];
        assert_eq!(trace.query, "billing runbook");
        assert!(
            !trace.source_counts.is_empty(),
            "trace records which sources produced candidates"
        );
        assert!(
            trace.result_ids.contains(&id),
            "trace records the returned result ids"
        );
    }

    #[tokio::test]
    async fn hybrid_search_surfaces_valid_foresight_and_hides_expired_and_future() {
        use crate::storage::mock::MockStorage;
        use crate::types::{ForesightFact, TenantContext};

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let now = jiff::Timestamp::now();
        let mk = |fact_id, valid_from, valid_until| ForesightFact {
            tenant_id: ctx.tenant_id,
            session_id: sid,
            fact_id,
            content: "release deadline freeze the api".into(), // same terms for all
            valid_from,
            valid_until,
            created_at: now,
        };
        let valid_id = Uuid::new_v4();
        let expired_id = Uuid::new_v4();
        let future_id = Uuid::new_v4();
        storage
            .foresight_put(
                &ctx,
                &mk(
                    valid_id,
                    None,
                    Some(
                        now.checked_add(jiff::Span::new().hours(3 * 24))
                            .expect("timestamp arithmetic stays in range"),
                    ),
                ),
            )
            .await
            .unwrap();
        storage
            .foresight_put(
                &ctx,
                &mk(
                    expired_id,
                    None,
                    Some(
                        now.checked_sub(jiff::Span::new().hours(3 * 24))
                            .expect("timestamp arithmetic stays in range"),
                    ),
                ),
            )
            .await
            .unwrap();
        storage
            .foresight_put(
                &ctx,
                &mk(
                    future_id,
                    Some(
                        now.checked_add(jiff::Span::new().hours(3 * 24))
                            .expect("timestamp arithmetic stays in range"),
                    ),
                    None,
                ),
            )
            .await
            .unwrap();

        let config = FusionConfig::default();
        let results = hybrid_search(
            &storage,
            &ctx,
            sid,
            "release deadline api",
            None,
            10,
            None,
            None,
            None,
            &config,
            None,
        )
        .await
        .unwrap();

        assert!(
            results.iter().any(|r| r.id == valid_id),
            "a currently-valid foresight fact is surfaced"
        );
        assert!(
            !results.iter().any(|r| r.id == expired_id),
            "an expired foresight fact is filtered out"
        );
        assert!(
            !results.iter().any(|r| r.id == future_id),
            "a not-yet-active foresight fact is filtered out"
        );
    }

    #[tokio::test]
    async fn scene_match_expands_to_member_entities_that_did_not_match_alone() {
        use crate::storage::mock::MockStorage;
        use crate::types::{EntityEntry, MemScene, MemoryState, TenantContext};

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let mk = |name: &str| {
            let id = Uuid::new_v4();
            (
                id,
                EntityEntry {
                    tenant_id: ctx.tenant_id,
                    entity_id: id,
                    session_id: sid,
                    entity_name: name.into(),
                    entity_type: "note".into(),
                    source_fold_id: None,
                    context_snippet: format!("{name} notes"),
                    entity_embedding: None,
                    confidence: 1.0,
                    state: MemoryState::Active,
                    created_at: jiff::Timestamp::now(),
                    ..Default::default()
                },
            )
        };
        // Only "Zorblax" matches the query; the other two do not on their own.
        let (zid, ze) = mk("Zorblax");
        let (gid, ge) = mk("Glorptastic");
        let (wid, we) = mk("Wibblewobble");
        for e in [ze, ge, we] {
            storage.entity_put(&ctx, &e).await.unwrap();
        }
        storage
            .scene_put(
                &ctx,
                &MemScene {
                    tenant_id: ctx.tenant_id,
                    session_id: sid,
                    scene_id: Uuid::new_v4(),
                    member_ids: vec![zid, gid, wid],
                    summary: "Zorblax Glorptastic Wibblewobble".into(),
                    scene_embedding: None,
                    created_at: jiff::Timestamp::now(),
                },
            )
            .await
            .unwrap();

        let config = FusionConfig::default();
        let results = hybrid_search(
            &storage, &ctx, sid, "zorblax", None, 10, None, None, None, &config, None,
        )
        .await
        .unwrap();

        // All three cluster members surface — including the two that don't match
        // "zorblax" on their own — because their scene matched and expanded.
        for (id, label) in [
            (zid, "Zorblax"),
            (gid, "Glorptastic"),
            (wid, "Wibblewobble"),
        ] {
            assert!(
                results.iter().any(|r| r.id == id),
                "scene member {label} should surface via inline expansion"
            );
        }
    }

    #[tokio::test]
    async fn scene_matches_semantically_via_embedding_with_no_token_overlap() {
        use crate::storage::mock::MockStorage;
        use crate::types::{MemScene, TenantContext};

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let scene_id = Uuid::new_v4();
        // Summary shares NO tokens with the query; only the embedding connects them.
        storage
            .scene_put(
                &ctx,
                &MemScene {
                    tenant_id: ctx.tenant_id,
                    session_id: sid,
                    scene_id,
                    member_ids: vec![Uuid::new_v4()],
                    summary: "Glorptastic Wibblewobble planning cluster".into(),
                    scene_embedding: Some(vec![1.0, 0.0, 0.0]),
                    created_at: jiff::Timestamp::now(),
                },
            )
            .await
            .unwrap();

        let config = FusionConfig::default();
        // Query embedding aligned with the scene centroid (cosine 1.0).
        let aligned = [1.0_f32, 0.0, 0.0];
        let hit = hybrid_search(
            &storage,
            &ctx,
            sid,
            "zxqv unrelated lexical terms",
            Some(&aligned),
            10,
            None,
            None,
            None,
            &config,
            None,
        )
        .await
        .unwrap();
        assert!(
            hit.iter()
                .any(|r| r.id == scene_id && r.result_type == "scene"),
            "scene surfaces via embedding cosine despite zero token overlap"
        );

        // Control: an orthogonal query embedding (cosine 0) must NOT surface it.
        let orthogonal = [0.0_f32, 1.0, 0.0];
        let miss = hybrid_search(
            &storage,
            &ctx,
            sid,
            "zxqv unrelated lexical terms",
            Some(&orthogonal),
            10,
            None,
            None,
            None,
            &config,
            None,
        )
        .await
        .unwrap();
        assert!(
            !miss.iter().any(|r| r.id == scene_id),
            "orthogonal embedding (cosine 0) must not surface the scene"
        );
    }

    #[tokio::test]
    async fn hybrid_search_scope_both_drops_raw_context_from_unrelated_workspace() {
        use crate::storage::mock::MockStorage;
        use crate::types::TenantContext;

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let leaked_id = Uuid::new_v4();
        let local_id = Uuid::new_v4();
        let now = jiff::Timestamp::now();
        storage.context_segments.lock().await.extend([
            crate::context_segment::ContextSegment {
                tenant_id: ctx.tenant_id,
                session_id: Uuid::nil(),
                segment_id: leaked_id,
                source_session: Uuid::nil(),
                source_fold_id: None,
                conversation_id: format!("claude:{}:/home/dev/src/research", Uuid::new_v4()),
                segment_index: 0,
                start_turn: 0,
                end_turn: 0,
                start_time: None,
                end_time: None,
                segment_text: "FERROSA_LEAK_SENTINEL LinkedIn marketing context".into(),
                segment_summary: None,
                bm25_text: "FERROSA_LEAK_SENTINEL LinkedIn marketing context".to_ascii_lowercase(),
                segment_embedding: None,
                token_count: 5,
                content_hash: leaked_id.to_string(),
                prev_segment_id: None,
                next_segment_id: None,
                created_at: now,
            },
            crate::context_segment::ContextSegment {
                tenant_id: ctx.tenant_id,
                session_id: Uuid::nil(),
                segment_id: local_id,
                source_session: Uuid::nil(),
                source_fold_id: None,
                conversation_id: format!("claude:{}:/home/dev/src/notes", Uuid::new_v4()),
                segment_index: 1,
                start_turn: 0,
                end_turn: 0,
                start_time: None,
                end_time: None,
                segment_text: "FERROSA_LEAK_SENTINEL memory hook context".into(),
                segment_summary: None,
                bm25_text: "FERROSA_LEAK_SENTINEL memory hook context".to_ascii_lowercase(),
                segment_embedding: None,
                token_count: 5,
                content_hash: local_id.to_string(),
                prev_segment_id: None,
                next_segment_id: None,
                created_at: now,
            },
        ]);
        let filter = SearchFilter {
            scope: SearchScope::Both,
            workspace_cwd: Some("/home/dev/src/notes".into()),
            ..SearchFilter::default()
        };

        let results = hybrid_search(
            &storage,
            &ctx,
            sid,
            "FERROSA_LEAK_SENTINEL",
            None,
            10,
            None,
            None,
            None,
            &FusionConfig::profile("all").unwrap(),
            Some(&filter),
        )
        .await
        .unwrap();

        assert!(results.iter().any(|result| result.id == local_id));
        assert!(!results.iter().any(|result| result.id == leaked_id));
    }

    #[tokio::test]
    async fn hybrid_search_min_score_keeps_corroborated_hit_and_drops_singleton_noise() {
        use crate::storage::mock::MockStorage;
        use crate::types::{DocumentChunk, TenantContext};

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let relevant_id = Uuid::new_v4();
        let stale_id = Uuid::new_v4();
        let now = jiff::Timestamp::now();
        let chunk = |chunk_id, ordinal, content: &str, embedding| DocumentChunk {
            tenant_id: ctx.tenant_id,
            session_id: sid,
            document_id: chunk_id,
            chunk_id,
            ordinal,
            source_doc_id: format!("doc-{ordinal}"),
            title: format!("doc {ordinal}"),
            section_path: String::new(),
            semantic_kind: "text".into(),
            content: content.into(),
            bm25_text: content.into(),
            chunk_embedding: embedding,
            token_count: 16,
            content_hash: chunk_id.to_string(),
            prev_chunk_id: None,
            next_chunk_id: None,
            overlap_from_prev: false,
            overlap_to_next: false,
            metadata: serde_json::Value::Null,
            created_at: now,
            updated_at: now,
        };
        storage.document_chunks.lock().await.extend([
            chunk(
                relevant_id,
                0,
                "memory hook installer should pass min_score and memory_kinds to search",
                Some(vec![1.0, 0.0]),
            ),
            chunk(
                stale_id,
                1,
                "release notes from an unrelated stale workspace",
                None,
            ),
        ]);
        let filter = SearchFilter {
            scope: SearchScope::SessionOnly,
            min_score: Some(0.062),
            memory_kinds: Some(vec!["semantic".into()]),
            ..Default::default()
        };

        let results = hybrid_search(
            &storage,
            &ctx,
            sid,
            "memory hook installer search",
            Some(&[1.0, 0.0]),
            5,
            None,
            None,
            None,
            &FusionConfig::default(),
            Some(&filter),
        )
        .await
        .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, relevant_id);
        assert!(results[0].score >= 0.062);
    }

    #[tokio::test(start_paused = true)]
    async fn independent_reads_overlap_without_changing_order() {
        let now = tokio::time::Instant::now();
        let slow = |n| async move {
            tokio::time::sleep(std::time::Duration::from_millis(n)).await;
            n
        };
        let result = join_reads(true, slow(40), slow(10), slow(20), slow(30)).await;
        assert_eq!(result, (40, 10, 20, 30));
        assert!(now.elapsed().as_millis() < 60);
    }

    /// A 21 s search on a live install named no leg: the response listed only
    /// legs that FAILED, and a slow leg that answered (or answered with
    /// nothing) left no trace. Every leg that ran must report its time, and a
    /// delay in one leg must be attributed to that leg and no other.
    #[tokio::test(start_paused = true)]
    async fn every_leg_reports_its_time_and_a_slow_leg_is_attributed_to_itself() {
        use crate::storage::mock::MockStorage;
        use crate::types::TenantContext;

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let session = Uuid::new_v4();
        storage
            .entity_put(
                &ctx,
                &crate::types::EntityEntry {
                    tenant_id: ctx.tenant_id,
                    entity_id: Uuid::new_v4(),
                    session_id: session,
                    entity_name: "Lanternwick".into(),
                    entity_type: "fact".into(),
                    context_snippet: "Lanternwick keeps ledgers in brass drawers".into(),
                    confidence: 1.0,
                    state: crate::types::MemoryState::Active,
                    created_at: jiff::Timestamp::now(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let slow = std::time::Duration::from_millis(2_500);
        storage
            .leg_delay
            .lock()
            .unwrap()
            .insert("document_ann", slow);

        let output = hybrid_search_with_diagnostics(
            &storage,
            &ctx,
            session,
            "brass drawers",
            Some(&[0.1, 0.2, 0.3, 0.4]),
            5,
            None,
            None,
            None,
            &FusionConfig::default(),
            None,
        )
        .await
        .unwrap();
        let timings = &output.diagnostics.timings_ms;

        // The slow leg answered with nothing, so it has no `sources` entry;
        // the timing map is the only place it can show up.
        assert!(
            timings.get("document_ann").copied().unwrap_or(0) >= slow.as_millis() as u64,
            "the delay must be attributed to document_ann: {timings:?}"
        );
        for leg in ["entity_ann", "context_ann", "entity_phonetic", "fusion"] {
            let ms = timings
                .get(leg)
                .copied()
                .unwrap_or_else(|| panic!("{leg} ran and must report its time: {timings:?}"));
            assert!(
                ms < slow.as_millis() as u64,
                "{leg} must not absorb document_ann's delay: {timings:?}"
            );
        }
        let entity_ann = output
            .diagnostics
            .sources
            .iter()
            .find(|source| source.source == "entity_ann")
            .expect("entity_ann found the entity");
        assert!(
            entity_ann.duration_ms.is_some(),
            "a source carries its leg's duration: {entity_ann:?}"
        );
    }

    #[tokio::test]
    async fn hybrid_search_scope_both_retrieves_global_and_legacy_nil_corpus_chunks() {
        use crate::storage::mock::MockStorage;
        use crate::types::{DocumentChunk, TenantContext};

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let caller_session = Uuid::new_v4();
        let global_session = crate::scope::tenant_global_session_uuid(ctx.tenant_id);
        let nil_session = Uuid::nil();
        let now = jiff::Timestamp::now();
        let global_chunk_id = Uuid::new_v4();
        let nil_chunk_id = Uuid::new_v4();
        let make_chunk = |session_id, chunk_id, content: &str| DocumentChunk {
            tenant_id: ctx.tenant_id,
            session_id,
            document_id: chunk_id,
            chunk_id,
            ordinal: 0,
            source_doc_id: format!("doc-{chunk_id}"),
            title: "curated corpus".into(),
            section_path: String::new(),
            semantic_kind: "text".into(),
            content: content.into(),
            bm25_text: content.to_ascii_lowercase(),
            chunk_embedding: None,
            token_count: 16,
            content_hash: chunk_id.to_string(),
            prev_chunk_id: None,
            next_chunk_id: None,
            overlap_from_prev: false,
            overlap_to_next: false,
            metadata: serde_json::Value::Null,
            created_at: now,
            updated_at: now,
        };
        storage.document_chunks.lock().await.extend([
            make_chunk(
                global_session,
                global_chunk_id,
                "Curated corpus explains RLM trace persistence.",
            ),
            make_chunk(
                nil_session,
                nil_chunk_id,
                "Legacy nil corpus explains MemScene consolidation.",
            ),
        ]);
        let both_filter = SearchFilter {
            scope: SearchScope::Both,
            ..Default::default()
        };

        let both_results = hybrid_search(
            &storage,
            &ctx,
            caller_session,
            "curated corpus explains",
            None,
            10,
            None,
            None,
            None,
            &FusionConfig::default(),
            Some(&both_filter),
        )
        .await
        .unwrap();
        let both_ids = both_results
            .iter()
            .map(|result| result.id)
            .collect::<HashSet<_>>();

        assert!(both_ids.contains(&global_chunk_id));
        assert!(both_ids.contains(&nil_chunk_id));

        let session_filter = SearchFilter {
            scope: SearchScope::SessionOnly,
            ..Default::default()
        };
        let session_results = hybrid_search(
            &storage,
            &ctx,
            caller_session,
            "curated corpus explains",
            None,
            10,
            None,
            None,
            None,
            &FusionConfig::default(),
            Some(&session_filter),
        )
        .await
        .unwrap();

        assert!(session_results.is_empty());
    }

    /// Search from one note to a second that only an edge with `metadata`
    /// joins to it. Returns the second, if the search found it.
    async fn search_over_edge(edge_type: &str, metadata: &str) -> Option<SearchResult> {
        use crate::storage::mock::MockStorage;
        use crate::types::{EntityEntry, MemoryState, TenantContext, TypedEdge};

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let seed_id = Uuid::new_v4();
        let inferred_id = Uuid::new_v4();
        let now = jiff::Timestamp::now();

        storage
            .entity_put(
                &ctx,
                &EntityEntry {
                    tenant_id: ctx.tenant_id,
                    entity_id: seed_id,
                    session_id: sid,
                    entity_name: "Atlas cache".into(),
                    entity_type: "concept".into(),
                    context_snippet: "Atlas cache routes durable recall requests".into(),
                    confidence: 1.0,
                    state: MemoryState::Active,
                    created_at: now,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        storage
            .entity_put(
                &ctx,
                &EntityEntry {
                    tenant_id: ctx.tenant_id,
                    entity_id: inferred_id,
                    session_id: sid,
                    entity_name: "Borealis routing note".into(),
                    entity_type: "decision".into(),
                    context_snippet:
                        "Use the durable graph note when routing cannot answer directly.".into(),
                    confidence: 1.0,
                    state: MemoryState::Active,
                    created_at: now,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        storage
            .typed_edge_put(
                &ctx,
                &TypedEdge {
                    tenant_id: ctx.tenant_id,
                    session_id: sid,
                    src_id: seed_id,
                    edge_type: edge_type.into(),
                    dst_id: inferred_id,
                    weight: 0.9,
                    metadata: Some(metadata.into()),
                    created_at: now,
                },
            )
            .await
            .unwrap();

        let filter = SearchFilter {
            scope: SearchScope::SessionOnly,
            min_score: Some(0.062),
            datalog_frontier_min_confidence: Some(0.3),
            ..Default::default()
        };
        let results = hybrid_search(
            &storage,
            &ctx,
            sid,
            "Atlas cache",
            None,
            10,
            None,
            None,
            None,
            &FusionConfig::default(),
            Some(&filter),
        )
        .await
        .unwrap();

        results.into_iter().find(|result| result.id == inferred_id)
    }

    #[tokio::test]
    async fn hybrid_search_returns_memory_reachable_through_datalog_frontier() {
        let inferred = search_over_edge("task_relevant", r#"{"support_count":3}"#)
            .await
            .expect("graph-reachable memory should be returned");
        assert!(inferred.source.starts_with("datalog_frontier:"));
        assert!(inferred.score >= 0.062);
        assert!(
            inferred
                .hint
                .as_deref()
                .unwrap_or_default()
                .contains("Derived via task_relevant")
        );
    }

    /// Dream writes many links by similarity. Turning it on must not change
    /// what a plain search returns.
    #[tokio::test]
    async fn the_datalog_frontier_does_not_follow_dream_links() {
        for method in [
            "shared_entity",
            "embedding_similarity",
            "temporal_assertion",
        ] {
            let metadata = serde_json::json!({"support_count": 3, "method": method}).to_string();
            for edge_type in ["co_occurs", "related_to", "task_relevant"] {
                let found = search_over_edge(edge_type, &metadata).await;
                assert!(found.is_none(), "{edge_type} {method}: {found:?}");
            }
        }
    }

    #[tokio::test]
    async fn datalog_frontier_can_corroborate_existing_weak_seed_candidates() {
        use crate::storage::mock::MockStorage;
        use crate::types::{EntityEntry, MemoryState, TenantContext, TypedEdge};

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let lexical_seed_id = Uuid::new_v4();
        let weak_ann_id = Uuid::new_v4();
        let now = jiff::Timestamp::now();

        for (entity_id, entity_name, context_snippet) in [
            (
                lexical_seed_id,
                "Datalog frontier seed",
                "The lexical seed is directly query visible.",
            ),
            (
                weak_ann_id,
                "Datalog frontier neighbor",
                "This memory is useful only because the graph connects it.",
            ),
        ] {
            storage
                .entity_put(
                    &ctx,
                    &EntityEntry {
                        tenant_id: ctx.tenant_id,
                        entity_id,
                        session_id: sid,
                        entity_name: entity_name.into(),
                        entity_type: "concept".into(),
                        context_snippet: context_snippet.into(),
                        confidence: 1.0,
                        state: MemoryState::Active,
                        created_at: now,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        storage
            .typed_edge_put(
                &ctx,
                &TypedEdge {
                    tenant_id: ctx.tenant_id,
                    session_id: sid,
                    src_id: lexical_seed_id,
                    edge_type: "uses".into(),
                    dst_id: weak_ann_id,
                    weight: 0.9,
                    metadata: Some(r#"{"support_count":2}"#.into()),
                    created_at: now,
                },
            )
            .await
            .unwrap();

        let seed_candidates = vec![
            make_result(lexical_seed_id, "entity_phonetic", 1.0),
            make_result(weak_ann_id, "entity_ann", 1.0),
        ];
        let filter = SearchFilter {
            scope: SearchScope::SessionOnly,
            datalog_frontier_min_confidence: Some(0.3),
            ..Default::default()
        };
        let (frontier, signals) = datalog_frontier_candidates(
            &storage,
            &ctx,
            &[sid],
            &seed_candidates,
            10,
            Some(&filter),
        )
        .await
        .unwrap();

        let corroborated = frontier
            .iter()
            .find(|candidate| candidate.id == weak_ann_id)
            .expect("frontier should corroborate a weak candidate already seen by ANN");
        assert_eq!(corroborated.source, "datalog_frontier:uses");
        assert!(signals.contains_key(&weak_ann_id));
    }

    /// A link to an entity of a shared type is followed into the tenant's
    /// global session, but only when the search covers that session, and never
    /// to an entity that was forgotten.
    #[tokio::test]
    async fn datalog_frontier_follows_a_link_to_a_shared_type() {
        use crate::storage::mock::MockStorage;
        use crate::types::{MemoryState, TypedEdge};

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let (sid, global) = (
            Uuid::new_v4(),
            crate::scope::tenant_global_session_uuid(ctx.tenant_id),
        );
        let (project, decision) = (Uuid::new_v4(), Uuid::new_v4());
        for (entity_id, session_id) in [(project, sid), (decision, global)] {
            storage
                .entity_put(
                    &ctx,
                    &EntityEntry {
                        tenant_id: ctx.tenant_id,
                        entity_id,
                        session_id,
                        entity_name: format!("entity {entity_id}"),
                        state: MemoryState::Active,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        storage
            .typed_edge_put(
                &ctx,
                &TypedEdge {
                    tenant_id: ctx.tenant_id,
                    session_id: sid,
                    src_id: project,
                    edge_type: "uses".into(),
                    dst_id: decision,
                    weight: 0.9,
                    metadata: None,
                    created_at: jiff::Timestamp::now(),
                },
            )
            .await
            .unwrap();

        let seeds = [make_result(project, "entity_phonetic", 1.0)];
        let follow = async |sessions: &[Uuid]| {
            let (found, _) =
                datalog_frontier_candidates(&storage, &ctx, sessions, &seeds, 10, None)
                    .await
                    .unwrap();
            found.iter().any(|hit| hit.id == decision)
        };
        assert!(follow(&[sid, global]).await);
        assert!(!follow(&[sid]).await);

        storage
            .entity_update_state(&ctx, global, decision, MemoryState::Unavailable)
            .await
            .unwrap();
        assert!(!follow(&[sid, global]).await);
    }

    #[tokio::test]
    async fn datalog_frontier_suppresses_weak_candidates_before_hook_min_score() {
        use crate::storage::mock::MockStorage;
        use crate::types::{EntityEntry, MemoryState, TenantContext, TypedEdge};

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let seed_id = Uuid::new_v4();
        let weak_id = Uuid::new_v4();
        let now = jiff::Timestamp::now();

        storage
            .entity_put(
                &ctx,
                &EntityEntry {
                    tenant_id: ctx.tenant_id,
                    entity_id: weak_id,
                    session_id: sid,
                    entity_name: "Low confidence derived note".into(),
                    entity_type: "decision".into(),
                    context_snippet: "This should not clutter hook context.".into(),
                    confidence: 1.0,
                    state: MemoryState::Active,
                    created_at: now,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        storage
            .typed_edge_put(
                &ctx,
                &TypedEdge {
                    tenant_id: ctx.tenant_id,
                    session_id: sid,
                    src_id: seed_id,
                    edge_type: "task_relevant".into(),
                    dst_id: weak_id,
                    weight: 0.1,
                    metadata: None,
                    created_at: now,
                },
            )
            .await
            .unwrap();

        let seed = make_result(seed_id, "entity_phonetic", 1.0);
        let filter = SearchFilter {
            datalog_frontier_min_confidence: Some(0.3),
            ..Default::default()
        };
        let (frontier, signals) =
            datalog_frontier_candidates(&storage, &ctx, &[sid], &[seed], 10, Some(&filter))
                .await
                .unwrap();

        assert!(frontier.is_empty());
        assert!(signals.is_empty());
    }

    /// Fresh-install regression: every candidate came from an ANN
    /// source because no lexical source produced anything, and every one of them
    /// was then DISCARDED by the ann-only guard -- so a search over freshly
    /// ingested, correctly embedded content returns zero while the diagnostics
    /// report a healthy fan-out.
    ///
    /// The guard exists to suppress ANN noise when lexical evidence is available
    /// to corroborate it. When no lexical source produced a single candidate for
    /// this query there is nothing to corroborate against, and dropping the whole
    /// ANN set degrades silently to "found nothing" instead of returning the
    /// semantically nearest content. Demote, do not delete.
    #[tokio::test]
    async fn ann_only_candidates_survive_when_no_lexical_source_produced_anything() {
        use crate::storage::mock::MockStorage;
        use crate::types::{EntityEntry, MemoryState, TenantContext};

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();

        // Content with NO token overlap with the query, so lexical_hits == 0 for
        // every candidate. The mock's phonetic search is a name substring match,
        // so these names keep every lexical source empty -- exactly the observed
        // "candidate sources that produced anything: entity_ann" shape.
        for name in ["Alpha Runbook", "Beta Runbook", "Gamma Runbook"] {
            storage
                .entity_put(
                    &ctx,
                    &EntityEntry {
                        tenant_id: ctx.tenant_id,
                        entity_id: Uuid::new_v4(),
                        session_id: sid,
                        entity_name: name.into(),
                        entity_type: "note".into(),
                        source_fold_id: None,
                        context_snippet: format!("{name} describes an unrelated topic"),
                        entity_embedding: Some(vec![0.1, 0.2, 0.3]),
                        confidence: 1.0,
                        state: MemoryState::Active,
                        created_at: jiff::Timestamp::now(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }

        let query_embedding = vec![0.1_f32, 0.2, 0.3];
        let output = hybrid_search_with_diagnostics(
            &storage,
            &ctx,
            sid,
            "deferred work",
            Some(&query_embedding),
            5,
            None,
            None,
            None,
            &FusionConfig::default(),
            None,
        )
        .await
        .unwrap();

        assert!(
            output.diagnostics.total_candidates > 0,
            "precondition: the ANN source must have produced candidates"
        );
        assert!(
            output
                .diagnostics
                .sources
                .iter()
                .all(|source| source_is_ann(&source.source)),
            "precondition: only ANN sources produced candidates, got {:?}",
            output
                .diagnostics
                .sources
                .iter()
                .map(|source| source.source.clone())
                .collect::<Vec<_>>()
        );
        assert!(
            !output.results.is_empty(),
            "a search with {} candidates and no lexical source to corroborate them \
             must not return zero results -- that is a silent degradation, not a \
             genuine miss",
            output.diagnostics.total_candidates
        );
    }
    #[test]
    fn order_scored_uses_native_relevance_then_stable_id() {
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let c = Uuid::from_u128(3);
        let hits = vec![
            Scored::new((a, "low"), 0.25),
            Scored::new((b, "high"), 2.0),
            Scored::new((c, "tie"), 2.0),
        ];
        let ordered = order_scored(hits, |hit| hit.0);
        let ids: Vec<Uuid> = ordered.iter().map(|hit| hit.item.0).collect();
        assert_eq!(ids, vec![b, c, a], "BM25 desc, then UUID asc for ties");
    }

    #[test]
    fn rrf_merge_ties_are_deterministic_across_input_order() {
        let a = make_result(Uuid::from_u128(1), "entity", 1.0);
        let b = make_result(Uuid::from_u128(2), "entity", 1.0);
        let first = rrf_merge(vec![vec![a.clone()], vec![b.clone()]], 60.0, &[1.0, 1.0]);
        let second = rrf_merge(vec![vec![b], vec![a]], 60.0, &[1.0, 1.0]);
        let first_ids: Vec<Uuid> = first.iter().map(|result| result.id).collect();
        let second_ids: Vec<Uuid> = second.iter().map(|result| result.id).collect();
        assert_eq!(first_ids, second_ids);
        assert_eq!(
            first_ids,
            vec![Uuid::from_u128(1), Uuid::from_u128(2)],
            "equal RRF scores must fall back to stable result identity"
        );
    }
}
