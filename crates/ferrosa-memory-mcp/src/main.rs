//! # ferrosa-memory-mcp
//!
//! Last revised: 2026-10-13
//! Last changed: A SIGHUP auth reload starts the workers of tenants it ADDED.
//!
//! MCP server binary that exposes Ferrosa's memory tools via stdio or HTTP+SSE.
//!
//! Connects to a real Ferrosa cluster via CQL (cdrs-tokio). If the initial
//! connection fails, starts serving immediately with a "reconnecting" backend
//! that returns errors, while a background task retries with exponential backoff.
//! Never falls back to mock storage — mock silently loses data.
//!
//! Last revised: 2026-11-19
//! Last changed: The stdio endpoint serves runtime-registered capabilities (brokered).

mod brokered;
mod graph_outage_backoff;
mod mcp_mux;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ferrosa_memory_core::auth;
use ferrosa_memory_core::config::FerrosaCqlConfig;
use ferrosa_memory_core::config::{Config, ConsolidationConfig, validate_shared_http_config};
use ferrosa_memory_core::context_segment::{ContextSegment, TemporalEdge};
use ferrosa_memory_core::cql_storage::CqlStorage;
use ferrosa_memory_core::dispatch;
use ferrosa_memory_core::graph::GraphClient;
use ferrosa_memory_core::http;
use ferrosa_memory_core::remotes::types::{
    ImportBatch, ImportState, MemoryConflict, MemoryFeedback, MemoryProvenance, MemoryRemote,
    RemotePolicyFact, RemoteStub, TeachingItem, TeachingPacket,
};
use ferrosa_memory_core::storage::Storage;
use ferrosa_memory_core::transport;
use ferrosa_memory_core::types::*;
use futures_util::StreamExt;
use scylla::frame::response::result::{CqlValue, Row};
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use tokio::sync::RwLock;
use uuid::Uuid;

const SPARQL_MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Shared graph health gate for the tenant-scoped consolidation workers.
///
/// The client and the breaker state are grouped so that every replica in one
/// process shares a single outage transition: a multi-tenant deployment probes
/// the graph once per interval and logs one warning per outage, not one per
/// tenant. The mutex is taken only on this low-rate maintenance path.
struct ConsolidationGraphGate {
    client: Option<Arc<GraphClient>>,
    backoff: tokio::sync::Mutex<graph_outage_backoff::GraphOutageBackoff>,
}

/// Generate a 32-byte random key for signing stateless `forget` tokens.
///
/// No `rand` dependency is in this crate, so we derive the bytes from two
/// fresh v4 UUIDs (16 random bytes each). The key lives only in process memory
/// and is regenerated on each server start, so outstanding tokens are
/// invalidated by a restart.
fn random_forget_token_key() -> Vec<u8> {
    let mut key = Vec::with_capacity(32);
    key.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    key.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    key
}

/// Spawn the background `debug_stop` health monitor: every 10s it TCP-probes the
/// DB nodes and the configured embedding/LLM providers and publishes the snapshot
/// the serving-path `debug_stop` injection reads. Runs regardless of the current
/// flag so a mid-session `config { debug_stop: true }` has fresh data to act on;
/// the probes are a few cheap TCP connects and the alert only fires when enabled.
fn spawn_debug_stop_monitor(config: &Config, session: &std::sync::Arc<dispatch::SessionState>) {
    let db_endpoints = config.ferrosa.contact_points.clone();
    let embedding = if config.embeddings.provider != "synthetic"
        && config.embeddings.provider != "disabled"
    {
        ferrosa_memory_core::debug_stop::endpoint_authority(config.embeddings.resolved_base_url())
    } else {
        None
    };
    let reranker = ferrosa_memory_core::debug_stop::endpoint_authority(&config.enrich.llm_base_url);
    let monitor = ferrosa_memory_core::debug_stop::HealthMonitor::new(
        db_endpoints,
        embedding,
        reranker,
        std::sync::Arc::clone(&session.health),
    );
    tokio::spawn(monitor.run(std::time::Duration::from_secs(10)));
}

/// Storage wrapper that holds an `Option<CqlStorage>` behind a `RwLock`.
///
/// When `inner` is `None`, the server is still reconnecting — all Storage
/// methods return a descriptive error. Once connected, the background task
/// swaps in `Some(cql)` and all subsequent calls route to the real backend.
///
/// If a connected session starts returning connection errors (e.g. rolling
/// restart), the delegate macro marks it disconnected and signals the
/// reconnect watcher to re-establish the session.
///
/// ## Cancel safety
///
/// A generation counter prevents a stale connection-error callback from
/// disconnecting a freshly reconnected session. `mark_disconnected` only
/// nulls the session when the generation matches the one captured before
/// the failed query. `notify_one` is called while the write lock is still
/// held so the signal cannot be lost to cancellation.
/// Held for the duration of one schema migration run.
///
/// Releases on drop, including while unwinding from a panic, so a single failed
/// run cannot block migrations for the life of the process.
struct MigrationRunGuard {
    storage: std::sync::Arc<ReconnectingStorage>,
}

impl Drop for MigrationRunGuard {
    fn drop(&mut self) {
        self.storage
            .migration_in_flight
            .store(false, Ordering::Release);
    }
}

/// Resource policy defaults; deployment performance qualification is separate.
#[derive(Debug, Clone, Copy)]
struct RegistryPolicy {
    page_size: usize,
    max_new_workers: usize,
}

impl Default for RegistryPolicy {
    fn default() -> Self {
        Self {
            page_size: 32,
            max_new_workers: 32,
        }
    }
}

impl RegistryPolicy {
    fn parse(page: Option<&str>, batch: Option<&str>) -> anyhow::Result<Self> {
        fn number(
            name: &str,
            value: Option<&str>,
            default: usize,
            maximum: usize,
        ) -> anyhow::Result<usize> {
            let parsed = value
                .map(str::parse::<usize>)
                .transpose()
                .map_err(|_| anyhow::anyhow!("{name} must be a positive integer"))?
                .unwrap_or(default);
            anyhow::ensure!(
                (1..=maximum).contains(&parsed),
                "{name} must be between 1 and {maximum}"
            );
            Ok(parsed)
        }
        let default = Self::default();
        Ok(Self {
            page_size: number(
                "FERROSA_REGISTRY_PAGE_SIZE",
                page,
                default.page_size,
                ferrosa_memory_core::tenant_registry::MAX_REGISTRY_PAGE_SIZE,
            )?,
            max_new_workers: number(
                "FERROSA_REGISTRY_MAX_NEW_WORKERS",
                batch,
                default.max_new_workers,
                32,
            )?,
        })
    }

    fn from_env() -> anyhow::Result<Self> {
        fn read(name: &str) -> anyhow::Result<Option<String>> {
            match std::env::var(name) {
                Ok(value) => Ok(Some(value)),
                Err(std::env::VarError::NotPresent) => Ok(None),
                Err(std::env::VarError::NotUnicode(_)) => anyhow::bail!("{name} must be UTF-8"),
            }
        }
        let page = read("FERROSA_REGISTRY_PAGE_SIZE")?;
        let batch = read("FERROSA_REGISTRY_MAX_NEW_WORKERS")?;
        Self::parse(page.as_deref(), batch.as_deref())
    }
}

struct ReadinessObservation {
    phase_since: std::time::Instant,
    next_probe: Option<std::time::Instant>,
    phase: ferrosa_memory_core::readiness::ProbeStage,
    checks: ferrosa_memory_core::readiness::ProbeChecks,
    failure_class: Option<&'static str>,
}

impl Default for ReadinessObservation {
    fn default() -> Self {
        Self {
            phase_since: std::time::Instant::now(),
            next_probe: None,
            phase: ferrosa_memory_core::readiness::ProbeStage::RuntimeSession,
            checks: ferrosa_memory_core::readiness::ProbeChecks {
                runtime_session: Some(false),
                ..Default::default()
            },
            failure_class: None,
        }
    }
}

struct ReconnectingStorage {
    registry_policy: RegistryPolicy,
    registry_coverage: std::sync::Mutex<Option<ferrosa_memory_core::readiness::RegistryCoverage>>,
    readiness_observation: std::sync::Mutex<ReadinessObservation>,
    inner: RwLock<Option<Arc<CqlStorage>>>,
    /// Last bounded CQL probe result. `inner.is_some()` means a session exists;
    /// this flag means the session has answered a cheap read recently.
    cql_probe_ready: AtomicBool,
    /// Is a schema migration run in flight right now?
    ///
    /// The reconnect watcher runs migrations on every reconnect attempt, and
    /// without this a second run starts while the first is still going. On a
    /// clean install that happened 30 seconds in: the second run read a stale
    /// `current=34` while the first was applying 36, re-attempted 35 against
    /// objects the first was creating, and the collision left migration 35's
    /// ledger row unwritten. Every later run then retried 35 forever and the
    /// daemon never became ready.
    migration_in_flight: AtomicBool,
    /// Have schema migrations finished successfully?
    ///
    /// A CQL session comes up BEFORE migrations run, and a failed migration
    /// logs and lets the daemon keep serving. Without this, `/healthz/ready`
    /// answered 200 over an incomplete or half-applied schema, and anything
    /// gating on that endpoint — the workbench installer does — treated a
    /// broken install as a finished one.
    migrations_complete: AtomicBool,
    /// Why the last migration run failed, one bounded line; `None` once a run
    /// succeeds. `/healthz/ready` names it (t_8056ef46). Lock-free: the
    /// readiness probe reads it on every request.
    migration_failure: arc_swap::ArcSwapOption<String>,
    /// Monotonically increasing generation — bumped on every `set_connected`.
    /// Prevents stale errors from disconnecting a fresh session.
    generation: AtomicU64,
    /// Reserved under the observation lock before a probe performs IO.
    probe_sequence: AtomicU64,
    /// Signalled when a connection error is detected, waking the reconnect loop.
    reconnect_signal: tokio::sync::Notify,
    probe_signal: tokio::sync::Notify,
    /// Signalled when a migration run fails, waking `migration_retry_loop`.
    migration_retry_signal: tokio::sync::Notify,
    /// Config needed to reconnect (stashed at creation time).
    cql_config: FerrosaCqlConfig,
    /// Whether this storage owner is responsible for schema migrations before
    /// opening a runtime CQL session. Secondary readers rely on the primary
    /// watcher so startup DDL is ordered and not duplicated.
    run_migrations_on_connect: bool,
    graph: Option<Arc<GraphClient>>,
    sparql: Option<SparqlPassthrough>,
}

#[derive(Clone)]
struct SparqlPassthrough {
    http_url: String,
    username: String,
    password: String,
    client: reqwest::Client,
}

impl SparqlPassthrough {
    fn new(http_url: String, username: String, password: String) -> Self {
        Self {
            http_url,
            username,
            password,
            client: reqwest::Client::new(),
        }
    }

    fn query_url(&self) -> String {
        if self.http_url.ends_with("/sparql") {
            self.http_url.clone()
        } else {
            format!("{}/sparql", self.http_url.trim_end_matches('/'))
        }
    }
}

async fn read_sparql_response_body_bounded(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> anyhow::Result<String> {
    let mut body = Vec::with_capacity(max_bytes.min(64 * 1024));

    while let Some(chunk) = response.chunk().await? {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            anyhow::bail!("SPARQL response exceeded {max_bytes} bytes");
        }
        body.extend_from_slice(&chunk);
    }

    String::from_utf8(body).map_err(|e| anyhow::anyhow!("SPARQL response is not UTF-8: {e}"))
}

struct LimitedSparqlResult {
    columns: serde_json::Value,
    rows: Vec<serde_json::Value>,
    total_rows: usize,
    truncated: bool,
}

fn parse_sparql_response_limited(body: &str, limit: usize) -> anyhow::Result<LimitedSparqlResult> {
    let mut deserializer = serde_json::Deserializer::from_str(body);
    SparqlResponseSeed { limit }
        .deserialize(&mut deserializer)
        .map_err(anyhow::Error::from)
}

struct SparqlResponseSeed {
    limit: usize,
}

impl<'de> DeserializeSeed<'de> for SparqlResponseSeed {
    type Value = LimitedSparqlResult;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_map(SparqlResponseVisitor { limit: self.limit })
    }
}

struct SparqlResponseVisitor {
    limit: usize,
}

impl<'de> Visitor<'de> for SparqlResponseVisitor {
    type Value = LimitedSparqlResult;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a SPARQL JSON results object")
    }

    fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
    where
        M: MapAccess<'de>,
    {
        let mut columns = serde_json::Value::Array(Vec::new());
        let mut rows = Vec::with_capacity(self.limit.min(1024));
        let mut total_rows = 0usize;
        let mut truncated = false;

        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "head" => {
                    let head = map.next_value::<serde_json::Value>()?;
                    columns = head
                        .get("vars")
                        .cloned()
                        .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
                }
                "results" => {
                    let parsed = map.next_value_seed(SparqlResultsSeed { limit: self.limit })?;
                    rows = parsed.rows;
                    total_rows = parsed.total_rows;
                    truncated = parsed.truncated;
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }

        Ok(LimitedSparqlResult {
            columns,
            rows,
            total_rows,
            truncated,
        })
    }
}

struct ParsedBindings {
    rows: Vec<serde_json::Value>,
    total_rows: usize,
    truncated: bool,
}

struct SparqlResultsSeed {
    limit: usize,
}

impl<'de> DeserializeSeed<'de> for SparqlResultsSeed {
    type Value = ParsedBindings;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_map(SparqlResultsVisitor { limit: self.limit })
    }
}

struct SparqlResultsVisitor {
    limit: usize,
}

impl<'de> Visitor<'de> for SparqlResultsVisitor {
    type Value = ParsedBindings;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a SPARQL results object")
    }

    fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
    where
        M: MapAccess<'de>,
    {
        let mut parsed = ParsedBindings {
            rows: Vec::with_capacity(self.limit.min(1024)),
            total_rows: 0,
            truncated: false,
        };

        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "bindings" => {
                    parsed = map.next_value_seed(SparqlBindingsSeed { limit: self.limit })?;
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }

        Ok(parsed)
    }
}

struct SparqlBindingsSeed {
    limit: usize,
}

impl<'de> DeserializeSeed<'de> for SparqlBindingsSeed {
    type Value = ParsedBindings;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_seq(SparqlBindingsVisitor { limit: self.limit })
    }
}

struct SparqlBindingsVisitor {
    limit: usize,
}

impl<'de> Visitor<'de> for SparqlBindingsVisitor {
    type Value = ParsedBindings;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a SPARQL bindings array")
    }

    fn visit_seq<S>(self, mut seq: S) -> Result<Self::Value, S::Error>
    where
        S: SeqAccess<'de>,
    {
        let mut rows = Vec::with_capacity(self.limit.min(1024));
        let mut total_rows = 0usize;

        while rows.len() < self.limit {
            let Some(row) = seq.next_element::<serde_json::Value>()? else {
                return Ok(ParsedBindings {
                    rows,
                    total_rows,
                    truncated: false,
                });
            };
            rows.push(row);
            total_rows += 1;
        }

        let mut truncated = false;
        while seq.next_element::<IgnoredAny>()?.is_some() {
            total_rows += 1;
            truncated = true;
        }

        Ok(ParsedBindings {
            rows,
            total_rows,
            truncated,
        })
    }
}

impl ReconnectingStorage {
    /// Create in "reconnecting" state — no backend available yet.
    fn disconnected(
        config: FerrosaCqlConfig,
        graph: Option<Arc<GraphClient>>,
        sparql: Option<SparqlPassthrough>,
    ) -> Self {
        Self::disconnected_with_migration_mode(config, graph, sparql, true)
    }

    /// Create a reconnecting storage wrapper for an independent read path.
    ///
    /// Viz uses this to avoid sharing the primary MCP CQL session/RPC lanes
    /// with bulk ingest while still relying on the primary watcher to run
    /// ordered schema migrations.
    fn disconnected_secondary_reader(
        config: FerrosaCqlConfig,
        graph: Option<Arc<GraphClient>>,
        sparql: Option<SparqlPassthrough>,
    ) -> Self {
        Self::disconnected_with_migration_mode(config, graph, sparql, false)
    }

    fn disconnected_with_migration_mode(
        config: FerrosaCqlConfig,
        graph: Option<Arc<GraphClient>>,
        sparql: Option<SparqlPassthrough>,
        run_migrations_on_connect: bool,
    ) -> Self {
        Self {
            inner: RwLock::new(None),
            registry_policy: RegistryPolicy::default(),
            registry_coverage: std::sync::Mutex::new(None),
            readiness_observation: std::sync::Mutex::new(ReadinessObservation::default()),
            cql_probe_ready: AtomicBool::new(false),
            // False until a migration run reports success. Starting true would
            // reopen the exact window this closes.
            migration_in_flight: AtomicBool::new(false),
            migrations_complete: AtomicBool::new(false),
            migration_failure: arc_swap::ArcSwapOption::empty(),
            generation: AtomicU64::new(0),
            probe_sequence: AtomicU64::new(0),
            reconnect_signal: tokio::sync::Notify::new(),
            probe_signal: tokio::sync::Notify::new(),
            migration_retry_signal: tokio::sync::Notify::new(),
            cql_config: config,
            run_migrations_on_connect,
            graph,
            sparql,
        }
    }

    fn with_registry_policy(mut self, policy: RegistryPolicy) -> Self {
        self.registry_policy = policy;
        self
    }

    /// Swap in a newly connected CQL backend and bump the generation.
    async fn set_connected(&self, cql: CqlStorage) {
        let mut guard = self.inner.write().await;
        *guard = Some(Arc::new(cql));
        let mut observation = self
            .readiness_observation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // The report's generation and observations change under both locks.
        self.cql_probe_ready.store(false, Ordering::Release);
        self.generation.fetch_add(1, Ordering::Release);
        *observation = ReadinessObservation::default();
        observation.checks.runtime_session = Some(true);
        observation.phase = ferrosa_memory_core::readiness::ProbeStage::DatabaseTransport;
        self.probe_signal.notify_one();
    }

    /// Read the current generation (captured before a query, checked after).
    fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn graph_client(&self) -> anyhow::Result<&Arc<GraphClient>> {
        self.graph.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "graph/edge tools are unavailable: the graph client failed to initialize \
                 from the [graph] config at startup (check bolt_uri/http_url). Note the \
                 graph engine is a SEPARATE Ferrosa subsystem from CQL — enable it on the \
                 Ferrosa side and point [graph] in ferrosa-memory.toml at it, then restart."
            )
        })
    }

    #[cfg(test)]
    fn is_ready(&self) -> bool {
        self.readiness().is_ok()
    }

    /// `Ok` when `/healthz/ready` may answer 200, otherwise the first unmet
    /// condition, named for the 503 body (t_8056ef46).
    fn readiness(&self) -> Result<(), String> {
        let observation = self
            .readiness_observation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.readiness_with_observation(&observation)
    }

    fn readiness_with_observation(
        &self,
        _observation: &std::sync::MutexGuard<'_, ReadinessObservation>,
    ) -> Result<(), String> {
        if !self.cql_probe_ready.load(Ordering::Acquire) {
            return Err(
                "CQL readiness probe has not answered a cheap read within its budget".into(),
            );
        }
        // A session that cannot serve the schema is not ready, however
        // healthy the socket looks.
        if !self.migrations_complete() {
            return Err(match self.migration_failure.load_full() {
                Some(failure) => format!("schema migrations incomplete (last failure: {failure})"),
                None => "schema migrations incomplete (no run has finished yet)".into(),
            });
        }
        // A writer holding the lock is a reconnect swapping the session in.
        match self.inner.try_read() {
            Ok(guard) if guard.is_some() => Ok(()),
            Ok(_) => Err("no CQL session".into()),
            Err(_) => Err("CQL session is being replaced".into()),
        }
    }

    /// Record a migration run's outcome: completion for readiness, and the
    /// failure's first line for the 503 body.
    fn record_migration_outcome(&self, outcome: Result<(), String>) {
        match outcome {
            Ok(()) => {
                self.migration_failure.store(None);
                self.set_migrations_complete(true);
            }
            Err(failure) => {
                self.migration_failure
                    .store(Some(Arc::new(readiness_reason_line(&failure))));
                self.set_migrations_complete(false);
            }
        }
    }

    #[cfg(test)]
    fn set_cql_probe_ready(&self, ready: bool) {
        let _observation = self
            .readiness_observation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.cql_probe_ready.store(ready, Ordering::Release);
    }

    /// Claim the right to run migrations, or `None` if another run holds it.
    ///
    /// Declines rather than queues: the run already in flight will bring the
    /// schema up to date, and a queued duplicate would only re-run everything
    /// against a moving target — which is the collision this prevents.
    fn begin_migration_run(self: &std::sync::Arc<Self>) -> Option<MigrationRunGuard> {
        let mut observation = self
            .readiness_observation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.migration_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        self.migrations_complete.store(false, Ordering::Release);
        observation.phase = ferrosa_memory_core::readiness::ProbeStage::SchemaMigrations;
        observation.phase_since = std::time::Instant::now();
        observation.failure_class = None;
        Some(MigrationRunGuard {
            storage: self.clone(),
        })
    }

    fn migrations_complete(&self) -> bool {
        self.migrations_complete.load(Ordering::Acquire)
    }

    /// Retain an observed runtime owner, waking its worker for an unmet gate.
    fn hand_off_migration_retry(&self, runtime_present: bool) -> bool {
        let needed = runtime_present && !self.migrations_complete();
        if needed {
            self.migration_retry_signal.notify_one();
        }
        runtime_present
    }

    /// Record the outcome of a migration run. `false` on failure, so a daemon
    /// serving a half-applied schema keeps reporting not-ready instead of
    /// letting a caller mistake a live socket for a usable database.
    fn set_migrations_complete(&self, complete: bool) {
        self.migrations_complete.store(complete, Ordering::Release);
        if complete {
            self.probe_signal.notify_one();
        }
    }

    fn record_runtime_connect_phase(&self) {
        let mut observation = self
            .readiness_observation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        observation.phase = ferrosa_memory_core::readiness::ProbeStage::RuntimeSession;
        observation.phase_since = std::time::Instant::now();
        observation.failure_class = None;
    }

    fn readiness_report(&self) -> ferrosa_memory_core::readiness::ReadinessReport {
        use ferrosa_memory_core::readiness::{ProbeStage, ReadinessReport};
        let observation = self
            .readiness_observation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ready = self.readiness_with_observation(&observation).is_ok();
        ReadinessReport {
            ready,
            generation: self.current_generation(),
            phase: if observation.phase == ProbeStage::Ready && !self.migrations_complete() {
                ProbeStage::SchemaMigrations
            } else {
                observation.phase
            },
            phase_elapsed_ms: observation
                .phase_since
                .elapsed()
                .as_millis()
                .min(u64::MAX as u128) as u64,
            checks: observation.checks.clone(),
            schema_migrations_complete: self.migrations_complete(),
            schema_migrations_in_flight: self.migration_in_flight.load(Ordering::Acquire),
            failure_class: observation.failure_class,
            retry_after_ms: observation.next_probe.map(|deadline| {
                deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .as_millis() as u64
            }),
            tenant_registry: self
                .registry_coverage
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        }
    }

    fn reserve_probe_sequence(&self) -> u64 {
        let _observation = self
            .readiness_observation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.probe_sequence
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    async fn probe_cql_readiness(&self, budget: Duration) -> bool {
        let (conn_gen, probe_sequence, cql) = {
            let guard = self.inner.read().await;
            let Some(cql) = guard.as_ref() else {
                return false;
            };
            (
                self.current_generation(),
                self.reserve_probe_sequence(),
                Arc::clone(cql),
            )
        };
        let outcome = ferrosa_memory_core::readiness::probe_cql_readiness(
            &cql.typed_session(),
            &self.cql_config,
            budget,
        )
        .await;
        if let Some(ferrosa_memory_core::readiness::ProbeError::Query(error)) = &outcome.error
            && is_connection_error(error)
        {
            self.mark_disconnected(conn_gen).await;
        }
        self.publish_cql_probe(conn_gen, probe_sequence, outcome)
            .await
    }

    async fn publish_cql_probe(
        &self,
        conn_gen: u64,
        probe_sequence: u64,
        outcome: ferrosa_memory_core::readiness::ProbeOutcome,
    ) -> bool {
        let ready = outcome.is_ready();
        let _guard = self.inner.read().await;
        let mut observation = self
            .readiness_observation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.current_generation() != conn_gen
            || self.probe_sequence.load(Ordering::Acquire) != probe_sequence
        {
            return false;
        }
        self.cql_probe_ready.store(ready, Ordering::Release);
        let published_phase = if outcome.stage == ferrosa_memory_core::readiness::ProbeStage::Ready
            && !self.migrations_complete()
        {
            ferrosa_memory_core::readiness::ProbeStage::SchemaMigrations
        } else {
            outcome.stage
        };
        if observation.phase != published_phase {
            observation.phase_since = std::time::Instant::now();
        }
        observation.phase = published_phase;
        observation.checks = outcome.checks;
        observation.failure_class = outcome.error.map(|error| match error {
            ferrosa_memory_core::readiness::ProbeError::Timeout => "timeout",
            ferrosa_memory_core::readiness::ProbeError::Query(error) => {
                if ferrosa_memory_core::startup_retry::is_transient_startup_error(
                    &anyhow::Error::new(error),
                ) {
                    "transient"
                } else {
                    "permanent"
                }
            }
        });
        let retry_delay = if observation.failure_class == Some("permanent") {
            Duration::from_secs(300)
        } else {
            Duration::from_secs(5)
        };
        observation.next_probe = Some(std::time::Instant::now() + retry_delay);
        ready
    }

    async fn current_cql(&self) -> Option<Arc<CqlStorage>> {
        self.inner.read().await.as_ref().cloned()
    }

    /// Mark as disconnected and signal the reconnect watcher, but only if the
    /// generation hasn't changed since the caller observed the error. This
    /// prevents a stale error from a pre-reconnect query from killing a fresh
    /// session.
    ///
    /// The signal is sent while the write lock is held so the pair
    /// (set-to-None, notify) is atomic w.r.t. cancellation.
    async fn mark_disconnected(&self, observed_gen: u64) {
        let mut guard = self.inner.write().await;
        let current = self.generation.load(Ordering::Acquire);
        if current != observed_gen {
            // A reconnect already happened — this is a stale error.
            return;
        }
        if guard.is_some() {
            tracing::warn!("CQL connection lost — entering reconnecting mode");
            *guard = None;
            let mut observation = self
                .readiness_observation
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.cql_probe_ready.store(false, Ordering::Release);
            self.generation.fetch_add(1, Ordering::Release);
            *observation = ReadinessObservation::default();
            // Signal while lock is held: even if this future is cancelled after
            // the signal, the None state is already visible to readers.
            self.reconnect_signal.notify_one();
            self.probe_signal.notify_one();
        }
    }
}

/// Error returned when CQL is not yet connected.
const NOT_CONNECTED_MSG: &str = "CQL connection not yet established, retrying in background...";

/// Returns true if the error looks like a connection / transport failure
/// (as opposed to a query-level error like "table not found").
fn is_connection_error(err: impl std::fmt::Display) -> bool {
    let msg = err.to_string().to_lowercase();

    // Ferrosa/Cassandra query-level consistency failures are storage results,
    // not transport failures. Treating them as connection loss poisons the
    // shared MCP storage handle and can turn a best-effort read timeout into a
    // write-path outage for the rest of the tool call.
    if msg.contains("read timeout: cl=") || msg.contains("write timeout: cl=") {
        return false;
    }

    msg.contains("broken pipe")
        || msg.contains("connection reset")
        || msg.contains("connection refused")
        || msg.contains("transport")
        || msg.contains("channel closed")
        || msg.contains("io error")
        || msg.contains("timed out")
        || msg.contains("not connected")
        || msg.contains("eof")
        // Stale prepared statements after node restart — need full reconnect
        // to re-prepare all statements.
        || msg.contains("column or udt property")
}

fn cql_cell_to_json(row: &Row, index: usize) -> serde_json::Value {
    let cell = match row.columns.get(index) {
        Some(c) => c,
        None => return serde_json::Value::Null,
    };
    match cell {
        None => serde_json::Value::Null,
        Some(CqlValue::Text(s)) | Some(CqlValue::Ascii(s)) => serde_json::Value::String(s.clone()),
        Some(CqlValue::BigInt(n)) => serde_json::Value::from(*n),
        Some(CqlValue::Counter(c)) => serde_json::Value::from(c.0),
        Some(CqlValue::Int(n)) => serde_json::Value::from(*n),
        Some(CqlValue::SmallInt(n)) => serde_json::Value::from(*n),
        Some(CqlValue::TinyInt(n)) => serde_json::Value::from(*n),
        Some(CqlValue::Boolean(b)) => serde_json::Value::Bool(*b),
        Some(CqlValue::Double(f)) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Some(CqlValue::Float(f)) => serde_json::Number::from_f64(f64::from(*f))
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Some(CqlValue::Uuid(u)) => serde_json::Value::String(u.to_string()),
        Some(CqlValue::Timeuuid(u)) => serde_json::Value::String(u.to_string()),
        Some(CqlValue::Timestamp(ts)) => {
            // ts.0 is milliseconds since epoch (CqlTimestamp wraps i64)
            let millis = ts.0;
            serde_json::Value::String(
                chrono::DateTime::from_timestamp_millis(millis)
                    .map(|dt| dt.to_rfc3339())
                    .unwrap_or_else(|| format!("<ts:{millis}>")),
            )
        }
        Some(CqlValue::Blob(bytes)) => {
            serde_json::Value::String(format!("<blob:{} bytes>", bytes.len()))
        }
        other => serde_json::Value::String(format!("<{}>", cql_value_type_name(other))),
    }
}

fn cql_value_type_name(v: &Option<CqlValue>) -> &'static str {
    match v {
        None => "null",
        Some(CqlValue::Ascii(_)) => "ascii",
        Some(CqlValue::Boolean(_)) => "boolean",
        Some(CqlValue::Blob(_)) => "blob",
        Some(CqlValue::Counter(_)) => "counter",
        Some(CqlValue::Decimal(_)) => "decimal",
        Some(CqlValue::Double(_)) => "double",
        Some(CqlValue::Float(_)) => "float",
        Some(CqlValue::Int(_)) => "int",
        Some(CqlValue::BigInt(_)) => "bigint",
        Some(CqlValue::Text(_)) => "text",
        Some(CqlValue::Timestamp(_)) => "timestamp",
        Some(CqlValue::Uuid(_)) => "uuid",
        Some(CqlValue::Varint(_)) => "varint",
        Some(CqlValue::Timeuuid(_)) => "timeuuid",
        Some(CqlValue::Inet(_)) => "inet",
        Some(CqlValue::Date(_)) => "date",
        Some(CqlValue::Time(_)) => "time",
        Some(CqlValue::SmallInt(_)) => "smallint",
        Some(CqlValue::TinyInt(_)) => "tinyint",
        Some(CqlValue::Duration(_)) => "duration",
        Some(CqlValue::List(_)) => "list",
        Some(CqlValue::Map(_)) => "map",
        Some(CqlValue::Set(_)) => "set",
        Some(CqlValue::UserDefinedType { .. }) => "udt",
        Some(CqlValue::Tuple(_)) => "tuple",
        Some(CqlValue::Empty) => "empty",
    }
}

fn normalize_public_query(query: &str) -> anyhow::Result<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        anyhow::bail!("query must not be empty");
    }
    if trimmed.ends_with(';') {
        Ok(trimmed.to_string())
    } else {
        Ok(format!("{trimmed};"))
    }
}

fn stdio_tenant_id(config: &Config) -> uuid::Uuid {
    config
        .server
        .tenant_id
        .as_ref()
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
        .unwrap_or_else(uuid::Uuid::new_v4)
}

fn parse_session_id(source: &str, raw: &str) -> anyhow::Result<uuid::Uuid> {
    uuid::Uuid::parse_str(raw).map_err(|e| anyhow::anyhow!("{source} is not a valid UUID: {e}"))
}

fn configured_or_env_session_id(config: &Config) -> anyhow::Result<Option<uuid::Uuid>> {
    if let Some(session_id) = configured_session_id(config)? {
        return Ok(Some(session_id));
    }

    if let Ok(raw) = std::env::var("FERROSA_MEMORY_SESSION_ID")
        && !raw.trim().is_empty()
    {
        return parse_session_id("FERROSA_MEMORY_SESSION_ID", raw.trim()).map(Some);
    }

    Ok(None)
}

fn configured_session_id(config: &Config) -> anyhow::Result<Option<uuid::Uuid>> {
    config
        .server
        .session_id
        .as_deref()
        .map(|s| parse_session_id("[server] session_id", s))
        .transpose()
}

/// Where the process's default session came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DefaultSessionSource {
    /// `[server] session_id` or `FERROSA_MEMORY_SESSION_ID`.
    Configured,
    /// Derived from an agent session in the environment.
    Agent,
    /// Nobody supplied one: the server's own stable session.
    ServerOwned,
}

fn startup_default_session_id(
    config: &Config,
    repo: &str,
) -> anyhow::Result<(uuid::Uuid, DefaultSessionSource)> {
    if let Some(session_id) = configured_or_env_session_id(config)? {
        return Ok((session_id, DefaultSessionSource::Configured));
    }

    let external = std::env::var("FERROSA_MEMORY_AGENT_SESSION_ID")
        .ok()
        .or_else(|| std::env::var("CLAUDE_CODE_SESSION_ID").ok())
        .or_else(|| std::env::var("CODEX_THREAD_ID").ok());
    let agent = std::env::var("FERROSA_MEMORY_AGENT").ok().or_else(|| {
        std::env::var("CLAUDECODE")
            .ok()
            .map(|_| "claude".to_string())
    });
    Ok(unconfigured_default_session_id(
        external.as_deref(),
        agent.as_deref(),
        repo,
    ))
}

/// The default session when none is configured, from the agent environment.
///
/// Pure so it can be tested without mutating the process environment.
///
/// With no agent session this is [`ferrosa_memory_core::scope::server_owned_session_uuid`], the
/// same id on every start. It was `Uuid::new_v4()`, which moved the server to
/// a new, empty partition on every restart and stranded everything stored
/// before it (DT-44).
fn unconfigured_default_session_id(
    external: Option<&str>,
    agent: Option<&str>,
    repo: &str,
) -> (uuid::Uuid, DefaultSessionSource) {
    let external = external.map(str::trim).filter(|s| !s.is_empty());
    let Some(external) = external else {
        return (
            ferrosa_memory_core::scope::server_owned_session_uuid(repo),
            DefaultSessionSource::ServerOwned,
        );
    };
    let agent = agent.unwrap_or("unknown-agent");
    let workspace = if repo.is_empty() {
        "unknown-workspace"
    } else {
        repo
    };
    (
        uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_URL,
            format!("ferrosa-memory:agent-session:v1:{agent}:{workspace}:{external}").as_bytes(),
        ),
        DefaultSessionSource::Agent,
    )
}

#[cfg(test)]
fn build_http_validator(config: &Config) -> anyhow::Result<Arc<http::CredentialValidator>> {
    validate_shared_http_config(config)?;
    let auth_file = config
        .server
        .auth_file
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("HTTP transport requires server.auth_file"))?;
    let validator = Arc::new(auth::FileAuthValidator::from_path(auth_file)?);
    Ok(Arc::new(move |user: &str, pass: &str| {
        validator.validate(user, pass)
    }))
}

/// Macro to delegate a Storage trait method through the RwLock.
///
/// Captures the generation before the query. On connection errors, calls
/// `mark_disconnected` with the captured generation so stale errors from
/// pre-reconnect queries cannot kill a fresh session.
macro_rules! delegate {
    ($self:ident, $method:ident $(, $arg:expr)*) => {{
        let conn_gen = $self.current_generation();
        let cql = $self.current_cql().await;
        match cql {
            Some(cql) => {
                let result = cql.$method($($arg),*).await;
                if let Err(ref e) = result {
                    if is_connection_error(e) {
                        $self.mark_disconnected(conn_gen).await;
                    }
                }
                result
            }
            None => Err(anyhow::anyhow!(NOT_CONNECTED_MSG)),
        }
    }};
}

/// Delegate all Storage methods through the `RwLock<Option<CqlStorage>>`.
impl Storage for ReconnectingStorage {
    async fn search_task_board(
        &self,
        ctx: &TenantContext,
        query: &str,
        k: usize,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::task_board_search::TaskBoardHit>> {
        delegate!(self, search_task_board, ctx, query, k)
    }

    async fn memo_get(
        &self,
        ctx: &TenantContext,
        content_hash: &str,
        model_version: &str,
    ) -> anyhow::Result<Option<MemoEntry>> {
        delegate!(self, memo_get, ctx, content_hash, model_version)
    }

    async fn memo_touch(
        &self,
        ctx: &TenantContext,
        content_hash: &str,
        model_version: &str,
    ) -> anyhow::Result<()> {
        delegate!(self, memo_touch, ctx, content_hash, model_version)
    }

    async fn memo_put(&self, ctx: &TenantContext, entry: &MemoEntry) -> anyhow::Result<()> {
        delegate!(self, memo_put, ctx, entry)
    }

    async fn proposal_put(
        &self,
        ctx: &TenantContext,
        proposal: &ferrosa_memory_core::types::EntityProposal,
    ) -> anyhow::Result<()> {
        delegate!(self, proposal_put, ctx, proposal)
    }

    async fn proposal_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        proposal_id: Uuid,
    ) -> anyhow::Result<Option<ferrosa_memory_core::types::EntityProposal>> {
        delegate!(self, proposal_get, ctx, session_id, proposal_id)
    }

    async fn proposal_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        status: Option<&str>,
        limit: usize,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::types::EntityProposal>> {
        delegate!(self, proposal_list_session, ctx, session_id, status, limit)
    }

    fn note_share_persistence_enabled(&self) -> bool {
        true
    }

    async fn tenant_registry_insert_if_absent(
        &self,
        entry: &ferrosa_memory_core::tenant_registry::TenantRegistration,
    ) -> anyhow::Result<ferrosa_memory_core::tenant_registry::RegistryInsert> {
        delegate!(self, tenant_registry_insert_if_absent, entry)
    }

    async fn tenant_registry_get(
        &self,
        tenant_id: Uuid,
    ) -> anyhow::Result<Option<ferrosa_memory_core::tenant_registry::TenantRegistration>> {
        delegate!(self, tenant_registry_get, tenant_id)
    }

    async fn tenant_registry_list(
        &self,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::tenant_registry::TenantRegistration>> {
        delegate!(self, tenant_registry_list)
    }

    async fn tenant_registry_page(
        &self,
        cursor: Option<ferrosa_memory_core::tenant_registry::RegistryCursor>,
        page_size: usize,
    ) -> anyhow::Result<ferrosa_memory_core::tenant_registry::RegistryPage> {
        delegate!(self, tenant_registry_page, cursor, page_size)
    }

    async fn tenant_registry_promote_legacy(
        &self,
        tenant_id: Uuid,
        to: ferrosa_memory_core::tenant_registry::TenantKind,
    ) -> anyhow::Result<bool> {
        delegate!(self, tenant_registry_promote_legacy, tenant_id, to)
    }

    async fn tenant_registry_mark_adoption(
        &self,
        adoption: &str,
        tenants_seen: usize,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        delegate!(
            self,
            tenant_registry_mark_adoption,
            adoption,
            tenants_seen,
            now
        )
    }

    async fn note_share_persist(
        &self,
        owner_account_id: uuid::Uuid,
        share: &ferrosa_memory_core::note_share::NoteShare,
    ) -> anyhow::Result<()> {
        delegate!(self, note_share_persist, owner_account_id, share)
    }

    async fn note_share_load(
        &self,
        share_id: uuid::Uuid,
    ) -> anyhow::Result<Option<(uuid::Uuid, ferrosa_memory_core::note_share::NoteShare)>> {
        delegate!(self, note_share_load, share_id)
    }

    async fn note_share_audit_read(
        &self,
        share_id: uuid::Uuid,
        recipient_account_id: uuid::Uuid,
        result: &str,
    ) -> anyhow::Result<()> {
        delegate!(
            self,
            note_share_audit_read,
            share_id,
            recipient_account_id,
            result
        )
    }

    async fn note_share_revoke_durable(
        &self,
        share_id: uuid::Uuid,
        owner_account_id: uuid::Uuid,
    ) -> anyhow::Result<bool> {
        delegate!(self, note_share_revoke_durable, share_id, owner_account_id)
    }

    // Delegate to the live CQL session so schema status reflects the actual
    // database, not the binary default. When disconnected this fails loudly
    // (NOT_CONNECTED_MSG) rather than reporting a fabricated db_version.
    async fn migration_status(
        &self,
    ) -> anyhow::Result<ferrosa_memory_core::migration::MigrationStatus> {
        delegate!(self, migration_status)
    }

    // Live cluster metadata from the ferrosa system tables. Fails loudly when
    // disconnected rather than fabricating topology.
    async fn cluster_info(
        &self,
        keyspace: &str,
    ) -> anyhow::Result<ferrosa_memory_core::storage::ClusterInfo> {
        delegate!(self, cluster_info, keyspace)
    }

    // --- Remote teacher/learner storage operations ---

    async fn remote_put(&self, ctx: &TenantContext, remote: &MemoryRemote) -> anyhow::Result<()> {
        delegate!(self, remote_put, ctx, remote)
    }

    async fn remote_get(
        &self,
        ctx: &TenantContext,
        remote_id: uuid::Uuid,
    ) -> anyhow::Result<Option<MemoryRemote>> {
        delegate!(self, remote_get, ctx, remote_id)
    }

    async fn remote_list(
        &self,
        ctx: &TenantContext,
        limit: usize,
    ) -> anyhow::Result<Vec<MemoryRemote>> {
        delegate!(self, remote_list, ctx, limit)
    }

    async fn remote_policy_put(
        &self,
        ctx: &TenantContext,
        fact: &RemotePolicyFact,
    ) -> anyhow::Result<()> {
        delegate!(self, remote_policy_put, ctx, fact)
    }

    async fn remote_policy_list(
        &self,
        ctx: &TenantContext,
        remote_id: uuid::Uuid,
    ) -> anyhow::Result<Vec<RemotePolicyFact>> {
        delegate!(self, remote_policy_list, ctx, remote_id)
    }

    async fn teaching_packet_put(
        &self,
        ctx: &TenantContext,
        remote_id: uuid::Uuid,
        packet: &TeachingPacket,
    ) -> anyhow::Result<()> {
        delegate!(self, teaching_packet_put, ctx, remote_id, packet)
    }

    async fn teaching_packet_get(
        &self,
        ctx: &TenantContext,
        remote_id: uuid::Uuid,
        packet_id: uuid::Uuid,
    ) -> anyhow::Result<Option<TeachingPacket>> {
        delegate!(self, teaching_packet_get, ctx, remote_id, packet_id)
    }

    async fn teaching_items_put(
        &self,
        ctx: &TenantContext,
        remote_id: uuid::Uuid,
        items: &[TeachingItem],
    ) -> anyhow::Result<()> {
        delegate!(self, teaching_items_put, ctx, remote_id, items)
    }

    async fn teaching_items_list_by_packet(
        &self,
        ctx: &TenantContext,
        packet_id: uuid::Uuid,
        limit: usize,
    ) -> anyhow::Result<Vec<TeachingItem>> {
        delegate!(self, teaching_items_list_by_packet, ctx, packet_id, limit)
    }

    async fn remote_stub_put(&self, ctx: &TenantContext, stub: &RemoteStub) -> anyhow::Result<()> {
        delegate!(self, remote_stub_put, ctx, stub)
    }

    async fn remote_stub_list_by_state(
        &self,
        ctx: &TenantContext,
        remote_id: uuid::Uuid,
        state: ImportState,
        limit: usize,
    ) -> anyhow::Result<Vec<RemoteStub>> {
        delegate!(
            self,
            remote_stub_list_by_state,
            ctx,
            remote_id,
            state,
            limit
        )
    }

    async fn remote_stub_update_state(
        &self,
        ctx: &TenantContext,
        remote_id: uuid::Uuid,
        stub_id: uuid::Uuid,
        old_state: ImportState,
        new_state: ImportState,
    ) -> anyhow::Result<()> {
        delegate!(
            self,
            remote_stub_update_state,
            ctx,
            remote_id,
            stub_id,
            old_state,
            new_state
        )
    }

    async fn memory_provenance_put(
        &self,
        ctx: &TenantContext,
        provenance: &MemoryProvenance,
    ) -> anyhow::Result<()> {
        delegate!(self, memory_provenance_put, ctx, provenance)
    }

    async fn memory_provenance_list_by_entity(
        &self,
        ctx: &TenantContext,
        local_entity_id: uuid::Uuid,
    ) -> anyhow::Result<Vec<MemoryProvenance>> {
        delegate!(self, memory_provenance_list_by_entity, ctx, local_entity_id)
    }

    async fn memory_conflict_put(
        &self,
        ctx: &TenantContext,
        conflict: &MemoryConflict,
    ) -> anyhow::Result<()> {
        delegate!(self, memory_conflict_put, ctx, conflict)
    }

    async fn memory_conflict_list_by_entity(
        &self,
        ctx: &TenantContext,
        local_entity_id: uuid::Uuid,
    ) -> anyhow::Result<Vec<MemoryConflict>> {
        delegate!(self, memory_conflict_list_by_entity, ctx, local_entity_id)
    }

    async fn memory_conflict_resolve(
        &self,
        ctx: &TenantContext,
        local_entity_id: uuid::Uuid,
        conflict_id: uuid::Uuid,
    ) -> anyhow::Result<()> {
        delegate!(
            self,
            memory_conflict_resolve,
            ctx,
            local_entity_id,
            conflict_id
        )
    }

    async fn memory_feedback_put(
        &self,
        ctx: &TenantContext,
        feedback: &MemoryFeedback,
    ) -> anyhow::Result<()> {
        delegate!(self, memory_feedback_put, ctx, feedback)
    }

    async fn memory_feedback_list_by_target(
        &self,
        ctx: &TenantContext,
        remote_id: uuid::Uuid,
        target_id: uuid::Uuid,
    ) -> anyhow::Result<Vec<MemoryFeedback>> {
        delegate!(
            self,
            memory_feedback_list_by_target,
            ctx,
            remote_id,
            target_id
        )
    }

    async fn import_batch_put(
        &self,
        ctx: &TenantContext,
        batch: &ImportBatch,
    ) -> anyhow::Result<()> {
        delegate!(self, import_batch_put, ctx, batch)
    }

    async fn import_batch_get(
        &self,
        ctx: &TenantContext,
        remote_id: uuid::Uuid,
        batch_id: uuid::Uuid,
    ) -> anyhow::Result<Option<ImportBatch>> {
        delegate!(self, import_batch_get, ctx, remote_id, batch_id)
    }

    async fn consolidation_request_upsert(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
    ) -> anyhow::Result<()> {
        delegate!(self, consolidation_request_upsert, ctx, session_id)
    }

    async fn consolidation_request_claim(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        lease_owner: &str,
        lease_expires_at: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<bool> {
        delegate!(
            self,
            consolidation_request_claim,
            ctx,
            session_id,
            lease_owner,
            lease_expires_at
        )
    }

    async fn consolidation_request_renew(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        lease_owner: &str,
        lease_expires_at: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<bool> {
        delegate!(
            self,
            consolidation_request_renew,
            ctx,
            session_id,
            lease_owner,
            lease_expires_at
        )
    }

    async fn consolidation_request_complete(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        lease_owner: &str,
        result: ferrosa_memory_core::types::ConsolidationResult,
        open_run: Option<ferrosa_memory_core::types::OpenRun>,
    ) -> anyhow::Result<()> {
        delegate!(
            self,
            consolidation_request_complete,
            ctx,
            session_id,
            lease_owner,
            result,
            open_run
        )
    }

    async fn consolidation_request_get(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
    ) -> anyhow::Result<Option<ferrosa_memory_core::types::ConsolidationRequest>> {
        delegate!(self, consolidation_request_get, ctx, session_id)
    }

    async fn consolidation_request_stream_pending(
        &self,
        ctx: TenantContext,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<uuid::Uuid>>,
    ) {
        // Hand-written rather than `delegate!` because this yields `()` — the
        // macro inspects a `Result` return to detect connection loss.
        //
        // A missing connection is reported THROUGH the channel. Returning
        // quietly would make "cannot reach the database" indistinguishable
        // from "no work outstanding", which is exactly how the invented-tenant
        // bug stayed invisible for two months.
        let conn_gen = self.current_generation();
        match self.current_cql().await {
            Some(cql) => cql.consolidation_request_stream_pending(ctx, tx).await,
            None => {
                self.mark_disconnected(conn_gen).await;
                let _ = tx
                    .send(Err(anyhow::anyhow!(
                        "consolidation stream unavailable: no CQL connection"
                    )))
                    .await;
            }
        }
    }

    async fn consolidation_run_insert(
        &self,
        ctx: &TenantContext,
        run: &ferrosa_memory_core::types::ConsolidationRun,
    ) -> anyhow::Result<()> {
        delegate!(self, consolidation_run_insert, ctx, run)
    }

    async fn consolidation_run_get_latest(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
    ) -> anyhow::Result<Option<ferrosa_memory_core::types::ConsolidationRun>> {
        delegate!(self, consolidation_run_get_latest, ctx, session_id)
    }

    async fn plan_put(&self, ctx: &TenantContext, node: &PlanNode) -> anyhow::Result<()> {
        delegate!(self, plan_put, ctx, node)
    }

    async fn plan_get(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        max_depth: Option<i32>,
    ) -> anyhow::Result<Vec<PlanNode>> {
        delegate!(self, plan_get, ctx, session_id, max_depth)
    }

    async fn plan_update_status(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        depth: i32,
        subtask_id: &str,
        status: PlanStatus,
        outcome_summary: Option<&str>,
    ) -> anyhow::Result<()> {
        delegate!(
            self,
            plan_update_status,
            ctx,
            session_id,
            depth,
            subtask_id,
            status,
            outcome_summary
        )
    }

    async fn session_task_put(
        &self,
        ctx: &TenantContext,
        task: &SessionTask,
    ) -> anyhow::Result<()> {
        delegate!(self, session_task_put, ctx, task)
    }

    async fn session_task_get(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        task_id: uuid::Uuid,
    ) -> anyhow::Result<Option<SessionTask>> {
        delegate!(self, session_task_get, ctx, session_id, task_id)
    }

    async fn session_task_list(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        status: Option<SessionTaskStatus>,
    ) -> anyhow::Result<Vec<SessionTask>> {
        delegate!(self, session_task_list, ctx, session_id, status)
    }

    async fn session_task_list_by_workspace(
        &self,
        ctx: &TenantContext,
        workspace: &str,
        status: SessionTaskStatus,
    ) -> anyhow::Result<Vec<SessionTask>> {
        delegate!(self, session_task_list_by_workspace, ctx, workspace, status)
    }

    async fn session_task_alias_put(
        &self,
        ctx: &TenantContext,
        alias: &SessionTaskAlias,
    ) -> anyhow::Result<()> {
        delegate!(self, session_task_alias_put, ctx, alias)
    }

    async fn session_task_alias_get(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        alias_scope: &str,
        alias: &str,
    ) -> anyhow::Result<Option<SessionTaskAlias>> {
        delegate!(
            self,
            session_task_alias_get,
            ctx,
            session_id,
            alias_scope,
            alias
        )
    }

    async fn session_task_focus_set(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        entries: &[SessionTaskFocusEntry],
    ) -> anyhow::Result<()> {
        delegate!(self, session_task_focus_set, ctx, session_id, entries)
    }

    async fn session_task_focus_get(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
    ) -> anyhow::Result<Vec<SessionTaskFocusEntry>> {
        delegate!(self, session_task_focus_get, ctx, session_id)
    }

    async fn session_task_event_put(
        &self,
        ctx: &TenantContext,
        event: &SessionTaskEvent,
    ) -> anyhow::Result<()> {
        delegate!(self, session_task_event_put, ctx, event)
    }

    async fn session_task_policy_get(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
    ) -> anyhow::Result<Option<SessionTaskPolicy>> {
        delegate!(self, session_task_policy_get, ctx, session_id)
    }

    async fn session_task_policy_put(
        &self,
        ctx: &TenantContext,
        policy: &SessionTaskPolicy,
    ) -> anyhow::Result<()> {
        delegate!(self, session_task_policy_put, ctx, policy)
    }

    async fn fold_put(&self, ctx: &TenantContext, entry: &FoldEntry) -> anyhow::Result<()> {
        delegate!(self, fold_put, ctx, entry)
    }

    async fn fold_get(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        fold_id: uuid::Uuid,
    ) -> anyhow::Result<Option<FoldEntry>> {
        delegate!(self, fold_get, ctx, session_id, fold_id)
    }

    async fn fold_append(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        fold_id: uuid::Uuid,
        text: &str,
    ) -> anyhow::Result<()> {
        delegate!(self, fold_append, ctx, session_id, fold_id, text)
    }

    async fn fold_complete(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        fold_id: uuid::Uuid,
        summary: &str,
        embedding: Vec<f32>,
        compression_ratio: f64,
    ) -> anyhow::Result<()> {
        delegate!(
            self,
            fold_complete,
            ctx,
            session_id,
            fold_id,
            summary,
            embedding,
            compression_ratio
        )
    }

    async fn fold_search(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        query_embedding: &[f32],
        k: usize,
        include_raw: bool,
    ) -> anyhow::Result<Vec<FoldSummary>> {
        delegate!(
            self,
            fold_search,
            ctx,
            session_id,
            query_embedding,
            k,
            include_raw
        )
    }

    async fn entity_put(&self, ctx: &TenantContext, entry: &EntityEntry) -> anyhow::Result<()> {
        delegate!(self, entity_put, ctx, entry)
    }

    async fn entity_find_phonetic(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        name: &str,
    ) -> anyhow::Result<Vec<EntityEntry>> {
        delegate!(self, entity_find_phonetic, ctx, session_id, name)
    }

    async fn entity_find_by_exact_name(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        name: &str,
        entity_type: &str,
    ) -> anyhow::Result<Option<EntityEntry>> {
        delegate!(
            self,
            entity_find_by_exact_name,
            ctx,
            session_id,
            name,
            entity_type
        )
    }

    async fn entity_get_by_id(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        entity_id: uuid::Uuid,
    ) -> anyhow::Result<Option<EntityEntry>> {
        delegate!(self, entity_get_by_id, ctx, session_id, entity_id)
    }

    async fn entity_find_session(
        &self,
        ctx: &TenantContext,
        entity_id: uuid::Uuid,
    ) -> anyhow::Result<Option<uuid::Uuid>> {
        delegate!(self, entity_find_session, ctx, entity_id)
    }

    async fn entity_get_batch(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        entity_ids: &[uuid::Uuid],
    ) -> anyhow::Result<Vec<EntityEntry>> {
        let conn_gen = self.current_generation();
        let cql = self.current_cql().await;
        match cql {
            Some(cql) => {
                let result = cql.entity_get_batch(ctx, session_id, entity_ids).await;
                if let Err(ref e) = result
                    && is_connection_error(e)
                {
                    self.mark_disconnected(conn_gen).await;
                }
                result
            }
            None => Err(anyhow::anyhow!(NOT_CONNECTED_MSG)),
        }
    }

    async fn entity_search_ann(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        query_embedding: &[f32],
        k: usize,
    ) -> anyhow::Result<Vec<EntityEntry>> {
        delegate!(self, entity_search_ann, ctx, session_id, query_embedding, k)
    }

    async fn entity_find_content_fts(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        query: &str,
        k: usize,
    ) -> anyhow::Result<Vec<EntityEntry>> {
        delegate!(self, entity_find_content_fts, ctx, session_id, query, k)
    }

    // The following forwards were also missing from ReconnectingStorage. Each
    // has an optimized CqlStorage impl that the MCP was silently bypassing in
    // favor of the trait's slower fallback default (full-scan / load-all-into-
    // memory). Results stayed correct (the fallbacks delegate to forwarded
    // list methods) but lost the indexed/streaming optimizations.
    async fn entity_find_by_exact_name_any_session(
        &self,
        ctx: &TenantContext,
        name: &str,
        entity_type: &str,
    ) -> anyhow::Result<Option<EntityEntry>> {
        delegate!(
            self,
            entity_find_by_exact_name_any_session,
            ctx,
            name,
            entity_type
        )
    }

    async fn entity_list_matching(
        &self,
        ctx: &TenantContext,
        query: EntityListQuery,
    ) -> anyhow::Result<Vec<EntityEntry>> {
        delegate!(self, entity_list_matching, ctx, query)
    }

    async fn entity_text_scan_bounded(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        cap: usize,
        budget: ferrosa_memory_core::storage::TextScanBudget,
    ) -> anyhow::Result<ferrosa_memory_core::storage::TextScan> {
        delegate!(
            self,
            entity_text_scan_bounded,
            ctx,
            session_id,
            query,
            cap,
            budget
        )
    }

    async fn entity_session_counts(
        &self,
        ctx: &TenantContext,
        budget: ferrosa_memory_core::storage::TextScanBudget,
    ) -> anyhow::Result<ferrosa_memory_core::storage::SessionCountScan> {
        delegate!(self, entity_session_counts, ctx, budget)
    }

    async fn entity_session_partitions(
        &self,
        ctx: &TenantContext,
        budget: ferrosa_memory_core::storage::TextScanBudget,
        progress_every: usize,
        progress: &mut (dyn FnMut(&ferrosa_memory_core::storage::SessionPartitionScan) + Send),
    ) -> anyhow::Result<ferrosa_memory_core::storage::SessionPartitionScan> {
        delegate!(
            self,
            entity_session_partitions,
            ctx,
            budget,
            progress_every,
            progress
        )
    }

    async fn entity_stream_session(
        &self,
        ctx: TenantContext,
        session_id: uuid::Uuid,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<EntityEntry>>>,
    ) {
        match self.current_cql().await {
            Some(cql) => {
                cql.entity_stream_session(ctx, session_id, chunk_size, tx)
                    .await
            }
            None => {
                let _ = tx.send(Err(anyhow::anyhow!(NOT_CONNECTED_MSG))).await;
            }
        }
    }

    async fn fold_stream_all(
        &self,
        ctx: TenantContext,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<FoldEntry>>>,
    ) {
        match self.current_cql().await {
            Some(cql) => cql.fold_stream_all(ctx, chunk_size, tx).await,
            None => {
                let _ = tx.send(Err(anyhow::anyhow!(NOT_CONNECTED_MSG))).await;
            }
        }
    }

    async fn typed_edge_stream_session(
        &self,
        ctx: TenantContext,
        session_id: uuid::Uuid,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TypedEdge>>>,
    ) {
        match self.current_cql().await {
            Some(cql) => {
                cql.typed_edge_stream_session(ctx, session_id, chunk_size, tx)
                    .await
            }
            None => {
                let _ = tx.send(Err(anyhow::anyhow!(NOT_CONNECTED_MSG))).await;
            }
        }
    }

    async fn entity_count(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
    ) -> anyhow::Result<usize> {
        delegate!(self, entity_count, ctx, session_id)
    }

    async fn entity_count_matching(
        &self,
        ctx: &TenantContext,
        query: EntityListQuery,
    ) -> anyhow::Result<usize> {
        delegate!(self, entity_count_matching, ctx, query)
    }

    async fn fold_count(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
    ) -> anyhow::Result<usize> {
        delegate!(self, fold_count, ctx, session_id)
    }

    async fn memo_count(&self, ctx: &TenantContext) -> anyhow::Result<usize> {
        delegate!(self, memo_count, ctx)
    }

    async fn entity_update_state(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        entity_id: uuid::Uuid,
        state: MemoryState,
    ) -> anyhow::Result<()> {
        delegate!(self, entity_update_state, ctx, session_id, entity_id, state)
    }

    async fn entity_delete(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        entity_id: uuid::Uuid,
    ) -> anyhow::Result<bool> {
        delegate!(self, entity_delete, ctx, session_id, entity_id)
    }

    async fn retraction_put(
        &self,
        ctx: &TenantContext,
        rec: &RetractionRecord,
    ) -> anyhow::Result<()> {
        delegate!(self, retraction_put, ctx, rec)
    }

    async fn retraction_get_latest(
        &self,
        ctx: &TenantContext,
        object_id: uuid::Uuid,
    ) -> anyhow::Result<Option<RetractionRecord>> {
        delegate!(self, retraction_get_latest, ctx, object_id)
    }

    async fn retraction_list_purgeable(
        &self,
        ctx: &TenantContext,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<Vec<RetractionRecord>> {
        delegate!(self, retraction_list_purgeable, ctx, now)
    }

    async fn retraction_delete(
        &self,
        ctx: &TenantContext,
        object_id: uuid::Uuid,
        retracted_at: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        delegate!(self, retraction_delete, ctx, object_id, retracted_at)
    }

    async fn forget_journal_put(
        &self,
        ctx: &TenantContext,
        entry: &ForgetJournalEntry,
    ) -> anyhow::Result<()> {
        delegate!(self, forget_journal_put, ctx, entry)
    }

    async fn forget_journal_insert_if_absent(
        &self,
        ctx: &TenantContext,
        entry: &ForgetJournalEntry,
    ) -> anyhow::Result<bool> {
        delegate!(self, forget_journal_insert_if_absent, ctx, entry)
    }

    async fn forget_journal_update_status(
        &self,
        ctx: &TenantContext,
        forget_id: uuid::Uuid,
        status: &str,
        step_states_json: &str,
        updated_at: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        delegate!(
            self,
            forget_journal_update_status,
            ctx,
            forget_id,
            status,
            step_states_json,
            updated_at
        )
    }

    async fn forget_journal_claim(
        &self,
        ctx: &TenantContext,
        created_at: chrono::DateTime<chrono::Utc>,
        forget_id: uuid::Uuid,
        observed: Option<i32>,
        next_version: i32,
        expires_at: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<bool> {
        delegate!(
            self,
            forget_journal_claim,
            ctx,
            created_at,
            forget_id,
            observed,
            next_version,
            expires_at
        )
    }

    async fn forget_journal_get(
        &self,
        ctx: &TenantContext,
        forget_id: uuid::Uuid,
    ) -> anyhow::Result<Option<ForgetJournalEntry>> {
        delegate!(self, forget_journal_get, ctx, forget_id)
    }

    async fn forget_journal_list_unfinished(
        &self,
        ctx: &TenantContext,
    ) -> anyhow::Result<Vec<ForgetJournalEntry>> {
        delegate!(self, forget_journal_list_unfinished, ctx)
    }

    async fn entity_list_session(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
    ) -> anyhow::Result<Vec<EntityEntry>> {
        delegate!(self, entity_list_session, ctx, session_id)
    }

    async fn scene_put(&self, ctx: &TenantContext, scene: &MemScene) -> anyhow::Result<()> {
        delegate!(self, scene_put, ctx, scene)
    }

    async fn scene_list_session(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
    ) -> anyhow::Result<Vec<MemScene>> {
        delegate!(self, scene_list_session, ctx, session_id)
    }

    async fn profile_put(&self, ctx: &TenantContext, profile: &MemProfile) -> anyhow::Result<()> {
        delegate!(self, profile_put, ctx, profile)
    }

    async fn profile_get(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
    ) -> anyhow::Result<Option<MemProfile>> {
        delegate!(self, profile_get, ctx, session_id)
    }

    async fn trace_put(&self, ctx: &TenantContext, trace: &RetrievalTrace) -> anyhow::Result<()> {
        delegate!(self, trace_put, ctx, trace)
    }

    async fn trace_list_session(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        limit: usize,
    ) -> anyhow::Result<Vec<RetrievalTrace>> {
        delegate!(self, trace_list_session, ctx, session_id, limit)
    }

    async fn foresight_put(&self, ctx: &TenantContext, fact: &ForesightFact) -> anyhow::Result<()> {
        delegate!(self, foresight_put, ctx, fact)
    }

    async fn foresight_list_session(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
    ) -> anyhow::Result<Vec<ForesightFact>> {
        delegate!(self, foresight_list_session, ctx, session_id)
    }

    async fn entity_counts_by_type_and_state(
        &self,
        ctx: &TenantContext,
        query: EntityListQuery,
    ) -> anyhow::Result<Vec<EntityTypeStateCount>> {
        delegate!(self, entity_counts_by_type_and_state, ctx, query)
    }

    async fn entity_source_record(
        &self,
        ctx: &TenantContext,
        draft: ferrosa_memory_core::tier_store::SourceDraft,
    ) -> anyhow::Result<ferrosa_memory_core::tier_store::EntitySource> {
        delegate!(self, entity_source_record, ctx, draft)
    }

    async fn document_chunk_put(
        &self,
        ctx: &TenantContext,
        chunk: &DocumentChunk,
    ) -> anyhow::Result<()> {
        delegate!(self, document_chunk_put, ctx, chunk)
    }

    async fn item_locate(
        &self,
        ctx: &TenantContext,
        item_id: uuid::Uuid,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::types::ItemLocation>> {
        delegate!(self, item_locate, ctx, item_id)
    }

    async fn board_task_get(
        &self,
        ctx: &TenantContext,
        task_id: &str,
    ) -> anyhow::Result<Option<ferrosa_memory_core::task_board_search::BoardTask>> {
        delegate!(self, board_task_get, ctx, task_id)
    }

    async fn document_chunk_get(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        chunk_id: uuid::Uuid,
    ) -> anyhow::Result<Option<DocumentChunk>> {
        delegate!(self, document_chunk_get, ctx, session_id, chunk_id)
    }

    async fn document_chunk_search_bm25(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        query: &str,
        k: usize,
    ) -> anyhow::Result<Vec<DocumentChunk>> {
        delegate!(self, document_chunk_search_bm25, ctx, session_id, query, k)
    }

    async fn document_chunk_search_phonetic(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        query: &str,
        k: usize,
    ) -> anyhow::Result<Vec<DocumentChunk>> {
        delegate!(
            self,
            document_chunk_search_phonetic,
            ctx,
            session_id,
            query,
            k
        )
    }

    async fn document_chunk_search_ann(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        query_embedding: &[f32],
        k: usize,
    ) -> anyhow::Result<Vec<DocumentChunk>> {
        delegate!(
            self,
            document_chunk_search_ann,
            ctx,
            session_id,
            query_embedding,
            k
        )
    }

    async fn document_chunk_count(
        &self,
        ctx: &TenantContext,
        session_id: Option<uuid::Uuid>,
    ) -> anyhow::Result<usize> {
        delegate!(self, document_chunk_count, ctx, session_id)
    }

    async fn entity_list_all(&self, ctx: &TenantContext) -> anyhow::Result<Vec<EntityEntry>> {
        delegate!(self, entity_list_all, ctx)
    }

    async fn entity_stream_all(
        &self,
        ctx: TenantContext,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<EntityEntry>>>,
    ) {
        let cql = self.current_cql().await;
        match cql {
            Some(cql) => cql.entity_stream_all(ctx, chunk_size, tx).await,
            None => {
                let _ = tx.send(Err(anyhow::anyhow!(NOT_CONNECTED_MSG))).await;
            }
        }
    }

    async fn fold_list_all(
        &self,
        ctx: &TenantContext,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::types::FoldEntry>> {
        delegate!(self, fold_list_all, ctx)
    }

    async fn temporal_list_all(
        &self,
        ctx: &TenantContext,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::types::TemporalEvent>> {
        delegate!(self, temporal_list_all, ctx)
    }

    async fn temporal_put(&self, ctx: &TenantContext, event: &TemporalEvent) -> anyhow::Result<()> {
        delegate!(self, temporal_put, ctx, event)
    }

    async fn temporal_get_current(
        &self,
        ctx: &TenantContext,
        entity_id: uuid::Uuid,
    ) -> anyhow::Result<Option<TemporalEvent>> {
        delegate!(self, temporal_get_current, ctx, entity_id)
    }

    async fn temporal_invalidate(
        &self,
        ctx: &TenantContext,
        entity_id: uuid::Uuid,
        event_id: uuid::Uuid,
    ) -> anyhow::Result<()> {
        delegate!(self, temporal_invalidate, ctx, entity_id, event_id)
    }

    async fn feedback_put(
        &self,
        ctx: &TenantContext,
        outcome: &FeedbackOutcome,
    ) -> anyhow::Result<()> {
        delegate!(self, feedback_put, ctx, outcome)
    }

    async fn feedback_list_all(&self) -> anyhow::Result<Vec<FeedbackOutcome>> {
        let conn_gen = self.current_generation();
        let cql = self.current_cql().await;
        match cql {
            Some(cql) => {
                let result = cql.feedback_list_all().await;
                if let Err(ref e) = result
                    && is_connection_error(e)
                {
                    self.mark_disconnected(conn_gen).await;
                }
                result
            }
            None => Err(anyhow::anyhow!(NOT_CONNECTED_MSG)),
        }
    }

    async fn delete_session(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
    ) -> anyhow::Result<usize> {
        delegate!(self, delete_session, ctx, session_id)
    }

    async fn edge_folded_into(
        &self,
        ctx: &TenantContext,
        source: uuid::Uuid,
        target: uuid::Uuid,
        session: uuid::Uuid,
    ) -> anyhow::Result<()> {
        self.graph_client()?
            .put_folded_into_edge(ctx.tenant_id, session, source, target)
            .await
    }

    async fn edge_mentioned_in(
        &self,
        ctx: &TenantContext,
        entity: uuid::Uuid,
        fold: uuid::Uuid,
        session: uuid::Uuid,
    ) -> anyhow::Result<()> {
        self.graph_client()?
            .put_mentioned_in_edge(ctx.tenant_id, session, entity, fold)
            .await
    }

    async fn edge_co_occurs(
        &self,
        ctx: &TenantContext,
        a: uuid::Uuid,
        b: uuid::Uuid,
        session: uuid::Uuid,
        strength: f32,
    ) -> anyhow::Result<()> {
        self.graph_client()?
            .put_co_occurs_edge(ctx.tenant_id, session, a, b, strength)
            .await
    }

    async fn edge_prune_stale(
        &self,
        ctx: &TenantContext,
        cutoff: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<usize> {
        let graph = self.graph_client()?;
        let edges = graph.list_co_occurs_edges(ctx.tenant_id).await?;
        let mut pruned = 0;
        for edge in edges {
            let is_stale = edge.last_reinforced.is_none_or(|ts| ts < cutoff);
            if !is_stale {
                continue;
            }
            graph
                .delete_co_occurs_edge(ctx.tenant_id, edge.src_id, edge.dst_id)
                .await?;
            pruned += 1;
        }
        Ok(pruned)
    }

    async fn edge_decay_weights(
        &self,
        ctx: &TenantContext,
        factor: f64,
        period_secs: u64,
        as_of: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<usize> {
        let graph = self.graph_client()?;
        let edges = graph.list_co_occurs_edges(ctx.tenant_id).await?;
        let mut decayed = 0;
        for edge in edges {
            let strength = ferrosa_memory_core::graph::decayed_co_occurs_strength(
                &edge,
                as_of,
                factor,
                period_secs,
            )?;
            // An edge with no clock yet starts one at its current strength.
            graph
                .set_co_occurs_decayed(
                    ctx.tenant_id,
                    edge.src_id,
                    edge.dst_id,
                    strength.unwrap_or(edge.strength),
                    as_of,
                )
                .await?;
            decayed += usize::from(strength.is_some());
        }
        Ok(decayed)
    }

    async fn edge_supersedes(
        &self,
        ctx: &TenantContext,
        new_id: uuid::Uuid,
        old_id: uuid::Uuid,
        entity: uuid::Uuid,
    ) -> anyhow::Result<()> {
        self.graph_client()?
            .put_supersedes_edge(ctx.tenant_id, entity, new_id, old_id)
            .await
    }

    async fn edge_list_session(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
    ) -> anyhow::Result<Vec<(uuid::Uuid, uuid::Uuid, String)>> {
        delegate!(self, edge_list_session, ctx, session_id)
    }

    async fn edge_list_all(
        &self,
        ctx: &TenantContext,
    ) -> anyhow::Result<Vec<(uuid::Uuid, uuid::Uuid, String)>> {
        delegate!(self, edge_list_all, ctx)
    }

    async fn edge_stream_all(
        &self,
        ctx: TenantContext,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<(uuid::Uuid, uuid::Uuid, String)>>>,
    ) {
        let cql = self.current_cql().await;
        match cql {
            Some(cql) => cql.edge_stream_all(ctx, chunk_size, tx).await,
            None => {
                let _ = tx.send(Err(anyhow::anyhow!(NOT_CONNECTED_MSG))).await;
            }
        }
    }

    async fn edge_list_for_entity(
        &self,
        ctx: &TenantContext,
        entity_id: uuid::Uuid,
    ) -> anyhow::Result<Vec<(uuid::Uuid, String)>> {
        delegate!(self, edge_list_for_entity, ctx, entity_id)
    }

    async fn intention_put(
        &self,
        ctx: &TenantContext,
        intention: &ferrosa_memory_core::intention::Intention,
    ) -> anyhow::Result<()> {
        delegate!(self, intention_put, ctx, intention)
    }

    async fn intention_list(
        &self,
        ctx: &TenantContext,
        repo: &str,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::intention::Intention>> {
        delegate!(self, intention_list, ctx, repo)
    }

    async fn intention_list_all(
        &self,
        ctx: &TenantContext,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::intention::Intention>> {
        delegate!(self, intention_list_all, ctx)
    }

    async fn intention_update_status(
        &self,
        ctx: &TenantContext,
        repo: &str,
        id: uuid::Uuid,
        status: &str,
        triggered_at: Option<chrono::DateTime<chrono::Utc>>,
        completed_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> anyhow::Result<()> {
        delegate!(
            self,
            intention_update_status,
            ctx,
            repo,
            id,
            status,
            triggered_at,
            completed_at
        )
    }

    async fn tool_usage_put(
        &self,
        ctx: &TenantContext,
        tool_name: &str,
        repo: &str,
        input_bytes: i32,
        output_bytes: i32,
        estimated_tokens: i32,
        latency_ms: i32,
        error: bool,
    ) -> anyhow::Result<()> {
        let cql = self.current_cql().await;
        match cql {
            Some(cql) => {
                let result = cql
                    .tool_usage_put(
                        ctx,
                        tool_name,
                        repo,
                        input_bytes,
                        output_bytes,
                        estimated_tokens,
                        latency_ms,
                        error,
                    )
                    .await;
                if result.is_err() {
                    return Err(anyhow::anyhow!("tool usage logging failed"));
                }
                Ok(())
            }
            None => Err(anyhow::anyhow!(NOT_CONNECTED_MSG)),
        }
    }

    async fn tool_usage_query(
        &self,
        ctx: &TenantContext,
        day: &str,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::types::ToolUsageRow>> {
        delegate!(self, tool_usage_query, ctx, day)
    }

    async fn audit_put(
        &self,
        ctx: &TenantContext,
        entry: &ferrosa_memory_core::types::AuditEntry,
    ) -> anyhow::Result<()> {
        delegate!(self, audit_put, ctx, entry)
    }

    async fn memo_total_hits(&self, ctx: &TenantContext) -> anyhow::Result<i64> {
        delegate!(self, memo_total_hits, ctx)
    }

    async fn fold_count_by_status(
        &self,
        ctx: &TenantContext,
        status: ferrosa_memory_core::types::FoldStatus,
    ) -> anyhow::Result<usize> {
        delegate!(self, fold_count_by_status, ctx, status)
    }

    async fn temporal_count(&self, ctx: &TenantContext) -> anyhow::Result<usize> {
        delegate!(self, temporal_count, ctx)
    }

    async fn edge_count(&self, ctx: &TenantContext) -> anyhow::Result<usize> {
        delegate!(self, edge_count, ctx)
    }

    /// A disconnected storage has no count to report, and must not imply one:
    /// the snapshot comes back stale so callers see "unknown", not zero.
    async fn stats_edge_count_snapshot(
        &self,
        ctx: &TenantContext,
        session_id: Option<uuid::Uuid>,
    ) -> ferrosa_memory_core::storage::EdgeCountSnapshot {
        match self.current_cql().await {
            Some(cql) => cql.stats_edge_count_snapshot(ctx, session_id).await,
            None => ferrosa_memory_core::storage::EdgeCountSnapshot {
                stale: true,
                ..Default::default()
            },
        }
    }

    async fn edge_counts_by_bucket(
        &self,
        ctx: &TenantContext,
    ) -> anyhow::Result<std::collections::BTreeMap<String, usize>> {
        delegate!(self, edge_counts_by_bucket, ctx)
    }

    // --- Warmth operations (Sprint 5) ---

    async fn warmth_get(
        &self,
        ctx: &TenantContext,
        entity_id: uuid::Uuid,
    ) -> anyhow::Result<Option<ferrosa_memory_core::types::WarmthEntry>> {
        delegate!(self, warmth_get, ctx, entity_id)
    }

    async fn warmth_put(
        &self,
        ctx: &TenantContext,
        entry: &ferrosa_memory_core::types::WarmthEntry,
    ) -> anyhow::Result<()> {
        delegate!(self, warmth_put, ctx, entry)
    }

    async fn warmth_boost(
        &self,
        ctx: &TenantContext,
        entity_id: uuid::Uuid,
        amount: f64,
        session_id: uuid::Uuid,
    ) -> anyhow::Result<()> {
        delegate!(self, warmth_boost, ctx, entity_id, amount, session_id)
    }

    async fn warmth_list_session(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::types::WarmthEntry>> {
        delegate!(self, warmth_list_session, ctx, session_id)
    }

    async fn warmth_decay_all(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        as_of: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<usize> {
        delegate!(self, warmth_decay_all, ctx, session_id, as_of)
    }

    async fn warmth_delete(
        &self,
        ctx: &TenantContext,
        entity_id: uuid::Uuid,
    ) -> anyhow::Result<()> {
        delegate!(self, warmth_delete, ctx, entity_id)
    }

    async fn context_segment_put(
        &self,
        ctx: &TenantContext,
        segment: &ContextSegment,
    ) -> anyhow::Result<()> {
        delegate!(self, context_segment_put, ctx, segment)
    }

    async fn context_segment_get(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        segment_id: uuid::Uuid,
    ) -> anyhow::Result<Option<ContextSegment>> {
        delegate!(self, context_segment_get, ctx, session_id, segment_id)
    }

    async fn context_segment_get_by_hash(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        content_hash: &str,
    ) -> anyhow::Result<Option<ContextSegment>> {
        delegate!(
            self,
            context_segment_get_by_hash,
            ctx,
            session_id,
            content_hash
        )
    }

    async fn context_segment_search_bm25(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        query: &str,
        k: usize,
    ) -> anyhow::Result<Vec<ContextSegment>> {
        delegate!(self, context_segment_search_bm25, ctx, session_id, query, k)
    }

    async fn context_segment_search_ann(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        query_embedding: &[f32],
        k: usize,
    ) -> anyhow::Result<Vec<ContextSegment>> {
        delegate!(
            self,
            context_segment_search_ann,
            ctx,
            session_id,
            query_embedding,
            k
        )
    }

    async fn context_segment_count(
        &self,
        ctx: &TenantContext,
        session_id: Option<uuid::Uuid>,
    ) -> anyhow::Result<usize> {
        delegate!(self, context_segment_count, ctx, session_id)
    }

    async fn temporal_edge_put(
        &self,
        ctx: &TenantContext,
        edge: &TemporalEdge,
    ) -> anyhow::Result<()> {
        delegate!(self, temporal_edge_put, ctx, edge)
    }

    async fn temporal_edge_list_from(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        src_id: uuid::Uuid,
        edge_type: &str,
    ) -> anyhow::Result<Vec<TemporalEdge>> {
        delegate!(
            self,
            temporal_edge_list_from,
            ctx,
            session_id,
            src_id,
            edge_type
        )
    }

    async fn temporal_edge_stream_session(
        &self,
        ctx: TenantContext,
        session_id: uuid::Uuid,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TemporalEdge>>>,
    ) {
        // Clone the CQL backend (drops the reconnect read lock) before awaiting
        // stream sends, then delegate to CqlStorage's paged-cursor override so
        // production never materializes the temporal edge set.
        let cql = self.current_cql().await;
        match cql {
            Some(cql) => {
                cql.temporal_edge_stream_session(ctx, session_id, chunk_size, tx)
                    .await
            }
            None => {
                let _ = tx.send(Err(anyhow::anyhow!(NOT_CONNECTED_MSG))).await;
            }
        }
    }

    async fn temporal_edge_stream_all(
        &self,
        ctx: TenantContext,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TemporalEdge>>>,
    ) {
        let cql = self.current_cql().await;
        match cql {
            Some(cql) => cql.temporal_edge_stream_all(ctx, chunk_size, tx).await,
            None => {
                let _ = tx.send(Err(anyhow::anyhow!(NOT_CONNECTED_MSG))).await;
            }
        }
    }

    async fn temporal_edge_count(
        &self,
        ctx: &TenantContext,
        session_id: Option<uuid::Uuid>,
    ) -> anyhow::Result<usize> {
        delegate!(self, temporal_edge_count, ctx, session_id)
    }

    async fn confidence_put(
        &self,
        ctx: &TenantContext,
        score: &ferrosa_memory_core::types::ConfidenceScore,
    ) -> anyhow::Result<()> {
        delegate!(self, confidence_put, ctx, score)
    }

    async fn confidence_get(
        &self,
        ctx: &TenantContext,
        entity_id: uuid::Uuid,
        fact_hash: &str,
    ) -> anyhow::Result<Option<ferrosa_memory_core::types::ConfidenceScore>> {
        delegate!(self, confidence_get, ctx, entity_id, fact_hash)
    }

    // --- Forget / cascade-cleanup operations (CQL-backed) ---

    async fn confidence_delete_by_entity(
        &self,
        ctx: &TenantContext,
        entity_id: uuid::Uuid,
    ) -> anyhow::Result<()> {
        delegate!(self, confidence_delete_by_entity, ctx, entity_id)
    }

    async fn temporal_delete_by_entity(
        &self,
        ctx: &TenantContext,
        entity_id: uuid::Uuid,
    ) -> anyhow::Result<usize> {
        delegate!(self, temporal_delete_by_entity, ctx, entity_id)
    }

    async fn provenance_delete_by_entity(
        &self,
        ctx: &TenantContext,
        entity_id: uuid::Uuid,
    ) -> anyhow::Result<usize> {
        delegate!(self, provenance_delete_by_entity, ctx, entity_id)
    }

    async fn derived_cache_delete_by_entity(
        &self,
        ctx: &TenantContext,
        entity_id: uuid::Uuid,
    ) -> anyhow::Result<usize> {
        delegate!(self, derived_cache_delete_by_entity, ctx, entity_id)
    }

    // --- Rule registry operations (Sprint 5) ---

    async fn rule_put(
        &self,
        ctx: &TenantContext,
        entry: &ferrosa_memory_core::types::RuleEntry,
    ) -> anyhow::Result<()> {
        delegate!(self, rule_put, ctx, entry)
    }

    async fn rule_list_family(
        &self,
        ctx: &TenantContext,
        family: &str,
        state: ferrosa_memory_core::types::RuleState,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::types::RuleEntry>> {
        delegate!(self, rule_list_family, ctx, family, state)
    }

    async fn rule_list_active(
        &self,
        ctx: &TenantContext,
        state: ferrosa_memory_core::types::RuleState,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::types::RuleEntry>> {
        delegate!(self, rule_list_active, ctx, state)
    }

    async fn rule_get(
        &self,
        ctx: &TenantContext,
        rule_id: &str,
    ) -> anyhow::Result<Option<ferrosa_memory_core::types::RuleEntry>> {
        delegate!(self, rule_get, ctx, rule_id)
    }

    async fn approval_append(
        &self,
        ctx: &TenantContext,
        entry: &ferrosa_memory_core::types::ApprovalEntry,
    ) -> anyhow::Result<()> {
        delegate!(self, approval_append, ctx, entry)
    }

    async fn approval_list(
        &self,
        ctx: &TenantContext,
        artifact_kind: &str,
        artifact_ref: &str,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::types::ApprovalEntry>> {
        delegate!(self, approval_list, ctx, artifact_kind, artifact_ref)
    }

    async fn approval_latest(
        &self,
        ctx: &TenantContext,
        artifact_kind: &str,
        artifact_ref: &str,
    ) -> anyhow::Result<Option<ferrosa_memory_core::types::ApprovalEntry>> {
        delegate!(self, approval_latest, ctx, artifact_kind, artifact_ref)
    }

    async fn alias_put(
        &self,
        ctx: &TenantContext,
        entry: &ferrosa_memory_core::types::AliasEntry,
    ) -> anyhow::Result<()> {
        delegate!(self, alias_put, ctx, entry)
    }

    async fn alias_list(
        &self,
        ctx: &TenantContext,
        alias_name: &str,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::types::AliasEntry>> {
        delegate!(self, alias_list, ctx, alias_name)
    }

    // --- Derived cache operations (Sprint 5) ---

    async fn derived_cache_get(
        &self,
        ctx: &TenantContext,
        cache_key: &str,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::types::DerivedFact>> {
        delegate!(self, derived_cache_get, ctx, cache_key)
    }

    async fn derived_cache_get_limited(
        &self,
        ctx: &TenantContext,
        cache_key: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::types::DerivedFact>> {
        delegate!(self, derived_cache_get_limited, ctx, cache_key, limit)
    }

    async fn derived_cache_stream(
        &self,
        ctx: TenantContext,
        cache_key: String,
        chunk_size: usize,
        limit: Option<usize>,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<ferrosa_memory_core::types::DerivedFact>>>,
    ) {
        let cql = self.current_cql().await;
        match cql {
            Some(cql) => {
                cql.derived_cache_stream(ctx, cache_key, chunk_size, limit, tx)
                    .await
            }
            None => {
                let _ = tx.send(Err(anyhow::anyhow!(NOT_CONNECTED_MSG))).await;
            }
        }
    }

    async fn derived_cache_put(
        &self,
        ctx: &TenantContext,
        cache_key: &str,
        facts: &[ferrosa_memory_core::types::DerivedFact],
    ) -> anyhow::Result<()> {
        delegate!(self, derived_cache_put, ctx, cache_key, facts)
    }

    async fn derived_cache_clear(&self, ctx: &TenantContext, pred: &str) -> anyhow::Result<()> {
        delegate!(self, derived_cache_clear, ctx, pred)
    }

    async fn derived_cache_list_all(
        &self,
        ctx: &TenantContext,
        limit: usize,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::types::DerivedFactRow>> {
        delegate!(self, derived_cache_list_all, ctx, limit)
    }

    async fn derived_cache_count(&self, ctx: &TenantContext) -> anyhow::Result<usize> {
        delegate!(self, derived_cache_count, ctx)
    }

    async fn derived_cache_ttl_track_put(
        &self,
        ctx: &TenantContext,
        cache_key: &str,
        facts: &[ferrosa_memory_core::types::TtlTrackEntry],
    ) -> anyhow::Result<()> {
        delegate!(self, derived_cache_ttl_track_put, ctx, cache_key, facts)
    }

    async fn derived_cache_ttl_track_get(
        &self,
        ctx: &TenantContext,
        cache_key: &str,
    ) -> anyhow::Result<Vec<(i32, i32)>> {
        delegate!(self, derived_cache_ttl_track_get, ctx, cache_key)
    }

    // --- Provenance operations (Sprint 5) ---

    async fn provenance_put(
        &self,
        ctx: &TenantContext,
        derived_edge_id: &str,
        steps: &[ferrosa_memory_core::types::ProvenanceStep],
    ) -> anyhow::Result<()> {
        delegate!(self, provenance_put, ctx, derived_edge_id, steps)
    }

    async fn provenance_get(
        &self,
        ctx: &TenantContext,
        derived_edge_id: &str,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::types::ProvenanceStep>> {
        delegate!(self, provenance_get, ctx, derived_edge_id)
    }

    // --- Heat telemetry operations (Sprint 5) ---

    async fn heat_record(
        &self,
        ctx: &TenantContext,
        pred: &str,
        hit: bool,
        compute_ms: Option<i64>,
    ) -> anyhow::Result<()> {
        delegate!(self, heat_record, ctx, pred, hit, compute_ms)
    }

    async fn heat_get(
        &self,
        ctx: &TenantContext,
        pred: &str,
        days: u32,
    ) -> anyhow::Result<(i64, i64)> {
        delegate!(self, heat_get, ctx, pred, days)
    }

    async fn materialized_edge_put(
        &self,
        ctx: &TenantContext,
        edge: &MaterializedEdge,
    ) -> anyhow::Result<()> {
        delegate!(self, materialized_edge_put, ctx, edge)
    }
    async fn materialized_edges_by_src(
        &self,
        ctx: &TenantContext,
        src_id: &str,
        pred: Option<&str>,
    ) -> anyhow::Result<Vec<MaterializedEdge>> {
        delegate!(self, materialized_edges_by_src, ctx, src_id, pred)
    }
    async fn materialized_edges_by_pred(
        &self,
        ctx: &TenantContext,
        pred: &str,
    ) -> anyhow::Result<Vec<MaterializedEdge>> {
        delegate!(self, materialized_edges_by_pred, ctx, pred)
    }
    async fn materialized_edges_clear(
        &self,
        ctx: &TenantContext,
        pred: &str,
    ) -> anyhow::Result<()> {
        delegate!(self, materialized_edges_clear, ctx, pred)
    }
    async fn promoted_predicate_get(
        &self,
        ctx: &TenantContext,
        pred: &str,
    ) -> anyhow::Result<Option<PromotedPredicate>> {
        delegate!(self, promoted_predicate_get, ctx, pred)
    }
    async fn promoted_predicate_put(
        &self,
        ctx: &TenantContext,
        entry: &PromotedPredicate,
    ) -> anyhow::Result<()> {
        delegate!(self, promoted_predicate_put, ctx, entry)
    }
    async fn promoted_predicate_list(
        &self,
        ctx: &TenantContext,
    ) -> anyhow::Result<Vec<PromotedPredicate>> {
        delegate!(self, promoted_predicate_list, ctx)
    }

    // --- Typed edge operations ---

    async fn typed_edge_put(&self, ctx: &TenantContext, edge: &TypedEdge) -> anyhow::Result<()> {
        self.graph_client()?
            .put_typed_edge(
                ctx.tenant_id,
                edge.session_id,
                edge.src_id,
                &edge.edge_type,
                edge.dst_id,
                edge.weight,
                edge.metadata.as_deref(),
            )
            .await
    }

    async fn typed_edge_list_session(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
    ) -> anyhow::Result<Vec<TypedEdge>> {
        delegate!(self, typed_edge_list_session, ctx, session_id)
    }

    async fn typed_edge_list_all(&self, ctx: &TenantContext) -> anyhow::Result<Vec<TypedEdge>> {
        delegate!(self, typed_edge_list_all, ctx)
    }

    async fn typed_edge_stream_all(
        &self,
        ctx: TenantContext,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TypedEdge>>>,
    ) {
        let cql = self.current_cql().await;
        match cql {
            Some(cql) => cql.typed_edge_stream_all(ctx, chunk_size, tx).await,
            None => {
                let _ = tx.send(Err(anyhow::anyhow!(NOT_CONNECTED_MSG))).await;
            }
        }
    }

    async fn typed_edge_list_from(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        src_id: uuid::Uuid,
    ) -> anyhow::Result<Vec<TypedEdge>> {
        delegate!(self, typed_edge_list_from, ctx, session_id, src_id)
    }

    async fn typed_edge_list_to(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        dst_id: uuid::Uuid,
    ) -> anyhow::Result<Vec<TypedEdge>> {
        // Reads are CQL-backed (the typed_edges table); routing matches
        // typed_edge_list_from.
        delegate!(self, typed_edge_list_to, ctx, session_id, dst_id)
    }

    async fn typed_edge_delete(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        src_id: uuid::Uuid,
        edge_type: &str,
        dst_id: uuid::Uuid,
    ) -> anyhow::Result<bool> {
        let exists = self
            .typed_edge_list_from(ctx, session_id, src_id)
            .await?
            .into_iter()
            .any(|edge| edge.dst_id == dst_id && edge.edge_type == edge_type);
        if !exists {
            return Ok(false);
        }
        self.graph_client()?
            .delete_typed_edge(ctx.tenant_id, session_id, src_id, edge_type, dst_id)
            .await?;
        Ok(true)
    }

    async fn delete_entity_node(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        entity_id: uuid::Uuid,
    ) -> anyhow::Result<()> {
        self.graph_client()?
            .delete_entity_node(ctx.tenant_id, session_id, entity_id)
            .await
    }

    async fn entity_edges_set_retracted(
        &self,
        ctx: &TenantContext,
        session_id: uuid::Uuid,
        entity_id: uuid::Uuid,
        mark: Option<uuid::Uuid>,
    ) -> anyhow::Result<()> {
        self.graph_client()?
            .set_entity_edges_retracted(ctx.tenant_id, session_id, entity_id, mark)
            .await
    }

    async fn supersedes_set_retracted(
        &self,
        ctx: &TenantContext,
        entity_id: uuid::Uuid,
        mark: Option<uuid::Uuid>,
    ) -> anyhow::Result<()> {
        self.graph_client()?
            .set_supersedes_retracted(ctx.tenant_id, entity_id, mark)
            .await
    }

    async fn temporal_set_retracted(
        &self,
        ctx: &TenantContext,
        entity_id: uuid::Uuid,
        mark: Option<uuid::Uuid>,
    ) -> anyhow::Result<()> {
        delegate!(self, temporal_set_retracted, ctx, entity_id, mark)
    }

    async fn edge_supersedes_list_for_entity(
        &self,
        ctx: &TenantContext,
        entity_id: uuid::Uuid,
    ) -> anyhow::Result<Vec<(uuid::Uuid, uuid::Uuid)>> {
        delegate!(self, edge_supersedes_list_for_entity, ctx, entity_id)
    }

    async fn edge_supersedes_delete(
        &self,
        ctx: &TenantContext,
        new_event_id: uuid::Uuid,
        old_event_id: uuid::Uuid,
    ) -> anyhow::Result<()> {
        self.graph_client()?
            .delete_supersedes_edge(ctx.tenant_id, new_event_id, old_event_id)
            .await
    }

    async fn application_revision_get(
        &self,
        ctx: &TenantContext,
        application_id: &str,
        revision_id: &str,
    ) -> anyhow::Result<Option<ApplicationRevision>> {
        delegate!(
            self,
            application_revision_get,
            ctx,
            application_id,
            revision_id
        )
    }

    async fn application_revision_head_get(
        &self,
        ctx: &TenantContext,
        application_id: &str,
    ) -> anyhow::Result<Option<String>> {
        delegate!(self, application_revision_head_get, ctx, application_id)
    }

    async fn application_revision_append(
        &self,
        ctx: &TenantContext,
        request: &ApplicationRevisionAppend,
    ) -> anyhow::Result<ApplicationRevisionAppendResult> {
        delegate!(self, application_revision_append, ctx, request)
    }

    async fn learner_pack_applied_get(
        &self,
        ctx: &TenantContext,
        pack_id: Uuid,
    ) -> anyhow::Result<Option<ferrosa_memory_core::learner_pack::LearnerPackPointer>> {
        delegate!(self, learner_pack_applied_get, ctx, pack_id)
    }

    async fn learner_pack_applied_cas(
        &self,
        ctx: &TenantContext,
        pack_id: Uuid,
        expected_version: Option<u64>,
        next: &ferrosa_memory_core::learner_pack::LearnerPackPointer,
    ) -> anyhow::Result<bool> {
        delegate!(
            self,
            learner_pack_applied_cas,
            ctx,
            pack_id,
            expected_version,
            next
        )
    }

    async fn learner_pack_applied_page(
        &self,
        ctx: &TenantContext,
        after: Option<Uuid>,
        limit: usize,
    ) -> anyhow::Result<Vec<(Uuid, ferrosa_memory_core::learner_pack::LearnerPackPointer)>> {
        delegate!(self, learner_pack_applied_page, ctx, after, limit)
    }

    async fn learner_pack_stage_put(
        &self,
        ctx: &TenantContext,
        stage: &ferrosa_memory_core::learner_pack::LearnerPackStage,
    ) -> anyhow::Result<()> {
        delegate!(self, learner_pack_stage_put, ctx, stage)
    }

    async fn learner_pack_stage_chunk_put(
        &self,
        ctx: &TenantContext,
        key: &ferrosa_memory_core::learner_pack::LearnerPackKey,
        index: u32,
        bytes: &[u8],
    ) -> anyhow::Result<()> {
        delegate!(self, learner_pack_stage_chunk_put, ctx, key, index, bytes)
    }

    async fn learner_pack_stage_get(
        &self,
        ctx: &TenantContext,
        key: &ferrosa_memory_core::learner_pack::LearnerPackKey,
    ) -> anyhow::Result<Option<ferrosa_memory_core::learner_pack::LearnerPackStage>> {
        delegate!(self, learner_pack_stage_get, ctx, key)
    }

    async fn learner_pack_stage_chunk_get(
        &self,
        ctx: &TenantContext,
        key: &ferrosa_memory_core::learner_pack::LearnerPackKey,
        index: u32,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        delegate!(self, learner_pack_stage_chunk_get, ctx, key, index)
    }

    async fn learner_pack_stage_list(
        &self,
        ctx: &TenantContext,
        pack_id: Uuid,
    ) -> anyhow::Result<Vec<ferrosa_memory_core::learner_pack::LearnerPackStage>> {
        delegate!(self, learner_pack_stage_list, ctx, pack_id)
    }

    async fn learner_pack_stage_delete(
        &self,
        ctx: &TenantContext,
        key: &ferrosa_memory_core::learner_pack::LearnerPackKey,
    ) -> anyhow::Result<()> {
        delegate!(self, learner_pack_stage_delete, ctx, key)
    }
}

impl http::OperatorQuerySurface for ReconnectingStorage {
    async fn cql_query_passthrough(
        &self,
        _ctx: &TenantContext,
        query: &str,
        limit: usize,
    ) -> anyhow::Result<serde_json::Value> {
        let conn_gen = self.current_generation();
        let cql = self
            .current_cql()
            .await
            .ok_or_else(|| anyhow::anyhow!(NOT_CONNECTED_MSG))?;

        let normalized = normalize_public_query(query)?;
        #[allow(deprecated)]
        let iter = cql.session().query_iter(normalized.clone(), ()).await;
        let mut iter = match iter {
            Ok(iter) => iter,
            Err(err) => {
                if is_connection_error(&err) {
                    self.mark_disconnected(conn_gen).await;
                }
                return Err(err.into());
            }
        };

        let columns: Vec<String> = iter
            .get_column_specs()
            .iter()
            .map(|spec| spec.name().to_string())
            .collect();
        let mut rendered_rows: Vec<serde_json::Value> = Vec::with_capacity(limit.min(1024));
        let mut total_rows = 0usize;
        let mut truncated = false;
        while let Some(row) = iter.next().await {
            let row = match row {
                Ok(row) => row,
                Err(err) => {
                    if is_connection_error(&err) {
                        self.mark_disconnected(conn_gen).await;
                    }
                    return Err(err.into());
                }
            };
            total_rows += 1;
            if rendered_rows.len() < limit {
                let mut object = serde_json::Map::new();
                for (index, name) in columns.iter().enumerate() {
                    object.insert(name.clone(), cql_cell_to_json(&row, index));
                }
                rendered_rows.push(serde_json::Value::Object(object));
            } else {
                truncated = true;
                break;
            }
        }

        Ok(serde_json::json!({
            "query": query,
            "columns": columns,
            "rows": rendered_rows,
            "count": rendered_rows.len(),
            "total_rows": total_rows,
            "truncated": truncated,
            "source": "ferrosa-cql",
        }))
    }

    async fn sparql_query_passthrough(
        &self,
        _ctx: &TenantContext,
        query: &str,
        limit: usize,
    ) -> anyhow::Result<serde_json::Value> {
        let sparql = self
            .sparql
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("SPARQL passthrough is not configured"))?;
        let response = sparql
            .client
            .post(sparql.query_url())
            .basic_auth(&sparql.username, Some(&sparql.password))
            .header("Content-Type", "application/sparql-query")
            .header("Accept", "application/sparql-results+json")
            .body(query.to_string())
            .send()
            .await?;
        let status = response.status();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = read_sparql_response_body_bounded(response, SPARQL_MAX_RESPONSE_BYTES).await?;
        if !status.is_success() {
            anyhow::bail!(
                "SPARQL passthrough failed: {} {}",
                status.as_u16(),
                body.trim()
            );
        }

        let parsed = parse_sparql_response_limited(&body, limit)?;

        Ok(serde_json::json!({
            "query": query,
            "columns": parsed.columns,
            "rows": parsed.rows,
            "count": parsed.total_rows.min(limit),
            "total_rows": parsed.total_rows,
            "truncated": parsed.truncated,
            "content_type": content_type,
            "source": "ferrosa-sparql",
        }))
    }
}

/// Backoff schedule for CQL reconnection: 1s, 2s, 4s, 8s, 16s, then 30s.
fn next_backoff(attempt: u32) -> Duration {
    if attempt < 5 {
        Duration::from_secs(1 << attempt)
    } else {
        Duration::from_secs(30)
    }
}

fn migrations_enabled() -> bool {
    matches!(
        std::env::var("FERROSA_MIGRATIONS_ENABLED").ok().as_deref(),
        None | Some("true" | "1" | "on" | "yes")
    )
}

/// Re-assert required secondary/full-text indexes after the versioned migration
/// pass. Existing deployments can report an up-to-date `schema_version` while
/// still missing indexes from pre-versioning or interrupted DDL application;
/// these idempotent statements repair that drift before runtime prepares search
/// queries that rely on them.
async fn ensure_required_indexes(
    session: &ferrosa_memory_core::cql_storage::CqlSession,
    keyspace: &str,
) -> anyhow::Result<usize> {
    let statements = [
        format!(
            "CREATE INDEX IF NOT EXISTS idx_warmth_session ON {keyspace}.entity_warmth (session_id)"
        ),
        format!(
            "CREATE INDEX IF NOT EXISTS idx_entity_name_fts ON {keyspace}.entity_store (entity_name) USING 'fulltext'"
        ),
        format!(
            "CREATE INDEX IF NOT EXISTS idx_context_segments_bm25_text_fts ON {keyspace}.context_segments (bm25_text) USING 'fulltext'"
        ),
        format!(
            "CREATE INDEX IF NOT EXISTS idx_document_chunks_bm25_text_fts ON {keyspace}.document_chunks (bm25_text) USING 'fulltext'"
        ),
    ];

    let mut attempted = 0usize;

    // The board's own text columns, when this deployment has a board at all.
    //
    // `agent_memory.tasks` belongs to forge and is OPTIONAL here, so this asks
    // whether the table exists before creating anything on it. Probing beats
    // matching an error string: a memory system without a board is a normal
    // deployment, and one whose schema pass fails because a table it does not
    // need is missing is not.
    //
    // What this buys: the board leg tokenises title/body/summary/block_reason/
    // created_by for every search. Without a full-text index that is a scan of the
    // tenant's whole partition — measured at 6.3 s of a 7.5 s search over 9,244
    // rows (t_505478a0).
    //
    // NOT ANN: a vector index needs a vector column, and a task row has none.
    // Adding one means deciding who writes the embeddings, which is a design
    // question rather than an index, so it is not pretended here.
    #[allow(deprecated)]
    let board_present = session
        .query_unpaged(
            format!("SELECT task_id FROM {keyspace}.tasks LIMIT 1").as_str(),
            (),
        )
        .await
        .is_ok();
    if board_present {
        for (name, column) in [
            ("idx_tasks_title_fts", "title"),
            ("idx_tasks_body_fts", "body"),
            ("idx_tasks_summary_fts", "summary"),
            ("idx_tasks_block_reason_fts", "block_reason"),
            ("idx_tasks_created_by_fts", "created_by"),
        ] {
            let stmt = format!(
                "CREATE INDEX IF NOT EXISTS {name} ON {keyspace}.tasks ({column}) USING 'fulltext'"
            );
            #[allow(deprecated)]
            session
                .query_unpaged(stmt.as_str(), ())
                .await
                .map_err(|error| anyhow::anyhow!("creating {name}: {error}"))?;
            // The driver waits for schema agreement after every SCHEMA_CHANGE
            // response and fails the query above if it times out, so a second
            // wait here only doubled each index's cost (t_6fd6a7d7).
            attempted += 1;
        }
    } else {
        tracing::info!("board full-text indexes skipped: {keyspace}.tasks is not present");
    }

    for stmt in statements {
        #[allow(deprecated)]
        session.query_unpaged(stmt.as_str(), ()).await?;
        attempted += 1;
    }
    Ok(attempted)
}

/// `Ok` when the schema is safe to serve, otherwise why not, for the 503 body.
///
/// `Ok` also for the disabled case: an externally managed keyspace (DBaaS)
/// is not this process's to vouch for, and reporting it permanently not-ready
/// would be a different lie.
async fn run_schema_migrations_if_enabled(config: &FerrosaCqlConfig) -> Result<(), String> {
    // Decide once, before any DDL: does this deployment use CQL role auth, and
    // which role will serve? The migration runner has no config of its own, so
    // it reads both from here. `OnceLock`s inside `migration` mean a reconnect
    // cannot change the answer mid-process.
    let admin_configured = config.admin_username.is_some() && config.admin_password.is_some();
    let auth_requested = ferrosa_memory_core::migration::resolve_auth_bootstrap(
        config.auth_enabled,
        std::env::var("FERROSA_AUTH_ENABLED").ok().as_deref(),
        admin_configured,
    );
    ferrosa_memory_core::migration::set_auth_bootstrap_enabled(auth_requested);
    ferrosa_memory_core::migration::set_runtime_role(&config.username);
    if auth_requested {
        tracing::info!(
            role = %config.username,
            admin_session = admin_configured,
            "CQL role auth is enabled: schema and grants are applied as the admin role, \
             then the serving role is verified by reading every required table"
        );
    }

    if !migrations_enabled() {
        tracing::info!(
            "FERROSA_MIGRATIONS_ENABLED is disabled; skipping schema migrations. \
             Ensure the keyspace schema is managed externally (DBaaS mode) or manually applied."
        );
        return Ok(());
    }

    // Auth off → this is the same session the daemon serves with, exactly as
    // before this change: no admin login is attempted. Auth on → the admin
    // login does the DDL and the GRANTs and is then dropped; the serving path
    // opens its own runtime session afterwards.
    match ferrosa_memory_core::cql_storage::connect_ddl_session(config, auth_requested).await {
        Ok(admin_session) => {
            let migrated = match ferrosa_memory_core::migration::run_migrations(
                &admin_session,
                &config.keyspace,
            )
            .await
            {
                Ok(0) => {
                    tracing::debug!("schema up to date");
                    Ok(())
                }
                Ok(n) => {
                    tracing::info!(applied = n, "schema migrations applied");
                    Ok(())
                }
                Err(e) => {
                    // The migration errors redact their own statement echoes;
                    // this covers any driver error that quotes a statement.
                    let e = ferrosa_memory_core::migration::redact_cql_secrets(&format!("{e:#}"));
                    tracing::error!(
                        "schema migration failed: {e}. The keyspace may be out of sync with this binary. \
                             Investigate the failing DDL and restart. This daemon will report NOT READY on \
                             /healthz/ready until migrations succeed, so installers and orchestrators do not \
                             mistake a live socket for a usable schema."
                    );
                    Err(format!("schema migration failed: {e}"))
                }
            };
            // Migration 075's data half: rows written before the item locator
            // existed must be locatable before `get`/`chunk_ctx` can be trusted,
            // so a failed backfill keeps the daemon NOT READY like a failed DDL.
            let migrated = match migrated {
                Ok(()) => match ferrosa_memory_core::item_locator::backfill(
                    &admin_session,
                    &config.keyspace,
                )
                .await
                {
                    Ok(outcomes) => {
                        tracing::debug!(?outcomes, "item locator backfill checked");
                        Ok(())
                    }
                    Err(e) => {
                        tracing::error!(
                            "item locator backfill failed: {e}. Items stored before migration 075 \
                             cannot be fetched by id until it completes; it resumes on the next \
                             start. This daemon will report NOT READY on /healthz/ready."
                        );
                        Err(format!("item locator backfill failed: {e}"))
                    }
                },
                Err(failure) => Err(failure),
            };
            // Migration 080's data half: claims filed before the review index
            // existed are in no review partition until this runs, and the
            // claims views refuse to list until it has finished.
            let migrated = match migrated {
                Ok(()) => match ferrosa_memory_core::knowledge::backfill_review_index(
                    &admin_session,
                    &config.keyspace,
                )
                .await
                {
                    Ok(indexed) => {
                        tracing::debug!(?indexed, "knowledge review index backfill checked");
                        Ok(())
                    }
                    Err(e) => {
                        tracing::error!(
                            "knowledge review index backfill failed: {e:#}. The Review inbox \
                             refuses to list claims until it completes; it resumes on the next \
                             start. This daemon will report NOT READY on /healthz/ready."
                        );
                        Err(format!("knowledge review index backfill failed: {e:#}"))
                    }
                },
                Err(failure) => Err(failure),
            };
            match ferrosa_memory_core::migration::migration_status(&admin_session, &config.keyspace)
                .await
            {
                Ok(status) => tracing::info!(
                    db_version = status.db_version,
                    binary_version = status.binary_version,
                    pending = ?status.pending,
                    "schema migration status"
                ),
                Err(e) => tracing::warn!("schema migration status unavailable: {e}"),
            }
            match ensure_required_indexes(&admin_session, &config.keyspace).await {
                Ok(n) => tracing::info!(attempted = n, "required schema indexes ensured"),
                Err(e) => tracing::error!(
                    "required schema index ensure failed: {e}. Runtime search/ranking queries may fail until indexes are rebuilt."
                ),
            }
            // Required-capability gate: the memory schema needs Ferrosa native
            // full-text search (fts_match) for lexical recall. release_version is
            // a fixed compat marker, so probe actual behavior. Tiered: fail loud
            // on a definitive gap (search would break / silently lie), warn on an
            // ambiguous/transient probe error.
            use ferrosa_memory_core::capabilities::{CapabilityStatus, probe_native_fts};
            match probe_native_fts(&admin_session, &config.keyspace).await {
                CapabilityStatus::Supported => {
                    tracing::info!(
                        "Ferrosa capability: native full-text search (fts_match) supported"
                    )
                }
                CapabilityStatus::Unsupported(detail) => {
                    tracing::error!(
                        "FATAL: the connected Ferrosa does not support native full-text search \
                         (fts_match), which this memory build REQUIRES for lexical recall (ddl/040, \
                         ddl/043). Search would fail or return silently-wrong results. Upgrade Ferrosa \
                         to a build with native FTS. Probe error: {detail}. Refusing to serve."
                    );
                    std::process::exit(1);
                }
                CapabilityStatus::Inconclusive(detail) => tracing::warn!(
                    "Ferrosa native-FTS capability probe inconclusive ({detail}); continuing, but \
                     lexical search may be degraded if FTS is unavailable."
                ),
            }
            // LAST: prove the role that will serve can read the schema the
            // admin session just created. The DDL log above says the schema is
            // correct; it says nothing about privileges, and "schema applied,
            // runtime role denied" is exactly the state that used to sit at 503
            // with no named cause. Only run when auth is in play — on an
            // auth-disabled cluster the runtime session has always been the
            // only one, and this check would report nothing new.
            let served = if auth_requested {
                match ferrosa_memory_core::migration::prove_serving_role(config).await {
                    Ok(report) => match report.failure_message() {
                        None => {
                            tracing::info!(
                                role = %report.role,
                                tables = report.checked(),
                                "serving role verified: every required table is readable"
                            );
                            Ok(())
                        }
                        Some(message) => {
                            tracing::error!(
                                "FATAL: the serving role cannot read the schema an admin session \
                                 just created. {message} /healthz/ready stays 503 until this is fixed; \
                                 retrying startup will re-apply the same grants and produce the same \
                                 refusal unless the cause above is addressed."
                            );
                            Err(format!(
                                "the serving role `{}` cannot read the schema: {message}",
                                report.role
                            ))
                        }
                    },
                    Err(e) => {
                        tracing::error!(
                            "could not open a session as the serving role `{}` to verify grants: \
                             {e}. Startup is not vouching for the schema. /healthz/ready stays 503.",
                            config.username
                        );
                        Err(format!(
                            "could not open a session as the serving role `{}`: {e}",
                            config.username
                        ))
                    }
                }
            } else {
                Ok(())
            };
            migrated.and(served)
        }
        Err(e) => {
            tracing::warn!(
                "admin CQL session unavailable ({e}), skipping migrations for this reconnect attempt"
            );
            // Unknown, so not vouched for. The next reconnect attempt runs
            // migrations again and can promote it.
            Err(format!("admin CQL session unavailable: {e}"))
        }
    }
}

/// Persistent reconnection watcher.
///
/// Waits for `reconnect_signal` (fired on initial failure or mid-operation
/// connection loss), then retries with exponential backoff until connected.
/// After connecting, goes back to waiting for the next signal — survives
/// rolling restarts, network blips, etc.
///
/// ## Cancel safety
///
/// This task is spawned via `tokio::spawn` and never aborted, so
/// cancellation within the retry loop is not a concern. The `notified()`
/// call at the top is cancel-safe per tokio docs. After successful
/// reconnection the inner state is checked to avoid spurious retry
/// cycles from stale permits.
/// Extracted reconnect termination policy; also used for delayed notifications.
fn reconnect_cycle_complete(session_published: bool, migrations_complete: bool) -> bool {
    session_published && migrations_complete
}

async fn cql_reconnect_watcher(storage: Arc<ReconnectingStorage>) {
    loop {
        // Wait until someone signals that reconnection is needed.
        storage.reconnect_signal.notified().await;

        // Check if we actually need to reconnect — a permit may have been
        // stored by a stale mark_disconnected that lost the generation race,
        // or by a second error while we were already reconnecting.
        {
            let guard = storage.inner.read().await;
            if reconnect_cycle_complete(guard.is_some(), storage.migrations_complete()) {
                tracing::debug!("reconnect watcher: spurious signal, already connected");
                continue;
            }
            if storage.hand_off_migration_retry(guard.is_some()) {
                // The runtime owner is healthy. The dedicated migration worker
                // repairs its unmet gate without starting a second retry loop.
                continue;
            }
        }

        tracing::info!("reconnect watcher: connection loss detected, starting reconnection");

        let mut attempt: u32 = 0;
        loop {
            let delay = next_backoff(attempt);
            tracing::info!(
                attempt = attempt + 1,
                delay_secs = delay.as_secs(),
                "CQL reconnection attempt scheduled"
            );
            tokio::time::sleep(delay).await;

            if storage.run_migrations_on_connect {
                // One run at a time. A reconnect that lands mid-migration must
                // NOT start a second one: the two read each other's half-written
                // ledger and collide, which is how a clean install ended up
                // retrying migration 35 forever.
                match storage.begin_migration_run() {
                    Some(_guard) => {
                        let outcome = run_schema_migrations_if_enabled(&storage.cql_config).await;
                        storage.record_migration_outcome(outcome);
                    }
                    None => tracing::info!(
                        "schema migrations already running; this reconnect will not start a \
                         second run"
                    ),
                }
            } else {
                // A secondary reader does not own the schema, so it has nothing
                // to verify and must not hold itself un-ready over it.
                tracing::debug!(
                    "secondary CQL reader reconnect skips migrations; primary watcher owns schema"
                );
                storage.set_migrations_complete(true);
            }

            // Preserve a published runtime owner. The dedicated worker retries
            // an unmet migration gate without rebuilding its prepared statements
            // and pool, and the shared migration guard still excludes overlap.
            let runtime_present = storage.current_cql().await.is_some();
            if runtime_present {
                storage.hand_off_migration_retry(runtime_present);
                break;
            }
            storage.record_runtime_connect_phase();
            match CqlStorage::connect(&storage.cql_config).await {
                Ok(cql) => {
                    tracing::info!("CQL reconnection successful");
                    storage.set_connected(cql).await;
                    storage.hand_off_migration_retry(true);
                    break; // back to waiting for the next connection-loss signal
                }
                Err(e) => {
                    attempt = attempt.saturating_add(1);
                    let error = e.to_string();
                    // Ferrosa's driver blames "schema replication lag" for any
                    // PREPARE that resolves no columns. When the table is one
                    // our own schema owns and it simply is not there, say so —
                    // retrying forever is not the remedy (t_34ef406d).
                    match ferrosa_memory_core::migration::diagnose_cql_connect_failure(&error) {
                        Some(diagnosis) => {
                            tracing::error!(attempt, %diagnosis, "CQL reconnection failed: {error}")
                        }
                        None => tracing::warn!(attempt, "CQL reconnection failed: {error}"),
                    }
                }
            }
        }
    }
}

/// Periodically verifies that the published CQL session can answer a cheap
/// read within budget. This catches Ferrosa ANN cold-load stalls where the
/// TCP/session handle exists but every query blocks long enough to make MCP
/// tools unusable.
async fn cql_readiness_probe_loop(storage: Arc<ReconnectingStorage>) {
    let mut last_readiness = None;
    loop {
        let ready = storage.probe_cql_readiness(Duration::from_secs(2)).await;
        if !ready {
            tracing::warn!(
                "CQL readiness probe failed or timed out; /healthz/ready will report not ready"
            );
        }
        match readiness_edge(&mut last_readiness, &storage.readiness()) {
            Some(Ok(())) => tracing::info!("/healthz/ready is now ready"),
            Some(Err(reason)) => tracing::warn!(%reason, "/healthz/ready is now not ready"),
            None => {}
        }
        let deadline = storage
            .readiness_observation
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_probe
            .unwrap_or_else(|| std::time::Instant::now() + Duration::from_secs(5));
        tokio::select! {
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {},
            _ = storage.probe_signal.notified() => {},
        }
    }
}

/// Longest readiness reason the 503 body carries.
const READINESS_REASON_MAX_BYTES: usize = 300;

/// The first line of `failure`, cut to [`READINESS_REASON_MAX_BYTES`] on a
/// char boundary. The whole error, statement echo included, is already in the
/// log; an unauthenticated body gets only enough to name the cause.
fn readiness_reason_line(failure: &str) -> String {
    let line = failure.lines().next().unwrap_or("").trim();
    if line.len() <= READINESS_REASON_MAX_BYTES {
        return line.to_string();
    }
    let mut cut = READINESS_REASON_MAX_BYTES;
    while !line.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}...", &line[..cut])
}

/// The readiness state to log, if `now` differs from the last one seen.
///
/// Edges, not ticks: the probe runs every five seconds, and an outage of
/// hours must be two lines, not thousands. Ready at the first look is the
/// expected state and not worth a line.
fn readiness_edge(
    last: &mut Option<Result<(), String>>,
    now: &Result<(), String>,
) -> Option<Result<(), String>> {
    let changed = match last.as_ref() {
        None => now.is_err(),
        Some(previous) => previous != now,
    };
    *last = Some(now.clone());
    changed.then(|| now.clone())
}

/// Re-runs schema migrations until a run succeeds; returns the attempts made.
///
/// The reconnect watcher only migrates when a connection is lost. A run that
/// fails on a transient error while the runtime session still connects
/// (t_0db508eb: migration 75, "Data lane timeout" during a rolling restart)
/// therefore never ran again, and `/healthz/ready` stayed 503 over a daemon
/// serving every query. This loop is what retries it. It shares the watcher's
/// single-run guard, so it never starts a run beside one already in flight.
async fn migrate_until_complete<F, Fut>(
    storage: &Arc<ReconnectingStorage>,
    run: F,
    backoff: fn(u32) -> Duration,
) -> u32
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let mut attempt: u32 = 0;
    while !storage.migrations_complete() {
        tokio::time::sleep(backoff(attempt)).await;
        let Some(_guard) = storage.begin_migration_run() else {
            tracing::debug!("a schema migration run is in flight; the retry waits for it");
            continue;
        };
        // The run that held the guard may have finished the job.
        if storage.migrations_complete() {
            break;
        }
        attempt = attempt.saturating_add(1);
        let outcome = run().await;
        let migrated = outcome.is_ok();
        storage.record_migration_outcome(outcome);
        if migrated {
            tracing::info!(
                attempt,
                "schema migrations completed on retry; readiness can recover"
            );
        } else {
            tracing::warn!(
                attempt,
                retry_in_secs = backoff(attempt).as_secs(),
                "schema migrations still incomplete; /healthz/ready stays 503 until a retry succeeds"
            );
        }
    }
    attempt
}

/// Waits for a failed migration run and retries it until one succeeds.
async fn migration_retry_loop(storage: Arc<ReconnectingStorage>) {
    loop {
        storage.migration_retry_signal.notified().await;
        let cfg = storage.cql_config.clone();
        migrate_until_complete(
            &storage,
            || run_schema_migrations_if_enabled(&cfg),
            next_backoff,
        )
        .await;
    }
}

/// Background worker that polls the durable consolidation queue and runs
/// consolidation under a database-backed lease.
///
/// The loop is tenant-scoped: it polls `consolidation_request_stream_pending`
/// for the default tenant context. The dispatcher writes a request row on
/// every successful write tool, so any replica can pick it up.
async fn consolidation_worker_loop<S: Storage + Send + Sync + 'static>(
    session: Arc<dispatch::SessionState>,
    storage: Arc<S>,
    ctx: Arc<TenantContext>,
    lease_owner: String,
    cfg: ConsolidationConfig,
    metrics: Arc<ferrosa_memory_core::metrics::MemoryMetrics>,
    graph_gate: Arc<ConsolidationGraphGate>,
) {
    let poll_secs = cfg.poll_seconds.max(1);
    let lease_secs = cfg.lease_seconds.max(poll_secs * 2);
    let renew_threshold = Duration::from_secs(lease_secs / 2);
    let tenant_label = ctx.tenant_id.to_string();

    // Back off while the queue is empty.
    //
    // Each pass is a full ring scan by construction — `consolidation_requests`
    // is keyed by `(tenant_id, session_id)`, so "outstanding for this tenant"
    // cannot address a partition (t_a553df97). It costs the same whether there
    // is work or not, so a fixed interval makes an idle deployment pay that
    // scan forever; measured, that was most of ~95% CPU on two nodes.
    //
    // Event-driven CDC (t_25c736b8) is the real answer, and this is not
    // scaffolding it removes: that design keeps "a bounded low-frequency sweep
    // as the correctness backstop" because the CDC bus is lossy with no
    // replay. A sweep that slows down when idle is that backstop.
    //
    // The ceiling is bounded by the LEASE as well as by config: a replica can
    // only reclaim a dead holder's lease on a pass that happens after it
    // expires, so a sweep allowed to sleep longer than a lease makes takeover
    // as slow as the sweep rather than as slow as the lease.
    let idle_max_secs = ferrosa_memory_core::poll_backoff::idle_ceiling_seconds(
        poll_secs,
        lease_secs,
        cfg.poll_idle_max_seconds,
    );
    let mut backoff = ferrosa_memory_core::poll_backoff::IdleBackoff::new(
        Duration::from_secs(poll_secs),
        Duration::from_secs(idle_max_secs),
    );

    // All tenant workers share one breaker because the graph endpoint is a
    // process-wide dependency. Keep the mutex limited to this low-rate
    // maintenance path; it serializes the probe and the state transition, so a
    // multi-tenant outage produces one warning and one probe at a time.
    loop {
        let normal_delay = backoff.delay();
        let delay = {
            let circuit = graph_gate.backoff.lock().await;
            match circuit.decision(Instant::now()) {
                graph_outage_backoff::ProbeDecision::Wait(delay) => delay,
                graph_outage_backoff::ProbeDecision::Probe
                | graph_outage_backoff::ProbeDecision::Healthy => normal_delay,
            }
        };
        tokio::time::sleep(delay).await;

        // Probe the graph before scanning or claiming work. During an outage the
        // durable queue is left untouched, and a later pass processes it once a
        // probe succeeds. Holding the mutex only across the bounded read-only
        // health request keeps each tenant worker from probing or logging the
        // same outage independently.
        let mut circuit = graph_gate.backoff.lock().await;
        match circuit.decision(Instant::now()) {
            graph_outage_backoff::ProbeDecision::Wait(delay) => {
                drop(circuit);
                tokio::time::sleep(delay).await;
                continue;
            }
            graph_outage_backoff::ProbeDecision::Probe => {
                let probe = match graph_gate.client.as_ref() {
                    Some(graph) => {
                        tokio::time::timeout(Duration::from_secs(2), graph.health_check())
                            .await
                            .map_err(|_| anyhow::anyhow!("graph health probe timed out"))
                            .and_then(|result| result)
                    }
                    None => Err(anyhow::anyhow!(
                        "graph client is unavailable; check the [graph] configuration"
                    )),
                };
                match probe {
                    Ok(()) => {
                        if circuit.probe_succeeded(Instant::now())
                            == graph_outage_backoff::Transition::Recovered
                        {
                            tracing::info!("graph engine recovered; resuming consolidation");
                        }
                    }
                    Err(error) => {
                        match circuit.probe_failed(Instant::now()) {
                            graph_outage_backoff::Transition::OutageStarted { retry_after } => {
                                tracing::warn!(
                                    error = %error,
                                    retry_after_seconds = retry_after.as_secs(),
                                    "graph engine unavailable; pausing consolidation until a health probe succeeds"
                                );
                            }
                            graph_outage_backoff::Transition::OutageContinues { .. }
                            | graph_outage_backoff::Transition::Healthy
                            | graph_outage_backoff::Transition::Recovered => {}
                        }
                        drop(circuit);
                        continue;
                    }
                }
            }
            graph_outage_backoff::ProbeDecision::Healthy => {}
        }
        drop(circuit);

        let mut found_work = false;
        // A pass that could not scan is not a pass that found nothing.
        let mut pass_failed = false;

        // Stream the outstanding sessions rather than fetching a batch.
        //
        // This used to take 64 at a time, which meant the storage layer had to
        // decide WHICH 64 — an ordering, and a buffer to sort candidates in.
        // Consuming the whole stream removes the selection, so nothing needs
        // ordering and nothing accumulates: each session is claimed and
        // processed as it arrives.
        //
        // The channel is small on purpose. Claiming and consolidating is far
        // slower than scanning, so the consumer is the throttle: the producer
        // blocks on `send` instead of racing ahead. That bounds the WORK in
        // flight without bounding the RESULT.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<anyhow::Result<uuid::Uuid>>(8);
        let producer = {
            let storage = Arc::clone(&storage);
            let ctx = (*ctx).clone();
            tokio::spawn(async move {
                storage.consolidation_request_stream_pending(ctx, tx).await;
            })
        };

        while let Some(item) = rx.recv().await {
            let sid = match item {
                Ok(sid) => sid,
                Err(e) => {
                    // Fail loud and abandon this pass; the next tick retries.
                    // Mark it FAILED rather than idle — the queue was never
                    // read, so it is not evidence there is nothing in it.
                    pass_failed = true;
                    tracing::warn!("consolidation pending stream failed: {e}");
                    break;
                }
            };
            let lease_expires = chrono::Utc::now() + chrono::Duration::seconds(lease_secs as i64);
            let claimed = match storage
                .consolidation_request_claim(&ctx, sid, &lease_owner, lease_expires)
                .await
            {
                Ok(true) => true,
                Ok(false) => {
                    tracing::debug!(
                        session = %sid,
                        "consolidation lease already held by another replica"
                    );
                    false
                }
                Err(e) => {
                    tracing::warn!(session = %sid, "consolidation claim failed: {e}");
                    false
                }
            };
            if !claimed {
                continue;
            }
            // A claim is the honest signal that this pass was worth its scan.
            // Seeing a row is not: another replica may already hold the lease,
            // and counting that as work would keep every replica at the base
            // interval whenever any one of them is busy.
            found_work = true;

            // Insert run audit record under this lease.
            let run_id = Uuid::now_v7();
            let run = ferrosa_memory_core::types::ConsolidationRun {
                tenant_id: ctx.tenant_id,
                session_id: sid,
                run_id,
                lease_owner: Some(lease_owner.clone()),
                started_at: chrono::Utc::now(),
                finished_at: None,
                status: "running".to_string(),
                entities_processed: 0,
                connections_created: 0,
                error: None,
            };
            let open_run = ferrosa_memory_core::types::OpenRun {
                run_id,
                started_at: run.started_at,
            };
            if let Err(e) = storage.consolidation_run_insert(&ctx, &run).await {
                tracing::warn!(session = %sid, "consolidation run log insert failed: {e}");
            }
            dispatch::record_consolidation_running(&session, sid).await;

            // Run the actual consolidation work under the lease. The run
            // finishes even if the lease is lost partway: every write it makes
            // is an upsert, so overlapping runs leave the state one run leaves
            // (MEM-18), and stopping midway would only waste the work done.
            let LeasedRun { result, lost } = run_consolidation_with_lease(
                storage.as_ref(),
                &ctx,
                HeldLease {
                    session_id: sid,
                    owner: &lease_owner,
                    lease_secs,
                    renew_every: renew_threshold,
                    confirmed_until: lease_expires,
                },
                &cfg,
            )
            .await;

            let consolidation_result = match &result {
                Ok(r) => ferrosa_memory_core::types::ConsolidationResult {
                    status: "success".to_string(),
                    entities_processed: r.entities_processed.min(i32::MAX as usize) as i32,
                    connections_created: r.connections_created.min(i32::MAX as usize) as i32,
                    error: None,
                },
                Err(e) => ferrosa_memory_core::types::ConsolidationResult {
                    status: "failed".to_string(),
                    entities_processed: 0,
                    connections_created: 0,
                    error: Some(e.to_string()),
                },
            };

            // Completion is a compare-and-set on the holder, so a replica that
            // lost the lease cannot close a request another replica now holds.
            // When it is refused, close only this run's own audit row.
            if let Err(e) = storage
                .consolidation_request_complete(
                    &ctx,
                    sid,
                    &lease_owner,
                    consolidation_result,
                    Some(open_run),
                )
                .await
            {
                let status = if lost.is_some() {
                    "lease_lost"
                } else {
                    "complete_failed"
                };
                tracing::warn!(
                    session = %sid,
                    status,
                    "consolidation finished but its request was not completed: {e:#}"
                );
                let closed = ferrosa_memory_core::types::ConsolidationRun {
                    finished_at: Some(chrono::Utc::now()),
                    status: status.to_string(),
                    error: Some(format!("{e:#}")),
                    ..run
                };
                if let Err(e) = storage.consolidation_run_insert(&ctx, &closed).await {
                    tracing::warn!(session = %sid, "consolidation run log close failed: {e}");
                }
                dispatch::record_consolidation_finished(&session, sid, Err(&format!("{e:#}")))
                    .await;
                metrics
                    .consolidation_runs
                    .with_label_values(&[&tenant_label, status])
                    .inc();
                continue;
            }

            match result {
                Ok(ref r) => {
                    dispatch::record_consolidation_finished(&session, sid, Ok(r)).await;
                    metrics
                        .consolidation_runs
                        .with_label_values(&[&tenant_label, "success"])
                        .inc();
                    tracing::info!(
                        session = %sid,
                        entities = r.entities_processed,
                        connections = r.connections_created,
                        "consolidation complete"
                    );
                }
                Err(ref e) => {
                    let error = e.to_string();
                    dispatch::record_consolidation_finished(&session, sid, Err(error.as_str()))
                        .await;
                    metrics
                        .consolidation_runs
                        .with_label_values(&[&tenant_label, "failed"])
                        .inc();
                    tracing::warn!(session = %sid, "consolidation failed: {e}");
                }
            }
        }

        // This pass is done. Drop the receiver first so a producer still
        // scanning stops on its next `send` — otherwise a `break` above
        // would leave it blocked — then join it so one pass cannot overlap
        // the next tick.
        drop(rx);
        let _ = producer.await;

        // Report the EDGES, not the ticks. A line per idle pass is what let
        // the original scan hide for two months: it ran the whole time,
        // found nothing, cost full price, and looked exactly like work.
        let transition = if pass_failed {
            backoff.record_failed_pass()
        } else {
            backoff.record(found_work)
        };
        match transition {
            ferrosa_memory_core::poll_backoff::Transition::BeganBackingOff => {
                tracing::info!(
                    tenant = %tenant_label,
                    base_seconds = poll_secs,
                    max_seconds = idle_max_secs,
                    "consolidation queue is empty; slowing the sweep until there is work"
                );
            }
            ferrosa_memory_core::poll_backoff::Transition::ResetAfterFailure => {
                tracing::warn!(
                    tenant = %tenant_label,
                    base_seconds = poll_secs,
                    "consolidation sweep could not read the queue; back to the base \
                     interval so a lease whose holder died is not left unclaimed"
                );
            }
            ferrosa_memory_core::poll_backoff::Transition::Resumed => {
                tracing::info!(
                    tenant = %tenant_label,
                    idle_passes = backoff.idle_passes(),
                    "consolidation work returned; sweeping at the base interval again"
                );
            }
            ferrosa_memory_core::poll_backoff::Transition::Steady => {}
        }
    }
}

/// The lease a worker holds for one consolidation run.
struct HeldLease<'a> {
    session_id: uuid::Uuid,
    owner: &'a str,
    lease_secs: u64,
    /// How often the holder renews; well inside `lease_secs`.
    renew_every: Duration,
    /// The expiry the database last CONFIRMED for this holder.
    confirmed_until: chrono::DateTime<chrono::Utc>,
}

/// Why a holder stopped holding its lease.
#[derive(Debug)]
struct ConsolidationLeaseLost {
    session_id: uuid::Uuid,
    reason: String,
}

impl std::fmt::Display for ConsolidationLeaseLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "consolidation lease for session {} lost: {}",
            self.session_id, self.reason
        )
    }
}

/// A consolidation run's result, and whether its lease was lost during it.
struct LeasedRun<T> {
    result: anyhow::Result<T>,
    lost: Option<ConsolidationLeaseLost>,
}

/// Runs decay, dream consolidation, and optional stale-edge pruning while
/// renewing this replica's lease.
async fn run_consolidation_with_lease<S: Storage>(
    storage: &S,
    ctx: &TenantContext,
    lease: HeldLease<'_>,
    cfg: &ConsolidationConfig,
) -> LeasedRun<ferrosa_memory_core::dream::DreamResult> {
    let session_id = lease.session_id;
    let steps = consolidation_steps(storage, ctx, session_id, cfg, chrono::Utc::now());
    hold_lease_while(storage, ctx, lease, steps).await
}

/// One consolidation run, every step measured at `as_of`: edge decay, warmth
/// decay and the stale-edge cutoff all use the instant the run started at.
async fn consolidation_steps<S: Storage>(
    storage: &S,
    ctx: &TenantContext,
    session_id: uuid::Uuid,
    cfg: &ConsolidationConfig,
    as_of: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<ferrosa_memory_core::dream::DreamResult> {
    // 1. Decay edge weights by the time since each was last reinforced or
    //    decayed, so unreinforced edges lose strength at a fixed rate however
    //    many runs there are.
    if cfg.edge_decay_factor < 1.0 {
        match storage
            .edge_decay_weights(
                ctx,
                cfg.edge_decay_factor,
                cfg.edge_decay_period_seconds,
                as_of,
            )
            .await
        {
            Ok(n) if n > 0 => tracing::info!(
                decayed = n,
                factor = cfg.edge_decay_factor,
                period_seconds = cfg.edge_decay_period_seconds,
                "edge decay applied"
            ),
            Err(e) => tracing::warn!("edge decay failed: {e}"),
            _ => {}
        }
    }

    // 2. Run consolidation — rediscovered edges get fresh weights.
    let result =
        ferrosa_memory_core::dream::run_consolidation_at(storage, ctx, session_id, as_of).await;

    // 3. Optionally prune stale edges (0 = disabled).
    if cfg.stale_edge_max_days > 0 {
        let cutoff = as_of - chrono::Duration::days(cfg.stale_edge_max_days as i64);
        match storage.edge_prune_stale(ctx, cutoff).await {
            Ok(pruned) if pruned > 0 => {
                tracing::info!(pruned, "edge pruning complete")
            }
            Err(e) => tracing::warn!("edge pruning failed: {e}"),
            _ => {}
        }
    }

    result
}

/// Drive `work` to completion while renewing the lease beside it.
///
/// Renewal used to happen only BETWEEN steps, so dream consolidation — one
/// long await — could outlive its lease unseen. Now the lease is confirmed
/// once before the work starts, then a heartbeat renews it on a fixed cadence
/// while the work runs.
///
/// A lost lease does NOT stop the work (decision Q-SYNC-07/08). The loss is
/// logged once and renewal stops; the work finishes. That is safe because
/// every write consolidation makes is an upsert that converges — content-
/// addressed folds, deterministic scenes, `MERGE`d edges, and decays measured
/// from the last decay — so another replica running the same session at the
/// same time leaves the state one run leaves (MEM-18). What the lost holder
/// may NOT do is complete the request: that is a compare-and-set on the
/// holder, which the caller attempts and which refuses it.
async fn hold_lease_while<S: Storage, T>(
    storage: &S,
    ctx: &TenantContext,
    mut lease: HeldLease<'_>,
    work: impl std::future::Future<Output = anyhow::Result<T>>,
) -> LeasedRun<T> {
    let session_id = lease.session_id;
    let first = renew_lease(storage, ctx, &mut lease).await;
    let (result, lost) = match first {
        Err(lost) => {
            log_lease_lost(&lost);
            (work.await, Some(lost))
        }
        Ok(()) => {
            tokio::pin!(work);
            tokio::select! {
                // Heartbeat first, so a loss is reported as soon as it is seen.
                biased;
                lost = renew_until_lost(storage, ctx, lease) => {
                    log_lease_lost(&lost);
                    ((&mut work).await, Some(lost))
                }
                result = &mut work => (result, None),
            }
        }
    };
    tracing::debug!(session = %session_id, lease_lost = lost.is_some(), "consolidation run finished");
    LeasedRun { result, lost }
}

fn log_lease_lost(lost: &ConsolidationLeaseLost) {
    tracing::warn!(
        session = %lost.session_id,
        reason = %lost.reason,
        "consolidation lease lost; the run finishes but will not complete the request"
    );
}

/// Renew the lease on a fixed cadence; return only when it is lost.
async fn renew_until_lost<S: Storage>(
    storage: &S,
    ctx: &TenantContext,
    mut lease: HeldLease<'_>,
) -> ConsolidationLeaseLost {
    loop {
        tokio::time::sleep(lease.renew_every).await;
        if let Err(lost) = renew_lease(storage, ctx, &mut lease).await {
            return lost;
        }
    }
}

/// One renewal. `Err` means this replica no longer holds the lease.
async fn renew_lease<S: Storage>(
    storage: &S,
    ctx: &TenantContext,
    lease: &mut HeldLease<'_>,
) -> Result<(), ConsolidationLeaseLost> {
    let session_id = lease.session_id;
    let expires = chrono::Utc::now() + chrono::Duration::seconds(lease.lease_secs as i64);
    match storage
        .consolidation_request_renew(ctx, session_id, lease.owner, expires)
        .await
    {
        Ok(true) => {
            lease.confirmed_until = expires;
            tracing::debug!(session = %session_id, "consolidation lease renewed");
            Ok(())
        }
        Ok(false) => Err(ConsolidationLeaseLost {
            session_id,
            reason: "renewal refused: another replica holds the lease".to_string(),
        }),
        Err(e) => {
            let cadence = chrono::Duration::milliseconds(lease.renew_every.as_millis() as i64);
            if chrono::Utc::now() + cadence >= lease.confirmed_until {
                // Give up BEFORE the confirmed expiry, not after: past it,
                // another replica may legitimately take the lease over.
                return Err(ConsolidationLeaseLost {
                    session_id,
                    reason: format!(
                        "could not renew before the lease expires at {}: {e:#}",
                        lease.confirmed_until
                    ),
                });
            }
            tracing::warn!(
                session = %session_id,
                confirmed_until = %lease.confirmed_until,
                "consolidation lease renew failed; retrying before it expires: {e:#}"
            );
            Ok(())
        }
    }
}

/// Extract a human-readable message from a panic payload.
fn panic_payload_str(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

/// Install a process-wide panic hook so no panic is ever silent.
///
/// Tokio swallows panics in spawned tasks — they vanish into a dropped
/// `JoinHandle` — which is exactly how a degraded fmem keeps "running" while a
/// supervisory task is dead, forcing long phantom hunts. This logs every panic
/// loudly (thread, location, payload) before delegating to the default hook.
fn install_fail_loud_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let thread = std::thread::current()
            .name()
            .unwrap_or("<unnamed>")
            .to_string();
        tracing::error!(
            target: "fail_loud",
            thread = %thread,
            location = %location,
            payload = %panic_payload_str(info.payload()),
            "PANIC — a thread or task panicked (fail-loud)"
        );
        default_hook(info);
    }));
}

/// Spawn a task expected to run for the lifetime of the process.
///
/// If it ever returns (its loop exited) that is logged at ERROR — a supervisory
/// task quietly ending is a fail-loud violation and the root cause of many
/// "why did fmem silently stop doing X" investigations. Panics inside `fut` are
/// caught by [`install_fail_loud_panic_hook`].
fn spawn_critical<F>(name: &'static str, fut: F) -> tokio::task::JoinHandle<()>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        fut.await;
        tracing::error!(
            target: "fail_loud",
            task = name,
            "CRITICAL TASK EXITED — a task that should run for the process \
             lifetime returned; fmem is now degraded (fail-loud)"
        );
    })
}

/// The tenants that already have a consolidation worker, and everything needed
/// to start one for a tenant that does not.
///
/// This is the ONLY place a consolidation worker is created. The boot path
/// starts one per tenant in the auth file; a SIGHUP reload starts the tenants the
/// reload ADDED, so onboarding a tenant no longer needs a restart. The set of
/// started tenants is what stops a reload from starting a SECOND worker for a
/// tenant it did not touch — two pollers for one tenant would double-claim its
/// consolidation work.
#[derive(Default)]
struct TenantWorkerState {
    started: std::collections::HashSet<Uuid>,
    tasks: std::collections::HashMap<Uuid, tokio::task::JoinHandle<()>>,
}

impl Drop for TenantWorkerState {
    fn drop(&mut self) {
        for handle in self.tasks.values() {
            handle.abort();
        }
    }
}

struct TenantWorkers {
    policy: RegistryPolicy,
    session: Arc<dispatch::SessionState>,
    storage: Arc<ReconnectingStorage>,
    cfg: ConsolidationConfig,
    metrics: Arc<ferrosa_memory_core::metrics::MemoryMetrics>,
    graph_gate: Arc<ConsolidationGraphGate>,
    state: std::sync::Mutex<TenantWorkerState>,
}

impl TenantWorkers {
    fn coverage(&self, eligible: &[Uuid]) -> ferrosa_memory_core::readiness::WorkerCoverage {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let is_running = |tenant: &Uuid| {
            state
                .tasks
                .get(tenant)
                .is_some_and(|task| !task.is_finished())
        };
        let running = state
            .tasks
            .values()
            .filter(|task| !task.is_finished())
            .count();
        ferrosa_memory_core::readiness::WorkerCoverage {
            enabled: true,
            running_owned_tasks: running,
            claimed_without_task: state
                .started
                .iter()
                .filter(|tenant| !state.tasks.contains_key(tenant))
                .count(),
            eligible_in_poll: eligible.len(),
            pending_eligible_in_poll: Some(
                eligible.iter().filter(|tenant| !is_running(tenant)).count(),
            ),
            max_new_workers_per_poll: self.policy.max_new_workers,
        }
    }

    fn new(
        session: Arc<dispatch::SessionState>,
        storage: Arc<ReconnectingStorage>,
        cfg: ConsolidationConfig,
        metrics: Arc<ferrosa_memory_core::metrics::MemoryMetrics>,
        graph_gate: Arc<ConsolidationGraphGate>,
    ) -> Self {
        let policy = storage.registry_policy;
        Self {
            policy,
            session,
            storage,
            cfg,
            metrics,
            graph_gate,
            state: std::sync::Mutex::new(TenantWorkerState::default()),
        }
    }

    /// The tenants in `tenants` that have no worker yet, recorded as started.
    /// A live worker is never returned twice. A completed tracked worker can
    /// be reclaimed; a cached UUID alone is not proof of liveness.
    fn claim(&self, tenants: &[Uuid]) -> Vec<Uuid> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let TenantWorkerState { started, tasks } = &mut *state;
        tasks.retain(|tenant, handle| {
            if handle.is_finished() {
                started.remove(tenant);
                false
            } else {
                true
            }
        });
        let mut claimed = Vec::with_capacity(tenants.len().min(self.policy.max_new_workers));
        for tenant in tenants {
            if started.contains(tenant) {
                continue;
            }
            if claimed.len() >= self.policy.max_new_workers {
                break;
            }
            started.insert(*tenant);
            claimed.push(*tenant);
        }
        claimed
    }

    /// Start a worker for every tenant in `tenants` that does not have one, and
    /// return the tenants that were just started.
    fn start(&self, tenants: &[Uuid]) -> Vec<Uuid> {
        self.start_with(tenants, |tenant| self.spawn_worker(tenant))
    }

    /// `start` with the spawn action injected, so a test can count the workers
    /// that were started without running a consolidation loop.
    fn start_with(&self, tenants: &[Uuid], mut spawn: impl FnMut(Uuid)) -> Vec<Uuid> {
        let started = self.claim(tenants);
        for tenant in &started {
            spawn(*tenant);
        }
        started
    }

    /// Own the task so liveness and later recovery are observable.
    fn record_worker_handle(&self, tenant: Uuid, handle: tokio::task::JoinHandle<()>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(previous) = state.tasks.insert(tenant, handle) {
            previous.abort();
        }
    }

    fn spawn_worker(&self, tenant: Uuid) {
        let lease_owner = format!("{}@{}", Uuid::new_v4(), std::process::id());
        let handle = spawn_critical(
            "consolidation_worker_loop",
            consolidation_worker_loop(
                Arc::clone(&self.session),
                Arc::clone(&self.storage),
                Arc::new(auth::authenticate_stdio(tenant)),
                lease_owner,
                self.cfg.clone(),
                Arc::clone(&self.metrics),
                Arc::clone(&self.graph_gate),
            ),
        );
        self.record_worker_handle(tenant, handle);
    }
}

/// The gateway authorizer for an HTTP server.
///
/// With `[control_plane_grants]` credentials, gateway assertions are
/// re-checked against the control plane's grant rows by
/// [`CqlControlPlaneGrants`], connected as that login (which must hold the
/// `memory_grant_reader` role). It connects lazily: an unreachable cluster
/// refuses gateway requests (503) instead of stopping the server.
///
/// A gateway principal WITHOUT those credentials refuses to start: such a
/// server could never authorize a gateway request. With neither, the gateway
/// path is [`UnwiredControlPlaneGrants`] (closed) and tenant principals are
/// served as always.
///
/// [`CqlControlPlaneGrants`]: ferrosa_memory_core::control_plane_cql::CqlControlPlaneGrants
/// [`UnwiredControlPlaneGrants`]: ferrosa_memory_core::control_plane_grants::UnwiredControlPlaneGrants
fn gateway_auth_for(
    validator: Arc<auth::FileAuthValidator>,
    config: &Config,
) -> anyhow::Result<ferrosa_memory_core::gateway_auth::GatewayAuth> {
    let gateway = validator.gateway_assertion();
    let grants: Arc<dyn ferrosa_memory_core::control_plane_grants::ControlPlaneGrants> =
        match (&config.control_plane_grants, &gateway) {
            (Some(credentials), _) => {
                let password = credentials.resolve_password()?;
                tracing::info!(
                    username = %credentials.username,
                    gateway_principal = gateway.is_some(),
                    "gateway assertions are re-checked against the control plane's grant rows"
                );
                Arc::new(
                    ferrosa_memory_core::control_plane_cql::CqlControlPlaneGrants::new(
                        config.ferrosa.clone(),
                        credentials.username.clone(),
                        password,
                    ),
                )
            }
            (None, Some(_)) => anyhow::bail!(
                "the auth file configures a kind = \"gateway\" principal, but the server config \
                 has no [control_plane_grants] section. Gateway requests must be re-checked \
                 against the control plane's grant rows as a login holding the \
                 memory_grant_reader role: add [control_plane_grants] with username and \
                 password_env (or password), or remove the gateway principal."
            ),
            (None, None) => {
                Arc::new(ferrosa_memory_core::control_plane_grants::UnwiredControlPlaneGrants)
            }
        };
    Ok(ferrosa_memory_core::gateway_auth::GatewayAuth::new(
        validator, grants,
    ))
}

/// One registry poll on this replica: every tenant the registry (or the auth
/// file) says should be consolidated, started through the one [`TenantWorkers`].
async fn start_registered_tenants<S: Storage>(
    sync: &mut ferrosa_memory_core::tenant_registry::RegistrySync,
    storage: &S,
    auth_tenants: &[Uuid],
    workers: &TenantWorkers,
    spawn: impl FnMut(Uuid),
) -> Vec<Uuid> {
    let wanted = sync
        .tick_page(storage, auth_tenants, chrono::Utc::now())
        .await;
    let started = workers.start_with(&wanted, spawn);
    *workers
        .storage
        .registry_coverage
        .lock()
        .unwrap_or_else(|e| e.into_inner()) =
        Some(ferrosa_memory_core::readiness::RegistryCoverage {
            observed_at: chrono::Utc::now(),
            registry: sync.observation(),
            workers: workers.coverage(&wanted),
        });
    if !started.is_empty() {
        tracing::info!(
            started = ?started,
            eligible = wanted.len(),
            "tenant registry: started consolidation workers"
        );
    }
    started
}

/// Poll the tenant registry for the life of the process, so a tenant
/// registered on ANY replica gets a worker on this one without an auth-file
/// edit or a SIGHUP. The first poll runs immediately; every poll also adopts
/// auth-file tenants not yet in the registry.
///
/// Runs with consolidation disabled too (`workers` is `None`): adoption is what
/// puts the auth-file tenants into the registry the gateway path checks.
async fn tenant_registry_loop(
    storage: Arc<ReconnectingStorage>,
    validator: Arc<auth::FileAuthValidator>,
    workers: Option<Arc<TenantWorkers>>,
) {
    let mut sync = ferrosa_memory_core::tenant_registry::RegistrySync::with_page_size(
        storage.registry_policy.page_size,
    )
    .expect("registry page policy validated before startup");
    let mut poll =
        tokio::time::interval(ferrosa_memory_core::tenant_registry::REGISTRY_POLL_INTERVAL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        poll.tick().await;
        let auth_tenants = validator.tenants();
        match &workers {
            Some(workers) => {
                start_registered_tenants(
                    &mut sync,
                    storage.as_ref(),
                    &auth_tenants,
                    workers,
                    |tenant| workers.spawn_worker(tenant),
                )
                .await;
            }
            None => {
                let eligible = sync
                    .tick_page(storage.as_ref(), &auth_tenants, chrono::Utc::now())
                    .await;
                *storage
                    .registry_coverage
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) =
                    Some(ferrosa_memory_core::readiness::RegistryCoverage {
                        observed_at: chrono::Utc::now(),
                        registry: sync.observation(),
                        workers: ferrosa_memory_core::readiness::WorkerCoverage {
                            enabled: false,
                            running_owned_tasks: 0,
                            claimed_without_task: 0,
                            eligible_in_poll: eligible.len(),
                            pending_eligible_in_poll: None,
                            max_new_workers_per_poll: storage.registry_policy.max_new_workers,
                        },
                    });
            }
        }
    }
}

/// The text `--version` / `--help` should print, or `None` to start the server.
///
/// Pure so it can be tested without spawning a process.
///
/// This exists because `ferrosa-memory-mcp --version` previously printed no
/// version at all: the flag fell through and the SERVER STARTED. Anything
/// probing the binary for its version — an installer, an update check — quietly
/// launched a memory daemon instead.
fn cli_meta_output(args: impl IntoIterator<Item = String>) -> Option<String> {
    let version = format!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    for arg in args {
        match arg.as_str() {
            "--version" | "-V" => return Some(version),
            "--help" | "-h" => {
                return Some(format!(
                    "{version}\n\n\
The Ferrosa Memory MCP server. Configuration is the first of: --config, the file\n\
named by FERROSA_MEMORY_CONFIG, ./ferrosa-memory.toml, ~/.config/ferrosa/memory.toml.\n\
A named file that is missing is an error; finding no config at all is an error.\n\
Unknown arguments are rejected.\n\n\
  --config <path>  config file (also --config=<path>); highest precedence\n\
  --allow-default-config\n\
                   DEVELOPMENT ONLY: when no config is found anywhere, start with\n\
                   the built-in localhost:19042 defaults and log a WARN saying so\n\
  --debug          verbose logging\n\
  -V, --version    print the version and exit\n\
  -h, --help       print this help and exit"
                ));
            }
            _ => {}
        }
    }
    None
}

/// Built-in config used ONLY under `--allow-default-config`.
const DEV_DEFAULT_CONFIG: &str = "[ferrosa]\ncontact_points = [\"localhost:19042\"]\n";

/// Resolve the startup config. A named config (`--config`, or
/// `FERROSA_MEMORY_CONFIG`) that is unusable is always an error. Finding no
/// config anywhere is an error unless `--allow-default-config` opted in to the
/// dev defaults, in which case the reason is logged at WARN.
fn load_startup_config(cli: &ferrosa_memory_core::mcp_cli::McpArgs) -> anyhow::Result<Config> {
    use ferrosa_memory_core::config::{self, ConfigLocateError};
    if let Some(path) = &cli.config {
        config::set_config_path_override(path.clone())?;
    }
    let err = match config::load_config() {
        Ok(loaded) => return Ok(loaded),
        Err(err) => err,
    };
    let not_found = matches!(
        err.downcast_ref::<ConfigLocateError>(),
        Some(ConfigLocateError::NotFound { .. })
    );
    if !(not_found && cli.allow_default_config) {
        return Err(err);
    }
    // Both channels: the tracing sink may be a file or Sentry rather than the
    // terminal, and this fallback must be visible to whoever launched it.
    let warning = format!(
        "--allow-default-config: starting with the built-in default config \
         (localhost:19042) because {err}. DEVELOPMENT ONLY; an agent using this \
         server may be talking to the wrong one"
    );
    eprintln!("ferrosa-memory-mcp: WARN {warning}");
    tracing::warn!("{warning}");
    Ok(config::parse_config(DEV_DEFAULT_CONFIG)?)
}

/// Entry point: any startup failure is one line on stderr and a non-zero exit,
/// not a `Debug`-formatted error chain or a panic backtrace.
#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!(
            "ferrosa-memory-mcp: startup error: {}",
            format!("{e:#}").replace('\n', " ")
        );
        std::process::exit(1);
    }
}

async fn run() -> anyhow::Result<()> {
    // Before tracing init and before any config/storage work, so the output is
    // a single clean line a caller can parse rather than log-interleaved.
    if let Some(output) = cli_meta_output(std::env::args().skip(1)) {
        println!("{output}");
        return Ok(());
    }

    let cli = ferrosa_memory_core::mcp_cli::parse_args(std::env::args().skip(1))?;
    let debug = cli.debug;

    let default_filter = if debug {
        "debug,scylla=warn,hyper=info,reqwest=info"
    } else {
        "ferrosa_memory_core=warn,ferrosa_memory_mcp=warn"
    };

    // Shared with the other two binaries. The stderr writer is not optional
    // here and telemetry::init enforces it: this process speaks MCP on stdout,
    // and a log line written there corrupts the JSON-RPC stream.
    let plan = ferrosa_memory_core::telemetry::plan_from_env();
    let _telemetry = ferrosa_memory_core::telemetry::init("memory-mcp", &plan, default_filter);

    // Fail loud: make every panic (including in spawned tasks tokio would
    // otherwise swallow) a visible ERROR log line. Installed before any task
    // is spawned.
    install_fail_loud_panic_hook();

    if debug {
        tracing::info!("ferrosa-memory-mcp starting (debug mode)");
    }

    let config = load_startup_config(&cli)?;
    let registry_policy = RegistryPolicy::from_env()?;

    if config.server.transport == "http" {
        validate_shared_http_config(&config)?;
    }

    // The approval mode is read once, here, and logged with the source that
    // decided it (env var, config key, or default). An unrecognised value
    // exits here rather than serving under a guessed policy.
    ferrosa_memory_core::config::install_enhanced_security_mode(&config)?;

    let tenant_id = stdio_tenant_id(&config);

    // Resolve repo for intention scoping and session-start identity:
    // CLAUDE_PROJECT_DIR env > empty. Other harnesses can set
    // FERROSA_MEMORY_AGENT_SESSION_ID/FERROSA_MEMORY_AGENT and call configure
    // from their session-start hook to rotate the runtime session.
    let repo = std::env::var("CLAUDE_PROJECT_DIR").unwrap_or_else(|_| String::new());
    if repo.is_empty() {
        tracing::debug!("CLAUDE_PROJECT_DIR not set; intentions take an explicit repo param");
    } else {
        tracing::info!(repo = %repo, "intention scoping: repo from CLAUDE_PROJECT_DIR");
    }

    let (default_session_id, default_session_source) = startup_default_session_id(&config, &repo)?;
    // Only the server's own session adopts the partitions earlier processes
    // stranded; a configured or agent session keeps exactly its own scope.
    let server_owned_session_id =
        (default_session_source == DefaultSessionSource::ServerOwned).then_some(default_session_id);
    tracing::info!(
        session_id = %default_session_id,
        source = ?default_session_source,
        "default session resolved"
    );

    // Immutable startup snapshot for the `system_describe` management tool.
    // Captured here, while the full effective config and resolved identity are
    // in scope; dynamic store/schema health is probed per call.
    let system_info = Arc::new(ferrosa_memory_core::system_describe::SystemInfo::build(
        &config,
        tenant_id,
        default_session_id,
        chrono::Utc::now().to_rfc3339(),
    ));
    let metrics = Arc::new(ferrosa_memory_core::metrics::MemoryMetrics::new()?);
    tracing::info!("metrics registered");
    let sparql = config.sparql.enabled.then(|| {
        SparqlPassthrough::new(
            config.sparql.http_url.clone(),
            config.ferrosa.username.clone(),
            config.ferrosa.password.clone(),
        )
    });

    // Build the graph client without a startup health check. Graph operations
    // still fail loudly per request if Ferrosa's graph endpoint is unavailable,
    // but MCP initialize must not wait on backend probes.
    let graph_client = match ferrosa_memory_core::graph::GraphClient::from_config_with_ca(
        &ferrosa_memory_core::graph::GraphConfig {
            http_url: config.graph.http_url.clone(),
            username: config.graph.username.clone(),
            password: config.graph.password.clone(),
            keyspace: config.ferrosa.keyspace.clone(),
        },
        config.graph.tls_ca_path.as_deref(),
    ) {
        Ok(graph) => Some(Arc::new(graph)),
        Err(e) => {
            tracing::warn!("graph client configuration failed ({e}), graph traversals disabled");
            None
        }
    };

    // One breaker for the whole process: the graph endpoint is a process-wide
    // dependency, not a per-tenant one. The floor of 10s keeps a fast
    // consolidation poll from turning a sick graph into a probe storm, and the
    // 300s ceiling bounds how long consolidation pauses after a long outage.
    let graph_gate = Arc::new(ConsolidationGraphGate {
        client: graph_client.clone(),
        backoff: tokio::sync::Mutex::new(graph_outage_backoff::GraphOutageBackoff::new(
            Duration::from_secs(config.consolidation.poll_seconds.max(10)),
            Duration::from_secs(300),
        )),
    });

    // Start disconnected and let the watcher perform migrations plus runtime
    // CQL connect in the background. This keeps MCP initialize independent of
    // CQL availability while preserving the migration-before-prepare invariant.
    let storage = Arc::new(
        ReconnectingStorage::disconnected(
            config.ferrosa.clone(),
            graph_client.clone(),
            sparql.clone(),
        )
        .with_registry_policy(registry_policy),
    );

    // Always spawn the reconnect watcher — it handles both initial failure
    // and mid-operation connection loss (rolling restarts, network blips).
    spawn_critical(
        "cql_reconnect_watcher",
        cql_reconnect_watcher(Arc::clone(&storage)),
    );
    spawn_critical(
        "cql_readiness_probe_loop",
        cql_readiness_probe_loop(Arc::clone(&storage)),
    );
    spawn_critical(
        "migration_retry_loop",
        migration_retry_loop(Arc::clone(&storage)),
    );
    storage.reconnect_signal.notify_one();

    // Load dynamic type registry from the database (falls back to defaults).
    //
    // The 3s budget was burning on cold-cluster startups: seed ran as 5
    // sequential INSERTs outside the timeout, then the two loads ran
    // serially inside it. Now seed (parallelized, see
    // `CqlStorage::seed_sprint1_types`) runs *concurrently* with both
    // loads under a single 10s budget. A fresh install may race — seed
    // lands after the loads read — but the next startup sees the
    // seeded rows, and defaults are safe in the meantime.
    let (entity_types, edge_types) = {
        let guard = storage.inner.read().await;
        if let Some(ref cql) = *guard {
            let load_result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let (seed_res, et, edg) = tokio::join!(
                    cql.seed_sprint1_types(),
                    cql.load_entity_types(),
                    cql.load_edge_types(),
                );
                if let Err(e) = seed_res {
                    tracing::warn!(error = %e, "type registry seed failed (non-fatal)");
                }
                (et, edg)
            })
            .await;
            match load_result {
                Ok((et, edg)) => {
                    tracing::info!(
                        entity_types = et.len(),
                        edge_types = edg.len(),
                        "loaded type registry"
                    );
                    (et, edg)
                }
                Err(_) => {
                    tracing::warn!("type registry load timed out (10s), using defaults");
                    (
                        ferrosa_memory_core::cql_storage::CqlStorage::default_entity_types(),
                        Vec::new(),
                    )
                }
            }
        } else {
            tracing::info!("no CQL connection yet, using default type registry");
            (
                ferrosa_memory_core::cql_storage::CqlStorage::default_entity_types(),
                Vec::new(),
            )
        }
    };

    // Embedding provider health check is non-fatal and must not block MCP
    // initialize. Tool calls still fail clearly if embeddings are unavailable.
    //
    // It runs FOR THE LIFE OF THE PROCESS, because the provider's availability
    // changes after startup. It used to try ten times three seconds apart and
    // stop: that covered llama-server losing the race to bind, but on a fresh
    // install llama-server first downloads its model and appears ~45 minutes
    // later, so the "unavailable" warning stood for the life of the process
    // and described nothing true. `EmbeddingProbe` owns the schedule (startup
    // grace, then capped backoff, then a slow healthy interval) and says which
    // outcomes are transitions; only transitions reach INFO/WARN.
    let embeddings_config = config.embeddings.clone();
    tokio::spawn(async move {
        use ferrosa_memory_core::embedding::{EmbeddingProbe, ProbeTransition};

        let embed_health = ferrosa_memory_core::embedding::EmbeddingClient::new(&embeddings_config);
        let mut probe = EmbeddingProbe::new();
        // A monitor loop: it ends with the runtime. Each iteration is one
        // local GET followed by a sleep of at least MIN_DELAY, so it cannot
        // spin.
        loop {
            let outcome = embed_health.health_check().await;
            match (probe.observe(outcome.is_ok()), &outcome) {
                (ProbeTransition::BecameAvailable, _) => tracing::info!(
                    provider = %embeddings_config.provider,
                    url = %embeddings_config.resolved_base_url(),
                    model = %embeddings_config.model,
                    "embedding provider reachable"
                ),
                (ProbeTransition::BecameUnavailable, Err(e)) => tracing::warn!(
                    provider = %embeddings_config.provider,
                    url = %embeddings_config.resolved_base_url(),
                    model = %embeddings_config.model,
                    failures = probe.consecutive_failures(),
                    error = %e,
                    "embedding provider check failed — tools that require embeddings \
                     (smart_ingest, hybrid_search, retrieve_fold_context, retrieve_entities) \
                     will continue with lexical/phonetic/graph fallback where possible; \
                     semantic ANN quality will be degraded and advertised eval results may \
                     not be reproducible. This build embeds with llama-server, not Ollama: \
                     check that it is running and serving the URL above, and that '{}' is \
                     the model it loaded. Still probing; recovery will be logged.",
                    embeddings_config.model
                ),
                (_, Err(e)) => {
                    // Per-attempt at DEBUG: a line per probe for a server that
                    // is down for an hour is how the one that matters gets
                    // skipped. The edges are what get reported.
                    tracing::debug!(
                        failures = probe.consecutive_failures(),
                        error = %e,
                        "embedding provider not ready"
                    );
                }
                (_, Ok(())) => {}
            }
            tokio::time::sleep(probe.next_delay()).await;
        }
    });

    // Start visualization server if enabled.
    //
    // Viz still authenticates nobody, so it binds LOOPBACK in every arm and an
    // explicit non-loopback bind is refused (resolve_viz_bind). Previously the
    // arm for stdio -- the DEFAULT transport -- bound 0.0.0.0, as did the
    // fallback arm for any unrecognised transport string, while viz.enabled
    // defaults to true. A default install therefore published the whole graph
    // (/viz, /viz/ws, /viz/snapshot, /viz/api/*) on every interface.
    //
    // Under HTTP transport we additionally require an explicit `[viz] tenant_id`
    // — the spec bans tenant fallback in HTTP mode.
    let shared_event_bus = Arc::new(ferrosa_memory_core::viz::EventBus::new());
    if config.viz.enabled {
        let transport = config.server.transport.as_str();
        let (_legacy_default_bind, viz_tenant_id) = match transport {
            "stdio" => ("127.0.0.1", tenant_id),
            "http" => {
                let raw = config.viz.tenant_id.as_deref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "viz.enabled = true under HTTP transport requires [viz] tenant_id"
                    )
                })?;
                let parsed = uuid::Uuid::parse_str(raw)
                    .map_err(|e| anyhow::anyhow!("[viz] tenant_id is not a valid UUID: {e}"))?;
                ("127.0.0.1", parsed)
            }
            // Fail CLOSED on an unrecognised transport. This arm used to hand
            // back 0.0.0.0, so a typo in `transport` published the graph.
            _ => ("127.0.0.1", tenant_id),
        };
        // viz cannot authenticate a caller yet, so a non-loopback bind is
        // refused rather than quietly narrowed -- an operator who asked for a
        // remote dashboard must be told it will not happen.
        let viz_bind: String =
            ferrosa_memory_core::config::resolve_viz_bind(config.viz.bind_addr.as_deref(), false)
                .map_err(|message| anyhow::anyhow!(message))?;
        let viz_bus = Arc::clone(&shared_event_bus);
        let viz_port = config.viz.port;
        let viz_storage = Arc::new(ReconnectingStorage::disconnected_secondary_reader(
            config.ferrosa.clone(),
            graph_client.clone(),
            sparql.clone(),
        ));
        spawn_critical(
            "cql_reconnect_watcher_viz",
            cql_reconnect_watcher(Arc::clone(&viz_storage)),
        );
        spawn_critical(
            "cql_readiness_probe_loop_viz",
            cql_readiness_probe_loop(Arc::clone(&viz_storage)),
        );
        viz_storage.reconnect_signal.notify_one();
        tracing::info!(
            "viz server using dedicated CQL reader connection isolated from MCP ingest traffic"
        );
        let viz_ctx = Arc::new(auth::authenticate_stdio(viz_tenant_id));
        let viz_session_id = default_session_id;
        let shell_routes = http::ShellRouteConfig {
            workbench_scheme: if config.server.require_tls {
                "https".into()
            } else {
                "http".into()
            },
            workbench_port: config.server.public_port.unwrap_or(config.server.http_port),
            viz_scheme: "http".into(),
            viz_port: config.viz.public_port.unwrap_or(viz_port),
        };
        // viz authenticates with the SAME credentials as the HTTP surface --
        // one auth story, not a parallel one. Browsers get a session cookie
        // (they cannot set headers on a WebSocket handshake); everything else
        // presents Authorization.
        let viz_sessions = Arc::new(ferrosa_memory_core::viz_session::VizSessions::new());
        let config_require_tls = config.server.require_tls;

        // No auth_file means no credentials to check against, so viz would be
        // an unauthenticated network surface. Under stdio that is the ONLY
        // network surface the daemon has -- stdio itself is stdin/stdout -- so
        // an unauthenticated viz is the entire attack surface.
        //
        // Refuse to open it. Loud, and NOT fatal: memory keeps serving over
        // stdio, only the insecure port stays shut.
        let viz_validator: Option<Arc<http::CredentialValidator>> =
            match config.server.auth_file.as_deref() {
                Some(auth_file) => {
                    let file_validator = Arc::new(auth::FileAuthValidator::from_path(auth_file)?);
                    Some(Arc::new(move |user: &str, pass: &str| {
                        file_validator.validate(user, pass)
                    }))
                }
                None => None,
            };
        let viz_credentials = viz_validator;
        let viz_bind_for_log = viz_bind.clone();
        // Skip viz only -- returning from here would exit main and take the
        // whole daemon down, turning a hardening change into an outage for
        // every stdio user on the default config.
        if let Some(viz_validator) = viz_credentials {
            tokio::spawn(async move {
                if let Err(e) = http::serve_viz(
                    &viz_bind,
                    viz_port,
                    viz_bus,
                    viz_storage,
                    viz_ctx,
                    viz_session_id,
                    shell_routes,
                    http::VizAuth {
                        sessions: viz_sessions,
                        credential_validator: viz_validator,
                        tls_enabled: config_require_tls,
                    },
                )
                .await
                {
                    tracing::warn!("viz server error: {e}");
                }
            });
            tracing::info!(
                "viz dashboard at http://{}:{}/viz",
                if viz_bind_for_log == "0.0.0.0" {
                    "localhost".to_string()
                } else {
                    viz_bind_for_log
                },
                config.viz.port
            );
        } else {
            tracing::error!(
                "viz.enabled = true but server.auth_file is not configured, so viz has no \
                 credentials to check and will NOT start. viz serves the whole graph over \
                 the network. Set server.auth_file, or set viz.enabled = false to silence \
                 this."
            );
        }
    }

    match config.server.transport.as_str() {
        "stdio" => {
            let ctx = Arc::new(auth::authenticate_stdio(tenant_id));
            tracing::info!(tenant_id = %tenant_id, "serving on stdio");

            let storage_ref = Arc::clone(&storage);
            let ctx_ref = Arc::clone(&ctx);
            let repo_lock = std::sync::OnceLock::new();
            if !repo.is_empty() {
                let _ = repo_lock.set(repo.clone());
            }
            let session = Arc::new(dispatch::SessionState {
                event_bus: Arc::clone(&shared_event_bus),
                default_session_id: Some(default_session_id),
                server_owned_session_id,
                repo: repo_lock,
                embed_provider: config.embeddings.provider.clone(),
                embed_api_key_file: config.embeddings.api_key_file.clone(),
                embed_request_timeout_seconds: config.embeddings.request_timeout_seconds,
                ollama_base_url: config.embeddings.resolved_base_url().to_owned(),
                ner_model: config.embeddings.ner_model.clone(),
                embed_model: config.embeddings.model.clone(),
                embed_dimensions: config.embeddings.dimensions,
                entity_types: entity_types.clone(),
                edge_types: edge_types.clone(),
                graph: graph_client.clone(),
                enrich_llm_url: config.enrich.llm_base_url.clone(),
                enrich_llm_model: config.enrich.llm_model.clone(),
                judge_config: Arc::new(tokio::sync::Mutex::new(config.judge.clone())),
                retrieval_default_limit: Arc::new(std::sync::atomic::AtomicUsize::new(
                    config.retrieval.default_limit.clamp(1, 50),
                )),
                system_info: Arc::clone(&system_info),
                search: Arc::new(tokio::sync::Mutex::new(config.search.clone())),
                forget: Arc::new(tokio::sync::Mutex::new(config.forget.clone())),
                forget_token_key: random_forget_token_key(),
                config_path: ferrosa_memory_core::config::resolve_config_path(),
                metrics: Some(Arc::clone(&metrics)),
                ..dispatch::SessionState::default()
            });
            session.set_debug_stop(config.server.debug_stop);
            spawn_debug_stop_monitor(&config, &session);
            // Searches from the server-owned session read the partitions
            // earlier processes stranded; this discovers them in the
            // background so no search waits for it (DT-44).
            ferrosa_memory_core::legacy_sessions::spawn_discovery_worker(
                Arc::clone(&storage),
                Arc::clone(&session.legacy_sessions),
                ferrosa_memory_core::legacy_sessions::DiscoveryLimits::default(),
            )?;
            tracing::info!(session_id = %default_session_id, "using server-owned default session_id");

            // Load persisted intentions from CQL (repo-scoped).
            if !repo.is_empty() {
                let load_storage = Arc::clone(&storage);
                let load_ctx = Arc::clone(&ctx);
                let load_session = Arc::clone(&session);
                let load_repo = repo.clone();
                tokio::spawn(async move {
                    match load_storage.intention_list(&load_ctx, &load_repo).await {
                        Ok(intentions) if !intentions.is_empty() => {
                            let count = intentions.len();
                            load_session.intentions.lock().await.load(intentions);
                            tracing::info!(count, repo = %load_repo, "loaded persisted intentions");
                        }
                        Ok(_) => {}
                        Err(e) => {
                            tracing::warn!(error = %e, "failed to load intentions from storage");
                        }
                    }
                });
            }
            let session_ref = Arc::clone(&session);
            let mux = if std::env::var("FERROSA_MEMORY_DISABLE_MUX").as_deref() == Ok("1") {
                None
            } else {
                std::env::var("FERROSA_MEMORY_HARNESS_ID")
                    .ok()
                    .map(mcp_mux::Mux::new)
                    .transpose()?
                    .map(Arc::new)
            };
            if mux.is_some() {
                tracing::info!(
                    "serving harness-scoped memory fan-out through the existing MCP server"
                );
            }
            // Outermost, around the mux or plain dispatch, so a brokered tool
            // is listed once. The mux's local child is started with the broker
            // off for the same reason.
            let brokered = brokered::Brokered::for_stdio(
                &fmem_cli::settings::root(),
                std::env::var(brokered::DISABLE_ENV).as_deref() == Ok("1"),
                std::env::var("FERROSA_MEMORY_HARNESS_ID").ok(),
            )
            .map(Arc::new);

            let handler: transport::Handler = Box::new(move |method: &str, params| {
                let storage = Arc::clone(&storage_ref);
                let ctx = Arc::clone(&ctx_ref);
                let session = Arc::clone(&session_ref);
                let mux = mux.clone();
                let brokered = brokered.clone();
                let method = method.to_string();
                Box::pin(async move {
                    let inner = move |method: String, params: serde_json::Value| async move {
                        if let Some(mux) = mux {
                            mux.call(&method, params).await
                        } else {
                            dispatch::dispatch(
                                &method,
                                params,
                                storage.as_ref(),
                                ctx.as_ref(),
                                &session,
                            )
                            .await
                        }
                    };
                    match brokered {
                        Some(brokered) => brokered.handle(&method, params, inner).await,
                        None => inner(method, params).await,
                    }
                })
            });

            // Spawn consolidation background task.
            if config.consolidation.enabled {
                let lease_owner = format!("{}@{}", Uuid::new_v4(), std::process::id());
                let consolidation_session = Arc::clone(&session);
                let consolidation_storage = Arc::clone(&storage);
                let consolidation_ctx = Arc::clone(&ctx);
                spawn_critical(
                    "consolidation_worker_loop",
                    consolidation_worker_loop(
                        consolidation_session,
                        consolidation_storage,
                        consolidation_ctx,
                        lease_owner,
                        config.consolidation.clone(),
                        Arc::clone(&metrics),
                        Arc::clone(&graph_gate),
                    ),
                );
                tracing::info!(
                    poll_seconds = config.consolidation.poll_seconds,
                    lease_seconds = config.consolidation.lease_seconds,
                    decay_factor = config.consolidation.edge_decay_factor,
                    prune_days = config.consolidation.stale_edge_max_days,
                    "consolidation worker enabled"
                );
            }

            transport::serve_stdio(handler).await?;
        }
        "http" => {
            tracing::info!("serving on HTTP port {}", config.server.http_port);
            let auth_validator =
                Arc::new(auth::FileAuthValidator::from_path(
                    config.server.auth_file.as_deref().ok_or_else(|| {
                        anyhow::anyhow!("HTTP transport requires server.auth_file")
                    })?,
                )?);
            let closure_validator: Arc<http::CredentialValidator> = Arc::new({
                let v = Arc::clone(&auth_validator);
                move |user: &str, pass: &str| v.validate(user, pass)
            });
            let gateway_auth = Arc::new(gateway_auth_for(Arc::clone(&auth_validator), &config)?);

            let readiness_storage = Arc::clone(&storage);
            let report_storage = Arc::clone(&storage);
            let repo_lock = std::sync::OnceLock::new();
            if !repo.is_empty() {
                let _ = repo_lock.set(repo.clone());
            }
            let session = Arc::new(dispatch::SessionState {
                event_bus: Arc::clone(&shared_event_bus),
                default_session_id: Some(default_session_id),
                server_owned_session_id,
                repo: repo_lock,
                embed_provider: config.embeddings.provider.clone(),
                embed_api_key_file: config.embeddings.api_key_file.clone(),
                embed_request_timeout_seconds: config.embeddings.request_timeout_seconds,
                ollama_base_url: config.embeddings.resolved_base_url().to_owned(),
                ner_model: config.embeddings.ner_model.clone(),
                embed_model: config.embeddings.model.clone(),
                embed_dimensions: config.embeddings.dimensions,
                entity_types: entity_types.clone(),
                edge_types: edge_types.clone(),
                graph: graph_client.clone(),
                enrich_llm_url: config.enrich.llm_base_url.clone(),
                enrich_llm_model: config.enrich.llm_model.clone(),
                judge_config: Arc::new(tokio::sync::Mutex::new(config.judge.clone())),
                retrieval_default_limit: Arc::new(std::sync::atomic::AtomicUsize::new(
                    config.retrieval.default_limit.clamp(1, 50),
                )),
                system_info: Arc::clone(&system_info),
                search: Arc::new(tokio::sync::Mutex::new(config.search.clone())),
                forget: Arc::new(tokio::sync::Mutex::new(config.forget.clone())),
                forget_token_key: random_forget_token_key(),
                config_path: ferrosa_memory_core::config::resolve_config_path(),
                metrics: Some(Arc::clone(&metrics)),
                gateway: Some(gateway_auth),
                ..dispatch::SessionState::default()
            });
            session.set_debug_stop(config.server.debug_stop);
            spawn_debug_stop_monitor(&config, &session);
            // Searches from the server-owned session read the partitions
            // earlier processes stranded; this discovers them in the
            // background so no search waits for it (DT-44).
            ferrosa_memory_core::legacy_sessions::spawn_discovery_worker(
                Arc::clone(&storage),
                Arc::clone(&session.legacy_sessions),
                ferrosa_memory_core::legacy_sessions::DiscoveryLimits::default(),
            )?;

            // Spawn the cross-replica consolidation worker for HTTP too.
            //
            // One worker PER CONFIGURED TENANT, taken from the auth file.
            //
            // This used to pass `authenticate_stdio(stdio_tenant_id(&config))`,
            // and that could never work in HTTP mode. `stdio_tenant_id` falls
            // back to `Uuid::new_v4()` when `server.tenant_id` is unset, and
            // `validate_shared_http_config` REFUSES to start an HTTP server
            // that sets it ("HTTP transport must not use server.tenant_id
            // fallback"). So the key is guaranteed absent, the fallback always
            // fires, and the worker polled a freshly-invented tenant that owned
            // nothing — every tick, forever.
            //
            // Observed 2026-08-22 on the live cluster: 275 consolidation
            // requests spanning 2026-06-28 to that day, 270 with
            // attempt_count = 0, zero rows in consolidation_runs, and five
            // leases stranded since 2026-06-30. Consolidation had never run.
            // The same fallback also left 63 orphan tenants in entity_store,
            // one per server boot.
            //
            // The tenant list is the auth file's tenant principals PLUS every
            // active tenant in the tenant registry (ddl/073). Auth-file tenants
            // start here, at boot, exactly as before; the registry loop adopts
            // them into the registry and starts every registered tenant —
            // including ones registered on another replica — on its polls.
            // Nothing is ever invented: no tenant, no worker.
            let tenant_workers = config.consolidation.enabled.then(|| {
                Arc::new(TenantWorkers::new(
                    Arc::clone(&session),
                    Arc::clone(&storage),
                    config.consolidation.clone(),
                    Arc::clone(&metrics),
                    Arc::clone(&graph_gate),
                ))
            });
            if let Some(workers) = &tenant_workers {
                let tenants = auth_validator.tenants();
                let started = workers.start(&tenants);
                if tenants.is_empty() {
                    tracing::warn!(
                        auth_file = ?config.server.auth_file,
                        "the auth file names no tenant principal; consolidation workers will \
                         start only for tenants in the tenant registry"
                    );
                }
                tracing::info!(
                    auth_file_tenants = tenants.len(),
                    workers_started = started.len(),
                    registry_poll_seconds =
                        ferrosa_memory_core::tenant_registry::REGISTRY_POLL_INTERVAL.as_secs(),
                    poll_seconds = config.consolidation.poll_seconds,
                    lease_seconds = config.consolidation.lease_seconds,
                    decay_factor = config.consolidation.edge_decay_factor,
                    prune_days = config.consolidation.stale_edge_max_days,
                    "consolidation worker enabled (http transport)"
                );
            }
            spawn_critical(
                "tenant_registry_loop",
                tenant_registry_loop(
                    Arc::clone(&storage),
                    Arc::clone(&auth_validator),
                    tenant_workers.clone(),
                ),
            );

            // SIGHUP applies an auth-file change to the RUNNING server. A reload
            // that ADDS a tenant starts that tenant's worker — through the same
            // `TenantWorkers` the boot path used, never a second spawn loop — and a
            // reload that REMOVES one is refused, leaving the serving tenant set
            // untouched (`auth::reload_preserving_tenants`). This is what makes
            // onboarding an enterprise tenant possible without a restart.
            let sighup_validator = Arc::clone(&auth_validator);
            let sighup_workers = tenant_workers.clone();
            #[cfg(unix)]
            tokio::spawn(async move {
                use tokio::signal::unix::{SignalKind, signal};
                let mut stream =
                    signal(SignalKind::hangup()).expect("failed to install SIGHUP handler");
                loop {
                    stream.recv().await;
                    tracing::info!(path = %sighup_validator.path(), "SIGHUP received, reloading auth file");
                    match sighup_validator.reload_preserving_tenants() {
                        Ok(outcome) => {
                            let started = sighup_workers
                                .as_ref()
                                .map(|workers| workers.start(&outcome.added_tenants))
                                .unwrap_or_default();
                            tracing::info!(
                                principals = outcome.principals,
                                added_tenants = outcome.added_tenants.len(),
                                workers_started = started.len(),
                                "auth file reloaded"
                            );
                        }
                        Err(e) => {
                            tracing::error!(error = %e, "failed to reload auth file, keeping old principals")
                        }
                    }
                }
            });

            http::serve_http_with_readiness_report(
                http::HttpConfig {
                    bind_addr: config.server.bind_addr.clone(),
                    port: config.server.http_port,
                    request_budget: std::time::Duration::from_secs(
                        config.server.request_timeout_seconds.clamp(1, 300),
                    ),
                    require_tls: config.server.require_tls,
                    cert_path: config.server.cert_path.clone(),
                    key_path: config.server.key_path.clone(),
                    rate_limit_per_minute: config
                        .server
                        .resolved_rate_limit_per_minute()
                        .expect("validated at startup by validate_shared_http_config"),
                    rate_limit_overrides: config
                        .server
                        .resolved_rate_limit_overrides()
                        .expect("validated at startup by validate_shared_http_config"),
                    readiness_checker: Arc::new(move || readiness_storage.readiness()),
                    shell_routes: http::ShellRouteConfig {
                        workbench_scheme: if config.server.require_tls {
                            "https".into()
                        } else {
                            "http".into()
                        },
                        workbench_port: config
                            .server
                            .public_port
                            .unwrap_or(config.server.http_port),
                        viz_scheme: "http".into(),
                        viz_port: config.viz.public_port.unwrap_or(config.viz.port),
                    },
                    session,
                },
                storage,
                metrics,
                closure_validator,
                Some(Arc::new(move || report_storage.readiness_report())),
            )
            .await?;
        }
        other => {
            anyhow::bail!("unsupported transport: {other}");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn older_probe_in_same_generation_cannot_overwrite_newer_denial() {
        use ferrosa_memory_core::readiness::{ProbeChecks, ProbeOutcome, ProbeStage};
        let storage = Arc::new(ReconnectingStorage::disconnected(
            ferrosa_memory_core::config::parse_config(
                "[ferrosa]\ncontact_points = [\"127.0.0.1:1\"]\n",
            )
            .unwrap()
            .ferrosa,
            None,
            None,
        ));
        let generation = storage.current_generation();
        let old_sequence = storage.reserve_probe_sequence();
        let old_success = ProbeOutcome {
            stage: ProbeStage::Ready,
            checks: ProbeChecks {
                runtime_session: Some(true),
                database_transport: Some(true),
                metadata: Some(true),
                application_read: Some(true),
                registry_read: Some(true),
            },
            error: None,
        };
        let mut newer_denial = old_success.clone();
        newer_denial.stage = ProbeStage::RegistryRead;
        newer_denial.checks.registry_read = Some(false);
        newer_denial.error = Some(ferrosa_memory_core::readiness::ProbeError::Query(
            scylla::transport::errors::QueryError::DbError(
                scylla::transport::errors::DbError::Unauthorized,
                "denied".into(),
            ),
        ));
        let (release, delayed) = tokio::sync::oneshot::channel();
        let old_storage = Arc::clone(&storage);
        let old = tokio::spawn(async move {
            delayed.await.unwrap();
            old_storage
                .publish_cql_probe(generation, old_sequence, old_success)
                .await
        });
        let newer_sequence = storage.reserve_probe_sequence();
        assert!(
            !storage
                .publish_cql_probe(generation, newer_sequence, newer_denial)
                .await
        );
        release.send(()).unwrap();
        assert!(
            !old.await.unwrap(),
            "an earlier probe must not publish success after a newer same-generation denial"
        );
        assert_eq!(storage.readiness_report().checks.registry_read, Some(false));
        assert!(!storage.cql_probe_ready.load(Ordering::Acquire));
    }

    #[test]
    fn migration_phase_is_published_before_runtime_session_exists() {
        use ferrosa_memory_core::readiness::ProbeStage;
        let storage = Arc::new(ReconnectingStorage::disconnected(
            ferrosa_memory_core::config::parse_config(
                "[ferrosa]\ncontact_points = [\"127.0.0.1:1\"]\n",
            )
            .unwrap()
            .ferrosa,
            None,
            None,
        ));
        assert_eq!(storage.readiness_report().phase, ProbeStage::RuntimeSession);
        let run = storage.begin_migration_run().unwrap();
        assert!(storage.migration_in_flight.load(Ordering::Acquire));
        assert_eq!(
            storage.readiness_report().phase,
            ProbeStage::SchemaMigrations,
            "actual migration owner must publish its in-flight phase before any runtime session exists"
        );
        assert!(!storage.readiness_report().ready);
        assert_eq!(
            serde_json::to_value(storage.readiness_report()).unwrap()["schema_migrations_in_flight"],
            true
        );
        storage.set_migrations_complete(false);
        drop(run);
        assert!(!storage.migration_in_flight.load(Ordering::Acquire));
        assert_eq!(
            storage.readiness_report().failure_class,
            None,
            "the bool migration runner does not provide a typed failure cause"
        );
        assert!(!storage.readiness_report().schema_migrations_in_flight);
        storage.record_runtime_connect_phase();
        assert_eq!(storage.readiness_report().phase, ProbeStage::RuntimeSession);
    }

    /// GAP-22 (Q-SYNC-07/08): a run whose lease was taken over FINISHES, and
    /// its holder cannot complete the request the new holder owns.
    #[tokio::test]
    async fn a_run_that_loses_its_lease_finishes_but_cannot_complete() {
        use ferrosa_memory_core::storage::mock::MockStorage;
        use ferrosa_memory_core::types::{ConsolidationRequestState, ConsolidationResult};

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: uuid::Uuid::new_v4(),
            session_origin: "gap-22".into(),
        };
        let sid = uuid::Uuid::new_v4();
        storage
            .consolidation_request_upsert(&ctx, sid)
            .await
            .unwrap();
        // Replica A claimed, then stalled past its lease; replica B took over.
        let lapsed = chrono::Utc::now() - chrono::Duration::minutes(5);
        assert!(
            storage
                .consolidation_request_claim(&ctx, sid, "replica-a", lapsed)
                .await
                .unwrap()
        );
        assert!(
            storage
                .consolidation_request_claim(
                    &ctx,
                    sid,
                    "replica-b",
                    chrono::Utc::now() + chrono::Duration::minutes(5),
                )
                .await
                .unwrap()
        );

        let LeasedRun { result, lost } = run_consolidation_with_lease(
            &storage,
            &ctx,
            HeldLease {
                session_id: sid,
                owner: "replica-a",
                lease_secs: 300,
                renew_every: Duration::from_secs(150),
                confirmed_until: lapsed,
            },
            &ConsolidationConfig::default(),
        )
        .await;

        result.expect("a run that lost its lease still finishes its work");
        assert!(lost.is_some(), "the loss must be reported to the worker");
        let refused = storage
            .consolidation_request_complete(
                &ctx,
                sid,
                "replica-a",
                ConsolidationResult {
                    status: "success".into(),
                    entities_processed: 0,
                    connections_created: 0,
                    error: None,
                },
                None,
            )
            .await;
        assert!(
            refused.is_err(),
            "a holder that lost its lease must not complete the request"
        );
        let request = storage
            .consolidation_request_get(&ctx, sid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(request.state, ConsolidationRequestState::Leased);
        assert_eq!(
            request.lease_owner.as_deref(),
            Some("replica-b"),
            "the new holder's lease must be left alone"
        );
    }

    /// GAP-22: the lease is watched DURING a step, and losing it there is
    /// reported without cutting the step short.
    #[tokio::test]
    async fn losing_the_lease_mid_step_is_reported_and_the_step_finishes() {
        use ferrosa_memory_core::storage::mock::MockStorage;

        let storage = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: uuid::Uuid::new_v4(),
            session_origin: "gap-22".into(),
        };
        let sid = uuid::Uuid::new_v4();
        storage
            .consolidation_request_upsert(&ctx, sid)
            .await
            .unwrap();
        let expires = chrono::Utc::now() + chrono::Duration::minutes(5);
        assert!(
            storage
                .consolidation_request_claim(&ctx, sid, "replica-a", expires)
                .await
                .unwrap()
        );

        // A long step — dream's single await. Partway through it, another
        // replica takes the lease.
        let thief = async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let mut requests = storage.consolidation_requests.lock().await;
            let request = requests
                .iter_mut()
                .find(|r| r.session_id == sid)
                .expect("the request exists");
            request.lease_owner = Some("replica-b".to_string());
        };
        let step = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            anyhow::Ok(42)
        };
        let held = hold_lease_while(
            &storage,
            &ctx,
            HeldLease {
                session_id: sid,
                owner: "replica-a",
                lease_secs: 300,
                renew_every: Duration::from_millis(10),
                confirmed_until: expires,
            },
            step,
        );
        let (LeasedRun { result, lost }, ()) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(held, thief) })
                .await
                .expect("the run must finish");
        assert_eq!(result.expect("the step finishes"), 42);
        let lost = lost.expect("the heartbeat must see the lease go");
        assert!(lost.reason.contains("another replica"), "{lost}");
    }

    /// The state a consolidation run leaves, with wall-clock stamps and
    /// per-run audit rows left out: they record WHEN, not WHAT.
    #[derive(Debug, PartialEq)]
    struct ConsolidatedState {
        folds: Vec<(uuid::Uuid, String, Option<uuid::Uuid>, Option<String>)>,
        edges: Vec<(uuid::Uuid, uuid::Uuid, String, uuid::Uuid)>,
        co_occurs: Vec<(uuid::Uuid, uuid::Uuid, i64)>,
        warmth: Vec<(uuid::Uuid, i64, i64)>,
        scenes: Vec<(uuid::Uuid, Vec<uuid::Uuid>, String)>,
        profiles: Vec<(uuid::Uuid, String)>,
    }

    /// Round to six significant decimals: a run takes milliseconds, and an
    /// hour of warmth decay or a day of edge decay moves these in the second
    /// or third place, so a double decay cannot hide in the rounding.
    fn micro(value: f64) -> i64 {
        (value * 1_000_000.0).round() as i64
    }

    async fn consolidated_state(
        storage: &ferrosa_memory_core::storage::mock::MockStorage,
    ) -> ConsolidatedState {
        let mut folds: Vec<_> = storage
            .folds
            .lock()
            .await
            .iter()
            .map(|f| {
                (
                    f.fold_id,
                    format!("{:?}", f.status),
                    f.parent_fold_id,
                    f.fold_summary.clone(),
                )
            })
            .collect();
        folds.sort();
        let mut edges: Vec<_> = storage
            .edges
            .lock()
            .await
            .iter()
            .map(|e| (e.source, e.target, e.edge_type.clone(), e.session_id))
            .collect();
        edges.sort();
        let mut co_occurs: Vec<_> = storage
            .co_occurs
            .lock()
            .await
            .iter()
            .map(|w| (w.row.src_id, w.row.dst_id, micro(f64::from(w.row.strength))))
            .collect();
        co_occurs.sort();
        let mut warmth: Vec<_> = storage
            .warmth_entries
            .lock()
            .await
            .iter()
            .map(|w| (w.entity_id, micro(w.warmth), micro(w.pagerank)))
            .collect();
        warmth.sort();
        let mut scenes: Vec<_> = storage
            .scenes
            .lock()
            .await
            .iter()
            .map(|s| (s.scene_id, s.member_ids.clone(), s.summary.clone()))
            .collect();
        scenes.sort();
        let mut profiles: Vec<_> = storage
            .profiles
            .lock()
            .await
            .iter()
            .map(|p| (p.session_id, p.summary.clone()))
            .collect();
        profiles.sort();
        ConsolidatedState {
            folds,
            edges,
            co_occurs,
            warmth,
            scenes,
            profiles,
        }
    }

    /// One tenant: a session of four related entities that were last touched
    /// ten hours ago, and an edge in another session last reinforced two days
    /// ago. Ids are fixed so two stores seeded alike are comparable.
    async fn seed_session_for_consolidation(
        storage: &ferrosa_memory_core::storage::mock::MockStorage,
        ctx: &TenantContext,
        sid: uuid::Uuid,
        base: chrono::DateTime<chrono::Utc>,
    ) {
        use ferrosa_memory_core::storage::mock::{MockCoOccurs, MockEdge};
        use ferrosa_memory_core::types::{DecayZone, EntityEntry, WarmthEntry};

        let touched = base - chrono::Duration::hours(10);
        for (n, name) in ["alpha", "beta", "gamma", "delta"].iter().enumerate() {
            let entity_id = uuid::Uuid::from_u128(0xe000 + n as u128);
            storage.entities.lock().await.push(EntityEntry {
                tenant_id: ctx.tenant_id,
                entity_id,
                session_id: sid,
                entity_name: (*name).to_string(),
                entity_type: "concept".to_string(),
                context_snippet: format!("shared consolidation context about {name}"),
                confidence: 0.9,
                created_at: touched,
                ..Default::default()
            });
            storage.warmth_entries.lock().await.push(WarmthEntry {
                tenant_id: ctx.tenant_id,
                entity_id,
                session_id: sid,
                warmth: 1.0,
                pagerank: 0.0,
                reputation: 0.0,
                last_accessed_at: touched,
                access_count: 1,
                decay_zone: DecayZone::Knowledge,
                updated_at: touched,
                decayed_at: None,
            });
        }
        let other_session = uuid::Uuid::from_u128(0x5e55);
        let (a, b) = (uuid::Uuid::from_u128(0xa0), uuid::Uuid::from_u128(0xb0));
        storage.edges.lock().await.push(MockEdge {
            source: a,
            target: b,
            edge_type: "CO_OCCURS".into(),
            session_id: other_session,
            entity_id: None,
        });
        storage.co_occurs.lock().await.push(MockCoOccurs {
            tenant_id: ctx.tenant_id,
            row: ferrosa_memory_core::graph::CoOccursEdgeRow {
                src_id: a,
                dst_id: b,
                strength: 0.8,
                last_reinforced: Some(base - chrono::Duration::days(2)),
                last_decayed: None,
            },
        });
    }

    /// GAP-22 (Q-SYNC-07/08, MEM-18): a run that lost its lease is allowed to
    /// finish, so two runs of one session can overlap. That is only sound if
    /// they leave the state ONE run leaves. They did not: each run minted its
    /// own fold (and its own `mentioned_in` edges), and each re-applied warmth
    /// decay over the whole idle period and edge decay to every edge of the
    /// tenant, so two runs decayed twice.
    ///
    /// Time is fixed. Each run used to read the wall clock itself, so the two
    /// worlds decayed over idle periods a few milliseconds apart and the
    /// fixed-point warmth differed whenever that straddled a rounding step
    /// (367879 vs 367878 on CI, 2026-11-13). Decays compose, so overlapping
    /// runs at `base` followed by a late run at `later` must equal one run at
    /// `later`, exactly.
    #[tokio::test]
    async fn two_overlapping_runs_over_a_session_equal_one_run() {
        use ferrosa_memory_core::storage::mock::MockStorage;

        let ctx = TenantContext {
            tenant_id: uuid::Uuid::from_u128(0x7e7a),
            session_origin: "mem-18".into(),
        };
        let sid = uuid::Uuid::from_u128(0x5e5);
        let cfg = ConsolidationConfig::default();
        let base = chrono::DateTime::parse_from_rfc3339("2026-11-13T12:00:00Z")
            .expect("fixed instant")
            .with_timezone(&chrono::Utc);
        let later = base + chrono::Duration::seconds(1);

        let once = MockStorage::new();
        seed_session_for_consolidation(&once, &ctx, sid, base).await;
        consolidation_steps(&once, &ctx, sid, &cfg, later)
            .await
            .expect("one run");

        let overlapping = MockStorage::new();
        seed_session_for_consolidation(&overlapping, &ctx, sid, base).await;
        let (first, second) = tokio::join!(
            consolidation_steps(&overlapping, &ctx, sid, &cfg, base),
            consolidation_steps(&overlapping, &ctx, sid, &cfg, base),
        );
        first.expect("first overlapping run");
        second.expect("second overlapping run");
        // And a third, after both: a holder that lost its lease mid-run can
        // finish after the new holder has.
        consolidation_steps(&overlapping, &ctx, sid, &cfg, later)
            .await
            .expect("late run");

        let one_run = consolidated_state(&once).await;
        assert_eq!(one_run.folds.len(), 1, "one run folds the session once");
        assert!(
            one_run.warmth.iter().all(|(_, w, _)| *w < 1_000_000),
            "the seeded warmth must have decayed, or this test checks nothing: {:?}",
            one_run.warmth
        );
        assert_eq!(consolidated_state(&overlapping).await, one_run);
    }

    /// DT-44: with no configured session and no agent session — the
    /// installed service — every process start must land in the SAME
    /// partition. It minted a random one, so an upgrade restart stranded
    /// everything stored before it.
    #[test]
    fn an_unconfigured_server_keeps_its_session_across_restarts() {
        let (first, source) = unconfigured_default_session_id(None, None, "");
        let (second, _) = unconfigured_default_session_id(None, None, "");
        assert_eq!(source, DefaultSessionSource::ServerOwned);
        assert_eq!(
            first, second,
            "a restart must not change the server's session"
        );
        assert_eq!(
            first,
            ferrosa_memory_core::scope::server_owned_session_uuid("")
        );
        // Blank agent ids are "no agent", not an agent called "".
        let (blank, source) = unconfigured_default_session_id(Some("  "), None, "");
        assert_eq!((blank, source), (first, DefaultSessionSource::ServerOwned));
    }

    #[test]
    fn an_agent_session_still_gets_its_own_partition() {
        let (sid, source) =
            unconfigured_default_session_id(Some("abc"), Some("claude"), "/work/repo");
        assert_eq!(source, DefaultSessionSource::Agent);
        assert_eq!(
            sid,
            uuid::Uuid::new_v5(
                &uuid::Uuid::NAMESPACE_URL,
                b"ferrosa-memory:agent-session:v1:claude:/work/repo:abc"
            )
        );
        assert_ne!(
            sid,
            ferrosa_memory_core::scope::server_owned_session_uuid("/work/repo")
        );
    }
    use std::fs;

    fn cli_args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    /// `--version` previously printed nothing and STARTED THE SERVER: the flag
    /// fell through to normal startup. Anything probing this binary for its
    /// version quietly launched a memory daemon.
    #[test]
    fn version_flag_prints_a_single_parseable_line() {
        for flag in ["--version", "-V"] {
            let output = cli_meta_output(cli_args(&[flag]))
                .unwrap_or_else(|| panic!("{flag} must not fall through to starting the server"));
            assert_eq!(output.lines().count(), 1, "{flag} output: {output}");
            assert_eq!(
                output,
                format!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
            );
            let (name, version) = output.split_once(' ').expect("name and version");
            assert_eq!(name, "ferrosa-memory-mcp");
            assert_eq!(version.split('.').count(), 3, "semver: {version}");
        }
    }

    #[test]
    fn help_flag_reports_the_version_and_exits() {
        for flag in ["--help", "-h"] {
            let output = cli_meta_output(cli_args(&[flag])).expect("help must be handled");
            assert!(output.starts_with("ferrosa-memory-mcp "), "{output}");
            assert!(output.contains("FERROSA_MEMORY_CONFIG"), "{output}");
        }
    }

    /// Non-meta arguments fall through to the real parser, which validates them.
    #[test]
    fn other_arguments_fall_through_to_the_parser() {
        assert!(cli_meta_output(cli_args(&[])).is_none());
        assert!(cli_meta_output(cli_args(&["--debug"])).is_none());
        assert!(cli_meta_output(cli_args(&["--config", "x.toml"])).is_none());
    }

    // --- is_connection_error tests ---

    // --- fail-loud hardening ---

    #[test]
    fn panic_payload_extracts_str_and_string_and_falls_back() {
        let as_str: &str = "boom";
        assert_eq!(panic_payload_str(&as_str), "boom");
        let owned: String = "kaboom".to_string();
        assert_eq!(panic_payload_str(&owned), "kaboom");
        let other: i32 = 42;
        assert_eq!(panic_payload_str(&other), "<non-string panic payload>");
    }

    #[tokio::test]
    async fn spawn_critical_runs_the_task() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let ran = Arc::new(AtomicBool::new(false));
        let ran2 = Arc::clone(&ran);
        spawn_critical("test_task", async move {
            ran2.store(true, Ordering::SeqCst);
        })
        .await
        .unwrap();
        assert!(
            ran.load(Ordering::SeqCst),
            "spawn_critical must drive the future"
        );
    }

    #[test]
    fn is_connection_error_broken_pipe() {
        let err = anyhow::anyhow!("Broken pipe");
        assert!(is_connection_error(&err));
    }

    #[test]
    fn is_connection_error_connection_reset() {
        let err = anyhow::anyhow!("Connection reset by peer");
        assert!(is_connection_error(&err));
    }

    #[test]
    fn is_connection_error_connection_refused() {
        let err = anyhow::anyhow!("Connection refused");
        assert!(is_connection_error(&err));
    }

    #[test]
    fn is_connection_error_transport() {
        let err = anyhow::anyhow!("Transport error occurred");
        assert!(is_connection_error(&err));
    }

    #[test]
    fn is_connection_error_channel_closed() {
        let err = anyhow::anyhow!("Channel closed unexpectedly");
        assert!(is_connection_error(&err));
    }

    #[test]
    fn is_connection_error_io_error() {
        let err = anyhow::anyhow!("IO error: something went wrong");
        assert!(is_connection_error(&err));
    }

    #[test]
    fn normalize_public_query_rejects_empty_input() {
        let err = normalize_public_query("   ").unwrap_err();
        assert!(err.to_string().contains("query must not be empty"));
    }

    #[test]
    fn normalize_public_query_appends_semicolon_once() {
        assert_eq!(
            normalize_public_query("SELECT * FROM agent_memory.entity_store LIMIT 1").unwrap(),
            "SELECT * FROM agent_memory.entity_store LIMIT 1;"
        );
        assert_eq!(
            normalize_public_query("SELECT * FROM agent_memory.entity_store LIMIT 1;").unwrap(),
            "SELECT * FROM agent_memory.entity_store LIMIT 1;"
        );
    }

    #[test]
    fn is_connection_error_timed_out() {
        let err = anyhow::anyhow!("Request timed out");
        assert!(is_connection_error(&err));
    }

    #[test]
    fn is_connection_error_false_for_cluster_read_timeout() {
        let err = anyhow::anyhow!(
            "server error: storage error: invalid data: cluster: read timeout: CL=LOCAL_QUORUM, received=1, required=2, data_present=true"
        );
        assert!(
            !is_connection_error(&err),
            "query-level quorum read timeouts must not poison the shared CQL session"
        );
    }

    #[test]
    fn is_connection_error_not_connected() {
        let err = anyhow::anyhow!("Not connected to server");
        assert!(is_connection_error(&err));
    }

    #[test]
    fn is_connection_error_eof() {
        let err = anyhow::anyhow!("Unexpected EOF");
        assert!(is_connection_error(&err));
    }

    #[test]
    fn is_connection_error_case_insensitive() {
        let err = anyhow::anyhow!("BROKEN PIPE from server");
        assert!(is_connection_error(&err));
    }

    #[test]
    fn is_connection_error_false_for_query_error() {
        let err = anyhow::anyhow!("table not found: agent_memory.entities");
        assert!(!is_connection_error(&err));
    }

    #[test]
    fn is_connection_error_false_for_auth_error() {
        let err = anyhow::anyhow!("authentication failed: bad credentials");
        assert!(!is_connection_error(&err));
    }

    #[test]
    fn is_connection_error_false_for_parse_error() {
        let err = anyhow::anyhow!("failed to parse CQL response");
        assert!(!is_connection_error(&err));
    }

    /// A fulltext query the guard skipped or stopped waiting on is a
    /// degraded search leg, not a lost connection. If its message read as
    /// connection loss, every skipped leg would tear down and rebuild a
    /// healthy CQL session.
    #[test]
    fn fulltext_guard_errors_are_not_connection_errors() {
        use ferrosa_memory_core::fulltext_guard::{
            FulltextLeg, FulltextUnavailable, QUERY_DEADLINE,
        };
        for leg in [
            FulltextLeg::EntityContent,
            FulltextLeg::EntityName,
            FulltextLeg::ContextBm25,
            FulltextLeg::DocumentBm25,
        ] {
            for err in [
                FulltextUnavailable::Skipped {
                    leg,
                    retry_in: std::time::Duration::from_secs(30),
                },
                FulltextUnavailable::NoAnswer {
                    leg,
                    after: QUERY_DEADLINE,
                },
            ] {
                let wrapped =
                    anyhow::anyhow!("entity name native FTS query failed for \"q\": {err}");
                assert!(!is_connection_error(&err), "{err}");
                assert!(!is_connection_error(&wrapped), "{wrapped}");
            }
        }
    }

    #[test]
    fn is_connection_error_false_for_generic_error() {
        let err = anyhow::anyhow!("something went wrong");
        assert!(!is_connection_error(&err));
    }

    #[test]
    fn stdio_tenant_id_uses_configured_value() {
        let config = ferrosa_memory_core::config::parse_config(
            r#"
[ferrosa]
contact_points = ["localhost:19042"]
[server]
tenant_id = "00000000-0000-0000-0000-000000000123"
"#,
        )
        .unwrap();

        assert_eq!(
            stdio_tenant_id(&config),
            uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000123").unwrap()
        );
    }

    #[test]
    fn build_http_validator_loads_auth_file() {
        let tenant_id = uuid::Uuid::new_v4();
        let auth_path =
            std::env::temp_dir().join(format!("ferrosa-auth-{}.toml", uuid::Uuid::new_v4()));
        fs::write(
            &auth_path,
            format!(
                "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{}\"\n",
                {
                    use sha2::{Digest, Sha256};
                    let mut hasher = Sha256::new();
                    hasher.update(b"s3cret");
                    hex::encode(hasher.finalize())
                },
                tenant_id
            ),
        )
        .unwrap();

        let config = ferrosa_memory_core::config::parse_config(&format!(
            r#"
[ferrosa]
contact_points = ["localhost:19042"]
[server]
transport = "http"
require_tls = true
cert_path = "/etc/ssl/cert.pem"
key_path = "/etc/ssl/key.pem"
auth_file = "{}"
[viz]
enabled = false
"#,
            auth_path.display()
        ))
        .unwrap();

        let validator = build_http_validator(&config).unwrap();
        assert_eq!(validator("alice", "s3cret"), Some(tenant_id));
        assert_eq!(validator("alice", "wrong"), None);

        let _ = fs::remove_file(auth_path);
    }

    // --- per-tenant consolidation workers (auth additions applied on SIGHUP) ---

    /// Rewrite an auth file in the `[[principal]]` format the server reads, with
    /// the sha256 of each password as the file stores it.
    fn write_auth_file(path: &std::path::Path, principals: &[(&str, &str, uuid::Uuid)]) {
        use sha2::{Digest, Sha256};
        let mut body = String::new();
        for (username, password, tenant_id) in principals {
            let mut hasher = Sha256::new();
            hasher.update(password.as_bytes());
            body.push_str(&format!(
                "[[principal]]\nusername = \"{username}\"\npassword_sha256 = \"{}\"\ntenant_id = \"{tenant_id}\"\n\n",
                hex::encode(hasher.finalize())
            ));
        }
        fs::write(path, body).unwrap();
    }

    fn test_tenant_workers() -> TenantWorkers {
        let cfg = FerrosaCqlConfig {
            tls_ca_path: None,
            tls_skip_hostname_verify: false,
            contact_points: vec!["localhost:19042".into()],
            keyspace: "agent_memory".into(),
            replication_factor: 1,
            consistency: "ONE".into(),
            username: "ferrosa_user".into(),
            password: "ferrosa_user".into(),
            admin_username: None,
            admin_password: None,
            auth_enabled: None,
        };
        TenantWorkers::new(
            std::sync::Arc::new(dispatch::SessionState::default()),
            std::sync::Arc::new(ReconnectingStorage::disconnected(cfg, None, None)),
            ConsolidationConfig::default(),
            std::sync::Arc::new(ferrosa_memory_core::metrics::MemoryMetrics::new().unwrap()),
            std::sync::Arc::new(ConsolidationGraphGate {
                client: None,
                backoff: tokio::sync::Mutex::new(graph_outage_backoff::GraphOutageBackoff::new(
                    Duration::from_secs(10),
                    Duration::from_secs(300),
                )),
            }),
        )
    }

    /// I3: onboarding a tenant must not need a restart. A reload of an auth file
    /// that ADDS a principal applies the addition, the new principal authenticates,
    /// and the tenant it names gets a consolidation worker — all while a server
    /// that is already running keeps serving the tenants it had.
    #[test]
    fn a_reload_that_adds_a_tenant_starts_its_worker_without_a_restart() {
        let serving = uuid::Uuid::new_v4();
        let added = uuid::Uuid::new_v4();
        let auth_path =
            std::env::temp_dir().join(format!("ferrosa-auth-{}.toml", uuid::Uuid::new_v4()));
        write_auth_file(&auth_path, &[("alice", "password_a", serving)]);

        let validator = auth::FileAuthValidator::from_path(auth_path.to_str().unwrap()).unwrap();
        let workers = test_tenant_workers();

        // Boot: one worker per tenant the auth file carried.
        let mut boot_spawned = Vec::new();
        let boot_started = workers.start_with(&validator.tenants(), |t| boot_spawned.push(t));
        assert_eq!(boot_started, vec![serving]);
        assert_eq!(boot_spawned, vec![serving]);

        // A new enterprise tenant is added to the file; the running server reloads.
        write_auth_file(
            &auth_path,
            &[
                ("alice", "password_a", serving),
                ("bob", "password_b", added),
            ],
        );
        let outcome = validator
            .reload_preserving_tenants()
            .expect("adding a tenant must be applied to a running server, not refused");
        let mut reload_spawned = Vec::new();
        let started = workers.start_with(&outcome.added_tenants, |t| reload_spawned.push(t));

        assert_eq!(
            started,
            vec![added],
            "the reload must start a worker for the tenant it added"
        );
        assert_eq!(reload_spawned, vec![added]);
        assert!(
            validator.tenants().contains(&added),
            "the added tenant must be in the tenant list the server serves"
        );
        assert_eq!(
            validator.validate("bob", "password_b"),
            Some(added),
            "the newly added principal must authenticate without a restart"
        );
        let _ = fs::remove_file(auth_path);
    }

    /// I4: a reload must leave a tenant that was ALREADY serving exactly one worker,
    /// and its principal authenticating. A second poller for one tenant would
    /// double-claim that tenant's consolidation work.
    #[test]
    fn a_reload_never_starts_a_second_worker_for_a_tenant_already_serving() {
        let serving = uuid::Uuid::new_v4();
        let added = uuid::Uuid::new_v4();
        let auth_path =
            std::env::temp_dir().join(format!("ferrosa-auth-{}.toml", uuid::Uuid::new_v4()));
        write_auth_file(&auth_path, &[("alice", "password_a", serving)]);

        let validator = auth::FileAuthValidator::from_path(auth_path.to_str().unwrap()).unwrap();
        let workers = test_tenant_workers();
        let mut boot_spawned = Vec::new();
        let boot_started = workers.start_with(&validator.tenants(), |t| boot_spawned.push(t));
        assert_eq!(boot_started, vec![serving]);

        write_auth_file(
            &auth_path,
            &[
                ("alice", "password_a", serving),
                ("bob", "password_b", added),
            ],
        );
        let outcome = validator.reload_preserving_tenants().unwrap();
        let mut reload_spawned = Vec::new();
        let started = workers.start_with(&outcome.added_tenants, |t| reload_spawned.push(t));

        assert_eq!(started, vec![added]);
        assert_eq!(boot_spawned, vec![serving]);
        assert!(
            !reload_spawned.contains(&serving),
            "the tenant already serving must not be started a second time: {reload_spawned:?}"
        );
        assert!(
            workers.claim(&[serving]).is_empty(),
            "the worker record must still hold the serving tenant's single worker"
        );
        assert_eq!(
            validator.validate("alice", "password_a"),
            Some(serving),
            "the pre-existing principal must keep authenticating"
        );
        let _ = fs::remove_file(auth_path);
    }

    /// I6: a reload that changes no tenant is idempotent — the same tenant set, the
    /// credential change applied, and no additional workers.
    #[test]
    fn a_reload_with_an_unchanged_tenant_set_starts_nothing_new() {
        let serving = uuid::Uuid::new_v4();
        let auth_path =
            std::env::temp_dir().join(format!("ferrosa-auth-{}.toml", uuid::Uuid::new_v4()));
        write_auth_file(&auth_path, &[("alice", "password_a", serving)]);

        let validator = auth::FileAuthValidator::from_path(auth_path.to_str().unwrap()).unwrap();
        let workers = test_tenant_workers();
        let before = validator.tenants();
        let mut spawned = Vec::new();
        workers.start_with(&before, |t| spawned.push(t));

        // Same tenant, rotated credential: the tenant set is unchanged.
        write_auth_file(&auth_path, &[("alice", "password_b", serving)]);
        let outcome = validator.reload_preserving_tenants().unwrap();
        assert!(
            outcome.added_tenants.is_empty(),
            "a credential rotation adds no tenant: {:?}",
            outcome.added_tenants
        );
        let started = workers.start_with(&outcome.added_tenants, |t| spawned.push(t));

        assert!(started.is_empty(), "nothing new may be started");
        assert_eq!(validator.tenants(), before);
        assert_eq!(spawned, vec![serving], "exactly the boot worker, no more");
        assert_eq!(validator.validate("alice", "password_b"), Some(serving));
        let _ = fs::remove_file(auth_path);
    }

    /// M1 (HA): two memory servers against one cluster. A tenant registered
    /// through replica A — no auth-file edit, no SIGHUP — gets a consolidation
    /// worker on replica B at B's next registry poll, and on A too; neither
    /// starts a second worker for it on later polls. The workers on the two
    /// replicas coordinate through the consolidation lease queue, so one per
    /// replica is the intended steady state.
    #[tokio::test]
    async fn a_tenant_registered_on_replica_a_gets_a_worker_on_replica_b() {
        use ferrosa_memory_core::storage::mock::MockStorage;
        use ferrosa_memory_core::tenant_registry::{
            RegistrySync, TenantKind, TenantRegistration, TenantStatus,
        };

        let cluster = MockStorage::new();
        let auth_tenant = uuid::Uuid::new_v4();
        let replica_a = test_tenant_workers();
        let replica_b = test_tenant_workers();
        let mut sync_a = RegistrySync::new();
        let mut sync_b = RegistrySync::new();
        let mut spawned_a = Vec::new();
        let mut spawned_b = Vec::new();

        // Both replicas boot with the same auth file and poll once.
        start_registered_tenants(&mut sync_a, &cluster, &[auth_tenant], &replica_a, |t| {
            spawned_a.push(t)
        })
        .await;
        start_registered_tenants(&mut sync_b, &cluster, &[auth_tenant], &replica_b, |t| {
            spawned_b.push(t)
        })
        .await;
        assert_eq!(spawned_a, vec![auth_tenant]);
        assert_eq!(spawned_b, vec![auth_tenant]);

        // The gateway registers a new tenant through replica A.
        let registered = uuid::Uuid::new_v4();
        cluster
            .tenant_registry_insert_if_absent(&TenantRegistration {
                tenant_id: registered,
                kind: TenantKind::Personal,
                status: TenantStatus::Active,
                registered_at: chrono::Utc::now(),
                registered_by: "gateway:system:registrar".into(),
            })
            .await
            .unwrap();

        let started_b =
            start_registered_tenants(&mut sync_b, &cluster, &[auth_tenant], &replica_b, |t| {
                spawned_b.push(t)
            })
            .await;
        assert_eq!(
            started_b,
            vec![registered],
            "replica B must start the tenant registered on A at its next poll"
        );
        let started_a =
            start_registered_tenants(&mut sync_a, &cluster, &[auth_tenant], &replica_a, |t| {
                spawned_a.push(t)
            })
            .await;
        assert_eq!(started_a, vec![registered]);

        // Later polls start nothing new on either replica.
        for _ in 0..3 {
            assert!(
                start_registered_tenants(&mut sync_a, &cluster, &[auth_tenant], &replica_a, |t| {
                    spawned_a.push(t)
                })
                .await
                .is_empty()
            );
            assert!(
                start_registered_tenants(&mut sync_b, &cluster, &[auth_tenant], &replica_b, |t| {
                    spawned_b.push(t)
                })
                .await
                .is_empty()
            );
        }
        assert_eq!(spawned_a, vec![auth_tenant, registered]);
        assert_eq!(spawned_b, vec![auth_tenant, registered]);
    }

    /// A gateway auth file, and the key that signs for it.
    fn gateway_auth_file() -> (std::path::PathBuf, ed25519_dalek::SigningKey) {
        let signing = ed25519_dalek::SigningKey::from_bytes(&[5u8; 32]);
        let public = {
            use base64::Engine as _;
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(signing.verifying_key().to_bytes())
        };
        let auth_path =
            std::env::temp_dir().join(format!("ferrosa-auth-{}.toml", uuid::Uuid::new_v4()));
        fs::write(
            &auth_path,
            format!(
                "[[principal]]\nusername = \"gw\"\npassword_sha256 = \"{}\"\nkind = \"gateway\"\n\n\
                 [gateway_assertion]\nissuer = \"gateway:e\"\naudience = \"memory:c\"\n\n\
                 [[gateway_assertion.keys]]\nkid = \"k\"\npublic_key = \"{public}\"\n",
                "0".repeat(64)
            ),
        )
        .unwrap();
        (auth_path, signing)
    }

    fn config_with(section: &str) -> Config {
        ferrosa_memory_core::config::parse_config(&format!(
            "[ferrosa]\ncontact_points = [\"127.0.0.1:1\"]\n{section}"
        ))
        .unwrap()
    }

    /// t_aacb1ac7: a gateway principal cannot be served without the
    /// grant-reader credentials, so the server refuses to START rather than
    /// run a gateway path it can never authorize.
    #[test]
    fn a_gateway_principal_without_grant_reader_credentials_refuses_to_start() {
        let (auth_path, _) = gateway_auth_file();
        let validator =
            Arc::new(auth::FileAuthValidator::from_path(auth_path.to_str().unwrap()).unwrap());
        let error = gateway_auth_for(validator, &config_with(""))
            .unwrap_err()
            .to_string();
        assert!(error.contains("[control_plane_grants]"), "{error}");

        let unset = config_with(
            "\n[control_plane_grants]\nusername = \"fmem_grants\"\npassword_env = \"FMEM_UNSET_GRANTS_PW\"\n",
        );
        let validator =
            Arc::new(auth::FileAuthValidator::from_path(auth_path.to_str().unwrap()).unwrap());
        let error = gateway_auth_for(validator, &unset).unwrap_err().to_string();
        assert!(error.contains("FMEM_UNSET_GRANTS_PW"), "{error}");
        let _ = fs::remove_file(auth_path);
    }

    /// Without a gateway principal no credentials are needed.
    #[test]
    fn a_server_without_a_gateway_principal_starts_without_grant_reader_credentials() {
        let auth_path =
            std::env::temp_dir().join(format!("ferrosa-auth-{}.toml", uuid::Uuid::new_v4()));
        write_auth_file(&auth_path, &[("alice", "pa", uuid::Uuid::new_v4())]);
        let validator =
            Arc::new(auth::FileAuthValidator::from_path(auth_path.to_str().unwrap()).unwrap());
        assert!(gateway_auth_for(validator, &config_with("")).is_ok());
        let _ = fs::remove_file(auth_path);
    }

    /// With credentials the reader connects lazily, so an unreachable cluster
    /// does not stop the server from starting; every gateway request is
    /// refused (503) until it can be reached — closed, never open.
    #[tokio::test]
    async fn an_unreachable_control_plane_refuses_gateway_requests_rather_than_serving_them() {
        let (auth_path, signing) = gateway_auth_file();
        let validator =
            Arc::new(auth::FileAuthValidator::from_path(auth_path.to_str().unwrap()).unwrap());
        let gateway = gateway_auth_for(
            validator,
            &config_with(
                "\n[control_plane_grants]\nusername = \"fmem_grants\"\npassword = \"x\"\n",
            ),
        )
        .expect("credentials present: the server starts");

        let storage = ferrosa_memory_core::storage::mock::MockStorage::new();
        let tenant = uuid::Uuid::new_v4();
        ferrosa_memory_core::tenant_registry::adopt_auth_file_tenants(
            &storage,
            &[tenant],
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        let now = chrono::Utc::now().timestamp();
        let token = ferrosa_memory_core::gateway_assertion::sign_for_test(
            &signing,
            &serde_json::json!({"alg": "EdDSA", "typ": "fmem-assertion+jwt", "kid": "k"}),
            &serde_json::json!({
                "iss": "gateway:e", "aud": "memory:c", "iat": now, "exp": now + 60,
                "jti": uuid::Uuid::new_v4().to_string(),
                "sub": format!("account:{}", uuid::Uuid::new_v4()), "act": "user",
                "read": [tenant.to_string()], "write": tenant.to_string()
            }),
        );
        let error = gateway
            .authorize(&storage, Some(&token), now)
            .await
            .unwrap_err();
        assert_eq!(error.code, "control_plane_grants_unavailable");
        assert!(error.status.starts_with("503"));
        let _ = fs::remove_file(auth_path);
    }

    /// M1: an archived registration gets no worker on any replica.
    #[tokio::test]
    async fn an_archived_tenant_gets_no_worker() {
        use ferrosa_memory_core::storage::mock::MockStorage;
        use ferrosa_memory_core::tenant_registry::{
            RegistrySync, TenantKind, TenantRegistration, TenantStatus,
        };

        let cluster = MockStorage::new();
        let archived = uuid::Uuid::new_v4();
        cluster
            .tenant_registry_insert_if_absent(&TenantRegistration {
                tenant_id: archived,
                kind: TenantKind::Group,
                status: TenantStatus::Archived,
                registered_at: chrono::Utc::now(),
                registered_by: "gateway:system:registrar".into(),
            })
            .await
            .unwrap();
        let workers = test_tenant_workers();
        let mut sync = RegistrySync::new();
        let mut spawned = Vec::new();
        let started =
            start_registered_tenants(&mut sync, &cluster, &[], &workers, |t| spawned.push(t)).await;
        assert!(started.is_empty(), "{started:?}");
        assert!(spawned.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn active_tenant_worker_is_not_started_twice() {
        let workers = test_tenant_workers();
        let tenant = Uuid::new_v4();
        let (release, hold) = tokio::sync::oneshot::channel::<()>();
        let mut hold = Some(hold);
        assert_eq!(
            workers.start_with(&[tenant], |id| {
                let hold = hold.take().unwrap();
                workers.record_worker_handle(
                    id,
                    tokio::spawn(async move {
                        let _ = hold.await;
                    }),
                );
            }),
            vec![tenant]
        );
        assert!(
            workers
                .start_with(&[tenant], |_| panic!("live worker duplicated"))
                .is_empty()
        );
        release.send(()).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn exited_tenant_worker_can_be_reclaimed_after_actual_task_completion() {
        let workers = test_tenant_workers();
        let tenant = Uuid::new_v4();
        let (finished, observed) = tokio::sync::oneshot::channel();
        let mut finished = Some(finished);
        assert_eq!(
            workers.start_with(&[tenant], |id| {
                let finished = finished.take().unwrap();
                workers.record_worker_handle(
                    id,
                    tokio::spawn(async move {
                        finished.send(()).unwrap();
                    }),
                );
            }),
            vec![tenant]
        );
        // On this explicitly single-thread runtime the task's poll returns
        // Ready and completes before this receiver can be scheduled again.
        observed.await.unwrap();
        assert_eq!(
            workers.start_with(&[tenant], |_| {}),
            vec![tenant],
            "a UUID cached as started is not proof its actual task is still running"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn registry_coverage_reports_partial_scan_and_batch_backlog() {
        use ferrosa_memory_core::storage::mock::MockStorage;
        use ferrosa_memory_core::tenant_registry::{RegistrySync, TenantRegistration};
        let storage = MockStorage::new();
        for n in 1..=10 {
            storage
                .tenant_registry_insert_if_absent(&TenantRegistration::adopted(
                    Uuid::from_u128(n),
                    chrono::Utc::now(),
                ))
                .await
                .unwrap();
        }
        let mut workers = test_tenant_workers();
        workers.policy = RegistryPolicy::parse(Some("7"), Some("2")).unwrap();
        let initial = serde_json::to_value(workers.storage.readiness_report()).unwrap();
        assert_eq!(
            initial.get("tenant_registry"),
            Some(&serde_json::Value::Null),
            "coverage is explicitly unknown until an actual registry poll completes"
        );
        let mut sync = RegistrySync::with_page_size(7).unwrap();
        let spawn =
            |tenant| workers.record_worker_handle(tenant, tokio::spawn(std::future::pending()));
        start_registered_tenants(&mut sync, &storage, &[], &workers, spawn).await;
        let report = serde_json::to_value(workers.storage.readiness_report()).unwrap();
        let coverage = &report["tenant_registry"];
        assert_eq!(coverage["registry"]["scan_complete"], false);
        assert_eq!(coverage["registry"]["observed_active_rows"], 7);
        assert_eq!(coverage["workers"]["running_owned_tasks"], 2);
        assert_eq!(coverage["workers"]["pending_eligible_in_poll"], 5);
        start_registered_tenants(&mut sync, &storage, &[], &workers, spawn).await;
        let report = serde_json::to_value(workers.storage.readiness_report()).unwrap();
        let coverage = &report["tenant_registry"];
        assert_eq!(coverage["registry"]["scan_complete"], true);
        assert_eq!(coverage["registry"]["last_completed_active_rows"], 10);
        assert_eq!(coverage["workers"]["running_owned_tasks"], 4);
        assert_eq!(coverage["workers"]["pending_eligible_in_poll"], 1);
        assert_eq!(coverage["workers"]["max_new_workers_per_poll"], 2);
        // Live earlier workers cannot starve later registered tenants.
        for _ in 0..12 {
            start_registered_tenants(&mut sync, &storage, &[], &workers, spawn).await;
        }
        assert_eq!(workers.state.lock().unwrap().tasks.len(), 10);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bounded_worker_batches_eventually_cover_large_live_population() {
        let workers = test_tenant_workers();
        let tenants: Vec<_> = (1..=1100).map(Uuid::from_u128).collect();
        let mut started = 0usize;
        for _ in 0..40 {
            started += workers
                .start_with(&tenants, |tenant| {
                    workers.record_worker_handle(tenant, tokio::spawn(std::future::pending()));
                })
                .len();
        }
        assert_eq!(
            started, 1100,
            "bounded starts must not impose population starvation"
        );
        assert_eq!(workers.state.lock().unwrap().tasks.len(), 1100);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn registry_policy_overrides_control_actual_worker_resources() {
        let mut workers = test_tenant_workers();
        workers.policy = RegistryPolicy::parse(Some("7"), Some("2")).unwrap();
        let tenants: Vec<_> = (1..=10).map(Uuid::from_u128).collect();
        let spawn =
            |tenant| workers.record_worker_handle(tenant, tokio::spawn(std::future::pending()));
        assert_eq!(workers.start_with(&tenants, spawn).len(), 2);
        assert_eq!(workers.start_with(&tenants, spawn).len(), 2);
        assert_eq!(workers.state.lock().unwrap().tasks.len(), 4);
    }

    #[test]
    fn registry_policy_rejects_invalid_resource_bounds() {
        assert!(RegistryPolicy::parse(Some("0"), None).is_err());
        assert!(RegistryPolicy::parse(Some("1025"), None).is_err());
        assert!(RegistryPolicy::parse(None, Some("0")).is_err());
        assert!(RegistryPolicy::parse(None, Some("33")).is_err());
        assert!(RegistryPolicy::parse(None, Some("1025")).is_err());
        assert!(RegistryPolicy::parse(None, Some("not-a-number")).is_err());
    }

    #[tokio::test]
    async fn registered_tenant_reconciliation_starts_bounded_batches_and_recovers_across_restart() {
        use ferrosa_memory_core::storage::mock::MockStorage;
        use ferrosa_memory_core::tenant_registry::{
            RegistrySync, TenantKind, TenantRegistration, TenantStatus,
        };
        let storage = MockStorage::new();
        let workers = test_tenant_workers();
        let mut expected = std::collections::BTreeSet::new();
        for n in 1..=97 {
            let tenant_id = Uuid::from_u128(n);
            expected.insert(tenant_id);
            storage
                .tenant_registry_insert_if_absent(&TenantRegistration {
                    tenant_id,
                    kind: TenantKind::Org,
                    status: TenantStatus::Active,
                    registered_at: chrono::Utc::now(),
                    registered_by: "gateway:registrar".into(),
                })
                .await
                .unwrap();
        }
        let mut sync = RegistrySync::new();
        let first = start_registered_tenants(&mut sync, &storage, &[], &workers, |_| {}).await;
        assert!(
            first.len() <= 32,
            "one reconciliation poll must bound new worker creation, got {}",
            first.len()
        );
        let mut observed: std::collections::BTreeSet<_> = first.into_iter().collect();
        // A coordinator restart repeats a page safely; already-started workers
        // remain idempotent and later pages must still be reached.
        let mut restarted = RegistrySync::new();
        for _ in 0..5 {
            let batch =
                start_registered_tenants(&mut restarted, &storage, &[], &workers, |_| {}).await;
            assert!(batch.len() <= 32);
            observed.extend(batch);
        }
        assert_eq!(observed, expected);
        assert_eq!(
            storage.tenant_registry_list_calls.load(Ordering::SeqCst),
            0,
            "worker reconciliation must not materialize the complete registry before slicing it"
        );
    }

    #[tokio::test]
    async fn reconnecting_storage_reports_readiness() {
        let cfg = FerrosaCqlConfig {
            tls_ca_path: None,
            tls_skip_hostname_verify: false,
            contact_points: vec!["localhost:19042".into()],
            keyspace: "agent_memory".into(),
            replication_factor: 3,
            consistency: "LOCAL_QUORUM".into(),
            username: "ferrosa_user".into(),
            password: "ferrosa_user".into(),
            admin_username: None,
            admin_password: None,
            auth_enabled: None,
        };
        let storage = ReconnectingStorage::disconnected(cfg, None, None);
        assert!(!storage.is_ready());
        storage.set_cql_probe_ready(true);
        assert!(
            !storage.is_ready(),
            "readiness still requires a connected CQL handle"
        );
    }

    /// Publication synchronization only; live serving grants are covered by
    /// control_plane_grants_live. No database or synthetic session is required.
    #[tokio::test]
    async fn delayed_old_probe_does_not_overwrite_new_generation_observation() {
        use ferrosa_memory_core::readiness::{ProbeChecks, ProbeOutcome, ProbeStage};
        let storage = Arc::new(ReconnectingStorage::disconnected(
            ferrosa_memory_core::config::parse_config(
                "[ferrosa]\ncontact_points = [\"127.0.0.1:1\"]\n",
            )
            .unwrap()
            .ferrosa,
            None,
            None,
        ));
        let success = || ProbeOutcome {
            stage: ProbeStage::Ready,
            checks: ProbeChecks {
                runtime_session: Some(true),
                database_transport: Some(true),
                metadata: Some(true),
                application_read: Some(true),
                registry_read: Some(true),
            },
            error: None,
        };
        let captured_generation = storage.current_generation();
        let captured_sequence = storage.reserve_probe_sequence();
        let (release, delayed) = tokio::sync::oneshot::channel();
        let pending_storage = Arc::clone(&storage);
        let old = success();
        let pending = tokio::spawn(async move {
            delayed.await.unwrap();
            pending_storage
                .publish_cql_probe(captured_generation, captured_sequence, old)
                .await
        });
        // The same write lock used by set_connected serializes replacement
        // against publication; the barrier places the old result afterwards.
        {
            let _guard = storage.inner.write().await;
            let mut observation = storage.readiness_observation.lock().unwrap();
            storage.generation.fetch_add(1, Ordering::Release);
            storage.cql_probe_ready.store(false, Ordering::Release);
            *observation = ReadinessObservation::default();
        }
        release.send(()).unwrap();
        assert!(!pending.await.unwrap());
        assert_eq!(storage.readiness_report().checks.registry_read, None);
        assert!(!storage.cql_probe_ready.load(Ordering::Acquire));
        let mut denied = success();
        denied.stage = ProbeStage::RegistryRead;
        denied.checks.registry_read = Some(false);
        denied.error = Some(ferrosa_memory_core::readiness::ProbeError::Query(
            scylla::transport::errors::QueryError::DbError(
                scylla::transport::errors::DbError::Unauthorized,
                "private server message must not reach HTTP".into(),
            ),
        ));
        assert!(
            !storage
                .publish_cql_probe(
                    storage.current_generation(),
                    storage.reserve_probe_sequence(),
                    denied
                )
                .await
        );
        assert_eq!(storage.readiness_report().checks.registry_read, Some(false));
        let denied_report = storage.readiness_report();
        assert_eq!(denied_report.failure_class, Some("permanent"));
        assert!(denied_report.retry_after_ms.is_some());
        assert!(
            !serde_json::to_string(&denied_report)
                .unwrap()
                .contains("private server message")
        );
        assert!(!storage.cql_probe_ready.load(Ordering::Acquire));
        assert!(
            storage
                .publish_cql_probe(
                    storage.current_generation(),
                    storage.reserve_probe_sequence(),
                    success()
                )
                .await
        );
        assert!(storage.cql_probe_ready.load(Ordering::Acquire));
    }

    #[test]
    fn reconnect_cycle_retries_unmet_migrations_after_session_publication() {
        assert!(reconnect_cycle_complete(true, true));
        assert!(!reconnect_cycle_complete(false, false));
        assert!(
            !reconnect_cycle_complete(true, false),
            "published runtime session must not strand the failed migration gate"
        );
    }

    /// Only ONE schema migration run at a time, ever.
    ///
    /// The reconnect watcher calls the migration runner on every reconnect
    /// attempt, and nothing stopped a second run starting while the first was
    /// still going. On a clean install that is exactly what happened:
    ///
    ///   03:41:37  applying schema migrations current=19 pending_count=31
    ///   03:41:49  applying migration version=35          <- succeeds
    ///   03:42:07  applying schema migrations current=34  <- SECOND RUN
    ///   03:42:08  migration 35 failed ... postcondition
    ///
    /// The second run read a stale `current=34` while the first was still
    /// applying 36 and 37, re-attempted 35 against objects the first run was
    /// creating, and the two collided. Migration 35's ledger row never landed,
    /// so every later run retried it — 28 runs in that log, and the daemon
    /// never became ready again. The install was permanently broken by two
    /// copies of the same work racing.
    ///
    /// A run that finds another in flight must decline, not queue: the one
    /// already running will bring the schema up to date, and a queued duplicate
    /// would just re-run everything against a moving target.
    #[tokio::test]
    async fn only_one_migration_run_happens_at_a_time() {
        let cfg = FerrosaCqlConfig {
            tls_ca_path: None,
            tls_skip_hostname_verify: false,
            contact_points: vec!["localhost:19042".into()],
            keyspace: "agent_memory".into(),
            replication_factor: 3,
            consistency: "LOCAL_QUORUM".into(),
            username: "ferrosa_user".into(),
            password: "ferrosa_user".into(),
            admin_username: None,
            admin_password: None,
            auth_enabled: None,
        };
        let storage = std::sync::Arc::new(ReconnectingStorage::disconnected(cfg, None, None));

        let first = storage
            .begin_migration_run()
            .expect("the first run must be admitted");

        assert!(
            storage.begin_migration_run().is_none(),
            "a second run must be refused while one is in flight — this is the \
             race that bricked a clean install"
        );

        drop(first);
        assert!(
            storage.begin_migration_run().is_some(),
            "once the run finishes the next reconnect must be able to migrate \
             again, or a failed run could never be retried"
        );
    }

    /// The guard must release even if the run panics, or one crash would block
    /// migrations for the life of the process.
    #[tokio::test]
    async fn a_panicking_migration_run_still_releases_the_guard() {
        let cfg = FerrosaCqlConfig {
            tls_ca_path: None,
            tls_skip_hostname_verify: false,
            contact_points: vec!["localhost:19042".into()],
            keyspace: "agent_memory".into(),
            replication_factor: 1,
            consistency: "ONE".into(),
            username: "ferrosa_user".into(),
            password: "ferrosa_user".into(),
            admin_username: None,
            admin_password: None,
            auth_enabled: None,
        };
        let storage = std::sync::Arc::new(ReconnectingStorage::disconnected(cfg, None, None));

        // AssertUnwindSafe: the guard's release is a Drop impl on an atomic, which
        // runs correctly while unwinding. Nothing here observes a
        // partially-mutated value after the panic — that is precisely what is
        // being asserted.
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe({
            let storage = storage.clone();
            move || {
                let _guard = storage.begin_migration_run().expect("first run admitted");
                panic!("migration blew up");
            }
        }));
        assert!(caught.is_err(), "the panic must actually happen");

        assert!(
            storage.begin_migration_run().is_some(),
            "the guard must be released by unwinding, not held forever"
        );
    }

    /// Readiness must mean "can serve", not "has a socket".
    ///
    /// `is_ready` was a CQL probe plus a live handle, and said nothing about
    /// schema migrations — which run AFTER the session is established and are
    /// allowed to fail without stopping the daemon. So `/healthz/ready` returned
    /// 200 over an incomplete or failed schema.
    ///
    /// That is not theoretical. On a QA VM the workbench installer waits for
    /// this endpoint, took the 200 as "install finished", recorded full setup
    /// evidence, and handed the daemon to launchd — which restarted it
    /// mid-migration. The restarted daemon then failed migration 35's
    /// postcondition 112 times and never became ready again. The installer had
    /// already reported success.
    ///
    /// A daemon whose migrations have not completed is not ready, and must say
    /// so while anyone can still act on it.
    #[tokio::test]
    async fn readiness_requires_migrations_to_have_completed() {
        let cfg = FerrosaCqlConfig {
            tls_ca_path: None,
            tls_skip_hostname_verify: false,
            contact_points: vec!["localhost:19042".into()],
            keyspace: "agent_memory".into(),
            replication_factor: 3,
            consistency: "LOCAL_QUORUM".into(),
            username: "ferrosa_user".into(),
            password: "ferrosa_user".into(),
            admin_username: None,
            admin_password: None,
            auth_enabled: None,
        };
        let storage = ReconnectingStorage::disconnected(cfg, None, None);

        storage.set_cql_probe_ready(true);
        assert!(
            !storage.migrations_complete(),
            "migrations start out incomplete"
        );

        storage.set_migrations_complete(false);
        assert!(
            !storage.is_ready(),
            "a daemon whose migrations failed must not report ready"
        );

        storage.set_migrations_complete(true);
        assert!(
            storage.migrations_complete(),
            "a completed migration run must be recorded"
        );
    }

    fn retry_test_storage() -> std::sync::Arc<ReconnectingStorage> {
        let cfg = FerrosaCqlConfig {
            tls_ca_path: None,
            tls_skip_hostname_verify: false,
            contact_points: vec!["localhost:19042".into()],
            keyspace: "agent_memory".into(),
            replication_factor: 1,
            consistency: "ONE".into(),
            username: "ferrosa_user".into(),
            password: "ferrosa_user".into(),
            admin_username: None,
            admin_password: None,
            auth_enabled: None,
        };
        std::sync::Arc::new(ReconnectingStorage::disconnected(cfg, None, None))
    }

    #[test]
    fn runtime_migration_handoff_notifies_without_bypassing_guard_or_readiness() {
        let storage = retry_test_storage();
        let poll_notification = || {
            let mut notification = std::pin::pin!(storage.migration_retry_signal.notified());
            std::future::Future::poll(
                notification.as_mut(),
                &mut std::task::Context::from_waker(std::task::Waker::noop()),
            )
        };
        assert!(!storage.hand_off_migration_retry(false));
        assert_eq!(poll_notification(), std::task::Poll::Pending);

        assert!(!reconnect_cycle_complete(
            true,
            storage.migrations_complete()
        ));
        // The worker completes after the watcher's first gate check. The
        // observed runtime must still prevent reconnect, without another retry.
        storage.set_migrations_complete(true);
        assert!(storage.hand_off_migration_retry(true));
        assert_eq!(poll_notification(), std::task::Poll::Pending);

        storage.set_cql_probe_ready(true);
        let held = storage.begin_migration_run().expect("one migration owner");
        assert!(storage.hand_off_migration_retry(true));
        assert_eq!(poll_notification(), std::task::Poll::Ready(()));
        assert!(storage.begin_migration_run().is_none());
        assert!(
            storage
                .readiness()
                .unwrap_err()
                .contains("schema migrations incomplete")
        );
        let report = storage.readiness_report();
        assert!(!report.ready && !report.schema_migrations_complete);
        assert!(report.schema_migrations_in_flight);
        assert_eq!(
            report.phase,
            ferrosa_memory_core::readiness::ProbeStage::SchemaMigrations
        );

        drop(held);
        assert!(storage.begin_migration_run().is_some());
    }

    fn no_backoff(_attempt: u32) -> Duration {
        Duration::ZERO
    }

    /// t_0db508eb: on the 0.6.0 upgrade migration 75 failed once on "Data lane
    /// timeout" while the cluster restarted. The runtime session still
    /// connected, so no reconnect ever came, and only a reconnect re-ran
    /// migrations: /healthz/ready answered 503 for hours over a daemon that
    /// served every query. A failed run must be retried until one succeeds.
    #[tokio::test]
    async fn a_failed_migration_run_is_retried_until_one_succeeds() {
        let storage = retry_test_storage();
        storage.set_migrations_complete(false);
        let runs = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));

        let attempts = migrate_until_complete(
            &storage,
            || {
                let runs = runs.clone();
                async move {
                    if runs.fetch_add(1, Ordering::SeqCst) + 1 >= 3 {
                        Ok(())
                    } else {
                        Err("Data lane timeout".to_string())
                    }
                }
            },
            no_backoff,
        )
        .await;

        assert!(
            storage.migrations_complete(),
            "the third run succeeded, so readiness must be able to report ready"
        );
        assert_eq!(
            runs.load(Ordering::SeqCst),
            3,
            "two failures, then the success"
        );
        assert_eq!(attempts, 3);
    }

    /// The retry must never start a second run beside one already in flight:
    /// that collision is what left migration 35 retrying forever.
    #[tokio::test]
    async fn the_retry_waits_out_a_run_already_in_flight() {
        let storage = retry_test_storage();
        storage.set_migrations_complete(false);
        let held = storage.begin_migration_run().expect("first run admitted");
        let runs = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));

        let retry = {
            let storage = storage.clone();
            let runs = runs.clone();
            tokio::spawn(async move {
                migrate_until_complete(
                    &storage,
                    || {
                        let runs = runs.clone();
                        async move {
                            runs.fetch_add(1, Ordering::SeqCst);
                            Ok(())
                        }
                    },
                    |_| Duration::from_millis(5),
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            0,
            "no run may start while another holds the guard"
        );

        drop(held);
        tokio::time::timeout(Duration::from_secs(5), retry)
            .await
            .expect("the retry must finish once the guard is free")
            .expect("retry task");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(storage.migrations_complete());
    }

    /// The retry is only a fix if the daemon starts it and the watcher wakes it.
    #[test]
    fn a_failed_migration_run_wakes_the_spawned_retry_loop() {
        let source = include_str!("main.rs");
        assert!(
            source.contains("migration_retry_loop(Arc::clone(&storage)),"),
            "main must spawn the migration retry loop for the primary storage"
        );
        let watcher = &source[source
            .find("async fn cql_reconnect_watcher")
            .expect("reconnect watcher must exist")..];
        let watcher = &watcher[..watcher
            .find("\nasync fn ")
            .expect("watcher is followed by another fn")];
        assert!(
            watcher.contains("storage.hand_off_migration_retry("),
            "a failed run in the watcher must wake the retry loop"
        );
    }

    /// A run that already succeeded is not repeated.
    #[tokio::test]
    async fn completed_migrations_are_not_rerun() {
        let storage = retry_test_storage();
        storage.set_migrations_complete(true);
        let attempts =
            migrate_until_complete(&storage, || async { panic!("must not run") }, no_backoff).await;
        assert_eq!(attempts, 0);
    }

    /// t_8056ef46: /healthz/ready answered a bare "not ready" for hours after
    /// the 0.6.0 upgrade, and the cause was only in the log. Each unmet
    /// condition is named, the migration one with its last failure.
    #[test]
    fn not_ready_names_the_unmet_condition() {
        let storage = retry_test_storage();
        let reason = storage
            .readiness()
            .expect_err("a fresh storage is not ready");
        assert!(reason.contains("CQL readiness probe"), "{reason}");

        storage.set_cql_probe_ready(true);
        let reason = storage.readiness().expect_err("no migration run yet");
        assert!(
            reason.contains("schema migrations incomplete")
                && reason.contains("no run has finished"),
            "{reason}"
        );

        storage.record_migration_outcome(Err(
            "schema migration failed: migration 75 failed: Data lane timeout".into(),
        ));
        let reason = storage.readiness().expect_err("migrations failed");
        assert!(
            reason.contains("schema migrations incomplete")
                && reason.contains("migration 75 failed: Data lane timeout"),
            "{reason}"
        );

        storage.record_migration_outcome(Ok(()));
        let reason = storage.readiness().expect_err("no session yet");
        assert!(reason.contains("no CQL session"), "{reason}");
        assert!(
            !reason.contains("migration 75"),
            "a recovered failure is not reported: {reason}"
        );
    }

    /// The reason is one bounded line: the full error, with its statement
    /// echo, belongs in the log, not in an unauthenticated response body.
    #[test]
    fn the_readiness_reason_is_one_bounded_line() {
        let storage = retry_test_storage();
        storage.set_cql_probe_ready(true);
        let long = format!(
            "first line {}\n--- statement ---\nCREATE TABLE t",
            "x".repeat(2000)
        );
        storage.record_migration_outcome(Err(long));
        let reason = storage.readiness().expect_err("migrations failed");
        assert!(!reason.contains('\n'), "{reason}");
        assert!(!reason.contains("CREATE TABLE"), "{reason}");
        assert!(reason.len() <= 400, "{} bytes", reason.len());
        assert!(reason.contains("first line"), "{reason}");
    }

    /// Readiness changes are logged on the edge, not on every probe tick.
    #[test]
    fn readiness_edges_are_logged_once_per_change() {
        let mut last = None;
        assert_eq!(
            readiness_edge(&mut last, &Ok(())),
            None,
            "ready from the start is not an edge"
        );
        let down = Err("no CQL session".to_string());
        assert_eq!(readiness_edge(&mut last, &down), Some(down.clone()));
        assert_eq!(
            readiness_edge(&mut last, &down),
            None,
            "same reason, no new line"
        );
        let other = Err("schema migrations incomplete".to_string());
        assert_eq!(readiness_edge(&mut last, &other), Some(other.clone()));
        assert_eq!(
            readiness_edge(&mut last, &Ok(())),
            Some(Ok(())),
            "recovery is an edge"
        );
        assert_eq!(readiness_edge(&mut last, &Ok(())), None);
    }

    #[tokio::test]
    async fn sparql_passthrough_bounds_large_result() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut request).await;
            let body = format!(
                r#"{{"head":{{"vars":["s"]}},"results":{{"bindings":[{}]}}}}"#,
                (0..128)
                    .map(|i| format!(r#"{{"s":{{"type":"literal","value":"row-{i}"}}}}"#))
                    .collect::<Vec<_>>()
                    .join(",")
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/sparql-results+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes())
                .await
                .unwrap();
        });

        let response = reqwest::Client::new()
            .post(format!("http://{addr}/sparql"))
            .body("SELECT ?s WHERE { ?s ?p ?o }")
            .send()
            .await
            .unwrap();

        let err = read_sparql_response_body_bounded(response, 128)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("SPARQL response exceeded 128 bytes"),
            "error must name the response cap: {err}"
        );
        server.await.unwrap();
    }

    #[test]
    fn sparql_result_parser_keeps_only_limit_bindings() {
        let body = r#"{
            "head": {"vars": ["s"]},
            "results": {"bindings": [
                {"s": {"type": "literal", "value": "row-1"}},
                {"s": {"type": "literal", "value": "row-2"}},
                {"s": {"type": "literal", "value": "row-3"}}
            ]}
        }"#;

        let parsed = parse_sparql_response_limited(body, 1).unwrap();

        assert_eq!(parsed.columns, serde_json::json!(["s"]));
        assert_eq!(parsed.rows.len(), 1);
        assert_eq!(parsed.total_rows, 3);
        assert!(parsed.truncated);
        assert_eq!(
            parsed.rows[0]["s"]["value"],
            serde_json::Value::String("row-1".into())
        );
    }

    #[test]
    fn reconnecting_storage_overrides_viz_stream_methods_with_cql_delegates() {
        let source = include_str!("main.rs");
        let impl_start = source
            .find("impl Storage for ReconnectingStorage")
            .expect("ReconnectingStorage must implement Storage");
        let impl_source = &source[impl_start..];
        for method in [
            "entity_stream_all",
            "edge_stream_all",
            "typed_edge_stream_all",
            "temporal_edge_stream_all",
        ] {
            let needle = format!("cql.{method}(ctx, chunk_size, tx).await");
            assert!(
                impl_source.contains(&needle),
                "ReconnectingStorage must delegate {method} to CqlStorage streaming override, not fall back to Storage's materializing default"
            );
        }
        assert!(
            impl_source
                .contains("cql.temporal_edge_stream_session(ctx, session_id, chunk_size, tx)"),
            "ReconnectingStorage must delegate temporal_edge_stream_session to CqlStorage's paged-cursor override (session-scoped sig)"
        );
        assert!(
            impl_source.contains("cql.derived_cache_stream(ctx, cache_key, chunk_size, limit, tx)"),
            "ReconnectingStorage must delegate derived_cache_stream to CqlStorage streaming override, not fall back to Storage's materializing default"
        );
    }

    /// Completeness guard for the whole forwarding-gap class. The `Storage`
    /// trait gives some methods a default impl; `ReconnectingStorage` (the
    /// wrapper the MCP uses) MUST override every defaulted method so calls reach
    /// `CqlStorage`'s real/optimized impl. A forgotten forward silently falls
    /// back to the default (an empty result, or a materializing/full-scan
    /// fallback) — the exact bug behind PR #115 (entity_find_content_fts + 6
    /// more), which the older hardcoded-subset tests above did not catch.
    ///
    /// This derives the method list from the trait source itself, so it can
    /// never go stale: add a new defaulted trait method without forwarding it
    /// and this test fails.
    #[test]
    fn reconnecting_storage_forwards_every_defaulted_storage_method() {
        let trait_src = include_str!("../../ferrosa-memory-core/src/storage.rs");
        let main_src = include_str!("main.rs");
        let impl_start = main_src
            .find("impl Storage for ReconnectingStorage")
            .expect("ReconnectingStorage must implement Storage");
        let impl_src = &main_src[impl_start..];

        // Bound the trait body: `pub trait Storage` .. the first column-0 `}`
        // (default bodies close at indented `    }` / `        }`, never `\n}`).
        let t_start = trait_src
            .find("pub trait Storage")
            .expect("Storage trait must exist");
        let t_len = trait_src[t_start..]
            .find("\n}")
            .expect("Storage trait must close");
        let trait_body = &trait_src[t_start..t_start + t_len];

        // Each method decl is `\n    fn NAME(` at 4-space indent (bodies are
        // indented deeper, so this only matches top-level decls). Normalize
        // whitespace so a line break between `+ Send` and `{` is handled too.
        // A method is defaulted iff its signature ends with `+ Send {` rather
        // than `+ Send;` — and that terminator is the first such token.
        let mut missing = Vec::new();
        for chunk in trait_body.split("\n    fn ").skip(1) {
            let name = chunk[..chunk.find('(').expect("fn must have params")].trim();
            let normalized = chunk.split_whitespace().collect::<Vec<_>>().join(" ");
            let semi = normalized.find("+ Send;");
            let brace = normalized.find("+ Send {");
            let defaulted = match (semi, brace) {
                (Some(s), Some(b)) => b < s,
                (None, Some(_)) => true,
                _ => false, // required (no default) — the compiler enforces it
            };
            if defaulted && !impl_src.contains(&format!("async fn {name}(")) {
                missing.push(name.to_string());
            }
        }
        assert!(
            missing.is_empty(),
            "ReconnectingStorage must forward every defaulted Storage method; a \
             missing forward silently uses the trait default. Missing: {missing:?}"
        );
    }

    #[test]
    fn reconnecting_storage_stream_methods_drop_read_lock_before_awaiting_sends() {
        let source = include_str!("main.rs");
        let impl_start = source
            .find("impl Storage for ReconnectingStorage")
            .expect("ReconnectingStorage must implement Storage");
        let impl_source = &source[impl_start..];
        for (method, next_method) in [
            ("entity_stream_all", "fold_list_all"),
            ("edge_stream_all", "edge_list_for_entity"),
            ("typed_edge_stream_all", "typed_edge_list_from"),
            ("temporal_edge_stream_session", "temporal_edge_stream_all"),
            ("temporal_edge_stream_all", "temporal_edge_count"),
            ("derived_cache_stream", "derived_cache_put"),
        ] {
            let method_start = impl_source
                .find(&format!("async fn {method}"))
                .unwrap_or_else(|| panic!("{method} must exist"));
            let tail = &impl_source[method_start..];
            let method_end = tail
                .find(&format!("async fn {next_method}"))
                .unwrap_or(tail.len());
            let method_source = &tail[..method_end];
            assert!(
                method_source.contains("let cql = self.current_cql().await;"),
                "{method} must clone the current CQL backend before awaiting stream sends"
            );
            assert!(
                !method_source.contains("let guard = self.inner.read().await;"),
                "{method} must not hold the reconnect RwLock read guard while awaiting stream sends"
            );
        }
    }

    #[test]
    fn reconnecting_storage_delegate_macro_does_not_hold_read_lock_across_await() {
        let source = include_str!("main.rs");
        let macro_start = source
            .find("macro_rules! delegate")
            .expect("delegate macro must exist");
        let macro_tail = &source[macro_start..];
        let macro_end = macro_tail
            .find("/// Delegate all Storage methods through")
            .expect("delegate macro section must end before Storage impl");
        let macro_source = &macro_tail[..macro_end];

        assert!(
            macro_source.contains("let cql = $self.current_cql().await;"),
            "delegate macro must clone the current CQL backend before awaiting storage calls"
        );
        assert!(
            !macro_source.contains("let guard = $self.inner.read().await;"),
            "delegate macro must not hold the reconnect RwLock read guard across awaited storage calls"
        );
    }

    #[test]
    fn reconnecting_storage_clones_arc_not_cql_backend() {
        let source = include_str!("main.rs");
        let impl_start = source
            .find("impl ReconnectingStorage")
            .expect("ReconnectingStorage impl must exist");
        let impl_tail = &source[impl_start..];
        let impl_end = impl_tail
            .find("/// Error returned when CQL is not yet connected.")
            .expect("ReconnectingStorage impl section must end before error constants");
        let impl_source = &impl_tail[..impl_end];
        assert!(
            source.contains("inner: RwLock<Option<Arc<CqlStorage>>>"),
            "ReconnectingStorage must store Arc<CqlStorage> so each request clones only a pointer"
        );
        assert!(
            impl_source.contains("async fn current_cql(&self) -> Option<Arc<CqlStorage>>"),
            "current_cql must return Arc<CqlStorage>, not clone the prepared-statement cache"
        );
        assert!(
            impl_source.contains("*guard = Some(Arc::new(cql));"),
            "set_connected must wrap the backend in Arc before publishing it"
        );
        assert!(
            !impl_source.contains("async fn current_cql(&self) -> Option<CqlStorage>"),
            "current_cql must not clone CqlStorage directly"
        );
    }

    #[test]
    fn tool_usage_logging_does_not_use_connection_error_delegate() {
        let source = include_str!("main.rs");
        let impl_start = source
            .find("impl Storage for ReconnectingStorage")
            .expect("ReconnectingStorage must implement Storage");
        let impl_source = &source[impl_start..];
        let method_start = impl_source
            .find("async fn tool_usage_put")
            .expect("tool_usage_put override must exist");
        let tail = &impl_source[method_start..];
        let method_end = tail
            .find("async fn tool_usage_query")
            .expect("tool_usage_put section must end before tool_usage_query");
        let method_source = &tail[..method_end];

        assert!(
            !method_source.contains("delegate!("),
            "best-effort telemetry must not use the generic delegate path"
        );
        assert!(
            !method_source.contains("is_connection_error"),
            "best-effort telemetry must not format/inspect driver errors"
        );
        assert!(
            method_source.contains("tool usage logging failed"),
            "telemetry failures should collapse to a bounded local error"
        );
    }

    #[test]
    fn operator_cql_passthrough_does_not_hold_read_lock_while_streaming_rows() {
        let source = include_str!("main.rs");
        let impl_start = source
            .find("impl http::OperatorQuerySurface for ReconnectingStorage")
            .expect("operator query impl must exist");
        let impl_source = &source[impl_start..];
        let method_start = impl_source
            .find("async fn cql_query_passthrough")
            .expect("cql_query_passthrough must exist");
        let tail = &impl_source[method_start..];
        let method_end = tail
            .find("async fn sparql_query_passthrough")
            .unwrap_or(tail.len());
        let method_source = &tail[..method_end];

        assert!(
            method_source.contains(".current_cql()"),
            "operator passthrough must clone the CQL backend before query/row awaits"
        );
        assert!(
            !method_source.contains("self.inner.read().await"),
            "operator passthrough must not hold the reconnect RwLock read guard while streaming rows"
        );
    }

    #[test]
    fn startup_main_does_not_await_backend_connects_before_serving() {
        let source = include_str!("main.rs");
        let main_start = source.find("async fn main()").expect("main must exist");
        let main_tail = &source[main_start..];
        let test_start = main_tail.find("#[cfg(test)]").unwrap_or(main_tail.len());
        let main_source = &main_tail[..test_start];

        for forbidden in [
            "GraphClient::connect(",
            "connect_admin_session(&config.ferrosa).await",
            "CqlStorage::connect(&config.ferrosa).await",
        ] {
            assert!(
                !main_source.contains(forbidden),
                "main must not block MCP startup on backend probe `{forbidden}`"
            );
        }

        assert!(
            main_source.contains("ReconnectingStorage::disconnected("),
            "main should start with reconnecting storage and let the watcher connect in the background"
        );
        assert!(
            main_source.contains("spawn_critical(")
                && main_source.contains("cql_reconnect_watcher(Arc::clone(&storage))"),
            "main should spawn the background CQL reconnect watcher (fail-loud supervised) \
             before serving transports"
        );
        assert!(
            main_source.contains("cql_readiness_probe_loop(Arc::clone(&storage))"),
            "main should spawn a bounded CQL readiness probe so /healthz/ready catches ANN cold-load stalls"
        );
        assert!(
            health_check_is_spawned(main_source),
            "the embedding health check is no longer inside the spawned task, so \
             MCP initialize would wait on a backend before serving"
        );
    }

    /// Is the embedding health check inside a spawned task?
    ///
    /// The PROPERTY is that MCP initialize never waits on it. This used to be
    /// pinned as the literal text `tokio::spawn(async move {\n        let
    /// embed_health`, which pinned the FORMATTING: adding two `const`
    /// declarations at the top of the same spawned block broke CI while the
    /// property held exactly as before. A guard that fails for a blank line
    /// teaches people to edit the guard.
    ///
    /// A predicate rather than an inline assert, so the two cases below can
    /// prove it still catches the regression. Sabotaging the real file to check
    /// that does not work: the edit stops it compiling, and a test that never
    /// runs is not evidence of anything.
    fn health_check_is_spawned(main_source: &str) -> bool {
        const SPAWN_OPEN: &str = "tokio::spawn(async move {";
        const HEALTH_CALL: &str = "embed_health.health_check()";
        let Some(health_at) = main_source.find(HEALTH_CALL) else {
            return false;
        };
        let Some(spawn_at) = main_source[..health_at].rfind(SPAWN_OPEN) else {
            return false;
        };
        // Nothing may close that block in between. `});` at the outer indent is
        // how this file ends a spawned task, so one appearing there means the
        // health check escaped back into main.
        !main_source[spawn_at + SPAWN_OPEN.len()..health_at].contains("\n    });")
    }

    #[test]
    fn the_spawn_guard_accepts_a_check_inside_the_task() {
        let source = "\
    tokio::spawn(async move {
        const ATTEMPTS: usize = 10;
        let embed_health = EmbeddingClient::new(&cfg);
        embed_health.health_check().await
    });
";
        assert!(health_check_is_spawned(source));
    }

    #[test]
    fn the_spawn_guard_rejects_a_check_that_escaped_into_main() {
        // The regression: the task closes, and the health check runs inline.
        let source = "\
    tokio::spawn(async move {
        tracing::debug!(\"unrelated\");
    });
    let embed_health = EmbeddingClient::new(&cfg);
    embed_health.health_check().await;
";
        assert!(!health_check_is_spawned(source));
    }

    #[test]
    fn the_spawn_guard_rejects_a_check_that_is_gone_entirely() {
        assert!(!health_check_is_spawned("fn main() {}"));
    }

    #[test]
    fn reconnect_watcher_runs_migrations_before_runtime_cql_connect() {
        let source = include_str!("main.rs");
        let watcher_start = source
            .find("async fn cql_reconnect_watcher")
            .expect("reconnect watcher must exist");
        let watcher_source = &source[watcher_start..];
        let migration_pos = watcher_source
            .find("run_schema_migrations_if_enabled(&storage.cql_config).await")
            .expect("watcher must run migrations");
        let connect_pos = watcher_source
            .find("CqlStorage::connect(&storage.cql_config).await")
            .expect("watcher must connect runtime CQL");

        assert!(
            migration_pos < connect_pos,
            "migrations must run before runtime CQL prepare/connect attempts"
        );
    }

    #[test]
    fn startup_migration_pass_repairs_required_indexes() {
        let source = include_str!("main.rs");
        let migration_start = source
            .find("async fn run_schema_migrations_if_enabled")
            .expect("startup migration function must exist");
        let migration_source = &source[migration_start..];

        assert!(
            migration_source
                .contains("ensure_required_indexes(&admin_session, &config.keyspace).await"),
            "startup migration pass must re-assert required indexes before runtime CQL connect"
        );
        for required in [
            "idx_warmth_session",
            "idx_entity_name_fts",
            "idx_context_segments_bm25_text_fts",
            "idx_document_chunks_bm25_text_fts",
        ] {
            assert!(
                source.contains(required),
                "required index {required} must be part of startup index repair"
            );
        }
    }

    #[test]
    fn reconnect_watcher_can_skip_migrations_for_secondary_readers() {
        let source = include_str!("main.rs");
        let watcher_start = source
            .find("async fn cql_reconnect_watcher")
            .expect("reconnect watcher must exist");
        let watcher_source = &source[watcher_start..];

        assert!(
            watcher_source.contains("if storage.run_migrations_on_connect"),
            "secondary readers must be able to connect without running duplicate migrations"
        );
        assert!(
            watcher_source.contains("run_schema_migrations_if_enabled(&storage.cql_config).await"),
            "primary reconnect watcher must still run migrations before CQL connect"
        );
    }

    /// t_34ef406d: the reconnect loop must translate a missing-table PREPARE
    /// failure instead of relaying the driver's "schema replication lag" guess,
    /// which is wrong on a single-node install and sent the original
    /// investigation to the wrong repository.
    #[test]
    fn reconnect_watcher_diagnoses_missing_table_failures() {
        let source = include_str!("main.rs");
        let watcher_start = source
            .find("async fn cql_reconnect_watcher")
            .expect("reconnect watcher must exist");
        let watcher_source = &source[watcher_start..];
        assert!(
            watcher_source
                .contains("ferrosa_memory_core::migration::diagnose_cql_connect_failure(&error)"),
            "reconnect failures must be run through the missing-table diagnosis"
        );
    }

    #[test]
    fn viz_server_uses_dedicated_reconnecting_storage() {
        let source = include_str!("main.rs");
        let viz_start = source
            .find("// Start visualization server if enabled.")
            .expect("viz startup block must exist");
        let viz_tail = &source[viz_start..];
        let next_section = viz_tail
            .find("// Start idle consolidation")
            .unwrap_or(viz_tail.len());
        let viz_source = &viz_tail[..next_section];

        assert!(
            viz_source.contains("ReconnectingStorage::disconnected_secondary_reader("),
            "viz must use its own reconnecting storage so graph scans do not share the primary ingest CQL session"
        );
        assert!(
            viz_source.contains("cql_reconnect_watcher(Arc::clone(&viz_storage))"),
            "viz storage must have its own reconnect watcher and CQL session"
        );
        assert!(
            !viz_source.contains("let viz_storage = Arc::clone(&storage);"),
            "viz must not clone the primary MCP storage handle"
        );
    }

    // --- next_backoff tests ---

    #[test]
    fn next_backoff_attempt_0() {
        assert_eq!(next_backoff(0), Duration::from_secs(1));
    }

    #[test]
    fn next_backoff_attempt_1() {
        assert_eq!(next_backoff(1), Duration::from_secs(2));
    }

    #[test]
    fn next_backoff_attempt_2() {
        assert_eq!(next_backoff(2), Duration::from_secs(4));
    }

    #[test]
    fn next_backoff_attempt_3() {
        assert_eq!(next_backoff(3), Duration::from_secs(8));
    }

    #[test]
    fn next_backoff_attempt_4() {
        assert_eq!(next_backoff(4), Duration::from_secs(16));
    }

    #[test]
    fn next_backoff_attempt_5_caps_at_30() {
        assert_eq!(next_backoff(5), Duration::from_secs(30));
    }

    #[test]
    fn next_backoff_attempt_10_still_capped() {
        assert_eq!(next_backoff(10), Duration::from_secs(30));
    }

    #[test]
    fn next_backoff_attempt_100_still_capped() {
        assert_eq!(next_backoff(100), Duration::from_secs(30));
    }

    #[test]
    fn next_backoff_u32_max_capped() {
        assert_eq!(next_backoff(u32::MAX), Duration::from_secs(30));
    }

    /// Verify the NOT_CONNECTED_MSG constant is non-empty.
    #[test]
    fn not_connected_msg_is_non_empty() {
        assert!(!NOT_CONNECTED_MSG.is_empty());
        assert!(NOT_CONNECTED_MSG.contains("CQL"));
    }
}
