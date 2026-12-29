//! Runs the durable Dream pipeline for one tenant, off the request path.
//!
//! The worker leases sessions from the consolidation queue, runs bounded
//! checkpointed phases and renews its lease between phases. When `[dream]` is
//! enabled it takes the place of the consolidation worker for that tenant.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use ferrosa_memory_core::config::{Config, DreamConfig, EmbeddingConfig};
use ferrosa_memory_core::dream_embedding::EmbeddingRetry;
use ferrosa_memory_core::dream_pipeline::{
    CatchUpSchedule, DreamPhaseRunner as _, DreamPipelineOptions, DreamRunReport, DreamWorker,
    StorageDreamRunner, default_ontology, pacing, retry::Outage,
};
use ferrosa_memory_core::embedding::EmbeddingClient;
use ferrosa_memory_core::entity_extraction::OntologySpec;
use ferrosa_memory_core::storage::Storage;
use ferrosa_memory_core::types::TenantContext;
use tokio::time::{Instant, MissedTickBehavior};

/// Everything a Dream worker needs, checked once at startup.
#[derive(Clone)]
pub(crate) struct DreamRuntime {
    config: DreamConfig,
    embedding: EmbeddingConfig,
    ontology: OntologySpec,
}

impl DreamRuntime {
    /// `None` when `[dream]` is off.
    ///
    /// # Errors
    ///
    /// The ontology file cannot be read or parsed.
    pub(crate) fn from_config(config: &Config) -> anyhow::Result<Option<Self>> {
        if !config.dream.enabled {
            return Ok(None);
        }
        Ok(Some(Self {
            config: config.dream.clone(),
            embedding: config.embeddings.clone(),
            ontology: load_ontology(&config.dream.ontology_path)?,
        }))
    }

    fn runner<S>(&self, storage: Arc<S>) -> StorageDreamRunner<S> {
        StorageDreamRunner {
            storage,
            ontology: self.ontology.clone(),
            // Embedding turned off is the lexical-only mode: no client, so the
            // dream logs that once instead of failing every chunk.
            embedding: EmbeddingClient::when_enabled(&self.embedding),
            embedding_outage: Default::default(),
            options: DreamPipelineOptions {
                synthesis: self.config.synthesis,
                ..DreamPipelineOptions::default()
            },
        }
    }
}

/// The ontology the extraction phases use. An empty path selects the built-in
/// heuristics.
fn load_ontology(path: &str) -> anyhow::Result<OntologySpec> {
    let path = path.trim();
    if path.is_empty() {
        return Ok(default_ontology());
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("[dream] ontology_path {path} cannot be read"))?;
    let mut ontology: OntologySpec = serde_json::from_str(&raw)
        .with_context(|| format!("[dream] ontology_path {path} is not a valid ontology"))?;
    if ontology.version.trim().is_empty() {
        ontology.version = "custom-v1".to_string();
    }
    Ok(ontology)
}

/// Dream for `ctx` until the process ends.
pub(crate) async fn run<S>(
    storage: Arc<S>,
    ctx: TenantContext,
    runtime: DreamRuntime,
    lease_owner: String,
) where
    S: Storage + Send + Sync + 'static,
{
    let mut tenant = TenantDream::new(storage, ctx, &runtime, lease_owner);
    let mut poll = tokio::time::interval(Duration::from_secs(runtime.config.poll_seconds.max(1)));
    poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        poll.tick().await;
        tenant.tick().await;
    }
}

struct TenantDream<S> {
    ctx: TenantContext,
    worker: DreamWorker<S, StorageDreamRunner<S>>,
    /// How long the server must be idle before the deep phases, if napping.
    nap_idle_seconds: Option<u64>,
    /// Writes enqueue their own sessions; the whole-tenant catch-up scan runs
    /// at startup and then hourly.
    schedule: CatchUpSchedule,
    embedding_retry: EmbeddingRetry,
    /// What is going wrong now. Each is logged when it starts and when it
    /// ends, not on every poll.
    scan: Outage,
    queue: Outage,
    sessions: Outage,
}

impl<S: Storage + Send + Sync + 'static> TenantDream<S> {
    fn new(
        storage: Arc<S>,
        ctx: TenantContext,
        runtime: &DreamRuntime,
        lease_owner: String,
    ) -> Self {
        let runner = runtime.runner(Arc::clone(&storage));
        if runner.embedding.is_none() {
            tracing::info!(
                "dream pipeline: embeddings are disabled; chunks and links are lexical-only"
            );
        }
        let mut worker = DreamWorker::new(storage, runner, lease_owner);
        worker.lease_seconds = runtime.config.lease_seconds.max(1);
        Self {
            ctx,
            worker,
            nap_idle_seconds: runtime
                .config
                .nap_enabled
                .then_some(runtime.config.idle_seconds),
            schedule: CatchUpSchedule::new(CatchUpSchedule::DEFAULT_EVERY),
            embedding_retry: EmbeddingRetry::default(),
            scan: Outage::default(),
            queue: Outage::default(),
            sessions: Outage::default(),
        }
    }

    async fn tick(&mut self) {
        self.check_embedding_server().await;
        let mut awaiting = self.catch_up().await;
        awaiting += self.run_pending().await;
        // One line an outage, however many sessions it touches.
        if awaiting > 0 && self.embedding_retry.wait(Instant::now()) {
            tracing::warn!(
                tenant_id = %self.ctx.tenant_id,
                sessions = awaiting,
                "dream: the embedding server is not working; sessions are dreamed without \
                 embeddings and get them when it is back"
            );
        }
    }

    async fn check_embedding_server(&mut self) {
        if !self.embedding_retry.is_due(Instant::now()) {
            return;
        }
        if self.worker.runner.embedding_available().await {
            tracing::info!(
                tenant_id = %self.ctx.tenant_id,
                "dream: the embedding server is back; adding the missing embeddings"
            );
            self.embedding_retry.answered();
            self.schedule.expedite();
        } else {
            self.embedding_retry.still_down(Instant::now());
        }
    }

    /// Queue sessions no write queued. Returns those waiting for embeddings.
    async fn catch_up(&mut self) -> usize {
        if !self.schedule.is_due(Instant::now()) {
            return 0;
        }
        match self.worker.enqueue_missing(&self.ctx).await {
            Ok(found) => {
                self.schedule.record_success(Instant::now());
                if self.scan.recovered() {
                    tracing::info!(tenant_id = %self.ctx.tenant_id, "dream catch-up scan works again");
                }
                if found.enqueued > 0 {
                    tracing::info!(
                        tenant_id = %self.ctx.tenant_id,
                        enqueued = found.enqueued,
                        "dream catch-up scan enqueued sessions"
                    );
                }
                if found.leased > 0 {
                    tracing::info!(
                        tenant_id = %self.ctx.tenant_id,
                        sessions = found.leased,
                        lease_seconds = self.worker.lease_seconds,
                        "dream: another worker holds these sessions, or one that stopped did; \
                         they are taken over when its lease ends"
                    );
                }
                found.awaiting_embeddings
            }
            Err(error) => {
                self.schedule.record_failure(Instant::now());
                if self.scan.failed() {
                    tracing::warn!(
                        tenant_id = %self.ctx.tenant_id,
                        error = %format!("{error:#}"),
                        "dream catch-up scan failed; it is retried until it works"
                    );
                }
                0
            }
        }
    }

    /// Run queued sessions. Returns those left without embeddings.
    async fn run_pending(&mut self) -> usize {
        let pending = self.worker.run_pending(&self.ctx);
        let batch = match self.nap_idle_seconds {
            Some(idle) => pacing::scheduled(idle, pending).await,
            None => pending.await,
        };
        match batch {
            Ok(reports) => {
                if self.queue.recovered() {
                    tracing::info!(tenant_id = %self.ctx.tenant_id, "dream queue can be read again");
                }
                self.report(&reports)
            }
            Err(error) => {
                if self.queue.failed() {
                    tracing::warn!(
                        tenant_id = %self.ctx.tenant_id,
                        error = %format!("{error:#}"),
                        "dream queue cannot be read; retrying every poll until it can"
                    );
                }
                0
            }
        }
    }

    fn report(&mut self, reports: &[DreamRunReport]) -> usize {
        let completed = reports.iter().filter(|report| report.completed).count();
        if completed > 0 {
            tracing::info!(
                tenant_id = %self.ctx.tenant_id,
                completed,
                "dream pipeline completed sessions"
            );
        }
        // Each failed run has its own stored record; the log has one line
        // when sessions begin to fail and one when none does.
        let mut failures = reports
            .iter()
            .filter_map(|report| Some((report.session_id, report.error.as_ref()?)));
        if let Some((session_id, error)) = failures.next()
            && self.sessions.failed()
        {
            tracing::warn!(
                tenant_id = %self.ctx.tenant_id,
                failed = 1 + failures.count(),
                first_session = %session_id,
                first_error = %error,
                "dream pipeline: sessions fail; each is retried after a growing wait"
            );
        }
        if self.worker.failing_sessions() == 0 && self.sessions.recovered() {
            tracing::info!(tenant_id = %self.ctx.tenant_id, "dream pipeline: no session fails now");
        }
        let awaiting = reports.iter().filter(|r| r.embedding_pending).count();
        if completed > 0 && awaiting == 0 {
            self.embedding_retry.embedded();
        }
        awaiting
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(dream: &str) -> Config {
        toml::from_str(&format!(
            "[ferrosa]\ncontact_points = [\"127.0.0.1:1\"]\n{dream}"
        ))
        .unwrap()
    }

    #[test]
    fn dream_is_off_unless_configured() {
        let off = DreamRuntime::from_config(&config("")).unwrap();
        assert!(off.is_none());
        let on = config("[dream]\nenabled = true\n");
        let on = DreamRuntime::from_config(&on).unwrap();
        assert_eq!(on.unwrap().ontology, default_ontology());
    }

    #[test]
    fn a_bad_ontology_file_stops_startup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ontology.json");
        let load = || load_ontology(path.to_str().unwrap());
        assert!(load().unwrap_err().to_string().contains("cannot be read"));
        std::fs::write(&path, "{").unwrap();
        assert!(load().unwrap_err().to_string().contains("not a valid"));
        std::fs::write(
            &path,
            r#"{"version":" ","entity_labels":["person"],"relation_labels":[]}"#,
        )
        .unwrap();
        assert_eq!(load().unwrap().version, "custom-v1");
    }

    #[tokio::test]
    async fn a_tick_dreams_the_stored_sessions() {
        use ferrosa_memory_core::storage::mock::MockStorage;
        use ferrosa_memory_core::types::{EntityEntry, MemoryState};
        let storage = Arc::new(MockStorage::default());
        let ctx = TenantContext {
            tenant_id: uuid::Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let session = uuid::Uuid::new_v4();
        let entity_id = uuid::Uuid::new_v4();
        storage
            .entity_put(
                &ctx,
                &EntityEntry {
                    tenant_id: ctx.tenant_id,
                    session_id: session,
                    entity_id,
                    entity_name: "note".into(),
                    entity_type: "concept".into(),
                    context_snippet: "Ada met Grace in Paris.".into(),
                    state: MemoryState::Active,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let on = config(
            "[dream]\nenabled = true\nnap_enabled = false\n[embeddings]\nprovider = \"synthetic\"\n",
        );
        let runtime = DreamRuntime::from_config(&on).unwrap();
        let mut tenant = TenantDream::new(
            Arc::clone(&storage),
            ctx.clone(),
            &runtime.unwrap(),
            "test".into(),
        );
        tenant.tick().await;
        let checkpoint =
            ferrosa_memory_core::dream_pipeline::load_checkpoint(storage.as_ref(), &ctx, session)
                .await
                .unwrap();
        assert!(
            !checkpoint.source_fingerprint.is_empty(),
            "the session was not dreamed"
        );
    }
}
