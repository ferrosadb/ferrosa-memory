//! Prometheus metrics for the Ferrosa Memory MCP system.
//!
//! All memory operations emit metrics consumable by Prometheus at `/metrics`.
//! Metrics are registered once at startup via [`MemoryMetrics::new`] and shared
//! across all tool handlers via `Arc<MemoryMetrics>`.
//!
//! ## Key metrics
//!
//! - `ferrosa_memory_memo_hits_total` / `memo_misses_total` — cache efficiency
//! - `ferrosa_memory_retrieval_latency_ms` — latency by strategy
//! - `ferrosa_memory_search_step_latency_ms` — per-step search latency
//!   (each leg, embedding, authority load, rerank, ..., and `total`)
//! - `ferrosa_memory_fold_token_count` / `fold_compression_ratio` — fold sizing
//! - `ferrosa_memory_routing_strategy_total` — strategy selection distribution
//! - `ferrosa_memory_poisoning_flags_total` — anomaly detection triggers
//! - `ferrosa_memory_entity_upserts_total` — entity writes by outcome
//! - `ferrosa_memory_consolidation_runs_total` — consolidation runs by status
//! - `ferrosa_memory_build_info` — constant 1, labelled with the build's
//!   `version` and `git_sha`; always present, so a scrape is never empty
//!
//! Every metric except `build_info` is a labelled vector, and a vector with no
//! label set yet observed prints NOTHING (not a zero). A fresh server's scrape
//! is therefore `build_info` alone until a tool call records something.

use prometheus::{CounterVec, GaugeVec, HistogramVec, Opts, Registry, histogram_opts};

/// All Ferrosa Memory metrics, registered against a Prometheus [`Registry`].
pub struct MemoryMetrics {
    pub registry: Registry,
    pub memo_hits: CounterVec,
    pub memo_misses: CounterVec,
    pub retrieval_latency_ms: HistogramVec,
    /// Wall-clock milliseconds per search step, labelled by step name.
    /// Buckets reach 60 s because a whole search has taken over 20 s live.
    pub search_step_latency_ms: HistogramVec,
    pub fold_token_count: HistogramVec,
    pub fold_compression_ratio: HistogramVec,
    pub routing_strategy: CounterVec,
    pub poisoning_flags: CounterVec,
    pub entity_upserts: CounterVec,
    pub consolidation_runs: CounterVec,
    pub consolidation_lease_takeovers: CounterVec,
    /// Constant 1 labelled `version` and `git_sha` (`unknown` when the build
    /// could not learn its commit).
    pub build_info: GaugeVec,
}

impl MemoryMetrics {
    /// Create and register all metrics. Call once at startup.
    ///
    /// # Errors
    ///
    /// Returns an error if metric registration fails (duplicate names).
    pub fn new() -> Result<Self, prometheus::Error> {
        let registry = Registry::new();

        let memo_hits = CounterVec::new(
            Opts::new("ferrosa_memory_memo_hits_total", "Cache hits"),
            &["model_version", "tenant_id"],
        )?;

        let memo_misses = CounterVec::new(
            Opts::new("ferrosa_memory_memo_misses_total", "Cache misses"),
            &["model_version", "tenant_id"],
        )?;

        let retrieval_latency_ms = HistogramVec::new(
            histogram_opts!(
                "ferrosa_memory_retrieval_latency_ms",
                "Retrieval latency by strategy",
                vec![1.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0]
            ),
            &["strategy"],
        )?;

        let search_step_latency_ms = HistogramVec::new(
            histogram_opts!(
                "ferrosa_memory_search_step_latency_ms",
                "Search latency by step (leg, embedding, authority load, rerank, total)",
                vec![
                    1.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0,
                    10000.0, 20000.0, 60000.0
                ]
            ),
            &["step"],
        )?;

        let fold_token_count = HistogramVec::new(
            histogram_opts!(
                "ferrosa_memory_fold_token_count",
                "Token count per fold at completion",
                vec![64.0, 128.0, 256.0, 512.0, 1024.0, 2048.0, 4096.0, 8192.0]
            ),
            &["tenant_id"],
        )?;

        let fold_compression_ratio = HistogramVec::new(
            histogram_opts!(
                "ferrosa_memory_fold_compression_ratio",
                "Compression ratio achieved",
                vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.0]
            ),
            &["tenant_id"],
        )?;

        let routing_strategy = CounterVec::new(
            Opts::new(
                "ferrosa_memory_routing_strategy_total",
                "Strategy selected by router",
            ),
            &["strategy", "task_complexity"],
        )?;

        let poisoning_flags = CounterVec::new(
            Opts::new(
                "ferrosa_memory_poisoning_flags_total",
                "Anomaly detection triggers",
            ),
            &["tenant_id"],
        )?;

        let entity_upserts = CounterVec::new(
            Opts::new(
                "ferrosa_memory_entity_upserts_total",
                "Entity upserts (new vs matched)",
            ),
            &["tenant_id", "result"],
        )?;

        let consolidation_runs = CounterVec::new(
            Opts::new(
                "ferrosa_memory_consolidation_runs_total",
                "Consolidation runs completed",
            ),
            &["tenant_id", "status"],
        )?;

        let consolidation_lease_takeovers = CounterVec::new(
            Opts::new(
                "ferrosa_memory_consolidation_lease_takeovers_total",
                "Times a replica took over a stale lease from a dead peer",
            ),
            &["tenant_id"],
        )?;

        let build_info = GaugeVec::new(
            Opts::new(
                "ferrosa_memory_build_info",
                "Build identity: constant 1, labelled with version and git_sha",
            ),
            &["version", "git_sha"],
        )?;
        build_info
            .with_label_values(&[
                env!("CARGO_PKG_VERSION"),
                crate::telemetry::build_git_sha().unwrap_or("unknown"),
            ])
            .set(1.0);

        registry.register(Box::new(memo_hits.clone()))?;
        registry.register(Box::new(memo_misses.clone()))?;
        registry.register(Box::new(retrieval_latency_ms.clone()))?;
        registry.register(Box::new(search_step_latency_ms.clone()))?;
        registry.register(Box::new(fold_token_count.clone()))?;
        registry.register(Box::new(fold_compression_ratio.clone()))?;
        registry.register(Box::new(routing_strategy.clone()))?;
        registry.register(Box::new(poisoning_flags.clone()))?;
        registry.register(Box::new(entity_upserts.clone()))?;
        registry.register(Box::new(consolidation_runs.clone()))?;
        registry.register(Box::new(consolidation_lease_takeovers.clone()))?;
        registry.register(Box::new(build_info.clone()))?;

        Ok(Self {
            registry,
            memo_hits,
            memo_misses,
            retrieval_latency_ms,
            search_step_latency_ms,
            fold_token_count,
            fold_compression_ratio,
            routing_strategy,
            poisoning_flags,
            entity_upserts,
            consolidation_runs,
            consolidation_lease_takeovers,
            build_info,
        })
    }

    /// One entity write. `result` is the outcome: `new` (created), `matched`
    /// (deduplicated onto an existing entity), `updated` or `superseded`.
    pub fn record_entity_upsert(&self, tenant_id: &uuid::Uuid, result: &str) {
        self.entity_upserts
            .with_label_values(&[tenant_id.to_string().as_str(), result])
            .inc();
    }

    /// One completed retrieval, labelled by the retrieval tool that served it.
    pub fn record_retrieval(&self, strategy: &str, elapsed: std::time::Duration) {
        self.retrieval_latency_ms
            .with_label_values(&[strategy])
            .observe(elapsed.as_secs_f64() * 1000.0);
    }

    /// One memo-cache lookup: a hit or a miss.
    pub fn record_memo_lookup(&self, model_version: &str, tenant_id: &uuid::Uuid, hit: bool) {
        let counter = if hit {
            &self.memo_hits
        } else {
            &self.memo_misses
        };
        counter
            .with_label_values(&[model_version, tenant_id.to_string().as_str()])
            .inc();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus::Encoder;

    #[test]
    fn metrics_register_without_conflict() {
        let m = MemoryMetrics::new().expect("metrics should register");
        // Increment a counter and verify it appears in output
        m.memo_hits.with_label_values(&["gpt-5", "tenant-1"]).inc();
        m.memo_misses
            .with_label_values(&["gpt-5", "tenant-1"])
            .inc();
        m.retrieval_latency_ms
            .with_label_values(&["hnsw_ann"])
            .observe(42.0);

        let mut buf = Vec::new();
        let encoder = prometheus::TextEncoder::new();
        encoder.encode(&m.registry.gather(), &mut buf).unwrap();
        let output = String::from_utf8(buf).unwrap();

        assert!(output.contains("ferrosa_memory_memo_hits_total"));
        assert!(output.contains("ferrosa_memory_memo_misses_total"));
        assert!(output.contains("ferrosa_memory_retrieval_latency_ms"));
    }

    #[test]
    fn search_step_latency_is_exported_per_step() {
        let m = MemoryMetrics::new().expect("metrics should register");
        m.search_step_latency_ms
            .with_label_values(&["document_ann"])
            .observe(12_000.0);
        let mut buf = Vec::new();
        prometheus::TextEncoder::new()
            .encode(&m.registry.gather(), &mut buf)
            .unwrap();
        let output = String::from_utf8(buf).unwrap();
        assert!(
            output.contains(
                "ferrosa_memory_search_step_latency_ms_bucket{step=\"document_ann\",le=\"20000\"} 1"
            ),
            "{output}"
        );
    }

    #[test]
    fn build_info_is_present_before_anything_is_recorded() {
        let m = MemoryMetrics::new().expect("metrics should register");
        let families = m.registry.gather();
        assert_eq!(families.len(), 1, "only build_info on a fresh registry");
        assert_eq!(families[0].name(), "ferrosa_memory_build_info");
    }

    #[test]
    fn all_eight_metrics_registered() {
        let m = MemoryMetrics::new().expect("metrics should register");

        // Touch each metric to make it observable via gather()
        m.memo_hits.with_label_values(&["m", "t"]).inc();
        m.memo_misses.with_label_values(&["m", "t"]).inc();
        m.retrieval_latency_ms
            .with_label_values(&["ann"])
            .observe(1.0);
        m.fold_token_count.with_label_values(&["t"]).observe(1.0);
        m.fold_compression_ratio
            .with_label_values(&["t"])
            .observe(0.5);
        m.routing_strategy
            .with_label_values(&["ann", "simple"])
            .inc();
        m.poisoning_flags.with_label_values(&["t"]).inc();
        m.entity_upserts.with_label_values(&["t", "new"]).inc();

        let families = m.registry.gather();
        // The eight touched above, plus build_info which is always present.
        assert_eq!(
            families.len(),
            9,
            "expected 9 metric families, got {}",
            families.len()
        );
    }
}
