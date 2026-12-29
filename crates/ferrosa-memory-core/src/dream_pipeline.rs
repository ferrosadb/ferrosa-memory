//! Durable, resumable dream pipeline.
//!
//! Dream is background work: it decomposes source content, resolves entities,
//! materializes temporal/spatial structure, creates relationships, and builds
//! retrieval indexes. It never runs on the request path and never invents
//! facts: every derived artifact carries source IDs and extractor/ontology
//! versions and can be rebuilt from the source corpus.
//!
//! Coordination reuses the existing consolidation lease queue
//! (`consolidation_requests`) for claim/renew/complete. Phase progress is
//! stored as an internal checkpoint entity, so a new lease owner resumes from
//! the last committed phase cursor after a crash.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use uuid::Uuid;

use crate::document_chunking::{ConversationChunkConfig, ConversationTurn};
use crate::dream_embedding::{DreamEmbedder, EmbeddingGap, EmbeddingOutage, embedding_available};
use crate::embedding::EmbeddingClient;
use crate::entity_extraction::{
    ExtractionSlice, NerEntityExtractor, OntologySpec, run_dream_extraction_slice,
};
use crate::knowledge_lifecycle::{self, FactAssertion};
use crate::storage::Storage;
use crate::types::{
    ConsolidationRequestState, ConsolidationResult, DocumentChunk, EntityEntry, MemoryState,
    TenantContext,
};

pub const DREAM_CHECKPOINT_TYPE: &str = "dream_checkpoint";
pub const SPEAKER_INDEX_TYPE: &str = "dream_speaker_index";
pub const TEMPORAL_INDEX_TYPE: &str = "dream_temporal_index";
pub const SPATIAL_INDEX_TYPE: &str = "dream_spatial_index";
pub const RELATION_INDEX_TYPE: &str = "dream_relation_index";
pub const ROUTE_POLICY_TYPE: &str = "dream_route_policy";
pub const DREAM_RUN_STATS_TYPE: &str = "dream_run_stats";

const DREAM_NAMESPACE: Uuid = Uuid::from_u128(0x0064_7265_616d_2d70_6970_656c_696e_6531);
const INDEX_NAMESPACE: Uuid = Uuid::from_u128(0x6472_6561_6d2d_696e_6465_782d_7631_0000);
const DEFAULT_LEASE_SECONDS: u64 = 300;
const DEFAULT_TICK_BUDGET: usize = 250;

/// How the storage runner builds chunks and its optional indexes. The request
/// path never runs any of it.
#[derive(Debug, Clone, Default)]
pub struct DreamPipelineOptions {
    /// Build the topic and speaker indexes for deep recall.
    pub synthesis: bool,
    /// Where one conversation chunk ends and the next begins.
    pub chunk: ConversationChunkConfig,
}

/// Entities whose vectors have at least this cosine are linked.
const LINK_SIMILARITY: f64 = 0.82;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DreamPhase {
    Scan,
    Extract,
    Resolve,
    Temporal,
    Spatial,
    Relate,
    Index,
    Export,
    Done,
}

impl DreamPhase {
    pub fn next(self) -> Self {
        match self {
            Self::Scan => Self::Extract,
            Self::Extract => Self::Resolve,
            Self::Resolve => Self::Temporal,
            Self::Temporal => Self::Spatial,
            Self::Spatial => Self::Relate,
            Self::Relate => Self::Index,
            Self::Index => Self::Export,
            Self::Export => Self::Done,
            Self::Done => Self::Done,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scan => "scan",
            Self::Extract => "extract",
            Self::Resolve => "resolve",
            Self::Temporal => "temporal",
            Self::Spatial => "spatial",
            Self::Relate => "relate",
            Self::Index => "index",
            Self::Export => "export",
            Self::Done => "done",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DreamCheckpoint {
    pub phase: DreamPhase,
    #[serde(default)]
    pub cursor: Vec<u8>,
    #[serde(default)]
    pub ontology_version: String,
    #[serde(default)]
    pub extractor_version: String,
    /// Hash of the source entities this checkpoint has indexed. A change
    /// means the session grew or was edited since the last completed dream.
    #[serde(default)]
    pub source_fingerprint: String,
    pub updated_at: Timestamp,
    #[serde(default)]
    pub attempts: u32,
    /// The embedding server failed during this dream, so some text has no
    /// vector. The catch-up scan dreams the session again once the server
    /// answers.
    #[serde(default)]
    pub embedding_pending: bool,
    /// Completed vector cache generation, independent of export timestamps.
    #[serde(default)]
    pub link_revision: Option<String>,
    #[serde(default)]
    pub extraction_pending: bool,
}

impl Default for DreamCheckpoint {
    fn default() -> Self {
        Self {
            phase: DreamPhase::Scan,
            cursor: Vec::new(),
            ontology_version: String::new(),
            extractor_version: String::new(),
            source_fingerprint: String::new(),
            updated_at: Timestamp::now(),
            attempts: 0,
            embedding_pending: false,
            link_revision: None,
            extraction_pending: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseOutcome {
    pub cursor: Vec<u8>,
    pub done: bool,
    pub processed: u64,
    /// What this phase actually materialized. `processed` remains the
    /// scheduler's work counter; these counters are what an operator sees in
    /// the stored run statistics.
    pub stats: DreamPhaseStats,
    /// What the phase stored without a vector because embedding it failed.
    pub embedding_gap: Option<EmbeddingGap>,
}

impl PhaseOutcome {
    pub fn completed(processed: u64) -> Self {
        Self {
            cursor: Vec::new(),
            done: true,
            processed,
            stats: DreamPhaseStats {
                processed,
                ..Default::default()
            },
            embedding_gap: None,
        }
    }

    pub fn with_stats(processed: u64, stats: DreamPhaseStats) -> Self {
        Self {
            cursor: Vec::new(),
            done: true,
            processed,
            stats,
            embedding_gap: None,
        }
    }
}

/// Durable per-run/per-phase counters. These are counts of source-grounded
/// artifacts the dream materialized, never generated facts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamPhaseStats {
    pub processed: u64,
    pub entities: u64,
    pub edges: u64,
    pub facts: u64,
    pub rules: u64,
    pub relationships: u64,
}

impl DreamPhaseStats {
    fn add(&mut self, other: &Self) {
        self.processed = self.processed.saturating_add(other.processed);
        self.entities = self.entities.saturating_add(other.entities);
        self.edges = self.edges.saturating_add(other.edges);
        self.facts = self.facts.saturating_add(other.facts);
        self.rules = self.rules.saturating_add(other.rules);
        self.relationships = self.relationships.saturating_add(other.relationships);
    }
}

/// One durable row per dream run. It lives in a dedicated internal session so
/// a phone can read recent runs without scanning the user's memory corpus.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamRunStats {
    #[serde(default)]
    pub operations: BTreeMap<String, measure::Measure>,
    #[serde(default)]
    pub source_count: u64,
    #[serde(default)]
    pub source_revision: String,
    pub run_id: Uuid,
    pub session_id: Uuid,
    pub started_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    pub status: String,
    pub error: Option<String>,
    /// Why a run that completed did less than it should have.
    #[serde(default)]
    pub degraded: Option<String>,
    #[serde(default)]
    pub phases: BTreeMap<String, DreamPhaseStats>,
    #[serde(default)]
    pub totals: DreamPhaseStats,
}

impl DreamRunStats {
    /// Add what one slice of `phase` did.
    fn record(&mut self, phase: String, outcome: &PhaseOutcome) {
        if let Some(gap) = &outcome.embedding_gap {
            let reason = format!("{phase}: {}", gap.reason);
            self.degraded = Some(match self.degraded.take() {
                Some(earlier) => format!("{earlier}; {reason}"),
                None => reason,
            });
        }
        self.totals.add(&outcome.stats);
        self.phases.entry(phase).or_default().add(&outcome.stats);
    }
}

pub trait DreamPhaseRunner {
    fn ontology_version(&self) -> String;
    fn extractor_version(&self) -> String;
    fn run_phase(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        phase: DreamPhase,
        cursor: &[u8],
        budget: usize,
    ) -> impl std::future::Future<Output = Result<PhaseOutcome>> + Send;

    /// Whether a session waiting for embeddings would get them now.
    fn embedding_available(&self) -> impl std::future::Future<Output = bool> + Send {
        async { false }
    }
}

/// What the catch-up scan found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatchUpReport {
    pub enqueued: usize,
    /// Sessions left alone because the embedding server is still down.
    pub awaiting_embeddings: usize,
    /// Enqueued sessions that another worker holds, or one that stopped did.
    /// They wait until its lease ends.
    pub leased: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DreamRunReport {
    pub session_id: Uuid,
    pub phases_completed: usize,
    pub processed: u64,
    pub completed: bool,
    pub skipped: bool,
    pub stats: Option<DreamRunStats>,
    /// Why the run failed. Set only by [`DreamWorker::run_pending`], which
    /// reports a failed session and goes on to the next.
    pub error: Option<String>,
    /// The run completed, and the session waits for the embedding server.
    pub embedding_pending: bool,
}

pub fn checkpoint_entity_id(session_id: Uuid) -> Uuid {
    Uuid::new_v5(&DREAM_NAMESPACE, session_id.as_bytes())
}

/// The internal partition that holds every run-stat row for one tenant.
pub fn stats_session_id(tenant_id: Uuid) -> Uuid {
    Uuid::new_v5(
        &DREAM_NAMESPACE,
        format!("dream-run-stats:{tenant_id}").as_bytes(),
    )
}

pub fn run_stats_entity_id(run_id: Uuid) -> Uuid {
    Uuid::new_v5(
        &DREAM_NAMESPACE,
        format!("dream-run-stats-row:{run_id}").as_bytes(),
    )
}

/// Attempts at a record written on the failure path.
const FAILURE_RECORD_ATTEMPTS: u32 = 5;

/// Write one failure-path record, retrying a refused write with backoff
/// (1, 2, 4, 8 s: a commit-log stall lasts seconds). Logs every refusal, and
/// an error naming the record if it is never accepted. Returns whether it was.
async fn persist_with_retry<F, Fut>(what: &str, session_id: Uuid, mut write: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    for attempt in 1..=FAILURE_RECORD_ATTEMPTS {
        match write().await {
            Ok(()) => return true,
            Err(error) if attempt < FAILURE_RECORD_ATTEMPTS => {
                tracing::warn!(%session_id, attempt, "could not persist {what}; retrying: {error:#}");
                tokio::time::sleep(std::time::Duration::from_secs(1 << (attempt - 1))).await;
            }
            Err(error) => {
                tracing::error!(
                    %session_id,
                    attempts = FAILURE_RECORD_ATTEMPTS,
                    "{what} was not persisted and is lost: {error:#}"
                );
            }
        }
    }
    false
}

pub async fn save_run_stats<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    stats: &DreamRunStats,
) -> Result<()> {
    let now = Timestamp::now();
    let entry = EntityEntry {
        tenant_id: ctx.tenant_id,
        entity_id: run_stats_entity_id(stats.run_id),
        session_id: stats_session_id(ctx.tenant_id),
        entity_name: format!("dream run {}", stats.run_id),
        entity_type: DREAM_RUN_STATS_TYPE.to_string(),
        context_snippet: format!(
            "{} dream run for {}: {}",
            stats.status, stats.session_id, stats.totals.processed
        ),
        properties: serde_json::to_value(stats)?,
        state: MemoryState::Unavailable,
        created_at: stats.started_at,
        updated_at: Some(now),
        ..Default::default()
    };
    storage.entity_put(ctx, &entry).await?;
    Ok(())
}

/// How many dream run records a tenant keeps.
pub const RUN_STATS_RETAINED: usize = 200;
/// How many old records one trim deletes. A larger backlog takes more trims.
const RUN_STATS_TRIM: usize = 1024;

/// Delete a tenant's oldest dream run records beyond `keep`, newest kept.
///
/// Runs after every dream, failed ones too, and reads the partition a page at
/// a time, so neither the partition nor the read grows with the failures.
pub async fn prune_run_stats<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    keep: usize,
) -> Result<usize> {
    let session_id = stats_session_id(ctx.tenant_id);
    let mut newest = BTreeSet::new();
    let mut old = Vec::new();
    for_each_session_row(storage, ctx, session_id, |entry| {
        if entry.entity_type != DREAM_RUN_STATS_TYPE {
            return;
        }
        newest.insert((entry.created_at, entry.entity_id));
        if newest.len() > keep
            && let Some((_, id)) = newest.pop_first()
            && old.len() < RUN_STATS_TRIM
        {
            old.push(id);
        }
    })
    .await?;
    for id in &old {
        storage
            .entity_delete(ctx, session_id, *id)
            .await
            .with_context(|| format!("deleting dream run record {id}"))?;
    }
    Ok(old.len())
}

/// Decode one stored dream record, or log it by id and skip it.
///
/// A listing (run history, an index set) stays usable when one row does not
/// decode, for example a row written by an older build. The skip is never
/// silent: each one logs a warning naming the row and the decode error.
fn decode_or_warn<T: serde::de::DeserializeOwned>(entry: &EntityEntry, kind: &str) -> Option<T> {
    match serde_json::from_value::<T>(entry.properties.clone()) {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::warn!(
                entity_id = %entry.entity_id,
                session_id = %entry.session_id,
                %error,
                "skipping a stored {kind} row that does not decode"
            );
            None
        }
    }
}

pub async fn load_checkpoint<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
) -> Result<DreamCheckpoint> {
    let id = checkpoint_entity_id(session_id);
    let Some(entry) = storage.entity_get_by_id(ctx, session_id, id).await? else {
        return Ok(DreamCheckpoint::default());
    };
    if entry.entity_type != DREAM_CHECKPOINT_TYPE {
        return Ok(DreamCheckpoint::default());
    }
    // It only says how far an earlier run got, so the session is dreamed from
    // the start. As an error it stopped every session, on every poll.
    Ok(
        serde_json::from_value(entry.properties).unwrap_or_else(|error| {
            tracing::warn!(
                %session_id, %error,
                "the dream checkpoint does not decode; the session is dreamed from the start"
            );
            DreamCheckpoint::default()
        }),
    )
}

pub async fn save_checkpoint<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    checkpoint: &DreamCheckpoint,
) -> Result<()> {
    let now = Timestamp::now();
    let entry = EntityEntry {
        tenant_id: ctx.tenant_id,
        entity_id: checkpoint_entity_id(session_id),
        session_id,
        entity_name: format!("dream checkpoint {session_id}"),
        entity_type: DREAM_CHECKPOINT_TYPE.to_string(),
        context_snippet: format!("dream checkpoint for {session_id}"),
        properties: serde_json::to_value(checkpoint)?,
        state: MemoryState::Unavailable,
        created_at: now,
        updated_at: Some(now),
        ..Default::default()
    };
    storage.entity_put(ctx, &entry).await?;
    storage
        .entity_update_state(ctx, session_id, entry.entity_id, MemoryState::Unavailable)
        .await?;
    Ok(())
}

pub async fn enqueue_dream<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
) -> Result<()> {
    storage.consolidation_request_upsert(ctx, session_id).await
}

/// Another worker holds the lease now, and with it the request and the
/// checkpoint.
#[derive(Debug)]
struct LostLease(Uuid);

impl std::fmt::Display for LostLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "dream worker lost its lease for session {}", self.0)
    }
}

impl std::error::Error for LostLease {}

/// How far a claimed run has got, for the records of how it ended.
struct Progress {
    report: DreamRunReport,
    stats: DreamRunStats,
    /// `None` until the stored one was read: a failure before that must not
    /// replace it.
    checkpoint: Option<DreamCheckpoint>,
    run: Option<Arc<RunInputs>>,
}

impl Progress {
    fn new(session_id: Uuid) -> Self {
        Self {
            report: DreamRunReport {
                session_id,
                ..Default::default()
            },
            stats: DreamRunStats {
                operations: Default::default(),
                source_count: 0,
                source_revision: String::new(),
                run_id: Uuid::now_v7(),
                session_id,
                started_at: Timestamp::now(),
                finished_at: None,
                status: "running".to_string(),
                error: None,
                degraded: None,
                phases: BTreeMap::new(),
                totals: DreamPhaseStats::default(),
            },
            checkpoint: None,
            run: None,
        }
    }

    /// The request result for a run that ended with `status`.
    fn result(&self, status: &str) -> ConsolidationResult {
        ConsolidationResult {
            status: status.to_string(),
            entities_processed: self.report.processed.min(i32::MAX as u64) as i32,
            connections_created: self.stats.totals.edges.min(i32::MAX as u64) as i32,
            error: None,
        }
    }
}

/// Where a run starts, given what the last one stored, and the revision whose
/// links it may keep.
fn resume(
    stored: DreamCheckpoint,
    fingerprint: String,
    ontology: String,
    extractor: String,
) -> (DreamCheckpoint, Option<String>) {
    let complete =
        stored.phase == DreamPhase::Done && !stored.embedding_pending && !stored.extraction_pending;
    let prior = stored.link_revision.clone().filter(|_| complete);
    let unchanged = stored.source_fingerprint == fingerprint
        && stored.ontology_version == ontology
        && stored.extractor_version == extractor;
    // A cursor identifies a position in one revision only. Route feedback
    // can change independently, even if every source is unchanged.
    let mut checkpoint = if stored.phase == DreamPhase::Done {
        let mut fresh = DreamCheckpoint::default();
        if unchanged && complete {
            fresh.link_revision = prior.clone();
            fresh.phase = DreamPhase::Export;
        }
        fresh
    } else if !unchanged && !stored.source_fingerprint.is_empty() {
        DreamCheckpoint::default()
    } else {
        stored
    };
    checkpoint.ontology_version = ontology;
    checkpoint.extractor_version = extractor;
    checkpoint.source_fingerprint = fingerprint;
    (checkpoint, prior)
}

pub struct DreamWorker<S, R> {
    pub storage: Arc<S>,
    pub runner: R,
    pub lease_owner: String,
    pub lease_seconds: u64,
    pub tick_budget: usize,
    /// Pending sessions whose last run failed, and when each may run again.
    failing: BTreeMap<Uuid, retry::Backoff>,
}

impl<S, R> DreamWorker<S, R>
where
    S: Storage + Send + Sync + 'static,
    R: DreamPhaseRunner + Send + Sync,
{
    pub fn new(storage: Arc<S>, runner: R, lease_owner: impl Into<String>) -> Self {
        Self {
            storage,
            runner,
            lease_owner: lease_owner.into(),
            lease_seconds: DEFAULT_LEASE_SECONDS,
            tick_budget: DEFAULT_TICK_BUDGET,
            failing: BTreeMap::new(),
        }
    }

    // Long disk joins can outlast a lease. Keep the same in-flight future
    // pinned across renewals. Losing ownership cancels it without writing
    // a checkpoint or completing a request now owned by another worker.
    async fn leased<T>(
        &self,
        ctx: &TenantContext,
        session: Uuid,
        work: impl std::future::Future<Output = T>,
    ) -> Result<T> {
        let cadence = std::time::Duration::from_secs(self.lease_seconds.max(1)) / 3;
        tokio::pin!(work);
        loop {
            let expires = Timestamp::now()
                + jiff::SignedDuration::from_secs(self.lease_seconds.min(i64::MAX as u64) as i64);
            if !self
                .storage
                .consolidation_request_renew(ctx, session, &self.lease_owner, expires)
                .await?
            {
                return Err(LostLease(session).into());
            }
            tokio::select! {
                output=&mut work=>return Ok(output),
                _=tokio::time::sleep(cadence)=>{}
            }
        }
    }

    /// Dream one session, unless another worker holds its lease.
    pub async fn run_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> Result<DreamRunReport> {
        let result = self.claim_and_run(ctx, session_id).await;
        if !matches!(&result, Ok(report) if report.skipped) {
            self.trim_run_stats(ctx, session_id).await;
        }
        result
    }

    /// Housekeeping: a failed trim does not change how the run ended. It is
    /// logged and retried after the next run.
    async fn trim_run_stats(&self, ctx: &TenantContext, session_id: Uuid) {
        match prune_run_stats(self.storage.as_ref(), ctx, RUN_STATS_RETAINED).await {
            Ok(0) => {}
            Ok(removed) => tracing::debug!(%session_id, removed, "trimmed dream run records"),
            Err(error) => tracing::warn!(
                %session_id,
                error = %format!("{error:#}"),
                "could not trim dream run records; retried after the next run"
            ),
        }
    }

    async fn claim_and_run(&self, ctx: &TenantContext, session_id: Uuid) -> Result<DreamRunReport> {
        let mut at = Progress::new(session_id);
        let expires = Timestamp::now()
            + jiff::SignedDuration::from_secs(self.lease_seconds.min(i64::MAX as u64) as i64);
        if !self
            .storage
            .consolidation_request_claim(ctx, session_id, &self.lease_owner, expires)
            .await?
        {
            at.report.skipped = true;
            return Ok(at.report);
        }
        let run_id = at.stats.run_id;
        if let Err(error) = save_run_stats(self.storage.as_ref(), ctx, &at.stats).await {
            tracing::warn!(%session_id, %run_id, "could not persist dream run stats: {error:#}");
        }
        // Whatever fails from here on ends the run like a failed phase does. An
        // error that only returned left the run recorded "running" and the
        // request leased until the lease ran out.
        if let Err(error) = self.run_claimed(ctx, session_id, &mut at).await {
            if let Some(run) = &at.run
                && let Err(error) = run
                    .sources
                    .cleanup(self.storage.as_ref(), ctx, session_id)
                    .await
            {
                tracing::warn!(
                    %session_id, %run_id, error = %format!("{error:#}"),
                    "could not look for forgotten sources after a failed dream; the next run does"
                );
            }
            return Err(self
                .fail_run(
                    ctx,
                    session_id,
                    &mut at.stats,
                    at.checkpoint.as_ref(),
                    error,
                )
                .await);
        }
        at.report.stats = Some(at.stats);
        Ok(at.report)
    }

    /// Everything a run does under its lease.
    async fn run_claimed(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        at: &mut Progress,
    ) -> Result<()> {
        let (run, mut checkpoint) = self.open_run(ctx, session_id, at).await?;
        let nap = pacing::enabled()
            && matches!(
                checkpoint.phase,
                DreamPhase::Scan | DreamPhase::Extract | DreamPhase::Resolve
            );
        while checkpoint.phase != DreamPhase::Done {
            self.run_tick(ctx, session_id, &run, &mut checkpoint, at)
                .await?;
            if pacing::deep(checkpoint.phase) && (nap || pacing::busy()) {
                let status = if nap { "napped" } else { "yielded" };
                return self.pause_run(ctx, session_id, &run, status, at).await;
            }
        }
        self.storage
            .consolidation_request_complete(
                ctx,
                session_id,
                &self.lease_owner,
                at.result("completed"),
                None,
            )
            .await?;
        if let Err(e) = memo::remember_links(&run, at.stats.run_id.to_string()).await {
            tracing::warn!(%e,"could not cache completed Dream vectors");
        }
        self.close_run(ctx, session_id, "completed", at).await;
        at.report.completed = true;
        at.report.embedding_pending = checkpoint.embedding_pending;
        Ok(())
    }

    /// Read the session and the stored checkpoint.
    async fn open_run(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        at: &mut Progress,
    ) -> Result<(Arc<RunInputs>, DreamCheckpoint)> {
        let storage = self.storage.as_ref();
        let scanning = std::time::Instant::now();
        let prepare =
            async { index_stream::Scratch::prepare_clean(storage, ctx, session_id).await };
        let (sources, retrievable, fingerprint) = self
            .leased(ctx, session_id, prepare)
            .await?
            .with_context(|| {
                format!("dream could not load session {session_id} to fingerprint it")
            })?;
        at.stats.source_revision = fingerprint.clone();
        at.stats.source_count = retrievable;
        let scan = at.stats.operations.entry("prepare".into()).or_default();
        scan.observe(scanning, false);
        scan.inputs = retrievable;
        scan.kept = retrievable;
        let (checkpoint, prior) = resume(
            load_checkpoint(storage, ctx, session_id).await?,
            fingerprint,
            self.runner.ontology_version(),
            self.runner.extractor_version(),
        );
        at.checkpoint = Some(checkpoint.clone());
        let run = Arc::new(RunInputs {
            renewed: index_stream::renewed_rows().await?,
            operations: std::sync::Mutex::new(at.stats.operations.clone()),
            responses: Default::default(),
            prior,
            linked: Default::default(),
            witnesses: Default::default(),
            extraction_failed: Default::default(),
            version: format!(
                "{:?}",
                (&checkpoint.ontology_version, &checkpoint.extractor_version)
            ),
            tenant: ctx.tenant_id,
            session: session_id,
            sources,
            retrievable,
            lifecycle: Default::default(),
        });
        at.run = Some(run.clone());
        Ok((run, checkpoint))
    }

    /// Run one slice of the checkpoint's phase and store how far that got.
    async fn run_tick(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        run: &Arc<RunInputs>,
        checkpoint: &mut DreamCheckpoint,
        at: &mut Progress,
    ) -> Result<()> {
        let phase_name = checkpoint.phase.as_str().to_string();
        let work = async {
            Box::pin(self.runner.run_phase(
                ctx,
                session_id,
                checkpoint.phase,
                &checkpoint.cursor,
                self.tick_budget,
            ))
            .await
        };
        let started = std::time::Instant::now();
        let result = self
            .leased(ctx, session_id, INPUTS.scope(run.clone(), work))
            .await?;
        {
            let mut ops = run
                .operations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ops.entry(phase_name.clone())
                .or_default()
                .observe(started, result.is_err());
            at.stats.operations = ops.clone();
        }
        let outcome = result?;
        at.report.processed += outcome.processed;
        at.report.phases_completed += usize::from(outcome.done);
        checkpoint.embedding_pending |= outcome.embedding_gap.as_ref().is_some_and(|gap| gap.retry);
        at.stats.record(phase_name, &outcome);
        if outcome.done {
            checkpoint.phase = checkpoint.phase.next();
            checkpoint.cursor.clear();
        } else {
            checkpoint.cursor = outcome.cursor;
        }
        checkpoint.updated_at = Timestamp::now();
        checkpoint.extraction_pending |= run.extraction_failed.get().is_some();
        let linked = run.linked.get().is_some() || run.witnesses.get().is_some();
        if checkpoint.phase == DreamPhase::Done && linked {
            checkpoint.link_revision = Some(at.stats.run_id.to_string());
        }
        checkpoint.attempts = checkpoint.attempts.saturating_add(1);
        at.checkpoint = Some(checkpoint.clone());
        let storage = self.storage.as_ref();
        save_checkpoint(storage, ctx, session_id, checkpoint).await?;
        if let Err(error) = save_run_stats(storage, ctx, &at.stats).await {
            let run_id = at.stats.run_id;
            tracing::warn!(%session_id, %run_id, "could not persist dream run progress: {error:#}");
        }
        Ok(())
    }

    /// End a run before its long phases and leave the rest to a later one.
    async fn pause_run(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        run: &RunInputs,
        status: &str,
        at: &mut Progress,
    ) -> Result<()> {
        let storage = self.storage.as_ref();
        self.leased(
            ctx,
            session_id,
            run.sources.cleanup(storage, ctx, session_id),
        )
        .await??;
        // Bump the generation under the current lease. Settling it now
        // leaves a pending request without a crash window.
        enqueue_dream(storage, ctx, session_id).await?;
        storage
            .consolidation_request_complete(
                ctx,
                session_id,
                &self.lease_owner,
                at.result(status),
                None,
            )
            .await?;
        self.close_run(ctx, session_id, status, at).await;
        Ok(())
    }

    /// Record how a run ended whose request is settled.
    async fn close_run(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        status: &str,
        at: &mut Progress,
    ) {
        at.stats.status = status.to_string();
        at.stats.finished_at = Some(Timestamp::now());
        let (storage, stats) = (self.storage.as_ref(), &at.stats);
        persist_with_retry(&format!("{status} dream run stats"), session_id, || {
            save_run_stats(storage, ctx, stats)
        })
        .await;
    }

    /// Record a run that ended in `error`: the failed run record, the
    /// checkpoint reached (when the run got that far), the failed request and
    /// a retry request. Returns the error to propagate. A run that lost its
    /// lease only has its own record to write.
    async fn fail_run(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        stats: &mut DreamRunStats,
        checkpoint: Option<&DreamCheckpoint>,
        error: anyhow::Error,
    ) -> anyhow::Error {
        let message = format!("{error:#}");
        stats.status = "failed".to_string();
        stats.error = Some(message.clone());
        stats.finished_at = Some(Timestamp::now());
        let stats = &*stats;
        // The failure that ended the run is often a write stall, and the same
        // stall refuses these records. Each is retried briefly; one that is
        // still refused is logged as lost.
        let storage = self.storage.as_ref();
        persist_with_retry("failed dream run stats", session_id, || {
            save_run_stats(storage, ctx, stats)
        })
        .await;
        if error.is::<LostLease>() {
            return error;
        }
        if let Some(checkpoint) = checkpoint {
            persist_with_retry("dream checkpoint", session_id, || {
                save_checkpoint(storage, ctx, session_id, checkpoint)
            })
            .await;
        }
        persist_with_retry("failed consolidation request", session_id, || {
            storage.consolidation_request_complete(
                ctx,
                session_id,
                &self.lease_owner,
                ConsolidationResult {
                    status: "failed".to_string(),
                    entities_processed: 0,
                    connections_created: 0,
                    error: Some(message.clone()),
                },
                None,
            )
        })
        .await;
        persist_with_retry("dream retry request", session_id, || {
            storage.consolidation_request_upsert(ctx, session_id)
        })
        .await;
        error.context(message)
    }

    /// Enqueue sessions that have no completed checkpoint for the current
    /// extractor/ontology versions or source corpus. A completed checkpoint
    /// is a no-op, so a quiet corpus does not re-run forever.
    ///
    /// This is the catch-up scan, not the queue: every write already records
    /// its session's request. It covers what writes cannot (an extractor or
    /// ontology upgrade, a request lost while recording failed), so callers
    /// run it at startup and on [`CatchUpSchedule`], not every poll. It
    /// spools source digests to temporary storage and hashes in session order.
    ///
    /// A session that is done but for its embeddings is enqueued only when
    /// the embedding server answers, asked at most once a scan.
    pub async fn enqueue_missing(&self, ctx: &TenantContext) -> Result<CatchUpReport> {
        let db = scratch::ScratchDb::new(
            "CREATE TABLE digests(session BLOB,id BLOB,value BLOB);
            CREATE INDEX ordered ON digests(session,id,value)",
        )
        .await?;
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let producer = self.storage.entity_stream_all(ctx.clone(), 128, tx);
        let consumer = async move {
            while let Some(chunk) = rx.recv().await {
                let chunk: Vec<EntityEntry> = chunk.context("dream catch-up scan")?;
                db.run(move |c| {
                    let tr = c.transaction()?;
                    {
                        let mut put = tr.prepare("INSERT INTO digests VALUES(?,?,?)")?;
                        for e in chunk.iter().filter(|e| is_source_entry(e)) {
                            put.execute(rusqlite::params![
                                e.session_id,
                                e.entity_id,
                                source_digest(e).to_be_bytes()
                            ])?;
                        }
                    }
                    tr.commit()?;
                    Ok(())
                })
                .await?;
            }
            anyhow::Ok(db)
        };
        let ((), db) = tokio::join!(producer, consumer);
        let mut sessions = ordered_fingerprints(&db?);
        let mut report = CatchUpReport::default();
        let mut available: Option<bool> = None;
        while let Some(result) = sessions.recv().await {
            let (session_id, fingerprint) = result?;
            let checkpoint = load_checkpoint(self.storage.as_ref(), ctx, session_id).await?;
            let stale = checkpoint.phase != DreamPhase::Done
                || checkpoint.extraction_pending
                || checkpoint.ontology_version != self.runner_ontology_version()
                || checkpoint.extractor_version != self.runner_extractor_version()
                || checkpoint.source_fingerprint != fingerprint;
            if !stale {
                if !checkpoint.embedding_pending {
                    continue;
                }
                let available = match available {
                    Some(known) => known,
                    None => *available.insert(self.runner.embedding_available().await),
                };
                if !available {
                    report.awaiting_embeddings += 1;
                    continue;
                }
            }
            self.storage
                .consolidation_request_upsert(ctx, session_id)
                .await?;
            report.enqueued += 1;
            let held = self
                .storage
                .consolidation_request_get(ctx, session_id)
                .await?
                .is_some_and(|request| {
                    request.state == ConsolidationRequestState::Leased
                        && !crate::types::consolidation_lease_takeover_due(
                            request.lease_expires_at,
                            jiff::Timestamp::now(),
                        )
                });
            report.leased += usize::from(held);
        }
        Ok(report)
    }

    fn runner_ontology_version(&self) -> String {
        self.runner.ontology_version()
    }

    fn runner_extractor_version(&self) -> String {
        self.runner.extractor_version()
    }

    /// Dream every session that has a request waiting, one after the other.
    ///
    /// A session that fails is reported in its own [`DreamRunReport::error`]
    /// and the tick goes on: its request is queued again, so stopping there
    /// would starve every session behind it on every tick. `Err` means the
    /// queue itself could not be read.
    ///
    /// A session that keeps failing is left alone for longer each time
    /// ([`retry::Backoff`]); it stays queued and other sessions go on.
    pub async fn run_pending(&mut self, ctx: &TenantContext) -> Result<Vec<DreamRunReport>> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        // Drain while the producer runs. Awaiting it first blocks on request 65.
        let read = self
            .storage
            .consolidation_request_stream_pending(ctx.clone(), tx);
        let drain = async move {
            let mut sessions = Vec::new();
            while let Some(item) = rx.recv().await {
                sessions.push(item?);
            }
            anyhow::Ok(sessions)
        };
        let ((), sessions) = tokio::join!(read, drain);
        let mut sessions = sessions?;
        // Forget failures of sessions that are no longer waiting.
        let mut waiting = std::mem::take(&mut self.failing);
        self.failing = sessions
            .iter()
            .filter_map(|id| Some((*id, waiting.remove(id)?)))
            .collect();
        let now = tokio::time::Instant::now();
        sessions.retain(|id| self.failing.get(id).is_none_or(|wait| wait.is_due(now)));
        let mut reports = Vec::new();
        let mut deep = Vec::new();
        let mut local = Vec::new();
        for id in sessions {
            if pacing::enabled() && self.is_deep(ctx, id).await {
                deep.push(id);
            } else {
                local.push(id);
            }
        }
        for (session_id, deferred) in local
            .into_iter()
            .map(|id| (id, false))
            .chain(deep.into_iter().map(|id| (id, true)))
        {
            if deferred && pacing::busy() {
                break;
            }
            reports.push(match Box::pin(self.run_session(ctx, session_id)).await {
                Ok(report) => {
                    if !report.skipped {
                        self.failing.remove(&session_id);
                    }
                    report
                }
                Err(error) => {
                    self.failing
                        .entry(session_id)
                        .or_default()
                        .failed(tokio::time::Instant::now());
                    DreamRunReport {
                        session_id,
                        error: Some(format!("{error:#}")),
                        ..Default::default()
                    }
                }
            });
        }
        Ok(reports)
    }

    /// Whether the long phases of a session are next. One whose checkpoint
    /// cannot be read is taken now: its own run meets the error and reports it,
    /// and the other sessions go on.
    async fn is_deep(&self, ctx: &TenantContext, session_id: Uuid) -> bool {
        match load_checkpoint(self.storage.as_ref(), ctx, session_id).await {
            Ok(checkpoint) => pacing::deep(checkpoint.phase),
            Err(error) => {
                tracing::warn!(
                    %session_id, error = %format!("{error:#}"),
                    "could not read a dream checkpoint before its run"
                );
                false
            }
        }
    }

    /// Waiting sessions whose last run failed.
    pub fn failing_sessions(&self) -> usize {
        self.failing.len()
    }
}

/// Source-pointer index for one speaker. Contains IDs only, never generated
/// facts or source text.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SpeakerIndex {
    pub speaker: String,
    /// Canonical (session, entity) only for a consistently bound speaker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<(Uuid, Uuid)>,
    pub sessions: BTreeMap<String, Vec<String>>,
    /// Entity primary keys behind the source pointers. The hot retrieval path
    /// uses these for point reads instead of scanning the whole session.
    #[serde(default)]
    pub entity_ids: Vec<Uuid>,
}

/// Source-pointer index for speaker/month buckets.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TemporalIndex {
    pub speaker: String,
    pub buckets: BTreeMap<String, Vec<String>>,
    /// Entity primary keys per `YYYY-MM` bucket.
    #[serde(default)]
    pub entity_buckets: BTreeMap<String, Vec<Uuid>>,
}

/// Source-pointer index for place names.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SpatialIndex {
    pub place: String,
    pub source_ids: Vec<String>,
    #[serde(default)]
    pub entity_ids: Vec<Uuid>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelationIndex {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub source_ids: Vec<String>,
    #[serde(default)]
    pub subject_name: String,
    #[serde(default)]
    pub entity_ids: Vec<Uuid>,
}

fn message_context(entry: &EntityEntry) -> Option<serde_json::Value> {
    serde_json::from_str(&entry.context_snippet).ok()
}

pub(crate) fn source_message_id(entry: &EntityEntry) -> Option<String> {
    let value = message_context(entry)?;
    value
        .get("id")
        .and_then(|id| id.as_str())
        .map(str::to_string)
        .or_else(|| Some(entry.entity_id.to_string()))
}

fn source_property(entry: &EntityEntry, key: &str) -> Option<String> {
    entry
        .properties
        .get(key)
        .or_else(|| {
            entry
                .properties
                .get("attrs")
                .and_then(|attrs| attrs.get(key))
        })
        .and_then(|value| value.as_str())
        .map(str::to_string)
}

fn source_speaker(entry: &EntityEntry) -> Option<String> {
    let from_context = message_context(entry)
        .and_then(|value| {
            value
                .get("speaker")
                .and_then(|speaker| speaker.as_str())
                .map(str::to_string)
        })
        .filter(|speaker| !speaker.is_empty());
    from_context
        .or_else(|| source_property(entry, "speaker"))
        .map(|speaker| speaker.to_ascii_lowercase())
}

fn source_session(entry: &EntityEntry) -> String {
    message_context(entry)
        .and_then(|value| {
            value
                .get("session_id")
                .and_then(|id| id.as_str())
                .map(str::to_string)
        })
        .or_else(|| source_property(entry, "session_id"))
        .unwrap_or_else(|| entry.session_id.to_string())
}

/// A source's recorded time, never the wall clock of ingestion.
pub(crate) fn recorded_at(entry: &EntityEntry) -> Option<Timestamp> {
    if !is_source_entry(entry) {
        return None;
    }
    crate::entity_extraction::parse_source_timestamp(&source_timestamp(entry)?)
}

fn source_month(entry: &EntityEntry) -> Option<String> {
    month_bucket(&source_timestamp(entry)?)
}

pub(crate) fn source_timestamp(entry: &EntityEntry) -> Option<String> {
    message_context(entry)
        .and_then(|value| {
            value
                .get("timestamp")
                .and_then(|value| value.as_str())
                .map(str::to_string)
        })
        .or_else(|| source_property(entry, "timestamp"))
}

fn month_bucket(timestamp: &str) -> Option<String> {
    const MONTHS: &[(&str, u32)] = &[
        ("january", 1),
        ("february", 2),
        ("march", 3),
        ("april", 4),
        ("may", 5),
        ("june", 6),
        ("july", 7),
        ("august", 8),
        ("september", 9),
        ("october", 10),
        ("november", 11),
        ("december", 12),
    ];
    let lower = timestamp.to_ascii_lowercase();
    if let Some((year, month)) = lower.split_once('-')
        && year.len() == 4
        && month.len() >= 2
        && year.chars().all(|ch| ch.is_ascii_digit())
        && month[..2].chars().all(|ch| ch.is_ascii_digit())
    {
        return Some(format!("{year}-{}", &month[..2]));
    }
    let year = lower
        .split(|ch: char| !ch.is_ascii_digit())
        .find(|part| part.len() == 4)
        .and_then(|part| part.parse::<u32>().ok())
        .filter(|year| (1900..=2100).contains(year))?;
    let month = MONTHS.iter().find_map(|(name, number)| {
        lower
            .split(|ch: char| !ch.is_ascii_alphabetic())
            .any(|token| token == *name)
            .then_some(*number)
    })?;
    Some(format!("{year:04}-{month:02}"))
}

fn is_source_entry(entry: &EntityEntry) -> bool {
    !crate::entity_extraction::is_internal_entity_type(&entry.entity_type)
        && entry
            .properties
            .get("extraction_derived")
            .and_then(|value| value.as_bool())
            != Some(true)
}

/// One source entry's contribution to its session fingerprint. Kept small
/// (an id and a u64) so a tenant-wide scan holds digests, not entries.
///
/// SHA-256, not `DefaultHasher`: the fingerprint is persisted in every
/// checkpoint, and `DefaultHasher` output may change between Rust releases,
/// which would make every checkpoint look stale and re-dream every session.
fn source_digest(entry: &EntityEntry) -> u64 {
    let updated = entry
        .updated_at
        .as_ref()
        .map(|updated| updated.to_string())
        .unwrap_or_default();
    let mut hasher = sha2::Sha256::new();
    for field in [
        entry.entity_type.as_str(),
        entry.context_snippet.as_str(),
        &entry.created_at.to_string(),
        &updated,
    ] {
        // Length-prefixed, so no two field splits hash alike.
        hasher.update((field.len() as u64).to_le_bytes());
        hasher.update(field.as_bytes());
    }
    if !entry.state.is_retrievable() {
        hasher.update(b"unavailable");
    }
    if entry.properties.as_object().is_some_and(|m| !m.is_empty()) {
        hasher.update(entry.properties.to_string().as_bytes());
    }
    first_u64(&hasher.finalize())
}

// SQLite sorts big-endian blobs in unsigned order. Hash the original
// little-endian bytes so existing checkpoints continue to match.
fn ordered_fingerprints(
    db: &scratch::ScratchDb,
) -> tokio::sync::mpsc::Receiver<Result<(Uuid, String)>> {
    db.stream(|c, tx| {
        let mut q = c.prepare("SELECT session,id,value FROM digests ORDER BY session,id,value")?;
        let mut rows = q.query([])?;
        let mut current = None;
        let mut hash = sha2::Sha256::new();
        let emit = |id, digest: sha2::Sha256| {
            tx.blocking_send(Ok((id, format!("{:016x}", first_u64(&digest.finalize())))))
                .is_ok()
        };
        while let Some(row) = rows.next()? {
            let id: Uuid = row.get(0)?;
            if let Some(prev) = current
                && prev != id
                && !emit(prev, std::mem::take(&mut hash))
            {
                return Ok(());
            }
            current = Some(id);
            hash.update(row.get_ref(1)?.as_blob()?);
            let mut digest: [u8; 8] = row.get(2)?;
            digest.reverse();
            hash.update(digest);
        }
        if let Some(id) = current {
            emit(id, hash);
        }
        Ok(())
    })
}

#[cfg(test)]
fn fingerprint_of_digests(mut digests: Vec<(Uuid, u64)>) -> String {
    digests.sort_unstable();
    let mut hasher = sha2::Sha256::new();
    for (entity_id, digest) in digests {
        hasher.update(entity_id.as_bytes());
        hasher.update(digest.to_le_bytes());
    }
    format!("{:016x}", first_u64(&hasher.finalize()))
}

fn first_u64(digest: &[u8]) -> u64 {
    let mut head = [0u8; 8];
    head.copy_from_slice(&digest[..8]);
    u64::from_le_bytes(head)
}

/// Deterministic fingerprint of a session's source corpus. Dream artifacts,
/// derived assertions, and checkpoints are excluded so rebuilding them does
/// not make the fingerprint change forever.
#[cfg(test)]
async fn session_source_fingerprint<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
) -> Result<String> {
    // One session partition, streamed: it holds an id and a digest per
    // source row, never the rows. It used to list the whole tenant, and then
    // the whole session, on every run.
    let mut digests = Vec::new();
    for_each_session_row(storage, ctx, session_id, |entry| {
        if is_source_entry(&entry) {
            digests.push((entry.entity_id, source_digest(&entry)));
        }
    })
    .await
    .with_context(|| format!("dream could not load session {session_id} to fingerprint it"))?;
    Ok(fingerprint_of_digests(digests))
}

/// Rows per chunk when dream streams a session partition.
const SESSION_STREAM_CHUNK: usize = 1_000;

/// Stream one session partition, every state, and hand each row to `visit`.
/// Returns how many rows were streamed.
///
/// A read error fails the call: a phase that saw part of a session must not
/// finish as though it saw all of it. Unlike `entity_list_session`, nothing
/// here holds the partition; a caller keeps only what it folds out of a row.
pub(crate) async fn for_each_session_row<S, F>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    visit: F,
) -> Result<u64>
where
    S: Storage + ?Sized,
    F: FnMut(EntityEntry),
{
    visit_session_pages(storage, ctx, session_id, SESSION_STREAM_CHUNK, visit).await
}
pub(crate) async fn visit_session_pages<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    page: usize,
    mut visit: impl FnMut(EntityEntry),
) -> Result<u64> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let producer = storage.entity_stream_session(ctx.clone(), session_id, page, tx);
    let consumer = async move {
        let mut streamed = 0u64;
        while let Some(chunk) = rx.recv().await {
            let chunk: Vec<EntityEntry> =
                chunk.with_context(|| format!("streaming session {session_id}"))?;
            streamed += chunk.len() as u64;
            chunk.into_iter().for_each(&mut visit);
        }
        anyhow::Ok(streamed)
    };
    let ((), streamed) = tokio::join!(producer, consumer);
    streamed
}

pub(crate) mod index_stream;
pub(crate) mod journal;
pub mod measure;
pub(crate) mod memo;
pub mod pacing;
pub(crate) mod profiles;
pub(crate) mod synthesis;
mod vector_index;

struct RunInputs {
    operations: std::sync::Mutex<BTreeMap<String, measure::Measure>>,
    responses: std::sync::Mutex<memo::Cache>,
    prior: Option<String>,
    extraction_failed: std::sync::OnceLock<()>,
    linked: std::sync::OnceLock<scratch::ScratchDb>,
    witnesses: std::sync::OnceLock<scratch::ScratchDb>,
    version: String,
    tenant: Uuid,
    session: Uuid,
    sources: index_stream::Scratch,
    retrievable: u64,
    lifecycle: std::sync::OnceLock<scratch::ScratchDb>,
    /// Index rows this run has written. Apart from `sources`, which a writer
    /// is often still reading from.
    renewed: scratch::ScratchDb,
}

// Scope the shared handles to this lease, including across extraction ticks.
// Independent phase executions and other sessions still read their own inputs.
tokio::task_local! { static INPUTS: Arc<RunInputs>; }
fn inputs(ctx: &TenantContext, session: Uuid) -> Option<Arc<RunInputs>> {
    INPUTS
        .try_with(Arc::clone)
        .ok()
        .filter(|r| r.tenant == ctx.tenant_id && r.session == session)
}

pub(crate) async fn extraction_page(
    ctx: &TenantContext,
    session: Uuid,
    offset: u64,
    limit: usize,
) -> Result<Option<Vec<EntityEntry>>> {
    match inputs(ctx, session) {
        Some(run) => Ok(Some(run.sources.page_after(offset, limit).await?)),
        None => Ok(None),
    }
}

mod lifecycle_stream;
pub mod retry;

fn add_speaker(indexes: &mut BTreeMap<String, SpeakerIndex>, entry: &EntityEntry) {
    let (Some(speaker), Some(message_id)) = (source_speaker(entry), source_message_id(entry))
    else {
        return;
    };
    let session = source_session(entry);
    let actor = &entry.properties["speaker_entity"];
    let person = actor["session"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .zip(actor["id"].as_str().and_then(|s| Uuid::parse_str(s).ok()));
    let index = indexes
        .entry(speaker.clone())
        .and_modify(|i| {
            if i.person != person {
                i.person = None;
            }
        })
        .or_insert_with(|| SpeakerIndex {
            person,
            speaker: speaker.clone(),
            sessions: BTreeMap::new(),
            entity_ids: Vec::new(),
        });
    index.sessions.entry(session).or_default().push(message_id);
    index.entity_ids.push(entry.entity_id);
}

fn finish_speakers(indexes: &mut BTreeMap<String, SpeakerIndex>) {
    for index in indexes.values_mut() {
        for ids in index.sessions.values_mut() {
            ids.sort();
            ids.dedup();
        }
        index.entity_ids.sort();
        index.entity_ids.dedup();
    }
}

pub fn build_temporal_index(entries: &[EntityEntry]) -> BTreeMap<String, TemporalIndex> {
    let mut indexes: BTreeMap<String, TemporalIndex> = BTreeMap::new();
    for entry in entries.iter().filter(|entry| is_source_entry(entry)) {
        let (Some(speaker), Some(message_id), Some(bucket)) = (
            source_speaker(entry),
            source_message_id(entry),
            source_month(entry),
        ) else {
            continue;
        };
        let index = indexes
            .entry(speaker.clone())
            .or_insert_with(|| TemporalIndex {
                speaker: speaker.clone(),
                buckets: BTreeMap::new(),
                entity_buckets: BTreeMap::new(),
            });
        index
            .buckets
            .entry(bucket.clone())
            .or_default()
            .push(message_id);
        index
            .entity_buckets
            .entry(bucket)
            .or_default()
            .push(entry.entity_id);
    }
    for index in indexes.values_mut() {
        for ids in index.buckets.values_mut() {
            ids.sort();
            ids.dedup();
        }
        for ids in index.entity_buckets.values_mut() {
            ids.sort();
            ids.dedup();
        }
    }
    indexes
}

/// The assertion a `fact_assertion` row holds, or `None` for any other row.
/// A row that claims to be an assertion but does not decode is skipped with
/// a warning naming it, so one bad row costs only itself.
fn decode_assertion(entry: &EntityEntry) -> Option<FactAssertion> {
    match FactAssertion::from_entity_entry(entry) {
        Ok(assertion) => assertion,
        Err(error) => {
            tracing::warn!(
                entity_id = %entry.entity_id,
                session_id = %entry.session_id,
                error = %format!("{error:#}"),
                "skipping a fact_assertion row that does not decode"
            );
            None
        }
    }
}

pub fn build_spatial_index(entries: &[EntityEntry]) -> BTreeMap<String, SpatialIndex> {
    let mut indexes: BTreeMap<String, SpatialIndex> = BTreeMap::new();
    for entry in entries {
        let Some(assertion) = decode_assertion(entry) else {
            continue;
        };
        if !matches!(
            assertion.predicate.to_ascii_lowercase().as_str(),
            "located_at" | "located_near" | "located_in" | "contains" | "contained_in"
        ) {
            continue;
        }
        let place = assertion.object.trim().to_ascii_lowercase();
        if place.is_empty() {
            continue;
        }
        let source_ids = if assertion.source_ids.is_empty() {
            vec![entry.entity_id.to_string()]
        } else {
            assertion.source_ids.clone()
        };
        let entity_ids: Vec<Uuid> = assertion
            .source_ids
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect();
        let index = indexes
            .entry(place.clone())
            .or_insert_with(|| SpatialIndex {
                place: place.clone(),
                source_ids: Vec::new(),
                entity_ids: Vec::new(),
            });
        index.source_ids.extend(source_ids);
        index.entity_ids.extend(entity_ids);
    }
    for index in indexes.values_mut() {
        index.source_ids.sort();
        index.source_ids.dedup();
        index.entity_ids.sort();
        index.entity_ids.dedup();
    }
    indexes
}

pub(crate) fn index_entity(
    ctx: &TenantContext,
    session_id: Uuid,
    entity_id: Uuid,
    entity_type: &str,
    name: String,
    properties: serde_json::Value,
) -> EntityEntry {
    let now = Timestamp::now();
    EntityEntry {
        tenant_id: ctx.tenant_id,
        entity_id,
        session_id,
        entity_name: name,
        entity_type: entity_type.to_string(),
        context_snippet: format!("{entity_type} index"),
        properties,
        state: MemoryState::Unavailable,
        created_at: now,
        updated_at: Some(now),
        ..Default::default()
    }
}

/// Index rows that hold words or names of the sources they cite. Each run
/// writes them again, and deletes the ones it had nothing left to write for.
pub(crate) const INDEX_TYPES: [&str; 7] = [
    SPEAKER_INDEX_TYPE,
    TEMPORAL_INDEX_TYPE,
    SPATIAL_INDEX_TYPE,
    RELATION_INDEX_TYPE,
    synthesis::KIND,
    profiles::KIND,
    crate::ontology_reasoning::evidence_graph::turns::TYPE,
];

pub(crate) async fn write_index_entity<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    entry: &EntityEntry,
) -> Result<()> {
    storage.entity_put(ctx, entry).await?;
    storage
        .entity_update_state(
            ctx,
            entry.session_id,
            entry.entity_id,
            MemoryState::Unavailable,
        )
        .await?;
    if INDEX_TYPES.contains(&entry.entity_type.as_str())
        && let Some(run) = inputs(ctx, entry.session_id)
    {
        index_stream::renew(&run, entry.entity_id).await?;
    }
    Ok(())
}

pub(crate) fn index_id(kind: &str, session_id: Uuid, key: &str) -> Uuid {
    Uuid::new_v5(
        &INDEX_NAMESPACE,
        format!("{kind}:{session_id}:{key}").as_bytes(),
    )
}

async fn write_speakers<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    indexes: BTreeMap<String, SpeakerIndex>,
) -> Result<usize> {
    let mut written = 0;
    for index in indexes.values() {
        let id = index_id("speaker", session_id, &index.speaker);
        let entry = index_entity(
            ctx,
            session_id,
            id,
            SPEAKER_INDEX_TYPE,
            format!("speaker index: {}", index.speaker),
            serde_json::to_value(index)?,
        );
        write_index_entity(storage, ctx, &entry).await?;
        written += 1;
    }
    Ok(written)
}

async fn load_index_entries<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    kind: &str,
    terms: &[String],
) -> Result<Vec<EntityEntry>> {
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let mut keys: Vec<&str> = terms.iter().map(String::as_str).collect();
    keys.sort_unstable();
    keys.dedup();
    let ids: Vec<Uuid> = keys
        .into_iter()
        .map(|term| index_id(kind, session_id, term))
        .collect();
    storage.entity_get_batch(ctx, session_id, &ids).await
}

/// Point-read speaker indexes for candidate names. Returns only rows built by
/// dream; callers fall back to a session scan when this is empty.
pub async fn load_speaker_indexes<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    terms: &[String],
) -> Result<Vec<SpeakerIndex>> {
    let entries = load_index_entries(storage, ctx, session_id, "speaker", terms).await?;
    Ok(entries
        .into_iter()
        .filter(|entry| entry.entity_type == SPEAKER_INDEX_TYPE)
        .filter_map(|entry| decode_or_warn(&entry, "speaker index"))
        .collect())
}

/// Point-read speaker/month indexes for candidate names.
pub async fn load_temporal_indexes<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    terms: &[String],
) -> Result<Vec<TemporalIndex>> {
    let entries = load_index_entries(storage, ctx, session_id, "temporal", terms).await?;
    Ok(entries
        .into_iter()
        .filter(|entry| entry.entity_type == TEMPORAL_INDEX_TYPE)
        .filter_map(|entry| decode_or_warn(&entry, "temporal index"))
        .collect())
}

pub async fn load_spatial_indexes<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    terms: &[String],
) -> Result<Vec<SpatialIndex>> {
    let entries = load_index_entries(storage, ctx, session_id, "spatial", terms).await?;
    Ok(entries
        .into_iter()
        .filter(|entry| entry.entity_type == SPATIAL_INDEX_TYPE)
        .filter_map(|entry| decode_or_warn(&entry, "spatial index"))
        .collect())
}

pub async fn load_relation_indexes<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    terms: &[String],
) -> Result<Vec<RelationIndex>> {
    let entries = load_index_entries(storage, ctx, session_id, "relation", terms).await?;
    Ok(entries
        .into_iter()
        .filter(|entry| entry.entity_type == RELATION_INDEX_TYPE)
        .filter_map(|entry| decode_or_warn(&entry, "relation index"))
        .collect())
}

/// The id a conversation chunk lists this entry's turn under, if it is one.
pub(crate) fn conversation_turn_id(entry: &EntityEntry) -> Option<String> {
    conversation_turn_from_entry(entry).map(|turn| turn.source_id)
}

/// The document that holds a session's Dream conversation chunks.
pub(crate) fn semantic_document_id(session_id: Uuid) -> Uuid {
    Uuid::new_v5(&session_id, b"dream-semantic-conversation")
}

fn conversation_turn_from_entry(entry: &EntityEntry) -> Option<ConversationTurn> {
    let value: serde_json::Value = serde_json::from_str(&entry.context_snippet).ok()?;
    let text = value
        .get("content")
        .and_then(|value| value.as_str())
        .unwrap_or(&entry.context_snippet);
    if text.trim().is_empty() {
        return None;
    }
    let source_id = value
        .get("id")
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| entry.entity_id.to_string());
    let speaker = value
        .get("speaker")
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .or_else(|| source_property(entry, "speaker"))
        .unwrap_or_default();
    let session_id = value
        .get("session_id")
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| entry.session_id.to_string());
    let timestamp = value
        .get("timestamp")
        .and_then(|value| value.as_str())
        .and_then(crate::entity_extraction::parse_source_timestamp)
        .or(Some(entry.created_at));
    let mut text = text.to_string();
    if let Some(caption) = value["blip_caption"]
        .as_str()
        .filter(|v| !v.trim().is_empty())
    {
        text.push_str(&format!(" [Automatic image caption: {caption}]"));
    }
    Some(ConversationTurn {
        source_id,
        speaker,
        text,
        session_id,
        timestamp,
    })
}

struct ChunkLinks {
    now: Timestamp,
    prev: Option<Uuid>,
    next: Option<Uuid>,
}
fn semantic_id(session: Uuid, chunk: &crate::document_chunking::ConversationChunk) -> Uuid {
    Uuid::new_v5(
        &semantic_document_id(session),
        format!("semantic-chunk:{}", chunk.primary_source_id).as_bytes(),
    )
}
async fn write_chunk<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    chunk: &crate::document_chunking::ConversationChunk,
    embedder: &mut DreamEmbedder<'_>,
    links: ChunkLinks,
) -> Result<()> {
    let now = links.now;
    let document_id = semantic_document_id(session_id);
    let chunk_id = semantic_id(session_id, chunk);
    let content = serde_json::json!({
        "source_message_ids": chunk.source_ids,
        "text": chunk.text,
    })
    .to_string();
    let content_hash = crate::entity_extraction::content_hash(&chunk.text);
    let mut chunk_embedding = None;
    if !embedder.is_off() {
        chunk_embedding = embedder.embed(&chunk.text).await;
        if chunk_embedding.is_none() {
            // An outage must not erase the vector an earlier run stored
            // for this same text.
            chunk_embedding = storage
                .document_chunk_get(ctx, session_id, chunk_id)
                .await?
                .filter(|stored| stored.content_hash == content_hash)
                .and_then(|stored| stored.chunk_embedding);
        }
    }
    let record = DocumentChunk {
        tenant_id: ctx.tenant_id,
        session_id,
        document_id,
        chunk_id,
        ordinal: chunk.ordinal as i32,
        source_doc_id: session_id.to_string(),
        title: "dream semantic conversation".to_string(),
        section_path: chunk.primary_source_id.clone(),
        semantic_kind: "conversation".to_string(),
        content,
        bm25_text: chunk.bm25_text.clone(),
        chunk_embedding,
        token_count: chunk.text.split_whitespace().count() as i32,
        content_hash,
        prev_chunk_id: links.prev,
        next_chunk_id: links.next,
        overlap_from_prev: chunk.ordinal > 0,
        overlap_to_next: chunk.next_ordinal.is_some(),
        metadata: serde_json::json!({
            "dream_semantic_chunk": true,
            "source_message_ids": chunk.source_ids,
            "primary_source_id": chunk.primary_source_id,
        }),
        created_at: now,
        updated_at: now,
    };
    storage.document_chunk_put(ctx, &record).await?;
    Ok(())
}

/// Materialize place entities and `located_at`/`located_near` edges from
/// lifecycle assertions so Datalog can traverse spatial evidence too.
pub async fn write_spatial_links<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    entries: &[EntityEntry],
) -> Result<usize> {
    let mut written = 0;
    for entry in entries {
        let Some(assertion) = decode_assertion(entry) else {
            continue;
        };
        let predicate = assertion.predicate.to_ascii_lowercase();
        if !matches!(
            predicate.as_str(),
            "located_at" | "located_near" | "located_in" | "contains" | "contained_in"
        ) {
            continue;
        }
        let place_name = assertion.object.trim().to_ascii_lowercase();
        if place_name.is_empty() {
            continue;
        }
        let place_id = Uuid::new_v5(&ctx.tenant_id, format!("place:{place_name}").as_bytes());
        let place = EntityEntry {
            tenant_id: ctx.tenant_id,
            entity_id: place_id,
            session_id,
            entity_name: place_name.clone(),
            entity_type: "place".to_string(),
            context_snippet: format!("place: {place_name}"),
            state: MemoryState::Unavailable,
            created_at: entry.created_at,
            properties: serde_json::json!({"extraction_derived": true}),
            ..Default::default()
        };
        storage.entity_put(ctx, &place).await?;
        storage
            .entity_update_state(ctx, session_id, place_id, MemoryState::Unavailable)
            .await?;
        for source in assertion
            .source_ids
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
        {
            let metadata = serde_json::json!({
                "confidence": assertion.confidence,
                "support_count": 1,
                "method": "spatial_assertion",
            })
            .to_string();
            crate::graph_write::create_typed_edge(
                storage,
                ctx,
                session_id,
                source,
                predicate.clone(),
                place_id,
                assertion.confidence,
                Some(metadata),
            )
            .await?;
            written += 1;
        }
    }
    Ok(written)
}

mod links;
pub(crate) mod scratch;
pub use links::write_embedding_links;

fn cosine_similarity(left: &[f32], right: &[f32]) -> f64 {
    if left.len() != right.len() || left.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f64;
    let mut left_norm = 0.0f64;
    let mut right_norm = 0.0f64;
    for (a, b) in left.iter().zip(right) {
        let a = f64::from(*a);
        let b = f64::from(*b);
        dot += a * b;
        left_norm += a * a;
        right_norm += b * b;
    }
    if left_norm == 0.0 || right_norm == 0.0 {
        0.0
    } else {
        dot / (left_norm.sqrt() * right_norm.sqrt())
    }
}

/// Property naming the canonical entity that replaced a legacy one.
pub const SUPERSEDED_BY: &str = "superseded_by";

/// Retire this session's extracted entities that carry a pre-0.8.6 id.
///
/// Older builds derived an extracted entity's id from its source message, so
/// one entity mentioned by ten messages was ten rows; 0.8.6 gives it one
/// canonical id per tenant. Re-extraction writes the canonical rows, and the
/// legacy rows would stay beside them as duplicates.
///
/// A legacy row is recognised exactly: its id equals the old formula over its
/// recorded `source_entity_id`, name and type, so no current row (canonical
/// entities, places, assertions) can match. Retiring is a marker, not a
/// delete: the row gains `superseded_by` with its canonical id and stays
/// quarantined, and stages that pick candidates skip it. A legacy row that
/// was made retrievable is left untouched and logged, since something may
/// rely on it.
pub async fn retire_legacy_proposals<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
) -> Result<usize> {
    let scratch = match inputs(ctx, session_id) {
        Some(run) => run.sources.clone(),
        None => index_stream::Scratch::scan(storage, ctx, session_id).await?,
    };
    let mut pages = scratch.pages("SELECT body FROM legacy");
    let mut retired = 0usize;
    while let Some(page) = pages.recv().await {
        for mut entry in page? {
            if entry.state != MemoryState::Unavailable {
                tracing::warn!(
                    %session_id,
                    entity_id = %entry.entity_id,
                    state = ?entry.state,
                    "legacy extracted entity is retrievable; left as is, not retired"
                );
                continue;
            }
            let canonical = crate::entity_extraction::canonical_proposal_id(
                ctx.tenant_id,
                &entry.entity_name,
                &entry.entity_type,
            );
            let Some(properties) = entry.properties.as_object_mut() else {
                continue;
            };
            properties.insert(SUPERSEDED_BY.into(), serde_json::json!(canonical));
            storage.entity_put(ctx, &entry).await?;
            // CQL `entity_put` does not persist `state`; keep it quarantined.
            storage
                .entity_update_state(ctx, session_id, entry.entity_id, MemoryState::Unavailable)
                .await?;
            retired += 1;
        }
    }
    if retired > 0 {
        tracing::info!(%session_id, retired, "dream retired legacy extracted entities");
    }
    Ok(retired)
}

/// A pre-0.8.6 extracted row not yet retired: its id is the old formula
/// over its recorded source, name and type.
fn is_legacy_proposal(entry: &EntityEntry) -> bool {
    if entry.properties.get(SUPERSEDED_BY).is_some() {
        return false;
    }
    let Some(source_id) = entry
        .properties
        .get("source_entity_id")
        .and_then(|value| value.as_str())
        .and_then(|value| Uuid::parse_str(value).ok())
    else {
        return false;
    };
    crate::entity_extraction::legacy_proposal_id(source_id, &entry.entity_name, &entry.entity_type)
        == entry.entity_id
}

/// Default production phase runner. It reuses the existing extraction and
/// lifecycle modules, then builds source-pointer indexes. Optional image summaries are unverified
/// retrieval aids, kept separate from asserted facts.
pub struct StorageDreamRunner<S> {
    pub storage: Arc<S>,
    pub ontology: OntologySpec,
    pub embedding: Option<EmbeddingClient>,
    pub embedding_outage: EmbeddingOutage,
    pub options: DreamPipelineOptions,
}

impl<S: Storage + Send + Sync + 'static> DreamPhaseRunner for StorageDreamRunner<S> {
    fn ontology_version(&self) -> String {
        self.ontology.version.clone()
    }

    fn extractor_version(&self) -> String {
        let mut version = String::new();
        if self.options.synthesis {
            version.push_str("-synthesis-v1");
        }
        version.push_str(&crate::models::current().dream_identity());
        version.push_str("-relations-v5-");
        let options = format!("{:?}:{}", self.options, self.embedding.is_some());
        version.push_str(&crate::entity_extraction::content_hash(&options));
        if crate::ontology_reasoning::evidence_graph::enabled() {
            version.push_str(&crate::ontology_reasoning::evidence_graph::turns::version());
            version.push_str("-evidence-v1");
        }
        if let Some(client) =
            crate::entity_multihop::turns::passages::configured(self.embedding.as_ref())
            && let Some(model) = client.turn_model()
        {
            if crate::entity_multihop::turns::windows::enabled() {
                version.push_str(crate::entity_multihop::turns::windows::KIND);
            }
            version.push_str("-passage-");
            version.push_str(&crate::entity_multihop::turns::passages::version(&model));
        }
        version
    }

    async fn embedding_available(&self) -> bool {
        embedding_available(self.embedding.as_ref(), &self.embedding_outage).await
    }

    async fn run_phase(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        phase: DreamPhase,
        cursor: &[u8],
        budget: usize,
    ) -> Result<PhaseOutcome> {
        // Each arm reads only what it uses, streamed; this used
        // to materialize the whole session before every phase tick. A session
        // that cannot be read fails the phase. Read as empty, it ran every
        // phase over nothing and was recorded Done.
        let storage = self.storage.as_ref();
        match phase {
            DreamPhase::Scan => {
                let retrievable = if let Some(run) = inputs(ctx, session_id) {
                    run.retrievable
                } else {
                    let mut retrievable = 0u64;
                    for_each_session_row(storage, ctx, session_id, |entry| {
                        if entry.state.is_retrievable() && is_source_entry(&entry) {
                            retrievable += 1;
                        }
                    })
                    .await
                    .with_context(|| {
                        format!("dream {phase:?} could not load session {session_id}")
                    })?;
                    retrievable
                };
                Ok(PhaseOutcome::with_stats(
                    retrievable,
                    DreamPhaseStats {
                        processed: retrievable,
                        ..Default::default()
                    },
                ))
            }
            DreamPhase::Extract => {
                // An empty cursor is the first slice of this dream's Extract.
                let fresh = cursor.is_empty();
                if fresh {
                    // Rows from builds before canonical ids are marked first,
                    // so the canonical rows extraction writes do not sit
                    // beside them.
                    retire_legacy_proposals(self.storage.as_ref(), ctx, session_id).await?;
                }
                // One slice examines at most `budget` source rows; the phase
                // stays open until a slice finds the session exhausted. It
                // used to raise the budget to the whole session.
                let budget = budget.max(1);
                let extractor = NerEntityExtractor::from_declared_vocabulary()?;
                tracing::debug!(
                    %session_id,
                    vocabulary_terms = extractor.vocabulary_len(),
                    "dream NER vocabulary"
                );
                let report = run_dream_extraction_slice(
                    Arc::clone(&self.storage),
                    ctx.clone(),
                    session_id,
                    &extractor,
                    &self.ontology,
                    ExtractionSlice {
                        max_items: budget,
                        extractor_version: if self.options.synthesis {
                            crate::entity_extraction::WITH_MENTIONS
                        } else {
                            ""
                        },
                        fresh,
                    },
                )
                .await?;
                if report.failed > 0
                    && let Some(run) = inputs(ctx, session_id)
                {
                    let _ = run.extraction_failed.set(());
                }
                let examined = report
                    .processed
                    .saturating_add(report.skipped)
                    .saturating_add(report.failed);
                measure::count("extract.rows", |m| {
                    m.inputs += examined;
                    m.kept += report.processed;
                    m.cached += report.skipped;
                    m.failed += report.failed;
                });
                let stats = DreamPhaseStats {
                    processed: report.processed,
                    entities: report.entities,
                    edges: report.relations,
                    facts: report.assertions.saturating_add(report.temporal),
                    rules: 0,
                    relationships: report.relations,
                };
                let exhausted = examined < budget as u64;
                Ok(PhaseOutcome {
                    // Any non-empty cursor marks "continuing"; the position
                    // itself lives in the extraction job's own checkpoint.
                    cursor: if exhausted {
                        Vec::new()
                    } else {
                        b"extracting".to_vec()
                    },
                    done: exhausted,
                    processed: report.processed,
                    stats,
                    embedding_gap: None,
                })
            }
            DreamPhase::Resolve => {
                let report = journal::resolve(self.storage.as_ref(), ctx, session_id).await?;
                measure::count("resolve.assertions", |m| {
                    m.inputs += report.assertions_seen as u64;
                    m.kept += report.written as u64;
                    m.reject("duplicate", report.deduplicated as u64);
                    m.reject("superseded", report.superseded as u64);
                    m.reject("conflict", report.conflicts as u64);
                });
                let stats = DreamPhaseStats {
                    processed: report.assertions_seen as u64,
                    edges: (report.deduplicated + report.superseded + report.conflicts) as u64,
                    facts: report.written as u64,
                    ..Default::default()
                };
                Ok(PhaseOutcome::with_stats(
                    report.assertions_seen as u64,
                    stats,
                ))
            }
            DreamPhase::Temporal => {
                let (indexes, links) =
                    lifecycle_stream::run(storage, ctx, session_id, phase).await?;
                let stats = DreamPhaseStats {
                    processed: (indexes + links) as u64,
                    entities: indexes as u64,
                    edges: links as u64,
                    relationships: links as u64,
                    ..Default::default()
                };
                Ok(PhaseOutcome::with_stats((indexes + links) as u64, stats))
            }
            DreamPhase::Spatial => {
                let (indexes, links) =
                    lifecycle_stream::run(storage, ctx, session_id, phase).await?;
                let stats = DreamPhaseStats {
                    processed: (indexes + links) as u64,
                    entities: indexes as u64,
                    edges: links as u64,
                    relationships: links as u64,
                    ..Default::default()
                };
                Ok(PhaseOutcome::with_stats((indexes + links) as u64, stats))
            }
            DreamPhase::Relate => {
                let (relations, source_links) =
                    lifecycle_stream::run(storage, ctx, session_id, phase).await?;
                let mut embedder =
                    DreamEmbedder::new(self.embedding.as_ref(), &self.embedding_outage);
                let embedding_links =
                    write_embedding_links(self.storage.as_ref(), ctx, session_id, &mut embedder)
                        .await?;
                let stats = DreamPhaseStats {
                    processed: (relations + source_links + embedding_links) as u64,
                    edges: (source_links + embedding_links) as u64,
                    relationships: relations as u64,
                    ..Default::default()
                };
                Ok(PhaseOutcome {
                    embedding_gap: embedder.gap(),
                    ..PhaseOutcome::with_stats(
                        (relations + source_links + embedding_links) as u64,
                        stats,
                    )
                })
            }
            DreamPhase::Index => Box::pin(index_stream::run(self, ctx, session_id)).await,
            DreamPhase::Export => {
                let policies = write_route_policy(self.storage.as_ref(), ctx, session_id).await?;
                // Rules are a store-level count, not something dream invents.
                // Reporting the current active count keeps this
                // number and the rule list about the same objects.
                let active_rules = self
                    .storage
                    .rule_list_active(ctx, crate::types::RuleState::Active)
                    .await
                    .map(|rules| rules.len() as u64)
                    .context("dream Export could not count active rules")?;
                let stats = DreamPhaseStats {
                    processed: policies as u64,
                    rules: active_rules,
                    ..Default::default()
                };
                Ok(PhaseOutcome::with_stats(policies as u64, stats))
            }
            DreamPhase::Done => Ok(PhaseOutcome::completed(0)),
        }
    }
}

fn observed_route(source_counts: &BTreeMap<String, usize>) -> &'static str {
    if source_counts
        .keys()
        .any(|source| source.starts_with("datalog_frontier"))
    {
        "datalog_frontier"
    } else if source_counts
        .keys()
        .any(|source| source.starts_with("document_"))
    {
        "semantic_chunks"
    } else if source_counts
        .keys()
        .any(|source| source.starts_with("context_"))
    {
        "context_segments"
    } else if source_counts
        .keys()
        .any(|source| source.starts_with("entity_"))
    {
        "entity_index"
    } else {
        "baseline"
    }
}

#[derive(Default)]
struct RouteGroup {
    support: usize,
    successes: usize,
    latency_ms: f64,
    source_counts: BTreeMap<String, usize>,
}

/// Learn a shadow route policy from retrieval traces and their usefulness
/// feedback. The policy is data, not code: a model can later replace this
/// aggregation without changing the hot-path contract.
pub async fn write_route_policy<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
) -> Result<usize> {
    let traces = storage.trace_list_session(ctx, session_id, 500).await?;
    // Feedback for these traces only: one tenant partition from the oldest
    // trace on. It used to read every tenant's feedback, and a failed read
    // became "no feedback", so every route was learned as never succeeding.
    let query_ids: std::collections::HashSet<Uuid> =
        traces.iter().map(|trace| trace.trace_id).collect();
    let feedback = match traces.iter().map(|trace| trace.created_at).min() {
        Some(oldest) => {
            // Feedback is written after its trace; the margin covers clock
            // skew between the nodes that stamped the two.
            let since = oldest - jiff::SignedDuration::from_mins(5);
            storage
                .feedback_for_queries(ctx, session_id, since, &query_ids)
                .await
                .with_context(|| format!("route policy feedback for session {session_id}"))?
        }
        None => Vec::new(),
    };
    let mut groups: BTreeMap<(String, String), RouteGroup> = BTreeMap::new();
    for trace in traces {
        let plan = crate::entity_multihop::plan_for_query(&trace.query);
        let shape = serde_json::to_value(plan.shape)
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_else(|| "direct".to_string());
        let route = observed_route(&trace.source_counts).to_string();
        let outcome = feedback.iter().find(|outcome| {
            outcome.tenant_id == ctx.tenant_id
                && outcome.session_id == session_id
                && outcome.query_id == trace.trace_id
        });
        let succeeded = outcome.is_some_and(|outcome| outcome.succeeded);
        let latency = outcome
            .map(|outcome| outcome.latency_ms as f64)
            .unwrap_or(0.0);
        let entry = groups.entry((shape, route)).or_default();
        entry.support += 1;
        entry.successes += usize::from(succeeded);
        entry.latency_ms += latency;
        for (source, count) in &trace.source_counts {
            *entry.source_counts.entry(source.clone()).or_insert(0) += count;
        }
    }

    let mut policy = crate::entity_multihop::RoutePolicy {
        version: 1,
        shapes: BTreeMap::new(),
    };
    for ((shape, route), group) in groups {
        let candidate = crate::entity_multihop::RoutePolicyEntry {
            route_hint: route,
            support: group.support,
            success_rate: group.successes as f64 / group.support.max(1) as f64,
            avg_latency_ms: group.latency_ms / group.support.max(1) as f64,
            source_counts: group.source_counts,
        };
        policy
            .shapes
            .entry(shape)
            .and_modify(|existing| {
                if candidate.success_rate > existing.success_rate
                    || (candidate.success_rate == existing.success_rate
                        && candidate.avg_latency_ms < existing.avg_latency_ms)
                {
                    *existing = candidate.clone();
                }
            })
            .or_insert(candidate);
    }
    let count = policy.shapes.len();
    let id = index_id("route-policy", session_id, "latest");
    let entry = index_entity(
        ctx,
        session_id,
        id,
        ROUTE_POLICY_TYPE,
        format!("dream route policy {session_id}"),
        serde_json::to_value(&policy)?,
    );
    write_index_entity(storage, ctx, &entry).await?;
    Ok(count)
}

pub async fn load_route_policy<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
) -> Result<Option<crate::entity_multihop::RoutePolicy>> {
    let id = index_id("route-policy", session_id, "latest");
    let Some(entry) = storage.entity_get_by_id(ctx, session_id, id).await? else {
        return Ok(None);
    };
    if entry.entity_type != ROUTE_POLICY_TYPE {
        return Ok(None);
    }
    let policy = serde_json::from_value(entry.properties)
        .with_context(|| format!("stored route policy for session {session_id} does not decode"))?;
    Ok(Some(policy))
}

/// When the dream worker runs its catch-up scan ([`DreamWorker::enqueue_missing`]).
///
/// Due on the first poll, then once per `every`. The scan reads the whole
/// tenant, and writes already enqueue their own sessions, so running it on
/// every poll (the old behaviour) re-read the tenant every few seconds to
/// find nothing.
#[derive(Debug, Clone)]
pub struct CatchUpSchedule {
    every: std::time::Duration,
    last: Option<tokio::time::Instant>,
    failed: retry::Backoff,
}

impl CatchUpSchedule {
    /// The default interval: an extractor upgrade or a lost request waits at
    /// most this long for its session to be dreamed.
    pub const DEFAULT_EVERY: std::time::Duration = std::time::Duration::from_secs(60 * 60);

    pub fn new(every: std::time::Duration) -> Self {
        assert!(
            !every.is_zero(),
            "a catch-up interval of zero is every poll"
        );
        Self {
            every,
            last: None,
            failed: retry::Backoff::default(),
        }
    }

    /// True when the scan is due at `now`.
    pub fn is_due(&self, now: tokio::time::Instant) -> bool {
        self.failed.is_due(now)
            && self
                .last
                .is_none_or(|last| now.saturating_duration_since(last) >= self.every)
    }

    /// Record a scan that finished at `now`.
    pub fn record_success(&mut self, now: tokio::time::Instant) {
        self.last = Some(now);
        self.failed = retry::Backoff::default();
    }

    /// Record a scan that failed at `now`. It is tried again after a short,
    /// growing wait instead of the whole interval.
    pub fn record_failure(&mut self, now: tokio::time::Instant) {
        self.failed.failed(now);
    }

    /// Make the next scan due now: the embedding server is back.
    pub fn expedite(&mut self) {
        self.last = None;
    }
}

pub fn default_ontology() -> OntologySpec {
    OntologySpec {
        version: "heuristic-v1".to_string(),
        entity_labels: Vec::new(),
        relation_labels: Vec::new(),
        discovery: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document_chunking::chunk_conversation_turns;
    use crate::storage::MockStorage;

    fn ctx() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".to_string(),
        }
    }

    /// The newest `limit` run records.
    async fn list_run_stats<S: Storage + ?Sized>(
        storage: &S,
        ctx: &TenantContext,
        limit: usize,
    ) -> Result<Vec<DreamRunStats>> {
        let session_id = stats_session_id(ctx.tenant_id);
        let mut runs = storage
            .entity_list_session_all_states(ctx, session_id)
            .await?
            .into_iter()
            .filter(|entry| entry.entity_type == DREAM_RUN_STATS_TYPE)
            .filter_map(|entry| decode_or_warn::<DreamRunStats>(&entry, "dream run stats"))
            .collect::<Vec<_>>();
        runs.sort_by(|left, right| {
            right
                .started_at
                .cmp(&left.started_at)
                .then_with(|| right.run_id.cmp(&left.run_id))
        });
        runs.truncate(limit.clamp(1, 100));
        Ok(runs)
    }

    /// Store `count` run records, each a second newer than the one before.
    async fn store_runs(storage: &MockStorage, ctx: &TenantContext, count: usize) {
        for i in 1..=count {
            let stats = DreamRunStats {
                operations: Default::default(),
                source_count: 0,
                source_revision: String::new(),
                run_id: Uuid::from_u128(i as u128),
                session_id: Uuid::nil(),
                started_at: Timestamp::from_second(1_000 + i as i64).unwrap(),
                finished_at: None,
                status: "completed".into(),
                error: None,
                degraded: None,
                phases: BTreeMap::new(),
                totals: DreamPhaseStats::default(),
            };
            save_run_stats(storage, ctx, &stats).await.unwrap();
        }
    }

    fn source_entry(session_id: Uuid, id: &str, speaker: &str, timestamp: &str) -> EntityEntry {
        let context = serde_json::json!({
            "id": id,
            "speaker": speaker,
            "session_id": "session_1",
            "timestamp": timestamp,
            "content": format!("content for {id}"),
        });
        EntityEntry {
            tenant_id: Uuid::nil(),
            entity_id: Uuid::new_v5(&Uuid::NAMESPACE_OID, id.as_bytes()),
            session_id,
            entity_name: id.to_string(),
            entity_type: "document".to_string(),
            context_snippet: context.to_string(),
            created_at: Timestamp::now(),
            ..Default::default()
        }
    }

    #[test]
    fn phase_order_is_total_and_terminates() {
        let mut phase = DreamPhase::Scan;
        let mut seen = Vec::new();
        while phase != DreamPhase::Done {
            seen.push(phase);
            phase = phase.next();
        }
        assert_eq!(
            seen,
            vec![
                DreamPhase::Scan,
                DreamPhase::Extract,
                DreamPhase::Resolve,
                DreamPhase::Temporal,
                DreamPhase::Spatial,
                DreamPhase::Relate,
                DreamPhase::Index,
                DreamPhase::Export,
            ]
        );
        assert_eq!(DreamPhase::Done.next(), DreamPhase::Done);
    }

    /// The speaker records the index phase would write for `entries`.
    fn speaker_index(entries: &[EntityEntry]) -> BTreeMap<String, SpeakerIndex> {
        let mut indexes = BTreeMap::new();
        for entry in entries.iter().filter(|entry| is_source_entry(entry)) {
            add_speaker(&mut indexes, entry);
        }
        finish_speakers(&mut indexes);
        indexes
    }

    #[test]
    fn indexes_use_source_pointers_only() {
        let session = Uuid::new_v4();
        let mut derived = source_entry(session, "s2:1", "Kirsty", "24 May, 2023");
        derived.entity_type = "concept".to_string();
        derived.properties = serde_json::json!({"extraction_derived": true});
        let entries = vec![
            source_entry(session, "s1:1", "Kirsty", "8 May, 2023"),
            source_entry(session, "s2:1", "Kirsty", "24 May, 2023"),
            source_entry(session, "s2:2", "Dorothy", "24 May, 2023"),
            derived,
        ];
        let speakers = speaker_index(&entries);
        assert_eq!(
            speakers["kirsty"].sessions["session_1"],
            vec!["s1:1", "s2:1"]
        );
        assert_eq!(speakers["dorothy"].sessions["session_1"], vec!["s2:2"]);
        let mut expected_kirsty_ids = vec![
            Uuid::new_v5(&Uuid::NAMESPACE_OID, b"s1:1"),
            Uuid::new_v5(&Uuid::NAMESPACE_OID, b"s2:1"),
        ];
        expected_kirsty_ids.sort_unstable();
        assert_eq!(speakers["kirsty"].entity_ids, expected_kirsty_ids);
        let temporal = build_temporal_index(&entries);
        assert_eq!(temporal["kirsty"].buckets["2023-05"], vec!["s1:1", "s2:1"]);
        assert_eq!(
            temporal["kirsty"].entity_buckets["2023-05"],
            expected_kirsty_ids
        );
        assert!(build_spatial_index(&entries).is_empty());
    }

    #[test]
    fn indexes_fall_back_to_raw_source_properties() {
        let session = Uuid::new_v4();
        let mut entry = source_entry(session, "s1:1", "", "8 May, 2023");
        entry.context_snippet = serde_json::json!({
            "id": "s1:1",
            "content": "raw text without speaker",
            "timestamp": "8 May, 2023",
        })
        .to_string();
        entry.properties = serde_json::json!({"speaker": "Kirsty", "session_id": "session_1"});
        let indexes = speaker_index(&[entry]);
        assert_eq!(
            indexes["kirsty"].sessions["session_1"],
            vec!["s1:1".to_string()]
        );
    }

    #[tokio::test]
    async fn a_relation_index_joins_only_one_subjects_sources() {
        let session = Uuid::new_v4();
        let ctx = ctx();
        let storage = MockStorage::default();
        let mut fact = FactAssertion {
            assertion_id: Uuid::new_v4(),
            subject: "alice".into(),
            predicate: "likes".into(),
            object: "coffee".into(),
            qualifier: None,
            polarity: crate::knowledge_lifecycle::Polarity::Affirmed,
            created_at: Timestamp::now(),
            valid_at: Timestamp::now(),
            invalid_at: None,
            expired_at: None,
            source_ids: Vec::new(),
            confidence: 0.9,
            uncertainty_set_id: None,
        };
        for (subject, second, source) in [
            ("alice", 100, "m1"),
            ("alice", 200, "m2"),
            ("bob", 300, "m3"),
        ] {
            fact.assertion_id = Uuid::new_v4();
            fact.subject = subject.into();
            fact.valid_at = Timestamp::from_second(second).unwrap();
            fact.source_ids = vec![source.into()];
            storage
                .entity_put(&ctx, &fact.to_entity_entry(ctx.tenant_id, session))
                .await
                .unwrap();
        }
        assert_eq!(
            lifecycle_stream::run(&storage, &ctx, session, DreamPhase::Relate)
                .await
                .unwrap(),
            (1, 0)
        );
        let names = ["alice".to_string(), "bob".to_string()];
        let relations = load_relation_indexes(&storage, &ctx, session, &names)
            .await
            .unwrap();
        assert_eq!(relations.len(), 1);
        assert_eq!(relations[0].source_ids, vec!["m1", "m2"]);
    }

    #[tokio::test]
    async fn lifecycle_links_span_pages_ties_and_more_than_a_thousand_sources() {
        let session = Uuid::new_v4();
        let ctx = ctx();
        let storage = MockStorage::default();
        let mut sources = Vec::new();
        for n in 0..1005 {
            // Two tied groups of different widths, then strictly ordered observations.
            let second = match n {
                0..=1 => 0,
                2..=4 => 1,
                _ => n,
            };
            let mut e = source_entry(
                session,
                &n.to_string(),
                "A",
                &Timestamp::from_second(second).unwrap().to_string(),
            );
            e.tenant_id = ctx.tenant_id;
            storage.entity_put(&ctx, &e).await.unwrap();
            sources.push(e.entity_id);
        }
        let mut a = FactAssertion {
            assertion_id: Uuid::new_v4(),
            subject: "Alice".into(),
            predicate: "located_in".into(),
            object: "Paris".into(),
            qualifier: None,
            polarity: crate::knowledge_lifecycle::Polarity::Affirmed,
            created_at: Timestamp::now(),
            valid_at: Timestamp::from_second(1).unwrap(),
            invalid_at: None,
            expired_at: None,
            confidence: 0.8,
            uncertainty_set_id: None,
            source_ids: Vec::new(),
        };
        for (n, id) in sources.iter().enumerate() {
            a.assertion_id = Uuid::new_v4();
            a.valid_at = Timestamp::from_second(n as i64).unwrap();
            a.source_ids = vec![id.to_string()];
            storage
                .entity_put(&ctx, &a.to_entity_entry(ctx.tenant_id, session))
                .await
                .unwrap();
        }
        for (phase, counts) in [
            (DreamPhase::Temporal, (1, 1005)),
            (DreamPhase::Spatial, (1, 1005)),
            (DreamPhase::Relate, (1, 0)),
        ] {
            assert_eq!(
                lifecycle_stream::run(&storage, &ctx, session, phase)
                    .await
                    .unwrap(),
                counts,
                "{phase:?}"
            );
        }
        let relations = load_relation_indexes(&storage, &ctx, session, &["alice".to_string()])
            .await
            .unwrap();
        assert_eq!(relations[0].entity_ids.len(), sources.len());
        let edges = storage
            .typed_edge_list_session(&ctx, session)
            .await
            .unwrap();
        for edge in edges.iter().filter(|e| e.edge_type == "happened_before") {
            assert!(!sources[..2].contains(&edge.dst_id));
            assert!(
                !(sources[2..5].contains(&edge.src_id) && sources[2..5].contains(&edge.dst_id))
            );
        }
    }
    #[tokio::test]
    async fn temporal_links_order_repeated_observations_by_source_time() {
        let session = Uuid::new_v4();
        let ctx = ctx();
        let first = source_entry(session, "a", "A", "1970-01-01T00:01:40Z");
        let middle = source_entry(session, "b", "A", "1970-01-01T00:03:20Z");
        let last = source_entry(session, "c", "A", "1970-01-01T00:05:00Z");
        let mut fact = FactAssertion {
            assertion_id: Uuid::new_v4(),
            subject: "alice".into(),
            predicate: "co_occurs".into(),
            object: "coffee".into(),
            qualifier: None,
            polarity: crate::knowledge_lifecycle::Polarity::Affirmed,
            created_at: Timestamp::now(),
            valid_at: Timestamp::from_second(100).unwrap(),
            invalid_at: None,
            expired_at: None,
            source_ids: vec![
                first.entity_id.to_string(),
                last.entity_id.to_string(),
                Uuid::new_v4().to_string(),
            ],
            confidence: 0.9,
            uncertainty_set_id: None,
        };
        let mut entries = vec![fact.to_entity_entry(ctx.tenant_id, session)];
        fact.assertion_id = Uuid::new_v4();
        fact.object = "tea".into();
        fact.source_ids = vec![middle.entity_id.to_string()];
        entries.push(fact.to_entity_entry(ctx.tenant_id, session));
        // A later message also reports an earlier event. Validity belongs
        // to the assertion, and must not move the reporting message.
        fact.assertion_id = Uuid::new_v4();
        fact.predicate = "visited".into();
        fact.valid_at = Timestamp::from_second(50).unwrap();
        fact.source_ids = vec![last.entity_id.to_string()];
        entries.push(fact.to_entity_entry(ctx.tenant_id, session));
        let [a, b, c] = [first.entity_id, middle.entity_id, last.entity_id];
        entries.extend([first, middle, last]);
        let storage = MockStorage::default();
        for entry in &mut entries {
            entry.tenant_id = ctx.tenant_id;
            storage.entity_put(&ctx, entry).await.unwrap();
        }
        assert_eq!(
            lifecycle_stream::run(&storage, &ctx, session, DreamPhase::Temporal)
                .await
                .unwrap()
                .1,
            2
        );
        let edges = storage.typed_edge_list_to(&ctx, session, c).await.unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(
            (edges[0].src_id, edges[0].edge_type.as_str()),
            (b, "happened_before")
        );
        let facts = crate::datalog::load_session_facts(&storage, &ctx, session)
            .await
            .unwrap();
        let (all, _) =
            crate::datalog::evaluate(&crate::datalog::builtin_rules(), &facts, 8, 1000).unwrap();
        use crate::types::Term::Const;
        assert!(all.contains("happened_after", &[Const(b), Const(a)]));
        assert!(all.contains("happened_after", &[Const(c), Const(b)]));
        assert!(!all.contains("happened_after", &[Const(a), Const(b)]));
    }

    #[tokio::test]
    async fn temporal_predicates_query_iso_weeks_across_calendar_years() {
        let ctx = ctx();
        let session = Uuid::new_v4();
        let storage = MockStorage::default();
        let mut ids = Vec::new();
        for (id, time) in [
            ("fri", "2021-12-31T23:59:59Z"),
            ("sat", "2022-01-01T00:00:00Z"),
            ("mon", "2022-01-03T00:00:00Z"),
            ("other", "2022-12-30T12:00:00Z"),
        ] {
            let mut row = source_entry(session, id, "Alice", time);
            row.tenant_id = ctx.tenant_id;
            ids.push(row.entity_id.to_string());
            storage.entity_put(&ctx, &row).await.unwrap();
        }
        let results = crate::datalog::query_predicate(
            &storage,
            &ctx,
            session,
            "same_week",
            &crate::config::DatalogConfig::default(),
        )
        .await
        .unwrap();
        assert_eq!(results.len(), 2);
        for (a, b) in [(0, 1), (1, 0)] {
            assert!(
                results
                    .iter()
                    .any(|r| r.src_id == ids[a] && r.dst_id == ids[b])
            );
        }
        let tight = crate::config::DatalogConfig {
            max_facts: 1,
            ..Default::default()
        };
        let err = crate::datalog::query_predicate(&storage, &ctx, session, "same_week", &tight)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("recorded_week"), "{err}");
        let ordinary = crate::datalog::load_effective_rules(&storage, &ctx, None)
            .await
            .unwrap();
        assert!(
            !ordinary
                .rules
                .iter()
                .any(|r| r.head.predicate.starts_with("same_"))
        );
    }

    #[tokio::test]
    async fn temporal_predicates_use_recorded_utc_time_and_exclude_unknowns() {
        use crate::types::Term::Const;
        let ctx = ctx();
        let session = Uuid::new_v4();
        let storage = MockStorage::default();
        let mut ids = Vec::new();
        for (i, time) in [
            "2023-01-01T00:00:00Z",
            "2022-12-31T19:00:00-05:00",
            "1:30 PM on 1 January, 2023",
            "2023-01-02T00:00:00Z",
            "2023-02-01T00:00:00Z",
            "2024-01-01T00:00:00Z",
            "unknown",
        ]
        .iter()
        .enumerate()
        {
            let mut row = source_entry(session, &i.to_string(), "Alice", time);
            row.tenant_id = ctx.tenant_id;
            ids.push(Const(row.entity_id));
            storage.entity_put(&ctx, &row).await.unwrap();
        }
        let facts = crate::datalog::load_session_facts(&storage, &ctx, session)
            .await
            .unwrap();
        for (pred, last) in [
            ("same_time", 1),
            ("same_day", 2),
            ("same_month", 3),
            ("same_year", 4),
        ] {
            let rules = crate::datalog::load_rules_for_predicates(&storage, &ctx, &[pred])
                .await
                .unwrap();
            let (all, _) = crate::datalog::evaluate(&rules, &facts, 8, 1000).unwrap();
            for (i, id) in ids.iter().enumerate() {
                for pair in [[ids[0].clone(), id.clone()], [id.clone(), ids[0].clone()]] {
                    assert_eq!(
                        all.contains(pred, &pair),
                        i > 0 && i <= last,
                        "{pred} at {i}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn nap_requeues_then_resumes_without_repeating_extraction() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let id = Uuid::new_v4();
        enqueue_dream(storage.as_ref(), &ctx, id).await.unwrap();
        let runner = FakeRunner {
            calls: Default::default(),
            fail_once: false.into(),
        };
        let mut worker = DreamWorker::new(storage.clone(), runner, "owner");
        let first = pacing::scheduled(0, worker.run_pending(&ctx))
            .await
            .unwrap();
        assert_eq!(first.len(), 1);
        assert!(!first[0].completed);
        assert_eq!(first[0].stats.as_ref().unwrap().status, "napped");
        assert_eq!(
            load_checkpoint(storage.as_ref(), &ctx, id)
                .await
                .unwrap()
                .phase,
            DreamPhase::Spatial
        );
        let second = pacing::scheduled(0, worker.run_pending(&ctx))
            .await
            .unwrap();
        assert!(second[0].completed);
        assert_eq!(worker.runner.calls.lock().unwrap().len(), 8);
    }
    struct FakeRunner {
        calls: std::sync::Mutex<Vec<DreamPhase>>,
        fail_once: std::sync::atomic::AtomicBool,
    }

    impl DreamPhaseRunner for FakeRunner {
        fn ontology_version(&self) -> String {
            "test-v1".to_string()
        }

        fn extractor_version(&self) -> String {
            "fake-v1".to_string()
        }

        async fn run_phase(
            &self,
            _ctx: &TenantContext,
            _session_id: Uuid,
            phase: DreamPhase,
            cursor: &[u8],
            _budget: usize,
        ) -> Result<PhaseOutcome> {
            self.calls.lock().unwrap().push(phase);
            if self
                .fail_once
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                anyhow::bail!("injected phase failure");
            }
            Ok(PhaseOutcome {
                cursor: cursor.to_vec(),
                done: true,
                processed: 1,
                stats: DreamPhaseStats {
                    processed: 1,
                    ..Default::default()
                },
                embedding_gap: None,
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn long_phase_renews_until_completion_and_stops_on_lost_lease() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        storage
            .consolidation_request_upsert(&ctx, session)
            .await
            .unwrap();
        let runner = FakeRunner {
            calls: std::sync::Mutex::new(vec![]),
            fail_once: false.into(),
        };
        let mut worker = DreamWorker::new(storage.clone(), runner, "test-worker");
        worker.lease_seconds = 3;
        assert!(
            storage
                .consolidation_request_claim(
                    &ctx,
                    session,
                    "test-worker",
                    Timestamp::now() + jiff::SignedDuration::from_secs(3)
                )
                .await
                .unwrap()
        );
        worker
            .leased(
                &ctx,
                session,
                tokio::time::sleep(std::time::Duration::from_secs(5)),
            )
            .await
            .unwrap();
        assert!(
            storage.consolidation_requests.lock().await[0]
                .lease_version
                .unwrap()
                >= 5
        );
        storage.consolidation_requests.lock().await[0].lease_owner = Some("new-owner".into());
        assert!(
            worker
                .leased(&ctx, session, std::future::ready(()))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn checkpoint_round_trip_and_worker_resume() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        storage
            .consolidation_request_upsert(&ctx, session)
            .await
            .unwrap();
        let runner = FakeRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            fail_once: std::sync::atomic::AtomicBool::new(true),
        };
        let worker = DreamWorker {
            storage: Arc::clone(&storage),
            runner,
            lease_owner: "worker-a".into(),
            lease_seconds: 60,
            tick_budget: 10,
            failing: BTreeMap::new(),
        };
        // The first run fails in Scan; the checkpoint remains at Scan and the
        // request is left retryable rather than silently skipped.
        let error = worker.run_session(&ctx, session).await;
        assert!(error.is_err());
        let checkpoint = load_checkpoint(storage.as_ref(), &ctx, session)
            .await
            .unwrap();
        assert_eq!(checkpoint.phase, DreamPhase::Scan);

        let runner = FakeRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            fail_once: std::sync::atomic::AtomicBool::new(false),
        };
        let worker = DreamWorker {
            storage: Arc::clone(&storage),
            runner,
            lease_owner: "worker-b".into(),
            lease_seconds: 60,
            tick_budget: 10,
            failing: BTreeMap::new(),
        };
        let report = worker.run_session(&ctx, session).await.unwrap();
        assert!(report.completed);
        assert_eq!(report.phases_completed, 8);
        let stats = report.stats.clone().expect("completed run stats");
        assert_eq!(stats.status, "completed");
        assert!(stats.finished_at.is_some());
        assert_eq!(stats.phases.len(), 8);
        assert!(stats.totals.processed > 0);
        let runs = list_run_stats(storage.as_ref(), &ctx, 10).await.unwrap();
        assert_eq!(runs.len(), 2);
        assert!(runs.iter().any(|run| run.status == "failed"));
        assert!(runs.iter().any(|run| run.run_id == stats.run_id));
        let checkpoint = load_checkpoint(storage.as_ref(), &ctx, session)
            .await
            .unwrap();
        assert_eq!(checkpoint.phase, DreamPhase::Done);
        let calls = worker.runner.calls.lock().unwrap();
        assert_eq!(calls.len(), 8);
    }

    /// One session that cannot be dreamed must not hold up the others. Its
    /// request is queued again after the failure, so a tick that stopped at it
    /// would stop there on every later tick too.
    #[tokio::test]
    async fn a_failing_session_does_not_stop_the_tick() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        for _ in 0..70 {
            storage
                .consolidation_request_upsert(&ctx, Uuid::new_v4())
                .await
                .unwrap();
        }
        let runner = FakeRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            fail_once: std::sync::atomic::AtomicBool::new(true),
        };
        let mut worker = DreamWorker::new(Arc::clone(&storage), runner, "worker-a");

        let reports =
            tokio::time::timeout(std::time::Duration::from_secs(10), worker.run_pending(&ctx))
                .await
                .expect("pending queue larger than channel must drain")
                .unwrap();

        assert_eq!(reports.len(), 70);
        assert_eq!(reports.iter().filter(|r| r.completed).count(), 69);
        let errors: Vec<&str> = reports.iter().filter_map(|r| r.error.as_deref()).collect();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("injected phase failure"), "{errors:?}");
    }

    /// A session that keeps failing is tried less and less often, and trims
    /// the run records like a session that completes.
    #[tokio::test(start_paused = true)]
    async fn a_session_that_keeps_failing_waits_longer_each_time() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        store_runs(&storage, &ctx, RUN_STATS_RETAINED + 50).await;
        let bad = Uuid::new_v4();
        storage
            .consolidation_request_upsert(&ctx, bad)
            .await
            .unwrap();
        let runner = FakeRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            fail_once: std::sync::atomic::AtomicBool::new(false),
        };
        let mut worker = DreamWorker::new(Arc::clone(&storage), runner, "worker-a");
        let start = tokio::time::Instant::now();
        let mut tried = Vec::new();
        for _ in 0..340 {
            let fail = &worker.runner.fail_once;
            fail.store(true, std::sync::atomic::Ordering::SeqCst);
            let reports = worker.run_pending(&ctx).await.unwrap();
            if !reports.is_empty() {
                assert!(reports[0].error.is_some(), "{reports:?}");
                tried.push(start.elapsed().as_secs());
            }
            assert_eq!(worker.failing_sessions(), 1);
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        assert_eq!(tried, [0, 5, 15, 35, 75, 155, 315]);
        let runs = storage
            .entity_list_session_all_states(&ctx, stats_session_id(ctx.tenant_id))
            .await
            .unwrap();
        assert_eq!(runs.len(), RUN_STATS_RETAINED);

        // Another session does not wait for it, and one success clears it.
        let good = Uuid::new_v4();
        storage
            .consolidation_request_upsert(&ctx, good)
            .await
            .unwrap();
        let fail = &worker.runner.fail_once;
        fail.store(false, std::sync::atomic::Ordering::SeqCst);
        let reports = worker.run_pending(&ctx).await.unwrap();
        assert_eq!(reports.len(), 1, "{reports:?}");
        assert!(reports[0].completed && reports[0].session_id == good);
        tokio::time::sleep(retry::Backoff::MAX).await;
        assert!(worker.run_pending(&ctx).await.unwrap()[0].completed);
        assert_eq!(worker.failing_sessions(), 0);
    }

    /// A phase that fails during a commit-log stall must still leave its
    /// failed-run record: the stall that failed the phase also refused the
    /// record, and the statistics then showed no failed run at all.
    #[tokio::test(start_paused = true)]
    async fn a_failed_run_is_recorded_through_a_brief_write_stall() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        storage
            .consolidation_request_upsert(&ctx, session)
            .await
            .unwrap();
        let worker = DreamWorker {
            storage: Arc::clone(&storage),
            runner: FakeRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                fail_once: std::sync::atomic::AtomicBool::new(true),
            },
            lease_owner: "worker-stall".into(),
            lease_seconds: 60,
            tick_budget: 10,
            failing: BTreeMap::new(),
        };
        // Three stats writes are refused: the "running" record (logged, not
        // fatal) and the first two attempts at the failed-run record.
        storage
            .transient_entity_put_failures
            .lock()
            .await
            .insert(DREAM_RUN_STATS_TYPE.to_string(), 3);

        assert!(worker.run_session(&ctx, session).await.is_err());

        let runs = list_run_stats(storage.as_ref(), &ctx, 10).await.unwrap();
        assert!(
            runs.iter().any(|run| run.status == "failed"),
            "the failed run left no record: {runs:?}"
        );
    }

    /// A checkpoint only says how far an earlier run got. One that does not
    /// decode restarts its session, and holds up neither the poll nor the
    /// catch-up scan for the others.
    #[tokio::test]
    async fn an_undecodable_checkpoint_restarts_its_session_alone() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let sessions = [Uuid::new_v4(), Uuid::new_v4()];
        for session in sessions {
            let turn = source_turn(&ctx, session, "s1:1", "Adelaide met Paris.");
            storage.entity_put(&ctx, &turn).await.unwrap();
        }
        let db = storage.as_ref();
        save_checkpoint(db, &ctx, sessions[0], &DreamCheckpoint::default())
            .await
            .unwrap();
        let mut rows = storage.entities.lock().await;
        let id = checkpoint_entity_id(sessions[0]);
        let broken = rows.iter_mut().find(|row| row.entity_id == id).unwrap();
        broken.properties = serde_json::json!({"phase": "a phase of another build"});
        drop(rows);
        let runner = FakeRunner {
            calls: Default::default(),
            fail_once: false.into(),
        };
        let mut worker = DreamWorker::new(storage.clone(), runner, "owner");

        let found = worker.enqueue_missing(&ctx).await.unwrap();
        assert_eq!(found.enqueued, 2);
        let reports = pacing::scheduled(0, worker.run_pending(&ctx)).await;
        let reports = reports.unwrap();

        assert_eq!(reports.len(), 2);
        assert!(reports.iter().all(|r| r.error.is_none()), "{reports:?}");
        for session in sessions {
            let reached = load_checkpoint(db, &ctx, session).await.unwrap();
            assert_eq!(reached.phase, DreamPhase::Spatial);
        }
    }

    /// Whatever fails after the claim ends the run: its record says "failed"
    /// and its request waits for the next try. A checkpoint that could not be
    /// stored left the run "running" and the request leased.
    #[tokio::test(start_paused = true)]
    async fn a_checkpoint_that_cannot_be_stored_ends_the_run() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        storage
            .consolidation_request_upsert(&ctx, session)
            .await
            .unwrap();
        *storage.force_entity_put_error.lock().await =
            Some((DREAM_CHECKPOINT_TYPE.to_string(), "write refused".into()));
        let runner = FakeRunner {
            calls: Default::default(),
            fail_once: false.into(),
        };
        let worker = DreamWorker::new(storage.clone(), runner, "owner");

        let error = worker.run_session(&ctx, session).await.unwrap_err();

        assert!(format!("{error:#}").contains("write refused"), "{error:#}");
        let runs = list_run_stats(storage.as_ref(), &ctx, 10).await.unwrap();
        let states: Vec<&str> = runs.iter().map(|run| run.status.as_str()).collect();
        assert_eq!(states, ["failed"]);
        let request = storage.consolidation_request_get(&ctx, session).await;
        let request = request.unwrap().unwrap();
        assert_eq!(request.state, ConsolidationRequestState::Pending);
        assert_eq!(request.lease_owner, None);
    }

    /// A run whose lease another worker took records only itself: the request
    /// and the checkpoint are the other worker's now.
    #[tokio::test]
    async fn a_run_that_lost_its_lease_leaves_the_request_alone() {
        struct Thief(Arc<MockStorage>);
        impl DreamPhaseRunner for Thief {
            fn ontology_version(&self) -> String {
                "test-v1".into()
            }
            fn extractor_version(&self) -> String {
                "fake-v1".into()
            }
            async fn run_phase(
                &self,
                _ctx: &TenantContext,
                _session_id: Uuid,
                _phase: DreamPhase,
                _cursor: &[u8],
                _budget: usize,
            ) -> Result<PhaseOutcome> {
                let mut requests = self.0.consolidation_requests.lock().await;
                requests[0].lease_owner = Some("new-owner".into());
                Ok(PhaseOutcome::completed(1))
            }
        }
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        enqueue_dream(storage.as_ref(), &ctx, session)
            .await
            .unwrap();
        let worker = DreamWorker::new(storage.clone(), Thief(storage.clone()), "owner");

        let error = worker.run_session(&ctx, session).await.unwrap_err();

        assert!(error.is::<LostLease>(), "{error:#}");
        let request = storage.consolidation_request_get(&ctx, session).await;
        let request = request.unwrap().unwrap();
        assert_eq!(request.state, ConsolidationRequestState::Leased);
        assert_eq!(request.lease_owner.as_deref(), Some("new-owner"));
        assert_eq!(request.generation, Some(1), "it was queued again");
        let runs = list_run_stats(storage.as_ref(), &ctx, 10).await.unwrap();
        assert_eq!(runs[0].status, "failed");
    }

    /// A session the runner cannot read fails its run. It used to be read as
    /// empty, run every phase over nothing, and be checkpointed Done, so the
    /// session was never dreamed and nothing said so.
    #[tokio::test]
    async fn a_session_that_cannot_be_read_does_not_reach_done() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        storage
            .entity_put(
                &ctx,
                &source_turn(&ctx, session, "s1:1", "Adelaide met Paris."),
            )
            .await
            .unwrap();
        storage
            .consolidation_request_upsert(&ctx, session)
            .await
            .unwrap();
        storage
            .failing_session_lists
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let runner = StorageDreamRunner {
            storage: Arc::clone(&storage),
            ontology: default_ontology(),
            embedding: None,
            embedding_outage: EmbeddingOutage::default(),
            options: DreamPipelineOptions::default(),
        };
        let worker = DreamWorker::new(Arc::clone(&storage), runner, "worker-unreadable");

        let error = worker
            .run_session(&ctx, session)
            .await
            .expect_err("an unreadable session completed");
        assert!(
            format!("{error:#}").contains("could not load session"),
            "{error:#}"
        );
        let checkpoint = load_checkpoint(storage.as_ref(), &ctx, session)
            .await
            .unwrap();
        assert_ne!(checkpoint.phase, DreamPhase::Done);
        // The run that ended before its first phase is recorded failed, not
        // left "running", and the session is queued to be dreamed again.
        let runs = list_run_stats(storage.as_ref(), &ctx, 10).await.unwrap();
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(runs[0].status, "failed", "{runs:?}");
        assert!(runs[0].finished_at.is_some());
        let retry = DreamWorker::new(
            Arc::clone(&storage),
            ner_runner(&storage),
            "worker-after-unreadable",
        );
        assert!(
            retry.run_session(&ctx, session).await.unwrap().completed,
            "the unreadable session was not re-queued, or its lease was kept"
        );
    }

    /// A phase whose session read fails fails, naming the session; read as
    /// empty it would run over nothing and finish.
    #[tokio::test]
    async fn a_phase_that_cannot_read_its_session_fails() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        storage
            .entity_put(
                &ctx,
                &source_turn(&ctx, session, "s1:1", "Adelaide met Paris."),
            )
            .await
            .unwrap();
        let runner = ner_runner(&storage);
        for phase in [
            DreamPhase::Scan,
            DreamPhase::Temporal,
            DreamPhase::Spatial,
            DreamPhase::Relate,
            DreamPhase::Index,
        ] {
            storage
                .failing_session_lists
                .store(1, std::sync::atomic::Ordering::SeqCst);
            let error = runner
                .run_phase(&ctx, session, phase, &[], 100)
                .await
                .expect_err("a phase over an unreadable session finished");
            assert!(
                format!("{error:#}").contains("could not load session"),
                "{phase:?}: {error:#}"
            );
        }
    }

    #[tokio::test]
    async fn ontology_discovery_dream_preserves_source_and_quarantine() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        let source = source_turn(&ctx, session, "S:1", "A thermostat regulates temperature.");
        storage.entity_put(&ctx, &source).await.unwrap();
        storage
            .consolidation_request_upsert(&ctx, session)
            .await
            .unwrap();
        let mut runner = ner_runner(&storage);
        runner.ontology = serde_json::from_value(serde_json::json!({
            "version":"test-derived-1","entity_labels":[],"relation_labels":[],
            "discovery":{"forms":{"thermostat":["thermostat"],"regulates":["regulate"]}}
        }))
        .unwrap();
        let worker = DreamWorker::new(Arc::clone(&storage), runner, "discovery-worker");
        assert!(worker.run_session(&ctx, session).await.unwrap().completed);
        let mut found = vec![];
        for_each_session_row(storage.as_ref(), &ctx, session, |entry| {
            if entry.entity_type == "ontology_proposal" {
                found.push(entry);
            }
        })
        .await
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].state, MemoryState::Unavailable);
        let props = &found[0].properties;
        assert_eq!(props["source_entity_id"], source.entity_id.to_string());
        assert_eq!(props["candidates"][0]["predicate"], "regulate");
        assert_eq!(props["candidates"][0]["subject"], "A thermostat");
    }

    #[tokio::test]
    async fn default_runner_builds_source_pointer_indexes() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        let mut first = source_entry(session, "s1:1", "Kirsty", "8 May, 2023");
        first.tenant_id = ctx.tenant_id;
        let mut second = source_entry(session, "s2:1", "Kirsty", "24 May, 2023");
        second.tenant_id = ctx.tenant_id;
        storage.entity_put(&ctx, &first).await.unwrap();
        storage.entity_put(&ctx, &second).await.unwrap();
        storage
            .consolidation_request_upsert(&ctx, session)
            .await
            .unwrap();

        let runner = StorageDreamRunner {
            storage: Arc::clone(&storage),
            ontology: default_ontology(),
            embedding: None,
            embedding_outage: EmbeddingOutage::default(),
            options: DreamPipelineOptions::default(),
        };
        let mut worker = DreamWorker::new(Arc::clone(&storage), runner, "worker-a");
        let report = worker.run_session(&ctx, session).await.unwrap();
        assert!(report.completed);
        assert_eq!(report.phases_completed, 8);

        let speaker_id = index_id("speaker", session, "kirsty");
        let speaker = storage
            .entity_get_by_id(&ctx, session, speaker_id)
            .await
            .unwrap()
            .expect("speaker index");
        assert_eq!(speaker.state, MemoryState::Unavailable);
        let index: SpeakerIndex = serde_json::from_value(speaker.properties).unwrap();
        assert_eq!(
            index.sessions.get("session_1").unwrap(),
            &vec!["s1:1".to_string(), "s2:1".to_string()]
        );

        // New source rows that arrive after a completed dream must re-enqueue
        // the session and rebuild the index, not leave a partial `done` pass.
        let mut third = source_entry(session, "s3:1", "Kirsty", "24 May, 2023");
        third.tenant_id = ctx.tenant_id;
        storage.entity_put(&ctx, &third).await.unwrap();
        assert_eq!(worker.enqueue_missing(&ctx).await.unwrap().enqueued, 1);
        let reports = worker.run_pending(&ctx).await.unwrap();
        assert!(reports.iter().any(|report| report.completed));
        let speaker = storage
            .entity_get_by_id(&ctx, session, speaker_id)
            .await
            .unwrap()
            .expect("rebuilt speaker index");
        let index: SpeakerIndex = serde_json::from_value(speaker.properties).unwrap();
        assert_eq!(
            index.sessions.get("session_1").unwrap(),
            &vec!["s1:1".to_string(), "s2:1".to_string(), "s3:1".to_string()]
        );
        assert_eq!(index.entity_ids.len(), 3);

        // A completed, current checkpoint is not re-enqueued.
        let runner = StorageDreamRunner {
            storage: Arc::clone(&storage),
            ontology: default_ontology(),
            embedding: None,
            embedding_outage: EmbeddingOutage::default(),
            options: DreamPipelineOptions::default(),
        };
        let worker = DreamWorker::new(Arc::clone(&storage), runner, "worker-b");
        assert_eq!(worker.enqueue_missing(&ctx).await.unwrap().enqueued, 0);
    }

    #[tokio::test]
    async fn stream_preserves_order_overlap_and_links_across_pages() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        let mut runner = ner_runner(&storage);
        runner.options.chunk.max_turns = 5;
        runner.options.chunk.overlap_turns = 2;
        let mut turns = Vec::new();
        for i in (1..=73).rev() {
            let row = source_turn(
                &ctx,
                session,
                &format!("s1:{i}"),
                &format!("Message number {i}"),
            );
            turns.push(conversation_turn_from_entry(&row).unwrap());
            storage.entity_put(&ctx, &row).await.unwrap();
        }
        runner
            .run_phase(&ctx, session, DreamPhase::Index, &[], 100)
            .await
            .unwrap();
        let expected = chunk_conversation_turns(&turns, &runner.options.chunk);
        let ids: Vec<_> = expected.iter().map(|c| semantic_id(session, c)).collect();
        for (i, c) in expected.iter().enumerate() {
            let row = storage
                .document_chunk_get(&ctx, session, ids[i])
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.bm25_text, c.bm25_text);
            assert_eq!(row.prev_chunk_id, i.checked_sub(1).map(|j| ids[j]));
            assert_eq!(row.next_chunk_id, ids.get(i + 1).copied());
        }
    }

    #[tokio::test]
    async fn oversized_source_spills_without_losing_a_turn() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        let row = source_turn(&ctx, session, "s1:1", &"a".repeat(256 << 10));
        storage.entity_put(&ctx, &row).await.unwrap();
        let scratch = index_stream::Scratch::scan(storage.as_ref(), &ctx, session)
            .await
            .unwrap();
        let mut pages = scratch.pages("SELECT body FROM source");
        assert_eq!(
            pages.recv().await.unwrap().unwrap()[0].context_snippet,
            row.context_snippet
        );
        assert!(pages.recv().await.is_none());
    }

    fn source_turn(ctx: &TenantContext, session: Uuid, id: &str, text: &str) -> EntityEntry {
        let context = serde_json::json!({
            "id": id,
            "speaker": "Adelaide",
            "session_id": "session_1",
            "content": text,
            "timestamp": "2:05 pm on 8 May, 2023",
        });
        EntityEntry {
            tenant_id: ctx.tenant_id,
            entity_id: Uuid::new_v5(&Uuid::NAMESPACE_OID, id.as_bytes()),
            session_id: session,
            entity_name: id.to_string(),
            entity_type: "document".to_string(),
            context_snippet: context.to_string(),
            created_at: Timestamp::now(),
            ..Default::default()
        }
    }

    /// With the default chunk size and a 512-token-class model, every dream
    /// chunk gets a vector. The default chunk (1,800 chars) is longer than
    /// such a model accepts, so it is embedded in pieces.
    #[tokio::test]
    async fn every_dream_chunk_gets_a_vector_from_a_short_context_model() {
        let storage = MockStorage::default();
        let ctx = ctx();
        let session = Uuid::new_v4();
        let long = "Adelaide talked about the support group and the painting she made. ".repeat(8);
        let entries: Vec<EntityEntry> = (1..=12)
            .map(|i| source_turn(&ctx, session, &format!("s1:{i}"), &long))
            .collect();
        // Accepts at most 600 chars, like a 512-token model on English text.
        let (base_url, _) = crate::embedding::tests::spawn_context_limited_server(600, 256);
        let client = EmbeddingClient::new(&crate::config::EmbeddingConfig {
            ollama_base_url: base_url,
            dimensions: 2,
            ..crate::config::EmbeddingConfig::default()
        });

        let written = index_stream::chunk_entries(
            &storage,
            &ctx,
            session,
            &entries,
            &mut DreamEmbedder::new(Some(&client), &EmbeddingOutage::default()),
            &DreamPipelineOptions::default(),
        )
        .await
        .unwrap();

        assert!(written >= 2);
        let chunks = storage
            .document_chunk_search_bm25(&ctx, session, "adelaide", 100)
            .await
            .unwrap();
        assert_eq!(chunks.len(), written);
        assert!(
            chunks.iter().all(|chunk| chunk.chunk_embedding.is_some()),
            "a dream chunk was stored without a vector"
        );
    }

    fn unreachable_client() -> EmbeddingClient {
        // Nothing listens on port 1: every embedding request fails.
        EmbeddingClient::new(&crate::config::EmbeddingConfig {
            provider: "llamacpp".into(),
            base_url: "http://127.0.0.1:1".into(),
            dimensions: 2,
            ..crate::config::EmbeddingConfig::default()
        })
    }

    fn embedding_worker(
        storage: &Arc<MockStorage>,
        client: EmbeddingClient,
        owner: &str,
    ) -> DreamWorker<MockStorage, StorageDreamRunner<MockStorage>> {
        let runner = StorageDreamRunner {
            storage: Arc::clone(storage),
            ontology: default_ontology(),
            embedding: Some(client),
            embedding_outage: EmbeddingOutage::default(),
            options: DreamPipelineOptions::default(),
        };
        DreamWorker::new(Arc::clone(storage), runner, owner)
    }

    /// With no embedding server a dream completes, its chunks answer word
    /// search, the run says what is missing, and nothing is queued again
    /// until the server answers. Then a new worker, as after a restart,
    /// fills in the vectors.
    #[tokio::test]
    async fn a_dream_without_its_embedding_server_completes_and_recovers() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        for (id, text) in [
            ("s1:1", "Adelaide met Matilda in Paris."),
            ("s1:2", "Matilda and Adelaide visited Paris again."),
        ] {
            storage
                .entity_put(&ctx, &source_turn(&ctx, session, id, text))
                .await
                .unwrap();
        }
        storage
            .consolidation_request_upsert(&ctx, session)
            .await
            .unwrap();

        let mut worker = embedding_worker(&storage, unreachable_client(), "worker-no-embeddings");
        let reports = worker.run_pending(&ctx).await.unwrap();
        assert_eq!(reports.len(), 1);
        assert!(reports[0].completed, "{reports:?}");
        assert_eq!(reports[0].error, None);
        assert!(reports[0].embedding_pending);
        let run = &list_run_stats(storage.as_ref(), &ctx, 10).await.unwrap()[0];
        assert_eq!(run.status, "completed");
        assert!(
            run.degraded
                .as_deref()
                .is_some_and(|reason| reason.contains("index: ")),
            "{run:?}"
        );
        let chunks = || async {
            storage
                .document_chunk_search_bm25(&ctx, session, "adelaide", 100)
                .await
                .unwrap()
        };
        let lexical = chunks().await;
        assert!(!lexical.is_empty());
        assert!(lexical.iter().all(|chunk| chunk.chunk_embedding.is_none()));

        assert_eq!(
            worker.enqueue_missing(&ctx).await.unwrap(),
            CatchUpReport {
                enqueued: 0,
                awaiting_embeddings: 1,
                leased: 0
            }
        );
        assert!(worker.run_pending(&ctx).await.unwrap().is_empty());

        let (base_url, _) = crate::embedding::tests::spawn_context_limited_server(10_000, 512);
        let live = EmbeddingClient::new(&crate::config::EmbeddingConfig {
            ollama_base_url: base_url,
            dimensions: 2,
            ..crate::config::EmbeddingConfig::default()
        });
        let mut worker = embedding_worker(&storage, live, "worker-embeddings-back");
        assert_eq!(worker.enqueue_missing(&ctx).await.unwrap().enqueued, 1);
        let reports = worker.run_pending(&ctx).await.unwrap();
        assert!(
            reports[0].completed && !reports[0].embedding_pending,
            "{reports:?}"
        );
        assert_eq!(reports[0].stats.as_ref().unwrap().degraded, None);
        assert!(
            chunks()
                .await
                .iter()
                .all(|chunk| chunk.chunk_embedding.is_some())
        );
        assert_eq!(
            worker.enqueue_missing(&ctx).await.unwrap(),
            CatchUpReport::default()
        );
    }

    /// A worker that was killed in the middle of a session keeps its lease.
    /// The pending list leaves such a session out, so the scan has to say it.
    #[tokio::test]
    async fn the_scan_counts_sessions_another_worker_holds() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        let turn = source_turn(&ctx, session, "s1:1", "Adelaide met Paris.");
        storage.entity_put(&ctx, &turn).await.unwrap();
        let mut worker = DreamWorker::new(
            Arc::clone(&storage),
            StorageDreamRunner {
                storage: Arc::clone(&storage),
                ontology: default_ontology(),
                embedding: None,
                embedding_outage: EmbeddingOutage::default(),
                options: DreamPipelineOptions::default(),
            },
            "worker-new",
        );
        assert_eq!(worker.enqueue_missing(&ctx).await.unwrap().leased, 0);
        for (seconds, leased) in [(300, 1), (-300, 0)] {
            let until = jiff::Timestamp::now() + jiff::Span::new().seconds(seconds);
            if leased == 1 {
                let claimed = storage
                    .consolidation_request_claim(&ctx, session, "worker-stopped", until)
                    .await;
                assert!(claimed.unwrap());
                assert!(worker.run_pending(&ctx).await.unwrap().is_empty());
            } else {
                let renewed = storage
                    .consolidation_request_renew(&ctx, session, "worker-stopped", until)
                    .await;
                assert!(renewed.unwrap());
            }
            let found = worker.enqueue_missing(&ctx).await.unwrap();
            assert_eq!((found.enqueued, found.leased), (1, leased));
        }
        assert!(worker.run_pending(&ctx).await.unwrap()[0].completed);
    }

    /// Dreaming a session again during an outage keeps the vectors its
    /// unchanged chunks already have, and drops one whose text changed.
    #[tokio::test]
    async fn an_outage_keeps_the_vectors_of_unchanged_chunks() {
        let storage = MockStorage::default();
        let ctx = ctx();
        let session = Uuid::new_v4();
        let mut entries = vec![source_turn(&ctx, session, "s1:1", "Adelaide met Paris.")];
        let options = DreamPipelineOptions::default();
        let (base_url, _) = crate::embedding::tests::spawn_context_limited_server(10_000, 64);
        let live = EmbeddingClient::new(&crate::config::EmbeddingConfig {
            ollama_base_url: base_url,
            dimensions: 2,
            ..crate::config::EmbeddingConfig::default()
        });
        let dead = unreachable_client();
        for (client, text, vector) in [
            (&live, "Adelaide met Paris.", true),
            (&dead, "Adelaide met Paris.", true),
            (&dead, "Adelaide left Paris.", false),
        ] {
            entries[0] = EntityEntry {
                entity_id: entries[0].entity_id,
                ..source_turn(&ctx, session, "s1:1", text)
            };
            let outage = EmbeddingOutage::default();
            let mut embedder = DreamEmbedder::new(Some(client), &outage);
            index_stream::chunk_entries(&storage, &ctx, session, &entries, &mut embedder, &options)
                .await
                .unwrap();
            let chunks = storage
                .document_chunk_search_bm25(&ctx, session, "adelaide", 10)
                .await
                .unwrap();
            assert_eq!(chunks.len(), 1);
            assert_eq!(chunks[0].chunk_embedding.is_some(), vector, "{text}");
        }
    }

    /// A checkpoint written before `embedding_pending` existed still loads.
    #[test]
    fn a_checkpoint_from_an_older_build_is_not_waiting_for_embeddings() {
        let mut stored = serde_json::to_value(DreamCheckpoint {
            embedding_pending: true,
            ..DreamCheckpoint::default()
        })
        .unwrap();
        stored.as_object_mut().unwrap().remove("embedding_pending");
        let checkpoint: DreamCheckpoint = serde_json::from_value(stored).unwrap();
        assert!(!checkpoint.embedding_pending);
    }

    fn chunk_options(max_chars: usize, max_turns: usize) -> DreamPipelineOptions {
        DreamPipelineOptions {
            chunk: ConversationChunkConfig {
                max_chars,
                overlap_turns: 1,
                time_gap_seconds: 1800,
                max_turns,
            },
            ..DreamPipelineOptions::default()
        }
    }

    /// Every chunk a run reports is a stored row: none is overwritten by a
    /// later chunk that shared its key.
    #[tokio::test]
    async fn every_written_chunk_is_its_own_row() {
        let storage = MockStorage::default();
        let ctx = ctx();
        let session = Uuid::new_v4();
        let long = "Adelaide painted the lake at dawn again. ".repeat(5);
        let entries = vec![
            source_turn(&ctx, session, "s1:1", &"Adelaide met Matilda. ".repeat(2)),
            source_turn(&ctx, session, "s1:2", &"Matilda said hello. ".repeat(2)),
            source_turn(&ctx, session, "s1:3", &long),
            source_turn(&ctx, session, "s1:4", &long),
        ];

        let written = index_stream::chunk_entries(
            &storage,
            &ctx,
            session,
            &entries,
            &mut DreamEmbedder::new(None, &EmbeddingOutage::default()),
            &chunk_options(200, 24),
        )
        .await
        .unwrap();

        assert!(written >= 3, "{written}");
        assert_eq!(
            storage
                .document_chunk_count(&ctx, Some(session))
                .await
                .unwrap(),
            written
        );
    }

    /// A rerun that draws different boundaries leaves only its own chunks:
    /// the previous run's chunks that it did not rewrite are removed, so
    /// search never returns a chunk whose text no longer matches its sources.
    #[tokio::test]
    async fn a_rerun_removes_the_chunks_it_no_longer_draws() {
        let storage = MockStorage::default();
        let ctx = ctx();
        let session = Uuid::new_v4();
        let entries: Vec<EntityEntry> = (1..=6)
            .map(|i| source_turn(&ctx, session, &format!("s1:{i}"), "Adelaide met Paris."))
            .collect();

        let first = index_stream::chunk_entries(
            &storage,
            &ctx,
            session,
            &entries,
            &mut DreamEmbedder::new(None, &EmbeddingOutage::default()),
            &chunk_options(1_800, 1),
        )
        .await
        .unwrap();
        let second = index_stream::chunk_entries(
            &storage,
            &ctx,
            session,
            &entries,
            &mut DreamEmbedder::new(None, &EmbeddingOutage::default()),
            &chunk_options(1_800, 24),
        )
        .await
        .unwrap();

        assert!(first > second, "first {first}, second {second}");
        assert_eq!(
            storage
                .document_chunk_count(&ctx, Some(session))
                .await
                .unwrap(),
            second
        );
    }

    #[tokio::test]
    async fn streaming_links_cross_every_tile_and_stay_limited_per_name() {
        let storage = MockStorage::default();
        let ctx = ctx();
        let session = Uuid::new_v4();
        let count = 260;
        // 47 identical rows would have a link for each of 1,081 pairs. The
        // other candidates are orthogonal, including across tile boundaries.
        for i in 0..count {
            let mut vector = vec![0.0f32; count];
            vector[if i >= count - 47 { count - 1 } else { i }] = 1.0;
            storage
                .entity_put(
                    &ctx,
                    &EntityEntry {
                        tenant_id: ctx.tenant_id,
                        entity_id: Uuid::new_v4(),
                        session_id: session,
                        entity_name: format!("entity {i}"),
                        entity_type: "person".into(),
                        context_snippet: format!("entity {i}"),
                        properties: serde_json::json!({"extraction_derived": true}),
                        entity_embedding: Some(vector),
                        state: MemoryState::Unavailable,
                        created_at: Timestamp::now(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        // Never called: every entity has a vector.
        let client = EmbeddingClient::new(&crate::config::EmbeddingConfig {
            provider: "llamacpp".into(),
            base_url: "http://127.0.0.1:1".into(),
            dimensions: 2,
            ..crate::config::EmbeddingConfig::default()
        });
        let written = write_embedding_links(
            &storage,
            &ctx,
            session,
            &mut DreamEmbedder::new(Some(&client), &EmbeddingOutage::default()),
        )
        .await
        .unwrap();

        assert_eq!(written, 47 * 8 - 36);
        let edges = storage
            .typed_edge_list_session(&ctx, session)
            .await
            .unwrap();
        assert_eq!(edges.len(), written);
        assert!(
            edges
                .iter()
                .all(|e| e.src_id < e.dst_id && e.edge_type == "related_to")
        );
    }

    /// Run the Relate phase over what is stored and count the links it wrote.
    async fn source_links(storage: &MockStorage, ctx: &TenantContext, session: Uuid) -> usize {
        lifecycle_stream::run(storage, ctx, session, DreamPhase::Relate)
            .await
            .unwrap()
            .1
    }

    #[tokio::test]
    async fn author_only_mentions_do_not_make_a_clique_but_named_mentions_still_link() {
        let storage = MockStorage::default();
        let ctx = ctx();
        let session = Uuid::new_v4();
        let person =
            crate::entity_extraction::canonical_proposal_id(ctx.tenant_id, "Alice", "person");
        for (i, speaker, text) in [
            (1, "Alice", "A beach"),
            (2, "Alice", "A city"),
            (3, "Bob", "Call Alice"),
            (4, "Alice", "My name is Alice"),
        ] {
            let mut e = source_entry(session, &i.to_string(), speaker, "1970-01-01T00:00:01Z");
            e.tenant_id = ctx.tenant_id;
            e.entity_id = Uuid::from_u128(i);
            e.context_snippet = serde_json::json!({"speaker":speaker,"content":text}).to_string();
            storage.entity_put(&ctx, &e).await.unwrap();
            crate::graph_write::create_typed_edge(
                &storage,
                &ctx,
                session,
                e.entity_id,
                "mentions",
                person,
                1.,
                None,
            )
            .await
            .unwrap();
        }
        assert_eq!(source_links(&storage, &ctx, session).await, 1);
        let edges = storage
            .typed_edge_list_session(&ctx, session)
            .await
            .unwrap();
        assert_eq!(
            edges.iter().filter(|e| e.edge_type == "mentions").count(),
            4
        );
        assert!(edges.iter().any(|e| e.edge_type == "co_occurs"
            && e.src_id.as_u128() == 3
            && e.dst_id.as_u128() == 4));
    }

    #[tokio::test]
    async fn streaming_links_join_every_source_of_a_hub() {
        let storage = MockStorage::default();
        let ctx = ctx();
        let session = Uuid::new_v4();
        let hub = Uuid::new_v4();
        for i in 1..=66 {
            crate::graph_write::create_typed_edge(
                &storage,
                &ctx,
                session,
                Uuid::from_u128(i),
                "mentions",
                hub,
                1.,
                None,
            )
            .await
            .unwrap();
        }
        assert_eq!(source_links(&storage, &ctx, session).await, 66 * 8 - 36);
    }

    /// A full dream with an embedder links similar extracted entities.
    ///
    /// The Relate stage listed candidates with `entity_list_session`, which
    /// hides `Unavailable` rows, and extraction stores every entity it
    /// derives as `Unavailable` until it is promoted. So the stage found no
    /// candidates and wrote nothing, on every run.
    #[tokio::test]
    async fn a_dream_with_an_embedder_links_its_extracted_entities() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        for (id, text) in [
            ("s1:1", "Adelaide met Matilda in Paris."),
            ("s1:2", "Matilda and Adelaide visited Paris again."),
        ] {
            storage
                .entity_put(&ctx, &source_turn(&ctx, session, id, text))
                .await
                .unwrap();
        }
        storage
            .consolidation_request_upsert(&ctx, session)
            .await
            .unwrap();
        // Every input embeds to the same vector, so every pair is similar.
        let (base_url, _) = crate::embedding::tests::spawn_context_limited_server(10_000, 512);
        let embedding = EmbeddingClient::new(&crate::config::EmbeddingConfig {
            ollama_base_url: base_url,
            dimensions: 2,
            ..crate::config::EmbeddingConfig::default()
        });
        let runner = StorageDreamRunner {
            storage: Arc::clone(&storage),
            ontology: default_ontology(),
            embedding: Some(embedding),
            embedding_outage: EmbeddingOutage::default(),
            options: DreamPipelineOptions::default(),
        };
        let worker = DreamWorker::new(Arc::clone(&storage), runner, "worker-embed-links");
        let report = worker.run_session(&ctx, session).await.unwrap();
        assert!(report.completed, "{report:?}");

        let edges = storage
            .typed_edge_list_session(&ctx, session)
            .await
            .unwrap();
        assert!(
            edges.iter().any(|edge| edge.edge_type == "related_to"
                && edge
                    .metadata
                    .as_deref()
                    .is_some_and(|m| m.contains("embedding_similarity"))),
            "no embedding link among {:?}",
            edges.iter().map(|e| &e.edge_type).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn dream_builds_semantic_chunks_and_datalog_links() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        let make_source = |id: &str, speaker: &str, text: &str| {
            let context = serde_json::json!({
                "id": id,
                "speaker": speaker,
                "session_id": "session_1",
                "content": text,
                "timestamp": "2:05 pm on 8 May, 2023",
            });
            EntityEntry {
                tenant_id: ctx.tenant_id,
                entity_id: Uuid::new_v5(&Uuid::NAMESPACE_OID, id.as_bytes()),
                session_id: session,
                entity_name: id.to_string(),
                entity_type: "document".to_string(),
                context_snippet: context.to_string(),
                created_at: Timestamp::now(),
                ..Default::default()
            }
        };
        let first = make_source("s1:1", "Adelaide", "Adelaide met Paris.");
        let second = make_source("s1:2", "Adelaide", "Adelaide visited Paris again.");
        storage.entity_put(&ctx, &first).await.unwrap();
        storage.entity_put(&ctx, &second).await.unwrap();
        storage
            .consolidation_request_upsert(&ctx, session)
            .await
            .unwrap();

        let runner = StorageDreamRunner {
            storage: Arc::clone(&storage),
            ontology: default_ontology(),
            embedding: None,
            embedding_outage: EmbeddingOutage::default(),
            options: DreamPipelineOptions {
                chunk: ConversationChunkConfig {
                    max_turns: 1,
                    ..ConversationChunkConfig::default()
                },
                ..DreamPipelineOptions::default()
            },
        };
        let worker = DreamWorker::new(Arc::clone(&storage), runner, "worker-links");
        let report = worker.run_session(&ctx, session).await.unwrap();
        assert!(report.completed);

        let edges = storage
            .typed_edge_list_session(&ctx, session)
            .await
            .unwrap();
        assert!(edges.iter().any(|edge| edge.edge_type == "mentions"));
        assert!(edges.iter().any(|edge| edge.edge_type == "co_occurs"));
        assert!(
            storage
                .document_chunk_count(&ctx, Some(session))
                .await
                .unwrap()
                >= 2
        );
        let chunks = storage
            .document_chunk_search_bm25(&ctx, session, "paris", 10)
            .await
            .unwrap();
        assert!(
            chunks
                .iter()
                .any(|chunk| chunk.content.contains("source_message_ids"))
        );
    }

    #[tokio::test]
    async fn spatial_and_relation_indexes_are_queryable_by_name() {
        let storage = MockStorage::default();
        let ctx = ctx();
        let session = Uuid::new_v4();
        let source = source_entry(session, "s1:1", "Kirsty", "8 May, 2023");
        let assertion = FactAssertion {
            assertion_id: Uuid::new_v4(),
            subject: "Kirsty".into(),
            predicate: "located_at".into(),
            object: "Paris".into(),
            qualifier: None,
            polarity: crate::knowledge_lifecycle::Polarity::Affirmed,
            created_at: Timestamp::now(),
            valid_at: Timestamp::now(),
            invalid_at: None,
            expired_at: None,
            source_ids: vec![source.entity_id.to_string()],
            confidence: 0.9,
            uncertainty_set_id: None,
        };
        let mut later = assertion.clone();
        later.assertion_id = Uuid::new_v4();
        later.valid_at = Timestamp::from_second(200).unwrap();
        for entry in [&assertion, &later] {
            storage
                .entity_put(&ctx, &entry.to_entity_entry(ctx.tenant_id, session))
                .await
                .unwrap();
        }
        for phase in [DreamPhase::Spatial, DreamPhase::Relate] {
            let (indexes, _) = lifecycle_stream::run(&storage, &ctx, session, phase)
                .await
                .unwrap();
            assert_eq!(indexes, 1, "{phase:?}");
        }
        let spatial = load_spatial_indexes(&storage, &ctx, session, &["paris".to_string()])
            .await
            .unwrap();
        assert_eq!(spatial.len(), 1);
        assert_eq!(spatial[0].entity_ids, vec![source.entity_id]);
        let relations = load_relation_indexes(&storage, &ctx, session, &["kirsty".to_string()])
            .await
            .unwrap();
        assert_eq!(relations.len(), 1);
        assert_eq!(relations[0].entity_ids, vec![source.entity_id]);
    }

    #[tokio::test]
    async fn route_policy_learns_from_feedback_and_is_shadow_read() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        let trace_id = Uuid::new_v4();
        storage
            .trace_put(
                &ctx,
                &crate::types::RetrievalTrace {
                    tenant_id: ctx.tenant_id,
                    session_id: session,
                    trace_id,
                    query: "where did emil travel?".into(),
                    source_counts: BTreeMap::from([("document_ann".to_string(), 3)]),
                    result_ids: vec![Uuid::new_v4()],
                    created_at: Timestamp::now(),
                },
            )
            .await
            .unwrap();
        storage
            .feedback_put(
                &ctx,
                &crate::types::FeedbackOutcome {
                    tenant_id: ctx.tenant_id,
                    session_id: session,
                    query_id: trace_id,
                    program_type: "retrieval".into(),
                    task_complexity: "simple".into(),
                    succeeded: true,
                    latency_ms: 12,
                    token_cost: 0,
                    created_at: Timestamp::now(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            write_route_policy(storage.as_ref(), &ctx, session)
                .await
                .unwrap(),
            1
        );
        let policy = load_route_policy(storage.as_ref(), &ctx, session)
            .await
            .unwrap()
            .expect("route policy");
        assert_eq!(
            policy.route_hint(crate::entity_multihop::QueryShape::Spatial),
            Some("semantic_chunks")
        );
    }

    /// A feedback read that fails fails the policy. It used to read as "no
    /// feedback", which learned every route as never succeeding and wrote
    /// that policy over the good one.
    #[tokio::test]
    async fn route_policy_fails_when_its_feedback_cannot_be_read() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        storage
            .trace_put(
                &ctx,
                &crate::types::RetrievalTrace {
                    tenant_id: ctx.tenant_id,
                    session_id: session,
                    trace_id: Uuid::new_v4(),
                    query: "where did emil travel?".into(),
                    source_counts: BTreeMap::from([("document_ann".to_string(), 3)]),
                    result_ids: vec![Uuid::new_v4()],
                    created_at: Timestamp::now(),
                },
            )
            .await
            .unwrap();
        storage
            .failing_feedback_reads
            .store(1, std::sync::atomic::Ordering::SeqCst);

        let error = write_route_policy(storage.as_ref(), &ctx, session)
            .await
            .expect_err("a policy was learned without its feedback");
        assert!(format!("{error:#}").contains("feedback"), "{error:#}");
        assert!(
            load_route_policy(storage.as_ref(), &ctx, session)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// The catch-up scan runs on the first poll and then once per interval,
    /// not every poll; a failed scan stays due. A scan reads the whole tenant.
    #[tokio::test(start_paused = true)]
    async fn the_catch_up_scan_runs_once_per_interval() {
        let mut schedule = CatchUpSchedule::new(std::time::Duration::from_secs(3_600));
        let start = tokio::time::Instant::now();
        assert!(schedule.is_due(start));
        // A failed scan is due again soon, not on every poll.
        schedule.record_failure(start);
        assert!(!schedule.is_due(start + std::time::Duration::from_secs(4)));
        assert!(schedule.is_due(start + std::time::Duration::from_secs(5)));
        schedule.record_success(start + std::time::Duration::from_secs(5));
        assert!(!schedule.is_due(start + std::time::Duration::from_secs(10)));
        assert!(!schedule.is_due(start + std::time::Duration::from_secs(3_604)));
        assert!(schedule.is_due(start + std::time::Duration::from_secs(3_605)));
    }

    /// Run records are trimmed to the newest `keep`, or the partition would
    /// grow a row per run forever.
    #[tokio::test]
    async fn run_stats_keep_only_the_newest() {
        let storage = MockStorage::default();
        let ctx = ctx();
        store_runs(&storage, &ctx, 12).await;

        assert_eq!(prune_run_stats(&storage, &ctx, 5).await.unwrap(), 7);

        let runs = list_run_stats(&storage, &ctx, 100).await.unwrap();
        let kept: Vec<Uuid> = runs.iter().map(|run| run.run_id).collect();
        let newest: Vec<Uuid> = (8..=12u128).rev().map(Uuid::from_u128).collect();
        assert_eq!(kept, newest);
        assert_eq!(prune_run_stats(&storage, &ctx, 5).await.unwrap(), 0);
    }

    fn ner_runner(storage: &Arc<MockStorage>) -> StorageDreamRunner<MockStorage> {
        StorageDreamRunner {
            storage: Arc::clone(storage),
            ontology: default_ontology(),
            embedding: None,
            embedding_outage: EmbeddingOutage::default(),
            options: DreamPipelineOptions::default(),
        }
    }

    /// Dream one stored turn with an extraction server at `url`.
    async fn dream_with_extractor(
        storage: &Arc<MockStorage>,
        ctx: &TenantContext,
        session: Uuid,
        url: &str,
    ) -> Result<DreamRunReport> {
        let config = crate::models::ModelsConfig {
            extractor: crate::models::EndpointConfig {
                base_url: url.into(),
                model: "m".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let models = Arc::new(crate::models::Models::from_config(&config).unwrap());
        storage.consolidation_request_upsert(ctx, session).await?;
        let worker = DreamWorker::new(Arc::clone(storage), ner_runner(storage), "extractor");
        crate::models::scoped(models, worker.run_session(ctx, session)).await
    }

    async fn turn_evidence(storage: &MockStorage, ctx: &TenantContext, session: Uuid) -> usize {
        let rows = storage
            .entity_list_session_all_states(ctx, session)
            .await
            .unwrap();
        rows.iter()
            .filter(|row| row.entity_type == "dream_turn_evidence")
            .count()
    }

    /// An extraction server that is down leaves no evidence and a run that
    /// says so. The same session gets its evidence once the server answers.
    #[tokio::test]
    async fn an_extraction_outage_is_recorded_and_the_session_dreamed_again() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        let turn = source_turn(&ctx, session, "s1:1", "Adelaide owns a bike.");
        storage.entity_put(&ctx, &turn).await.unwrap();

        let down = crate::models::Stub::closed_port().await;
        let outcome = dream_with_extractor(&storage, &ctx, session, &down).await;
        assert!(
            !outcome.is_ok_and(|report| report.completed && report.error.is_none()),
            "a dream without its extraction server passed as complete"
        );
        assert_eq!(turn_evidence(&storage, &ctx, session).await, 0);
        let runs = list_run_stats(storage.as_ref(), &ctx, 10).await.unwrap();
        assert!(!runs.is_empty(), "the outage left no run record");
        assert!(runs.iter().all(|run| run.status != "completed"), "{runs:?}");

        let stub =
            crate::models::Stub::json(serde_json::json!({"entities":[],"relations":[]})).await;
        let report = dream_with_extractor(&storage, &ctx, session, &stub.url)
            .await
            .unwrap();
        assert!(report.completed, "{report:?}");
        assert_eq!(turn_evidence(&storage, &ctx, session).await, 1);
        let seen = stub.seen();
        assert_eq!(seen[0].path, "/v1/ner");
        assert_eq!(seen[0].body["text"], "Adelaide owns a bike.");
    }

    /// `[models.extractor]` is the only switch: without an ontology file, Dream
    /// still stores what a relation tagger read as a claim, and a model's
    /// guess as a hint.
    #[tokio::test]
    async fn an_extraction_server_alone_gives_claims_and_hints() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        for (id, text) in [
            ("s1:1", "I own a bike."),
            ("s1:2", "I repaired a boat."),
            ("s1:3", "I repaired a kite."),
            ("s1:4", "I didn't repair a kite."),
        ] {
            let turn = source_turn(&ctx, session, id, text);
            storage.entity_put(&ctx, &turn).await.unwrap();
        }
        let stub = crate::models::Stub::start(|request| {
            let text = request.body["text"].as_str().unwrap();
            let asked = &request.body["relations"][0]["name"];
            let filler = |name: &str, role: &str, words: &str, source: &str| {
                let start = text.find(words).unwrap();
                serde_json::json!({"name":name,"slot":0,"role":role,"text":words,"score":1.0,
                    "start":start,"end":start + words.len(),"source":source})
            };
            let mut relations = Vec::new();
            for (verb, object, source) in [
                ("own", "a bike", "tagger"),
                ("repaired", "a boat", "gliner"),
                ("repaired", "a kite", "tagger"),
            ] {
                if asked == "action" && text.ends_with(&format!("I {verb} {object}.")) {
                    relations = vec![
                        filler("action", "who performed the action", "I", source),
                        filler("action", "action verb", verb, source),
                        filler("action", "object affected by the action", object, source),
                    ];
                }
            }
            if asked == "owns" && text.contains("own a bike") {
                relations = vec![
                    filler("owns", "head", "I", "gliner"),
                    filler("owns", "tail", "bike", "gliner"),
                ];
            }
            crate::models::Answer::Json(serde_json::json!({"entities":[],"relations":relations}))
        })
        .await;
        let report = dream_with_extractor(&storage, &ctx, session, &stub.url)
            .await
            .unwrap();
        assert!(report.completed, "{report:?}");

        let mut facts = crate::types::FactSet::new();
        crate::ontology_reasoning::caller_facts(storage.as_ref(), &ctx, session, &mut facts)
            .await
            .unwrap();
        let claim = |predicate: &str, object: &str| {
            let words = ["adelaide", predicate, object];
            facts.contains(
                "ontology_relation",
                &words.map(|word| crate::types::Term::ConstStr(word.into())),
            )
        };
        assert!(claim("own", "bike"), "{facts:?}");
        assert!(!claim("repaired", "boat"), "a model's guess became a claim");
        assert!(!claim("repaired", "kite"), "a denied statement was kept");
        let hint = facts
            .get("ontology_evidence")
            .into_iter()
            .flatten()
            .any(|row| row[1] == crate::types::Term::ConstStr("ev:proposal:owns".into()));
        assert!(hint, "{facts:?}");
    }

    async fn mentions_from(
        storage: &MockStorage,
        ctx: &TenantContext,
        session: Uuid,
        src: Uuid,
    ) -> usize {
        storage
            .typed_edge_list_session(ctx, session)
            .await
            .unwrap()
            .iter()
            .filter(|edge| edge.edge_type == "mentions" && edge.src_id == src)
            .count()
    }

    /// Extract examines at most the tick budget per slice and stays open
    /// until the session is exhausted. It used to raise the budget to the
    /// whole session.
    #[tokio::test]
    async fn extract_works_in_budgeted_slices() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        let turns: Vec<EntityEntry> = (1..=5)
            .map(|i| {
                source_turn(
                    &ctx,
                    session,
                    &format!("s1:{i}"),
                    "Adelaide met Matilda in Paris.",
                )
            })
            .collect();
        for turn in &turns {
            storage.entity_put(&ctx, turn).await.unwrap();
        }
        let runner = ner_runner(&storage);

        let first = runner
            .run_phase(&ctx, session, DreamPhase::Extract, &[], 2)
            .await
            .unwrap();
        assert!(!first.done, "a 2-row slice finished a 5-row session");
        assert!(!first.cursor.is_empty());
        let mut cursor = first.cursor;
        let mut slices = 1;
        loop {
            let next = runner
                .run_phase(&ctx, session, DreamPhase::Extract, &cursor, 2)
                .await
                .unwrap();
            slices += 1;
            assert!(slices <= 5, "Extract did not converge");
            if next.done {
                break;
            }
            cursor = next.cursor;
        }
        assert_eq!(slices, 3);
        for turn in &turns {
            assert!(mentions_from(&storage, &ctx, session, turn.entity_id).await > 0);
        }
    }

    /// A turn written after a dream is extracted by the next dream even when
    /// it sorts before the previous run's cursor in the partition (CQL orders
    /// a session by entity id, so a new turn lands anywhere). The cursor
    /// counts rows; resuming it skipped the new turn forever.
    #[tokio::test]
    async fn a_turn_added_before_the_old_cursor_is_extracted_by_the_next_dream() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        for i in 1..=3 {
            storage
                .entity_put(
                    &ctx,
                    &source_turn(
                        &ctx,
                        session,
                        &format!("s1:{i}"),
                        "Adelaide met Matilda in Paris.",
                    ),
                )
                .await
                .unwrap();
        }
        storage
            .consolidation_request_upsert(&ctx, session)
            .await
            .unwrap();
        let worker = DreamWorker::new(Arc::clone(&storage), ner_runner(&storage), "worker-first");
        assert!(worker.run_session(&ctx, session).await.unwrap().completed);

        let late = source_turn(&ctx, session, "s1:0", "Kirsty visited Rome with Emil.");
        storage.entities.lock().await.insert(0, late.clone());
        storage
            .consolidation_request_upsert(&ctx, session)
            .await
            .unwrap();
        let worker = DreamWorker::new(Arc::clone(&storage), ner_runner(&storage), "worker-second");
        assert!(worker.run_session(&ctx, session).await.unwrap().completed);

        assert!(
            mentions_from(&storage, &ctx, session, late.entity_id).await > 0,
            "the late turn was never extracted"
        );
    }

    /// Upgrade: a session extracted by a build before canonical ids holds
    /// per-source entity rows. A dream under this build marks each one
    /// superseded by its canonical id and keeps it quarantined, so it is not
    /// a duplicate beside the canonical row. The fixture
    /// is the row exactly as 0.8.5's `ensure_endpoint_entity` wrote it.
    #[tokio::test]
    async fn a_dream_after_upgrade_retires_legacy_extracted_entities() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        let source = source_turn(&ctx, session, "s1:1", "Adelaide met Paris.");
        storage.entity_put(&ctx, &source).await.unwrap();
        let legacy_id =
            crate::entity_extraction::legacy_proposal_id(source.entity_id, "Paris", "concept");
        storage
            .entity_put(
                &ctx,
                &EntityEntry {
                    tenant_id: ctx.tenant_id,
                    entity_id: legacy_id,
                    session_id: session,
                    entity_name: "Paris".into(),
                    entity_type: "concept".into(),
                    context_snippet: source.context_snippet.clone(),
                    state: MemoryState::Unavailable,
                    created_at: source.created_at,
                    properties: serde_json::json!({
                        "source_entity_id": source.entity_id,
                        "proposal": true,
                        "extraction_derived": true,
                        "extractor_version": "",
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        storage
            .entity_update_state(&ctx, session, legacy_id, MemoryState::Unavailable)
            .await
            .unwrap();
        storage
            .consolidation_request_upsert(&ctx, session)
            .await
            .unwrap();
        let runner = StorageDreamRunner {
            storage: Arc::clone(&storage),
            ontology: default_ontology(),
            embedding: None,
            embedding_outage: EmbeddingOutage::default(),
            options: DreamPipelineOptions::default(),
        };
        let worker = DreamWorker::new(Arc::clone(&storage), runner, "worker-upgrade");
        assert!(worker.run_session(&ctx, session).await.unwrap().completed);

        let legacy = storage
            .entity_get_by_id(&ctx, session, legacy_id)
            .await
            .unwrap()
            .expect("the legacy row is kept, not deleted");
        let canonical =
            crate::entity_extraction::canonical_proposal_id(ctx.tenant_id, "Paris", "concept");
        assert_eq!(
            legacy.properties.get(SUPERSEDED_BY),
            Some(&serde_json::json!(canonical))
        );
        assert_eq!(legacy.state, MemoryState::Unavailable);
    }

    /// Only the old formula marks a row legacy: canonical entities and dream
    /// places, which carry `source_entity_id` too, are never retired.
    #[tokio::test]
    async fn current_extracted_rows_are_never_retired() {
        let storage = MockStorage::default();
        let ctx = ctx();
        let session = Uuid::new_v4();
        let source = Uuid::new_v4();
        for (id, name, entity_type) in [
            (
                crate::entity_extraction::canonical_proposal_id(ctx.tenant_id, "Paris", "concept"),
                "Paris",
                "concept",
            ),
            (
                Uuid::new_v5(&ctx.tenant_id, b"place:paris"),
                "paris",
                "place",
            ),
        ] {
            storage
                .entity_put(
                    &ctx,
                    &EntityEntry {
                        tenant_id: ctx.tenant_id,
                        entity_id: id,
                        session_id: session,
                        entity_name: name.into(),
                        entity_type: entity_type.into(),
                        state: MemoryState::Unavailable,
                        created_at: Timestamp::now(),
                        properties: serde_json::json!({
                            "source_entity_id": source,
                            "extraction_derived": true,
                        }),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        assert_eq!(
            retire_legacy_proposals(&storage, &ctx, session)
                .await
                .unwrap(),
            0
        );
    }

    /// The fingerprint is a fixed function of the source rows, independent
    /// of the Rust release: the value below was computed outside Rust
    /// (Python hashlib). A persisted fingerprint that changed with the
    /// toolchain would re-dream every session after an upgrade.
    #[test]
    fn the_source_fingerprint_is_stable_across_toolchains() {
        let entry = EntityEntry {
            entity_id: Uuid::from_u128(1),
            entity_type: "document".into(),
            context_snippet: "Adelaide met Paris.".into(),
            created_at: "2023-05-08T14:05:00Z".parse().unwrap(),
            updated_at: None,
            ..Default::default()
        };
        assert_eq!(source_digest(&entry), 10_881_455_971_716_416_208);
        assert_eq!(
            fingerprint_of_digests(vec![(entry.entity_id, source_digest(&entry))]),
            "95c9d51f5be6c7a6"
        );
    }

    /// The catch-up scan finds the same staleness through the stream as a
    /// run's own fingerprint does, so a completed session is not requeued.
    #[tokio::test]
    async fn the_streamed_catch_up_fingerprint_matches_the_runs() {
        let storage = MockStorage::default();
        let ctx = ctx();
        let session = Uuid::new_v4();
        let entries = vec![
            source_turn(&ctx, session, "s1:1", "Adelaide met Paris."),
            source_turn(&ctx, session, "s1:2", "Matilda met Rome."),
        ];
        for entry in &entries {
            storage.entity_put(&ctx, entry).await.unwrap();
        }
        let from_run = session_source_fingerprint(&storage, &ctx, session)
            .await
            .unwrap();
        let digests = entries
            .iter()
            .rev()
            .map(|entry| (entry.entity_id, source_digest(entry)))
            .collect();
        assert_eq!(fingerprint_of_digests(digests), from_run);
    }

    #[test]
    fn checkpoint_entity_is_internal_and_hidden() {
        let session = Uuid::new_v4();
        let checkpoint = DreamCheckpoint::default();
        let entry = EntityEntry {
            tenant_id: Uuid::nil(),
            entity_id: checkpoint_entity_id(session),
            session_id: session,
            entity_name: "checkpoint".into(),
            entity_type: DREAM_CHECKPOINT_TYPE.into(),
            context_snippet: "checkpoint".into(),
            properties: serde_json::to_value(&checkpoint).unwrap(),
            state: MemoryState::Unavailable,
            created_at: Timestamp::now(),
            ..Default::default()
        };
        assert_eq!(entry.entity_type, DREAM_CHECKPOINT_TYPE);
        assert_eq!(entry.state, MemoryState::Unavailable);
    }

    #[test]
    fn month_bucket_parses_prose_and_rfc3339_timestamps() {
        assert_eq!(
            month_bucket("2:05 pm on 8 May, 2023").as_deref(),
            Some("2023-05")
        );
        assert_eq!(
            month_bucket("2023-07-04T10:00:00Z").as_deref(),
            Some("2023-07")
        );
        assert_eq!(month_bucket("no date here"), None);
    }

    /// Phases read the session only where they use it, and then as a stream.
    /// run_phase used to materialize the whole partition before every phase
    /// tick, including the phases that never looked at it (Extract, Resolve,
    /// Export) and once more for every budgeted Extract slice.
    /// Extract and Resolve stream too.
    #[tokio::test]
    async fn phases_read_the_session_only_where_they_use_it() {
        use std::sync::atomic::Ordering;
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        for i in 1..=5 {
            storage
                .entity_put(
                    &ctx,
                    &source_turn(
                        &ctx,
                        session,
                        &format!("s1:{i}"),
                        "Adelaide met Matilda in Paris.",
                    ),
                )
                .await
                .unwrap();
        }
        let runner = ner_runner(&storage);
        let mut listings = Vec::new();
        let mut scanned = None;
        for phase in [
            DreamPhase::Scan,
            DreamPhase::Extract,
            DreamPhase::Resolve,
            DreamPhase::Temporal,
            DreamPhase::Spatial,
            DreamPhase::Relate,
            DreamPhase::Index,
            DreamPhase::Export,
        ] {
            let before = storage.session_list_calls.load(Ordering::SeqCst);
            let outcome = runner
                .run_phase(&ctx, session, phase, &[], 100)
                .await
                .unwrap();
            assert!(outcome.done, "{phase:?} did not finish in one 100-row tick");
            if phase == DreamPhase::Scan {
                scanned = Some(outcome.processed);
            }
            let after = storage.session_list_calls.load(Ordering::SeqCst);
            listings.push((phase, after - before));
        }
        assert_eq!(scanned, Some(5), "Scan must still count the session's rows");
        for (phase, count) in &listings {
            assert_eq!(
                *count, 0,
                "{phase:?} materialized the session: {listings:?}"
            );
        }
    }

    /// A session larger than a whole-session listing allows is still
    /// dreamed: every phase streams it. Extract and Resolve listed it, and the
    /// CQL listing refuses a partition past CQL_ENTITY_LIST_MAX_ROWS, so such
    /// a session failed every dream.
    #[tokio::test]
    async fn a_session_past_the_listing_cap_is_dreamed() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        let turns: Vec<EntityEntry> = (1..=6)
            .map(|i| {
                source_turn(
                    &ctx,
                    session,
                    &format!("s1:{i}"),
                    "Adelaide met Matilda in Paris.",
                )
            })
            .collect();
        for turn in &turns {
            storage.entity_put(&ctx, turn).await.unwrap();
        }
        storage
            .session_list_cap
            .store(4, std::sync::atomic::Ordering::SeqCst);
        storage
            .consolidation_request_upsert(&ctx, session)
            .await
            .unwrap();
        let mut worker = DreamWorker::new(Arc::clone(&storage), ner_runner(&storage), "worker-big");
        worker.tick_budget = 2;

        let report = worker.run_session(&ctx, session).await.unwrap();

        assert!(report.completed, "{report:?}");
        // One source snapshot, a look for forgotten sources after Resolve and
        // after Index, and the trim of the run records, regardless of slice
        // count.
        assert_eq!(
            storage
                .session_streams
                .load(std::sync::atomic::Ordering::Relaxed),
            4
        );
        for turn in &turns {
            assert!(
                mentions_from(&storage, &ctx, session, turn.entity_id).await > 0,
                "turn {} was not extracted",
                turn.entity_name
            );
        }
    }

    #[tokio::test]
    async fn incremental_append_edit_and_no_change() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        let worker = DreamWorker::new(storage.clone(), ner_runner(&storage), "incremental");
        let mut first = source_turn(&ctx, session, "s1:1", "Rae met Lee in Paris.");
        storage.entity_put(&ctx, &first).await.unwrap();
        let run = || async {
            storage
                .consolidation_request_upsert(&ctx, session)
                .await
                .unwrap();
            worker
                .run_session(&ctx, session)
                .await
                .unwrap()
                .stats
                .unwrap()
                .phases
        };
        assert_eq!(run().await["extract"].processed, 1);
        let reused = run().await;
        assert_eq!(reused.len(), 1);
        assert!(reused.contains_key("export"));
        let second = source_turn(&ctx, session, "s1:2", "Rae met Jo in Rome.");
        storage.entity_put(&ctx, &second).await.unwrap();
        assert_eq!(run().await["extract"].processed, 1);
        first.context_snippet = first.context_snippet.replace("Paris", "Oslo");
        storage.entity_put(&ctx, &first).await.unwrap();
        assert_eq!(run().await["extract"].processed, 1);
        storage
            .entity_update_state(&ctx, session, second.entity_id, MemoryState::Unavailable)
            .await
            .unwrap();
        assert!(run().await.contains_key("index"));
    }

    /// Streamed phases see every state, so they must drop retracted rows
    /// themselves: a retracted turn is not indexed.
    #[tokio::test]
    async fn a_retracted_turn_is_not_indexed() {
        let storage = Arc::new(MockStorage::default());
        let ctx = ctx();
        let session = Uuid::new_v4();
        let mut kept = source_entry(session, "s1:1", "Kirsty", "8 May, 2023");
        kept.tenant_id = ctx.tenant_id;
        let mut retracted = source_entry(session, "s1:2", "Emil", "8 May, 2023");
        retracted.tenant_id = ctx.tenant_id;
        storage.entity_put(&ctx, &kept).await.unwrap();
        storage.entity_put(&ctx, &retracted).await.unwrap();
        storage
            .entity_update_state(&ctx, session, retracted.entity_id, MemoryState::Unavailable)
            .await
            .unwrap();
        let runner = ner_runner(&storage);

        runner
            .run_phase(&ctx, session, DreamPhase::Index, &[], 100)
            .await
            .unwrap();
        runner
            .run_phase(&ctx, session, DreamPhase::Temporal, &[], 100)
            .await
            .unwrap();

        let speakers = load_speaker_indexes(
            storage.as_ref(),
            &ctx,
            session,
            &["kirsty".to_string(), "emil".to_string()],
        )
        .await
        .unwrap();
        let names: Vec<&str> = speakers
            .iter()
            .map(|index| index.speaker.as_str())
            .collect();
        assert_eq!(names, vec!["kirsty"], "a retracted turn was indexed");
        let months = load_temporal_indexes(
            storage.as_ref(),
            &ctx,
            session,
            &["kirsty".to_string(), "emil".to_string()],
        )
        .await
        .unwrap();
        let names: Vec<&str> = months.iter().map(|index| index.speaker.as_str()).collect();
        assert_eq!(names, vec!["kirsty"], "a retracted turn was indexed");
    }
}
