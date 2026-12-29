//! Graph client for Ferrosa's HTTP Cypher endpoint.
//!
//! Ferrosa's graph model is property-graph-on-CQL: vertices are CQL rows in
//! tables annotated with `graph.type=vertex`, edges are CQL rows in tables
//! annotated with `graph.type=edge`. The graph adjacency index is maintained
//! automatically.
//!
//! Graph-owned reads and writes go through the public graph HTTP API.
//! App-owned tables remain on direct CQL elsewhere in the system.
//!
//! ## Edge types
//!
//! - `FOLDED_INTO` — child fold -> parent fold
//! - `TYPED_EDGE` — canonical typed entity -> entity edge table
//! - `CO_OCCURS_WITH` — legacy entity <-> entity (same fold)
//! - `MENTIONED_IN` — entity -> fold
//! - `SUPERSEDES` — new temporal fact -> old fact

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Graph client wrapping an HTTP connection to Ferrosa's graph endpoint.
pub struct GraphClient {
    client: reqwest::Client,
    base_url: String,
    auth_header: String,
    keyspace: String,
    /// Opened when the engine stops answering at the transport level, so
    /// callers fail at once instead of each waiting on it. Background loops
    /// (dream's CO_OCCURS writes, edge decay) used to retry an unreachable
    /// engine every ~10 s: 584 failed writes in under two hours on
    /// 2026-10-05, each adding load during the outage. Same
    /// state machine as the fulltext guard, half-open: after each probe
    /// interval ([`GRAPH_PROBE_INTERVAL_BASE`] doubling to
    /// [`GRAPH_PROBE_INTERVAL_MAX`]) one call probes, and a probe that gets
    /// an answer closes it at once. Edges are logged once per outage.
    breaker: crate::fulltext_guard::FulltextBreaker,
}

/// First probe interval after the graph breaker opens.
pub const GRAPH_PROBE_INTERVAL_BASE: std::time::Duration = std::time::Duration::from_secs(5);
/// Longest probe interval. Short on purpose: it is also the longest a
/// recovered engine can go on being refused, and graph writes are on the
/// serving path. The fulltext guard's 300 s would be a five-minute outage
/// after every recovery.
pub const GRAPH_PROBE_INTERVAL_MAX: std::time::Duration = std::time::Duration::from_secs(30);
/// A probe still unreported after this was cancelled; the next call probes.
/// Above the client's 10 s request timeout, so a live probe is not duplicated.
pub const GRAPH_PROBE_ABANDONED_AFTER: std::time::Duration = std::time::Duration::from_secs(20);

/// Why a graph request was not sent. Worded to avoid the phrases the CQL
/// reconnect classifier reads as connection loss.
fn graph_skip_message(base_url: &str, retry_in: std::time::Duration) -> String {
    format!(
        "graph engine request skipped: the graph engine at {base_url} stopped answering \
         recently; next attempt in {}s",
        retry_in.as_secs().max(1)
    )
}

/// Configuration for the graph connection.
pub struct GraphConfig {
    pub http_url: String,
    pub username: String,
    pub password: String,
    pub keyspace: String,
}

impl Default for GraphConfig {
    fn default() -> Self {
        Self {
            http_url: "http://localhost:17474".into(),
            username: "cassandra".into(),
            password: "cassandra".into(),
            keyspace: "agent_memory".into(),
        }
    }
}

#[derive(Serialize)]
struct CypherRequest<'a> {
    query: &'a str,
    keyspace: &'a str,
}

#[derive(Deserialize, Debug)]
struct CypherResponse {
    #[serde(default)]
    _columns: Vec<String>,
    #[serde(default)]
    rows: Vec<Vec<serde_json::Value>>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CoOccursEdgeRow {
    pub src_id: Uuid,
    pub dst_id: Uuid,
    pub strength: f32,
    pub last_reinforced: Option<jiff::Timestamp>,
    /// When a consolidation decay pass last decayed `strength`.
    pub last_decayed: Option<jiff::Timestamp>,
}

/// The strength a CO_OCCURS edge decays to by `as_of`, or `None` when the
/// edge has no clock to measure from yet.
///
/// Decay is `factor` per `period_secs`, measured from the later of the edge's
/// last reinforcement and its last decay. It used to be `factor` per call,
/// applied to every edge of the tenant on every session's run, so the rate
/// depended on how many runs happened and two overlapping runs of one session
/// decayed twice. Measured by elapsed time, decays compose: decaying at `t1`
/// and again at `t2` gives the strength one decay at `t2` gives (MEM-18).
///
/// An edge with neither timestamp has never been reinforced or decayed by a
/// build that records them; it starts its clock (`None`) instead of being
/// decayed by a guess.
pub fn decayed_co_occurs_strength(
    edge: &CoOccursEdgeRow,
    as_of: jiff::Timestamp,
    factor: f64,
    period_secs: u64,
) -> anyhow::Result<Option<f32>> {
    anyhow::ensure!(
        period_secs > 0,
        "edge decay period must be positive, got {period_secs}s"
    );
    anyhow::ensure!(
        (0.0..=1.0).contains(&factor),
        "edge decay factor must be within 0.0..=1.0, got {factor}"
    );
    let Some(anchor) = edge.last_reinforced.max(edge.last_decayed) else {
        return Ok(None);
    };
    let elapsed_secs = as_of.duration_since(anchor).as_millis().max(0) as f64 / 1000.0;
    let periods = elapsed_secs / period_secs as f64;
    Ok(Some(
        (f64::from(edge.strength) * factor.powf(periods)) as f32,
    ))
}

/// One end of a typed edge: an entity and the session its row is stored in,
/// which need not be the edge's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdgeEnd {
    pub session_id: Uuid,
    pub entity_id: Uuid,
}

impl GraphClient {
    /// Build a graph client without a startup health check.
    ///
    /// Use this on process startup paths where MCP handshake latency must not
    /// depend on graph endpoint availability. Individual graph operations still
    /// fail loudly through their normal request paths if the endpoint is down.
    pub fn from_config(config: &GraphConfig) -> anyhow::Result<Self> {
        Self::from_config_with_ca(config, None)
    }

    /// Build without graph IO, optionally adding PEM CA trust to the bundled roots.
    ///
    /// Certificate and hostname verification remain enabled. A configured CA
    /// must be readable and contain valid certificates before any graph IO.
    /// Errors omit the CA path, its contents, and connection credentials.
    pub fn from_config_with_ca(
        config: &GraphConfig,
        tls_ca_path: Option<&str>,
    ) -> anyhow::Result<Self> {
        let mut builder = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10));
        if let Some(path) = tls_ca_path {
            let pem = std::fs::read(path)
                .map_err(|_| anyhow::anyhow!("graph TLS CA file could not be read"))?;
            let certificates = reqwest::Certificate::from_pem_bundle(&pem)
                .map_err(|_| anyhow::anyhow!("graph TLS CA file is not valid PEM"))?;
            if certificates.is_empty() {
                anyhow::bail!("graph TLS CA file contains no certificates");
            }
            for certificate in certificates {
                builder = builder.add_root_certificate(certificate);
            }
        }
        // Rustls validates DER while building the client, rather than in the
        // PEM parser. Do not attach its error chain (which may contain input).
        let client = builder.build().map_err(|_| {
            if tls_ca_path.is_some() {
                anyhow::anyhow!("graph TLS CA could not configure a verified HTTP client")
            } else {
                anyhow::anyhow!("graph HTTP client could not be configured")
            }
        })?;

        let auth = base64_encode(&format!("{}:{}", config.username, config.password));
        let auth_header = format!("Basic {auth}");

        Ok(Self {
            client,
            base_url: config.http_url.clone(),
            auth_header,
            keyspace: config.keyspace.clone(),
            breaker: crate::fulltext_guard::FulltextBreaker::with_cooldown(
                GRAPH_PROBE_INTERVAL_BASE,
                GRAPH_PROBE_INTERVAL_MAX,
            )
            .with_probe_abandoned_after(GRAPH_PROBE_ABANDONED_AFTER),
        })
    }

    /// Fold one request's transport outcome into the breaker, logging edges.
    fn record_transport(&self, answered: bool, cause: &dyn std::fmt::Display) {
        use crate::fulltext_guard::BreakerEdge;
        match self
            .breaker
            .record_answered(tokio::time::Instant::now(), answered)
        {
            BreakerEdge::Opened => tracing::warn!(
                url = %self.base_url,
                %cause,
                first_probe_in_s = self.breaker.cooldown_base().as_secs(),
                max_probe_interval_s = self.breaker.cooldown_max().as_secs(),
                "graph engine is not answering; graph requests fail at once and it is \
                 re-probed with backoff until it answers (logged once per outage)"
            ),
            BreakerEdge::Closed => tracing::warn!(
                url = %self.base_url,
                "graph engine is answering again; graph requests resumed"
            ),
            BreakerEdge::Unchanged => {}
        }
    }

    /// Connect to Ferrosa's graph HTTP endpoint.
    pub async fn connect(config: &GraphConfig) -> anyhow::Result<Self> {
        Self::connect_with_ca(config, None).await
    }

    /// Connect with optional additional PEM CA trust, validated before the health probe.
    pub async fn connect_with_ca(
        config: &GraphConfig,
        tls_ca_path: Option<&str>,
    ) -> anyhow::Result<Self> {
        Self::connect_with_ca_and_probe(config, tls_ca_path, |request| async {
            let resp = request.send().await?;
            if !resp.status().is_success() {
                anyhow::bail!("graph health check failed: {}", resp.status());
            }
            Ok(())
        })
        .await
    }

    // Keep the probe injectable so constructor ordering and request semantics
    // can be tested without sockets or an external cluster.
    async fn connect_with_ca_and_probe<F, Fut>(
        config: &GraphConfig,
        tls_ca_path: Option<&str>,
        probe: F,
    ) -> anyhow::Result<Self>
    where
        F: FnOnce(reqwest::RequestBuilder) -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<()>>,
    {
        let graph = Self::from_config_with_ca(config, tls_ca_path)?;
        probe(graph.client.get(format!("{}/graph/health", graph.base_url))).await?;
        tracing::info!(url = %config.http_url, "graph client connected via HTTP");
        Ok(graph)
    }

    /// Probe the graph HTTP health endpoint without mutating anything.
    ///
    /// Read-only liveness check used by `system.describe`. Fails loudly with a
    /// specific error (non-2xx status or transport failure) so the caller can
    /// report `degraded`/`error` rather than a fabricated `ready`.
    pub async fn health_check(&self) -> anyhow::Result<()> {
        let resp = self
            .client
            .get(format!("{}/graph/health", self.base_url))
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("graph health check failed: {}", resp.status());
        }
        Ok(())
    }

    fn query_request(&self, cypher: &str) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}/graph/query", self.base_url))
            .header("Authorization", &self.auth_header)
            .header("Content-Type", "application/json")
            .json(&CypherRequest {
                query: cypher,
                keyspace: &self.keyspace,
            })
    }

    /// Execute a Cypher MATCH query against the graph endpoint.
    async fn query(&self, cypher: &str) -> anyhow::Result<CypherResponse> {
        if let crate::fulltext_guard::Admission::Skip { retry_in } =
            self.breaker.admit(tokio::time::Instant::now())
        {
            anyhow::bail!("{}", graph_skip_message(&self.base_url, retry_in));
        }

        let sent = self.query_request(cypher).send().await;
        // Any HTTP response is an answer, even an error status; only a
        // request that never got one says the engine is down.
        match &sent {
            Ok(_) => self.record_transport(true, &"answered"),
            Err(e) if e.is_connect() || e.is_timeout() => self.record_transport(false, e),
            Err(_) => self.record_transport(true, &"request error"),
        }
        let resp = sent.map_err(|e| {
            // Distinguish "graph engine is off / unreachable" from a schema
            // problem so operators don't chase typed_edges DDL when the
            // engine itself isn't running. The graph engine is a SEPARATE
            // Ferrosa subsystem from the CQL/storage engine — CQL being up
            // on 19042 says nothing about whether the graph engine is on.
            if e.is_connect() || e.is_timeout() {
                anyhow::anyhow!(
                    "graph engine unreachable at {} ({e}). Ferrosa's graph engine is \
                         separate from the CQL/storage engine — ensure it is enabled on the \
                         Ferrosa side and that [graph] (bolt_uri/http_url) in \
                         ferrosa-memory.toml points at it. This is NOT a typed_edges \
                         schema/migration problem.",
                    self.base_url
                )
            } else {
                anyhow::anyhow!("graph request to {} failed: {e}", self.base_url)
            }
        })?;

        let body = resp.text().await?;
        let parsed: CypherResponse = serde_json::from_str(&body)
            .map_err(|e| anyhow::anyhow!("graph response parse error: {e}, body: {body}"))?;

        if let Some(err) = &parsed.error {
            // The engine is REACHABLE (it answered) but rejected the query. If
            // it's a missing label/table, point at migrations, not the engine.
            if graph_error_is_missing_schema(err) {
                anyhow::bail!(
                    "graph query rejected by a reachable graph engine: {err}. The graph \
                     engine is running but the typed_edges schema/label is missing — run \
                     the ferrosa-memory migrations (ddl) against the cluster."
                );
            }
            anyhow::bail!("graph query error: {err}");
        }

        Ok(parsed)
    }

    /// Execute a graph mutation via the public Cypher API.
    pub async fn execute_mutation(&self, cypher: &str) -> anyhow::Result<()> {
        let _ = self.query(cypher).await?;
        Ok(())
    }

    /// Traverse the fold hierarchy: get all ancestors of a fold.
    pub async fn get_fold_ancestors(
        &self,
        fold_id: Uuid,
        session_id: Uuid,
        max_depth: usize,
    ) -> anyhow::Result<Vec<String>> {
        let cypher = format!(
            "MATCH (start:Fold {{fold_id: '{fold_id}', session_id: '{session_id}'}})\
             -[:FOLDED_INTO*1..{max_depth}]->(ancestor) \
             RETURN ancestor.fold_id AS ancestor_id"
        );
        let resp = self.query(&cypher).await?;
        Ok(extract_string_column(&resp))
    }

    /// Find entities related to a given entity within N hops.
    pub async fn find_related_entities(
        &self,
        tenant_id: Uuid,
        entity_id: Uuid,
        session_id: Uuid,
        _max_hops: usize,
    ) -> anyhow::Result<Vec<String>> {
        // Ferrosa graph currently accepts scoped one-hop TYPED_EDGE traversals
        // but rejects variable-length TYPED_EDGE* patterns. Multi-hop path
        // discovery is handled by the MCP chain tool over typed_edge storage.
        // The related entity may be stored in another session, so only the edge
        // says which one it is.
        let tenant = quote_cypher(&tenant_id.to_string());
        let session = quote_cypher(&session_id.to_string());
        let entity = quote_cypher(&entity_id.to_string());
        let cypher = format!(
            "MATCH (start:Entity {{tenant_id: {tenant}, session_id: {session}, entity_id: {entity}}})\
             -[r:TYPED_EDGE {{tenant_id: {tenant}, session_id: {session}}}]->(related:Entity) \
             WHERE {TYPED_EDGE_VISIBLE} \
             RETURN DISTINCT r.dst_id AS related_id"
        );
        let resp = self.query(&cypher).await?;
        Ok(extract_string_column(&resp))
    }

    /// List INBOUND typed edges pointing at `dst_id`, returning
    /// `(src_entity_id, edge_type)` pairs.
    ///
    /// Mirror of `find_related_entities` with the arrow reversed: instead of
    /// "edges out of `entity_id`" this finds "edges into `dst_id`". Used by the
    /// forget/cascade-cleanup path to discover which source entities reference
    /// the victim so their typed edges can be torn down.
    pub async fn list_typed_edges_to(
        &self,
        tenant_id: Uuid,
        session_id: Uuid,
        dst_id: Uuid,
    ) -> anyhow::Result<Vec<(Uuid, String)>> {
        let cypher = format!(
            "MATCH (src:Entity {{tenant_id: {}, session_id: {}}})\
             -[r:TYPED_EDGE {{tenant_id: {}, session_id: {}}}]->\
             (victim:Entity {{tenant_id: {}, session_id: {}, entity_id: {}}}) \
             WHERE {TYPED_EDGE_VISIBLE} \
             RETURN DISTINCT src.entity_id AS src_id, r.edge_type AS edge_type",
            quote_cypher(&tenant_id.to_string()),
            quote_cypher(&session_id.to_string()),
            quote_cypher(&tenant_id.to_string()),
            quote_cypher(&session_id.to_string()),
            quote_cypher(&tenant_id.to_string()),
            quote_cypher(&session_id.to_string()),
            quote_cypher(&dst_id.to_string()),
        );
        let resp = self.query(&cypher).await?;
        let mut edges = Vec::with_capacity(resp.rows.len());
        for row in resp.rows {
            let src_id = row
                .first()
                .and_then(|value| value.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing src_id from graph response"))?;
            let edge_type = row
                .get(1)
                .and_then(|value| value.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing edge_type from graph response"))?;
            edges.push((Uuid::parse_str(src_id)?, edge_type.to_string()));
        }
        Ok(edges)
    }

    /// Check whether adding an edge `src -[edge_type]-> dst` would create a
    /// cycle in the existing DAG. Used before emitting `PARENT_TAG`
    /// (tag hierarchy) and `REQUIRES` (skill prerequisite) edges.
    ///
    /// A cycle forms when there is already a path from `dst` back to `src`
    /// via `edge_type` — adding `src -> dst` closes that loop.
    ///
    /// Uses a bounded depth of 32 hops to cap query cost; any taxonomy
    /// deeper than that has bigger problems than cycle detection.
    ///
    /// Returns `Ok(true)` if the edge would form a cycle (reject it),
    /// `Ok(false)` if safe to add. Fails loud on query errors so callers
    /// can treat an unreachable graph as fail-closed.
    ///
    /// Retracted edges still count here: a restore unmarks them without a
    /// cycle check, so a path through a retracted edge must keep blocking an
    /// edge that would close a loop once it comes back.
    pub async fn would_create_cycle(
        &self,
        src_entity_id: Uuid,
        dst_entity_id: Uuid,
        edge_type: &str,
    ) -> anyhow::Result<bool> {
        let cypher = build_cycle_query(src_entity_id, dst_entity_id, edge_type);
        let resp = self.query(&cypher).await?;
        // Response shape: rows: [[true]] or [[false]].
        let value = resp
            .rows
            .first()
            .and_then(|row| row.first())
            .cloned()
            .unwrap_or(serde_json::Value::Bool(false));
        Ok(value.as_bool().unwrap_or(false))
    }

    /// Get entities mentioned in a specific fold.
    pub async fn get_entities_in_fold(
        &self,
        fold_id: Uuid,
        session_id: Uuid,
    ) -> anyhow::Result<Vec<String>> {
        let cypher = format!(
            "MATCH (e:Entity)-[r:MENTIONED_IN]->(f:Fold {{fold_id: '{fold_id}', session_id: '{session_id}'}}) \
             WHERE {MENTIONED_IN_VISIBLE} \
             RETURN e.entity_id AS entity_id"
        );
        let resp = self.query(&cypher).await?;
        Ok(extract_string_column(&resp))
    }

    /// Get the temporal supersession chain for a fact.
    pub async fn get_supersession_chain(
        &self,
        event_id: Uuid,
        entity_id: Uuid,
    ) -> anyhow::Result<Vec<String>> {
        let cypher = format!(
            "MATCH (start:Fact {{event_id: '{event_id}', entity_id: '{entity_id}'}})\
             -[:SUPERSEDES*1..]->(older) \
             WHERE start.retracted_by IS NULL AND older.retracted_by IS NULL \
             RETURN older.event_id AS event_id"
        );
        let resp = self.query(&cypher).await?;
        Ok(extract_string_column(&resp))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn put_typed_edge(
        &self,
        tenant_id: Uuid,
        session_id: Uuid,
        src_id: Uuid,
        edge_type: &str,
        dst_id: Uuid,
        weight: f64,
        metadata: Option<&str>,
    ) -> anyhow::Result<()> {
        let end = |entity_id| EdgeEnd {
            session_id,
            entity_id,
        };
        let cypher = build_typed_edge_merge_query(
            tenant_id,
            session_id,
            end(src_id),
            edge_type,
            end(dst_id),
            weight,
            metadata,
        );
        self.execute_mutation(&cypher).await
    }

    /// [`Self::put_typed_edge`] for ends whose rows may be in other sessions than
    /// the edge. An end that has no row where `src` or `dst` says gets an empty
    /// one, so the caller must know where the rows are.
    pub async fn put_typed_edge_between(
        &self,
        tenant_id: Uuid,
        edge: &crate::types::TypedEdge,
        src: EdgeEnd,
        dst: EdgeEnd,
    ) -> anyhow::Result<()> {
        let cypher = build_typed_edge_merge_query(
            tenant_id,
            edge.session_id,
            src,
            &edge.edge_type,
            dst,
            edge.weight,
            edge.metadata.as_deref(),
        );
        self.execute_mutation(&cypher).await
    }

    /// Delete one edge of `session_id`. The graph reaches it through its source,
    /// so `src` must name the session that entity is stored in; the target need
    /// not exist.
    pub async fn delete_typed_edge(
        &self,
        tenant_id: Uuid,
        session_id: Uuid,
        src: EdgeEnd,
        edge_type: &str,
        dst_id: Uuid,
    ) -> anyhow::Result<()> {
        let cypher = build_typed_edge_delete_query(tenant_id, session_id, src, edge_type, dst_id);
        self.execute_mutation(&cypher).await
    }

    /// Hard-delete an entity's graph node and ALL its incident edges atomically.
    ///
    /// Issues a `DETACH DELETE` against the `:Entity` node identified by
    /// `(tenant_id, session_id, entity_id)`. `DETACH DELETE` removes the node
    /// together with every relationship touching it — typed edges and legacy
    /// bidirectional edges (`CO_OCCURS_WITH`/`MENTIONED_IN`/`SUPERSEDES`), in
    /// both directions — in a single engine operation, so no orphaned node or
    /// dangling edge survives the forget. Idempotent: a `MATCH` that resolves to
    /// no node is a no-op.
    pub async fn delete_entity_node(
        &self,
        tenant_id: Uuid,
        session_id: Uuid,
        entity_id: Uuid,
    ) -> anyhow::Result<()> {
        let cypher = build_entity_node_detach_query(tenant_id, session_id, entity_id);
        self.execute_mutation(&cypher).await
    }

    pub async fn put_folded_into_edge(
        &self,
        tenant_id: Uuid,
        session_id: Uuid,
        source_fold_id: Uuid,
        target_fold_id: Uuid,
    ) -> anyhow::Result<()> {
        let cypher =
            build_folded_into_merge_query(tenant_id, session_id, source_fold_id, target_fold_id);
        self.execute_mutation(&cypher).await
    }

    pub async fn put_mentioned_in_edge(
        &self,
        tenant_id: Uuid,
        session_id: Uuid,
        entity_id: Uuid,
        fold_id: Uuid,
    ) -> anyhow::Result<()> {
        let cypher = build_mentioned_in_merge_query(tenant_id, session_id, entity_id, fold_id);
        self.execute_mutation(&cypher).await
    }

    pub async fn put_co_occurs_edge(
        &self,
        tenant_id: Uuid,
        session_id: Uuid,
        entity_a: Uuid,
        entity_b: Uuid,
        strength: f32,
    ) -> anyhow::Result<()> {
        let cypher =
            build_co_occurs_merge_query(tenant_id, session_id, entity_a, entity_b, strength);
        self.execute_mutation(&cypher).await
    }

    pub async fn list_co_occurs_edges(
        &self,
        tenant_id: Uuid,
    ) -> anyhow::Result<Vec<CoOccursEdgeRow>> {
        let cypher = format!(
            "MATCH (a:Entity)-[r:CO_OCCURS_WITH {{tenant_id: {}}}]->(b:Entity) \
             WHERE {CO_OCCURS_VISIBLE} \
             RETURN a.entity_id AS src_id, b.entity_id AS dst_id, r.strength AS strength, \
             r.last_reinforced AS last_reinforced, r.last_decayed AS last_decayed",
            quote_cypher(&tenant_id.to_string())
        );
        let resp = self.query(&cypher).await?;
        let mut rows = Vec::with_capacity(resp.rows.len());
        for row in resp.rows {
            let src_id = row
                .first()
                .and_then(|value| value.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing src_id from graph response"))?;
            let dst_id = row
                .get(1)
                .and_then(|value| value.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing dst_id from graph response"))?;
            // Every CO_OCCURS write sets a strength. A row without one is not
            // an edge of strength 1.0: reading it as one let decay write a
            // fabricated 1.0 back as the edge's real weight.
            let strength = row.get(2).and_then(|value| value.as_f64()).ok_or_else(|| {
                anyhow::anyhow!("CO_OCCURS edge {src_id}->{dst_id} has no strength")
            })? as f32;
            let timestamp = |column: usize| -> anyhow::Result<Option<jiff::Timestamp>> {
                Ok(row
                    .get(column)
                    .and_then(|value| value.as_str())
                    .map(|value| value.parse::<jiff::Timestamp>())
                    .transpose()?)
            };
            rows.push(CoOccursEdgeRow {
                src_id: Uuid::parse_str(src_id)?,
                dst_id: Uuid::parse_str(dst_id)?,
                strength,
                last_reinforced: timestamp(3)?,
                last_decayed: timestamp(4)?,
            });
        }
        Ok(rows)
    }

    /// Record a decay: the edge's new strength and the instant it was decayed
    /// to, which the next decay measures from.
    pub async fn set_co_occurs_decayed(
        &self,
        tenant_id: Uuid,
        entity_a: Uuid,
        entity_b: Uuid,
        strength: f32,
        decayed_at: jiff::Timestamp,
    ) -> anyhow::Result<()> {
        let cypher =
            build_co_occurs_decay_update_query(tenant_id, entity_a, entity_b, strength, decayed_at);
        self.execute_mutation(&cypher).await
    }

    pub async fn delete_co_occurs_edge(
        &self,
        tenant_id: Uuid,
        entity_a: Uuid,
        entity_b: Uuid,
    ) -> anyhow::Result<()> {
        let cypher = build_co_occurs_delete_query(tenant_id, entity_a, entity_b);
        self.execute_mutation(&cypher).await
    }

    /// Mark (`Some(forget_id)`) or unmark (`None`) every edge touching an
    /// entity: its typed edges in both directions, its `MENTIONED_IN` edges and
    /// its `CO_OCCURS_WITH` edges on either side. A marked edge stays in its
    /// table with every property intact and is hidden from every reader, so
    /// unmarking restores it exactly (Q-RET-01).
    ///
    /// Each endpoint has its own mark, so retracting two neighbours writes two
    /// columns of their shared edge, and restoring one leaves the edge hidden
    /// until the other is restored too. Every statement is idempotent.
    pub async fn set_entity_edges_retracted(
        &self,
        tenant_id: Uuid,
        session_id: Uuid,
        entity_id: Uuid,
        mark: Option<Uuid>,
    ) -> anyhow::Result<()> {
        for cypher in build_entity_edge_mark_queries(tenant_id, session_id, entity_id, mark) {
            self.execute_mutation(&cypher).await?;
        }
        Ok(())
    }

    /// Mark or unmark one edge of `session_id` on its target's side. For an edge
    /// whose source is stored in another session, which
    /// [`Self::set_entity_edges_retracted`] does not reach.
    pub async fn set_inbound_edge_retracted(
        &self,
        tenant_id: Uuid,
        session_id: Uuid,
        src: EdgeEnd,
        edge_type: &str,
        dst_id: Uuid,
        mark: Option<Uuid>,
    ) -> anyhow::Result<()> {
        let edge = typed_edge_pattern(tenant_id, session_id, src, edge_type, dst_id);
        self.execute_mutation(&format!(
            "MATCH {edge} {}",
            mark_clause("dst_retracted_by", mark)
        ))
        .await
    }

    /// Mark or unmark every `SUPERSEDES` edge of an entity's facts.
    pub async fn set_supersedes_retracted(
        &self,
        tenant_id: Uuid,
        entity_id: Uuid,
        mark: Option<Uuid>,
    ) -> anyhow::Result<()> {
        let cypher = build_supersedes_mark_query(tenant_id, entity_id, mark);
        self.execute_mutation(&cypher).await
    }

    pub async fn delete_supersedes_edge(
        &self,
        tenant_id: Uuid,
        new_event_id: Uuid,
        old_event_id: Uuid,
    ) -> anyhow::Result<()> {
        let cypher = build_supersedes_delete_query(tenant_id, new_event_id, old_event_id);
        self.execute_mutation(&cypher).await
    }

    /// Link facts already persisted in the requested tenant/entity scope.
    /// Fact identity also includes its original event_time; this operation
    /// matches existing endpoints and refuses an unobservable edge rather than
    /// inventing partial Fact rows or acknowledging a missing endpoint.
    pub async fn put_supersedes_edge(
        &self,
        tenant_id: Uuid,
        entity_id: Uuid,
        new_event_id: Uuid,
        old_event_id: Uuid,
    ) -> anyhow::Result<()> {
        let cypher = build_supersedes_merge_query(tenant_id, entity_id, new_event_id, old_event_id);
        self.execute_mutation(&cypher).await?;
        // Facts are application-owned and already persisted with event_time.
        // MATCH must not invent incomplete Fact vertices or silently accept a
        // missing endpoint. Verify the scoped edge through the same public API.
        let check = format!(
            "MATCH (n:Fact)-[r:SUPERSEDES {{tenant_id: {}, entity_id: {}, new_event_id: {}, old_event_id: {}}}]->(o:Fact) RETURN count(r)",
            quote_cypher(&tenant_id.to_string()),
            quote_cypher(&entity_id.to_string()),
            quote_cypher(&new_event_id.to_string()),
            quote_cypher(&old_event_id.to_string()),
        );
        let response = self.query(&check).await?;
        anyhow::ensure!(
            extract_usize_scalar(&response)? == 1,
            "SUPERSEDES requires both persisted Fact endpoints in the requested tenant/entity scope"
        );
        Ok(())
    }

    pub async fn count_edges(&self, tenant_id: Uuid) -> anyhow::Result<usize> {
        let tenant = quote_cypher(&tenant_id.to_string());
        let queries = [
            format!(
                "MATCH (a:Entity)-[r:CO_OCCURS_WITH {{tenant_id: {tenant}}}]->(b:Entity) \
                 WHERE {CO_OCCURS_VISIBLE} RETURN count(r)"
            ),
            format!(
                "MATCH (a:Entity)-[r:MENTIONED_IN {{tenant_id: {tenant}}}]->(b:Fold) \
                 WHERE {MENTIONED_IN_VISIBLE} RETURN count(r)"
            ),
            format!(
                "MATCH (a:Fold)-[r:FOLDED_INTO {{tenant_id: {tenant}}}]->(b:Fold) RETURN count(r)"
            ),
            format!(
                "MATCH (a:Fact)-[r:SUPERSEDES {{tenant_id: {tenant}}}]->(b:Fact) \
                 WHERE r.retracted_by IS NULL RETURN count(r)"
            ),
            format!(
                "MATCH (a:Entity)-[r:TYPED_EDGE {{tenant_id: {tenant}}}]->(b:Entity) \
                 WHERE {TYPED_EDGE_VISIBLE} RETURN count(r)"
            ),
        ];

        let mut total = 0usize;
        for cypher in queries {
            let resp = self.query(&cypher).await?;
            total += extract_usize_scalar(&resp)?;
        }
        Ok(total)
    }
}

/// A `TYPED_EDGE` bound to `r` is visible iff neither endpoint is retracted.
const TYPED_EDGE_VISIBLE: &str = "r.src_retracted_by IS NULL AND r.dst_retracted_by IS NULL";
/// A `MENTIONED_IN` bound to `r` is visible iff its entity is not retracted.
const MENTIONED_IN_VISIBLE: &str = "r.retracted_by IS NULL";
/// A `CO_OCCURS_WITH` bound to `r` is visible iff neither entity is retracted.
const CO_OCCURS_VISIBLE: &str = "r.a_retracted_by IS NULL AND r.b_retracted_by IS NULL";

/// `SET r.<column> = '<forget_id>'` to mark, `REMOVE r.<column>` to unmark.
fn mark_clause(column: &str, mark: Option<Uuid>) -> String {
    match mark {
        Some(forget_id) => format!("SET r.{column} = {}", quote_cypher(&forget_id.to_string())),
        None => format!("REMOVE r.{column}"),
    }
}

/// The statements behind [`GraphClient::set_entity_edges_retracted`], in the
/// order the mock storage's write points mirror: typed out, typed in,
/// `MENTIONED_IN`, `CO_OCCURS_WITH` as `entity_a`, then as `entity_b`.
fn build_entity_edge_mark_queries(
    tenant_id: Uuid,
    session_id: Uuid,
    entity_id: Uuid,
    mark: Option<Uuid>,
) -> Vec<String> {
    let tenant = quote_cypher(&tenant_id.to_string());
    let session = quote_cypher(&session_id.to_string());
    let entity = quote_cypher(&entity_id.to_string());
    let scope = format!("tenant_id: {tenant}, session_id: {session}");
    vec![
        format!(
            "MATCH (a:Entity {{{scope}, entity_id: {entity}}})-[r:TYPED_EDGE {{{scope}}}]->\
             (b:Entity) {}",
            mark_clause("src_retracted_by", mark)
        ),
        format!(
            "MATCH (a:Entity {{{scope}}})-[r:TYPED_EDGE {{{scope}}}]->\
             (b:Entity {{{scope}, entity_id: {entity}}}) {}",
            mark_clause("dst_retracted_by", mark)
        ),
        format!(
            "MATCH (e:Entity)-[r:MENTIONED_IN {{tenant_id: {tenant}, entity_id: {entity}}}]->\
             (f:Fold) {}",
            mark_clause("retracted_by", mark)
        ),
        format!(
            "MATCH (a:Entity)-[r:CO_OCCURS_WITH {{tenant_id: {tenant}, entity_a: {entity}}}]->\
             (b:Entity) {}",
            mark_clause("a_retracted_by", mark)
        ),
        format!(
            "MATCH (a:Entity)-[r:CO_OCCURS_WITH {{tenant_id: {tenant}, entity_b: {entity}}}]->\
             (b:Entity) {}",
            mark_clause("b_retracted_by", mark)
        ),
    ]
}

/// The statement behind [`GraphClient::set_supersedes_retracted`]: the edge
/// table persists the owning `entity_id`, so one match covers the entity's
/// whole supersession chain.
fn build_supersedes_mark_query(tenant_id: Uuid, entity_id: Uuid, mark: Option<Uuid>) -> String {
    format!(
        "MATCH (n:Fact)-[r:SUPERSEDES {{tenant_id: {}, entity_id: {}}}]->(o:Fact) {}",
        quote_cypher(&tenant_id.to_string()),
        quote_cypher(&entity_id.to_string()),
        mark_clause("retracted_by", mark)
    )
}

/// Build the Cypher query for the cycle check. Extracted so unit tests can
/// assert on the exact query shape without a live graph endpoint.
///
/// The edge_type must be alphanumeric-or-underscore — enforced by the
/// callers (edge type registry validation). A separate `sanitize_edge_type`
/// helper trims anything unusual defensively.
///
/// All typed edges live in one table under `graph.label='TYPED_EDGE'`
/// (see `ddl/017_typed_edges.cql`), with the CQL `edge_type` column exposed
/// as a relationship property. Traversals filter by `{edge_type: '<type>'}`
/// on the TYPED_EDGE label rather than naming the edge_type as its own label.
fn build_cycle_query(src: Uuid, dst: Uuid, edge_type: &str) -> String {
    // take_while stops at the first unsafe char — prevents an attacker from
    // stuffing injected Cypher after a benign prefix (filter would keep the
    // good chars while silently dropping the bad ones, producing a
    // malformed-but-concatenated identifier).
    let safe_type: String = edge_type
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    // The anchor node must carry the `:Entity` label so the planner can
    // resolve it to the entity_store table (ddl/003 registers that label).
    // Without the label the planner falls through to "relationship pattern
    // found before any anchor node".
    format!(
        "MATCH path = (dst:Entity {{entity_id: '{dst}'}})\
         -[:TYPED_EDGE*1..32 {{edge_type: '{safe_type}'}}]->\
         (src:Entity {{entity_id: '{src}'}}) \
         RETURN count(path) > 0 AS would_cycle"
    )
}

/// Classify a graph-engine query error: does it indicate a missing
/// schema/label (typed_edges DDL not applied) rather than a bad query? Used to
/// point operators at migrations vs. the engine. Pure + testable so the
/// classification stays honest as the engine's error wording evolves.
fn graph_error_is_missing_schema(err: &str) -> bool {
    let lc = err.to_lowercase();
    lc.contains("graph.label")
        || lc.contains("no table with graph.label")
        || lc.contains("does not exist")
        || lc.contains("unknown label")
        || (lc.contains("typed_edges") && (lc.contains("missing") || lc.contains("not found")))
}

/// Extract first column as strings from a Cypher response.
fn extract_string_column(resp: &CypherResponse) -> Vec<String> {
    resp.rows
        .iter()
        .filter_map(|row| row.first().and_then(|v| v.as_str().map(String::from)))
        .collect()
}

fn extract_usize_scalar(resp: &CypherResponse) -> anyhow::Result<usize> {
    let value = resp
        .rows
        .first()
        .and_then(|row| row.first())
        .ok_or_else(|| anyhow::anyhow!("missing scalar value in graph response"))?;
    let Some(count) = value.as_u64() else {
        anyhow::bail!("graph scalar response was not an unsigned integer: {value}");
    };
    Ok(count as usize)
}

fn quote_cypher(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn build_typed_edge_merge_query(
    tenant_id: Uuid,
    session_id: Uuid,
    src: EdgeEnd,
    edge_type: &str,
    dst: EdgeEnd,
    weight: f64,
    metadata: Option<&str>,
) -> String {
    let created_at = jiff::Timestamp::now().to_string();
    let metadata_clause = match metadata {
        Some(value) => format!(", r.metadata = {}", quote_cypher(value)),
        None => String::new(),
    };
    format!(
        // entity_store's primary key is ((tenant_id, session_id), entity_id).
        // The graph engine rejects MERGEs on scoped tables that omit any
        // scoped key — without tenant_id + session_id on the Entity
        // MERGE patterns, the validator returns "missing required
        // scoped key columns". This mirrors `build_co_occurs_merge_query`
        // which faces the same constraint.
        "MERGE (a:Entity {{tenant_id: {}, session_id: {}, entity_id: {}}})\
         MERGE (b:Entity {{tenant_id: {}, session_id: {}, entity_id: {}}})\
         MERGE (a)-[r:TYPED_EDGE {{tenant_id: {}, session_id: {}, edge_type: {}}}]->(b) \
         SET r.weight = {}, r.created_at = {}{} RETURN r",
        quote_cypher(&tenant_id.to_string()),
        quote_cypher(&src.session_id.to_string()),
        quote_cypher(&src.entity_id.to_string()),
        quote_cypher(&tenant_id.to_string()),
        quote_cypher(&dst.session_id.to_string()),
        quote_cypher(&dst.entity_id.to_string()),
        quote_cypher(&tenant_id.to_string()),
        quote_cypher(&session_id.to_string()),
        quote_cypher(edge_type),
        weight,
        quote_cypher(&created_at),
        metadata_clause,
    )
}

fn build_typed_edge_delete_query(
    tenant_id: Uuid,
    session_id: Uuid,
    src: EdgeEnd,
    edge_type: &str,
    dst_id: Uuid,
) -> String {
    let edge = typed_edge_pattern(tenant_id, session_id, src, edge_type, dst_id);
    format!("MATCH {edge} DELETE r")
}

/// One typed edge, bound to `r`, by its full key. The target is named on the
/// edge: named on the node, it would be looked up in one session only.
fn typed_edge_pattern(
    tenant_id: Uuid,
    session_id: Uuid,
    src: EdgeEnd,
    edge_type: &str,
    dst_id: Uuid,
) -> String {
    let tenant = quote_cypher(&tenant_id.to_string());
    format!(
        "(a:Entity {{tenant_id: {tenant}, session_id: {}, entity_id: {}}})\
         -[r:TYPED_EDGE {{tenant_id: {tenant}, session_id: {}, edge_type: {}, dst_id: {}}}]->\
         (b:Entity)",
        quote_cypher(&src.session_id.to_string()),
        quote_cypher(&src.entity_id.to_string()),
        quote_cypher(&session_id.to_string()),
        quote_cypher(edge_type),
        quote_cypher(&dst_id.to_string()),
    )
}

/// Build the Cypher `DETACH DELETE` for an entity node. Extracted so unit tests
/// can assert on the exact query shape without a live graph endpoint.
///
/// Matches the `:Entity` node by its scoped identity — `tenant_id`,
/// `session_id`, `entity_id` — using the SAME property keys that
/// `build_typed_edge_merge_query`/`find_related_entities` use to MERGE/MATCH
/// Entity nodes, so the node the writer created is the node the deleter targets.
/// `DETACH DELETE` removes the node plus every incident relationship atomically.
fn build_entity_node_detach_query(tenant_id: Uuid, session_id: Uuid, entity_id: Uuid) -> String {
    format!(
        "MATCH (n:Entity {{tenant_id: {}, session_id: {}, entity_id: {}}}) \
         DETACH DELETE n",
        quote_cypher(&tenant_id.to_string()),
        quote_cypher(&session_id.to_string()),
        quote_cypher(&entity_id.to_string()),
    )
}

fn build_folded_into_merge_query(
    tenant_id: Uuid,
    session_id: Uuid,
    source_fold_id: Uuid,
    target_fold_id: Uuid,
) -> String {
    let tenant = quote_cypher(&tenant_id.to_string());
    let session = quote_cypher(&session_id.to_string());
    let source = quote_cypher(&source_fold_id.to_string());
    let target = quote_cypher(&target_fold_id.to_string());
    let created_at = quote_cypher(&jiff::Timestamp::now().to_string());
    format!(
        "MERGE (a:Fold {{tenant_id: {tenant}, session_id: {session}, fold_id: {source}}})\
         MERGE (b:Fold {{tenant_id: {tenant}, session_id: {session}, fold_id: {target}}})\
         MERGE (a)-[r:FOLDED_INTO {{tenant_id: {tenant}, session_id: {session}, source_fold_id: {source}, target_fold_id: {target}}}]->(b) \
         SET r.created_at = {created_at} RETURN r"
    )
}

fn build_mentioned_in_merge_query(
    tenant_id: Uuid,
    session_id: Uuid,
    entity_id: Uuid,
    fold_id: Uuid,
) -> String {
    let tenant = quote_cypher(&tenant_id.to_string());
    let session = quote_cypher(&session_id.to_string());
    let entity = quote_cypher(&entity_id.to_string());
    let fold = quote_cypher(&fold_id.to_string());
    let created_at = quote_cypher(&jiff::Timestamp::now().to_string());
    format!(
        "MERGE (e:Entity {{tenant_id: {tenant}, session_id: {session}, entity_id: {entity}}})\
         MERGE (f:Fold {{tenant_id: {tenant}, session_id: {session}, fold_id: {fold}}})\
         MERGE (e)-[r:MENTIONED_IN {{tenant_id: {tenant}, session_id: {session}, entity_id: {entity}, fold_id: {fold}}}]->(f) \
         SET r.created_at = {created_at} RETURN r"
    )
}

fn build_co_occurs_merge_query(
    tenant_id: Uuid,
    session_id: Uuid,
    entity_a: Uuid,
    entity_b: Uuid,
    strength: f32,
) -> String {
    let now = jiff::Timestamp::now().to_string();
    format!(
        "MERGE (a:Entity {{tenant_id: {}, session_id: {}, entity_id: {}}})\
         MERGE (b:Entity {{tenant_id: {}, session_id: {}, entity_id: {}}})\
         MERGE (a)-[r:CO_OCCURS_WITH {{tenant_id: {}, session_id: {}, entity_a: {}, entity_b: {}}}]->(b) \
         SET r.strength = {}, r.created_at = {}, r.first_seen = {}, r.last_reinforced = {} RETURN r",
        quote_cypher(&tenant_id.to_string()),
        quote_cypher(&session_id.to_string()),
        quote_cypher(&entity_a.to_string()),
        quote_cypher(&tenant_id.to_string()),
        quote_cypher(&session_id.to_string()),
        quote_cypher(&entity_b.to_string()),
        quote_cypher(&tenant_id.to_string()),
        quote_cypher(&session_id.to_string()),
        quote_cypher(&entity_a.to_string()),
        quote_cypher(&entity_b.to_string()),
        strength,
        quote_cypher(&now),
        quote_cypher(&now),
        quote_cypher(&now),
    )
}

fn build_co_occurs_decay_update_query(
    tenant_id: Uuid,
    entity_a: Uuid,
    entity_b: Uuid,
    strength: f32,
    decayed_at: jiff::Timestamp,
) -> String {
    // IMPORTANT: update by the CO_OCCURS_WITH edge identity properties.
    // Ferrosa's graph storage exposes persisted co-occurrence identity on the
    // relationship (`entity_a`, `entity_b`); matching only endpoint
    // `entity_id`s has repeatedly been reverted into a no-op against live data.
    format!(
        "MATCH (a:Entity)\
         -[r:CO_OCCURS_WITH {{tenant_id: {}, entity_a: {}, entity_b: {}}}]->\
         (b:Entity) \
         SET r.strength = {}, r.last_decayed = {}",
        quote_cypher(&tenant_id.to_string()),
        quote_cypher(&entity_a.to_string()),
        quote_cypher(&entity_b.to_string()),
        strength,
        quote_cypher(&decayed_at.to_string()),
    )
}

fn build_co_occurs_delete_query(tenant_id: Uuid, entity_a: Uuid, entity_b: Uuid) -> String {
    // Keep this paired with build_co_occurs_decay_update_query; do not
    // simplify it to node-only entity_id predicates.
    format!(
        "MATCH (a:Entity)\
         -[r:CO_OCCURS_WITH {{tenant_id: {}, entity_a: {}, entity_b: {}}}]->\
         (b:Entity) \
         DELETE r",
        quote_cypher(&tenant_id.to_string()),
        quote_cypher(&entity_a.to_string()),
        quote_cypher(&entity_b.to_string()),
    )
}

/// Delete one `SUPERSEDES` by the identity the edge table persists
/// (`new_event_id`, `old_event_id`).
fn build_supersedes_delete_query(
    tenant_id: Uuid,
    new_event_id: Uuid,
    old_event_id: Uuid,
) -> String {
    format!(
        "MATCH (n:Fact)\
         -[r:SUPERSEDES {{tenant_id: {}, new_event_id: {}, old_event_id: {}}}]->\
         (o:Fact) \
         DELETE r",
        quote_cypher(&tenant_id.to_string()),
        quote_cypher(&new_event_id.to_string()),
        quote_cypher(&old_event_id.to_string()),
    )
}

fn build_supersedes_merge_query(
    tenant_id: Uuid,
    entity_id: Uuid,
    new_event_id: Uuid,
    old_event_id: Uuid,
) -> String {
    let tenant = quote_cypher(&tenant_id.to_string());
    let entity = quote_cypher(&entity_id.to_string());
    let new_event = quote_cypher(&new_event_id.to_string());
    let old_event = quote_cypher(&old_event_id.to_string());
    let created_at = quote_cypher(&jiff::Timestamp::now().to_string());
    format!(
        "MATCH (n:Fact {{tenant_id: {tenant}, entity_id: {entity}, event_id: {new_event}}}), \
         (o:Fact {{tenant_id: {tenant}, entity_id: {entity}, event_id: {old_event}}})\
         MERGE (n)-[r:SUPERSEDES {{tenant_id: {tenant}, entity_id: {entity}, new_event_id: {new_event}, old_event_id: {old_event}}}]->(o) \
         SET r.created_at = {created_at} RETURN r"
    )
}

fn base64_encode(input: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len() * 4 / 3 + 4);
    for chunk in input.as_bytes().chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // These CA tests use local files and built requests only; no sockets or cluster.
    mod graph_ca {
        use super::*;

        fn graph_config() -> GraphConfig {
            GraphConfig {
                http_url: "https://graph.invalid:17474".into(),
                username: "eval-user".into(),
                password: "eval-secret".into(),
                keyspace: "eval_keyspace".into(),
            }
        }

        fn ca_file() -> tempfile::NamedTempFile {
            let mut params =
                rcgen::CertificateParams::new(vec!["eval-root.invalid".into()]).expect("CA params");
            params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            let key = rcgen::KeyPair::generate().expect("CA key");
            let ca = params.self_signed(&key).expect("CA certificate");
            let file = tempfile::NamedTempFile::new().expect("local CA file");
            std::fs::write(file.path(), ca.pem()).expect("write local CA");
            file
        }

        fn assert_query_semantics(graph: &GraphClient) {
            let request = graph
                .query_request("RETURN 1")
                .build()
                .expect("query request");
            assert_eq!(request.method(), reqwest::Method::POST);
            assert_eq!(
                request.url().as_str(),
                "https://graph.invalid:17474/graph/query"
            );
            assert_eq!(
                request.headers()["Authorization"],
                "Basic ZXZhbC11c2VyOmV2YWwtc2VjcmV0"
            );
            let body: serde_json::Value = serde_json::from_slice(
                request
                    .body()
                    .expect("JSON body")
                    .as_bytes()
                    .expect("buffered JSON"),
            )
            .expect("valid JSON");
            assert_eq!(
                body,
                serde_json::json!({"query": "RETURN 1", "keyspace": "eval_keyspace"})
            );
        }

        #[test]
        fn valid_pem_ca_builds_without_io_and_retains_auth_and_keyspace() {
            let ca = ca_file();
            let config = graph_config();
            let graph = GraphClient::from_config_with_ca(&config, ca.path().to_str())
                .expect("valid configured CA builds before graph IO");
            assert_query_semantics(&graph);
        }

        #[tokio::test]
        async fn connection_uses_configured_ca_before_the_injected_health_probe() {
            let ca = ca_file();
            let config = graph_config();
            let mut probed = false;
            let graph =
                GraphClient::connect_with_ca_and_probe(&config, ca.path().to_str(), |request| {
                    probed = true;
                    let request = request.build().expect("health request");
                    assert_eq!(request.method(), reqwest::Method::GET);
                    assert_eq!(
                        request.url().as_str(),
                        "https://graph.invalid:17474/graph/health"
                    );
                    std::future::ready(Ok(()))
                })
                .await
                .expect("configured CA connection with local probe");
            assert!(
                probed,
                "connection performs its health probe after local CA validation"
            );
            assert_query_semantics(&graph);
        }

        #[test]
        fn absent_ca_preserves_existing_constructors_and_request_semantics() {
            let config = graph_config();
            assert_query_semantics(&GraphClient::from_config(&config).expect("legacy constructor"));
            assert_query_semantics(
                &GraphClient::from_config_with_ca(&config, None).expect("no CA"),
            );
        }

        fn assert_sanitized(error: anyhow::Error, path: &str) {
            let message = format!("{error:#}");
            assert!(
                message.contains("graph TLS CA"),
                "specific configuration error: {message}"
            );
            for sensitive in [path, "eval-secret", "PRIVATE-CA-CONTENTS"] {
                assert!(
                    !message.contains(sensitive),
                    "configuration errors must redact secrets: {message}"
                );
            }
        }

        #[tokio::test]
        async fn invalid_and_missing_ca_are_refused_before_connection_io() {
            let dir = tempfile::tempdir().expect("local CA directory");
            let missing = dir.path().join("PRIVATE-CA-CONTENTS-missing.pem");
            let invalid = dir.path().join("invalid.pem");
            let empty = dir.path().join("empty.pem");
            let bad_der = dir.path().join("bad-der.pem");
            std::fs::write(&invalid, "PRIVATE-CA-CONTENTS").unwrap();
            std::fs::write(&empty, "").unwrap();
            std::fs::write(
                &bad_der,
                "-----BEGIN CERTIFICATE-----\nYWJj\n-----END CERTIFICATE-----\n",
            )
            .unwrap();
            // An invalid URL makes it impossible for an accidentally ignored CA
            // to pass this assertion as a generic connection failure.
            let config = GraphConfig {
                http_url: "https://eval-user:eval-secret@invalid graph endpoint".into(),
                ..graph_config()
            };
            for path in [
                &missing,
                &invalid,
                &empty,
                &bad_der,
                &dir.path().to_path_buf(),
            ] {
                let path = path.to_str().unwrap();
                let error = GraphClient::from_config_with_ca(&config, Some(path))
                    .err()
                    .expect("configured bad CA must refuse client construction");
                assert_sanitized(error, path);
                let error = GraphClient::connect_with_ca(&config, Some(path))
                    .await
                    .err()
                    .expect("configured bad CA must fail before health IO");
                assert_sanitized(error, path);
            }
            let error = GraphClient::from_config_with_ca(&config, Some(""))
                .err()
                .expect("explicit empty path is invalid, not absent");
            assert!(error.to_string().contains("graph TLS CA"));
        }

        #[test]
        fn all_mcp_graph_initializers_forward_configured_ca() {
            let main = include_str!("../../ferrosa-memory-mcp/src/main.rs");
            let main = &main[main.find("async fn main()").expect("MCP main")..];
            let main = main.split("#[cfg(test)]").next().unwrap();
            assert!(main.contains("GraphClient::from_config_with_ca("));
            assert!(main.contains("config.graph.tls_ca_path.as_deref()"));
            assert!(!main.contains("GraphClient::from_config("));
            let maintenance =
                include_str!("../../ferrosa-memory-mcp/src/tools/reconcile_dangling_edges.rs");
            assert!(maintenance.contains("GraphClient::connect_with_ca("));
            assert!(maintenance.contains("config.graph.tls_ca_path.as_deref()"));
            assert!(!maintenance.contains("GraphClient::connect("));
        }
    }

    /// A loopback port nothing listens on: bound, then released.
    fn closed_loopback_url() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);
        format!("http://127.0.0.1:{port}")
    }

    fn client_at(url: String) -> GraphClient {
        GraphClient::from_config(&GraphConfig {
            http_url: url,
            ..GraphConfig::default()
        })
        .expect("client builds")
    }

    /// An unreachable engine opens the breaker on the FIRST
    /// refused connection, however fast it failed, and later requests fail
    /// at once with a skip that names the next attempt, without being sent.
    #[tokio::test]
    async fn an_unreachable_engine_is_skipped_until_the_next_probe() {
        let graph = client_at(closed_loopback_url());

        let first = graph
            .execute_mutation("RETURN 1")
            .await
            .expect_err("nothing listens there");
        assert!(
            first.to_string().contains("unreachable"),
            "the first failure names the cause: {first}"
        );

        let second = graph
            .execute_mutation("RETURN 1")
            .await
            .expect_err("still down");
        let message = second.to_string();
        assert!(
            message.contains("skipped") && message.contains("next attempt in"),
            "the second request must not be sent: {message}"
        );
        for phrase in [
            "timed out",
            "not connected",
            "connection refused",
            "transport",
        ] {
            assert!(
                !message.contains(phrase),
                "a skip must not read as CQL connection loss ({phrase}): {message}"
            );
        }
    }

    /// The breaker must not turn a recovered engine into an outage: the
    /// longest a healthy engine can still be refused is the longest probe
    /// interval (or a cancelled probe's abandonment window). The fulltext
    /// guard's 300 s cap would refuse graph writes for up to five minutes
    /// after recovery.
    #[test]
    fn a_recovered_engine_is_refused_for_at_most_thirty_seconds() {
        let graph = client_at("http://127.0.0.1:1".into());
        assert!(
            graph.breaker.worst_case_refusal_after_recovery() <= std::time::Duration::from_secs(30),
            "worst case {:?}",
            graph.breaker.worst_case_refusal_after_recovery()
        );
        assert_eq!(graph.breaker.cooldown_base(), GRAPH_PROBE_INTERVAL_BASE);
        assert_eq!(GRAPH_PROBE_INTERVAL_BASE, std::time::Duration::from_secs(5));
        assert_eq!(graph.breaker.cooldown_max(), GRAPH_PROBE_INTERVAL_MAX);
        assert_eq!(GRAPH_PROBE_INTERVAL_MAX, std::time::Duration::from_secs(30));
    }

    /// The outage is reported once, with the probe intervals the operator
    /// will see: first probe in 5 s, never more than 30 s apart.
    #[tokio::test]
    async fn an_unreachable_engine_is_warned_once_with_its_probe_intervals() {
        let graph = client_at(closed_loopback_url());
        let (log, _guard) = crate::test_log::capture();
        for _ in 0..3 {
            graph.execute_mutation("RETURN 1").await.expect_err("down");
        }
        let opened = log.at("WARN", "graph engine is not answering");
        assert_eq!(opened.len(), 1, "{:?}", log.lines());
        assert!(
            opened[0].contains("first_probe_in_s=5")
                && opened[0].contains("max_probe_interval_s=30"),
            "{}",
            opened[0]
        );
    }

    /// Serve one canned graph answer per connection on `listener`, forever.
    async fn serve_graph_answers(listener: tokio::net::TcpListener) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                // Read the headers, then the declared body, so the client is
                // never answered before it has finished sending.
                loop {
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    request.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&request);
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text[..end]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                let body = r#"{"rows":[[1]]}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write canned answer");
            });
        }
    }

    /// Half-open: once the engine answers again, the first call after the
    /// probe interval is the probe, it succeeds, and the breaker closes.
    #[tokio::test]
    async fn a_recovered_engine_is_answered_after_one_probe_interval() {
        let url = closed_loopback_url();
        let port: u16 = url.rsplit(':').next().unwrap().parse().unwrap();
        let interval = std::time::Duration::from_millis(100);
        let mut graph = client_at(url);
        graph.breaker = crate::fulltext_guard::FulltextBreaker::with_cooldown(interval, interval);

        graph.execute_mutation("RETURN 1").await.expect_err("down");
        let skipped = graph.execute_mutation("RETURN 1").await.expect_err("open");
        assert!(skipped.to_string().contains("skipped"), "{skipped}");

        // The engine comes back on the same address.
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .expect("rebind the engine's port");
        tokio::spawn(serve_graph_answers(listener));
        tokio::time::sleep(interval * 2).await;

        graph
            .execute_mutation("RETURN 1")
            .await
            .expect("the probe reaches the recovered engine");
        graph
            .execute_mutation("RETURN 1")
            .await
            .expect("closed after the probe: no further skip");
    }

    #[test]
    fn base64_encode_works() {
        assert_eq!(
            base64_encode("cassandra:cassandra"),
            "Y2Fzc2FuZHJhOmNhc3NhbmRyYQ=="
        );
    }

    #[test]
    fn cycle_query_names_dst_and_src_in_correct_direction() {
        // Adding src -> dst cycles iff a path already exists from dst back
        // to src. The query must traverse FROM dst TO src, not the other
        // way around — a classic off-by-direction bug that would silently
        // pass every cycle attempt.
        let src = Uuid::from_u128(0x1);
        let dst = Uuid::from_u128(0x2);
        let q = build_cycle_query(src, dst, "PARENT_TAG");
        // The dst binding must appear BEFORE the src binding in the path.
        let dst_pos = q.find(&dst.to_string()).expect("dst must appear");
        let src_pos = q.find(&src.to_string()).expect("src must appear");
        assert!(
            dst_pos < src_pos,
            "dst must be the starting node of the path traversal, got: {q}"
        );
        assert!(q.contains("would_cycle"));
    }

    #[test]
    fn cycle_query_traverses_typed_edge_label_with_edge_type_property_filter() {
        // The typed_edges table carries a single graph.label=TYPED_EDGE, with
        // the edge_type column exposed as a relationship property. Traversing
        // `[:PARENT_TAG*...]` as if PARENT_TAG were its own label errors out
        // with "no table with graph.label 'PARENT_TAG'". Traverse TYPED_EDGE
        // filtered by `{edge_type: '<type>'}` instead.
        let src = Uuid::from_u128(0x1);
        let dst = Uuid::from_u128(0x2);
        for edge_type in ["PARENT_TAG", "TAGGED_AS", "REQUIRES"] {
            let q = build_cycle_query(src, dst, edge_type);
            assert!(
                q.contains("[:TYPED_EDGE") || q.contains(":TYPED_EDGE*"),
                "query must traverse the TYPED_EDGE label, got: {q}"
            );
            assert!(
                q.contains("(dst:Entity") && q.contains("(src:Entity"),
                "anchor + target must carry :Entity label so the planner can resolve them, got: {q}"
            );
            assert!(
                !q.contains(&format!("[:{edge_type}")),
                "query must not use `{edge_type}` as a graph label, got: {q}"
            );
            assert!(
                q.contains(&format!("edge_type: '{edge_type}'")),
                "query must filter relationships by edge_type property, got: {q}"
            );
            assert!(q.contains("*1..32"), "var-length must be preserved: {q}");
        }
    }

    #[test]
    fn cycle_query_sanitizes_edge_type_injection() {
        // Prevent a caller from injecting Cypher via edge_type. The sanitizer
        // stops at the first unsafe char — everything after the first `'`,
        // `;`, space, `/`, etc. is dropped.
        let src = Uuid::from_u128(0x1);
        let dst = Uuid::from_u128(0x2);
        let q = build_cycle_query(src, dst, "DROP'; MATCH (n) DETACH DELETE n; //");
        // Injection markers must never reach the query.
        assert!(!q.contains("';"), "quote+semicolon must be stripped: {q}");
        assert!(!q.contains("DELETE"), "DELETE must be stripped: {q}");
        assert!(!q.contains("//"), "comment marker must be stripped: {q}");
        assert!(
            !q.contains(" MATCH (n)"),
            "nested MATCH must be stripped: {q}"
        );
        // Only the benign prefix ("DROP") survives as the edge_type literal
        // inside the relationship property filter.
        assert!(
            q.contains("edge_type: 'DROP'"),
            "sanitized prefix must land in edge_type filter: {q}"
        );
    }

    #[test]
    fn cycle_query_accepts_underscore_edge_types() {
        let src = Uuid::from_u128(0x1);
        let dst = Uuid::from_u128(0x2);
        let q = build_cycle_query(src, dst, "TAGGED_AS");
        assert!(q.contains("edge_type: 'TAGGED_AS'"));
    }

    #[test]
    fn graph_error_classifier_distinguishes_missing_schema_from_other_errors() {
        // Missing typed_edges schema / label → points operators at migrations.
        for msg in [
            "no table with graph.label 'TYPED_EDGE'",
            "Unknown label: TYPED_EDGE",
            "table typed_edges not found",
            "relation does not exist",
        ] {
            assert!(
                super::graph_error_is_missing_schema(msg),
                "should classify as missing-schema: {msg}"
            );
        }
        // Real query errors that are NOT a missing-schema condition → keep the
        // generic message (don't misdirect to migrations).
        for msg in [
            "syntax error near 'MATCH'",
            "parameter binding failed",
            "transaction conflict",
        ] {
            assert!(
                !super::graph_error_is_missing_schema(msg),
                "should NOT classify as missing-schema: {msg}"
            );
        }
    }

    #[test]
    fn extract_string_column_from_response() {
        let resp = CypherResponse {
            _columns: vec!["id".into()],
            rows: vec![
                vec![serde_json::json!("abc")],
                vec![serde_json::json!("def")],
            ],
            error: None,
        };
        assert_eq!(extract_string_column(&resp), vec!["abc", "def"]);
    }

    #[test]
    fn typed_edge_merge_query_uses_public_graph_labels_and_edge_properties() {
        let tenant_id = Uuid::from_u128(0x1);
        let session_id = Uuid::from_u128(0x2);
        let src_id = Uuid::from_u128(0x3);
        let dst_id = Uuid::from_u128(0x4);
        let global = Uuid::from_u128(0x9);
        let query = build_typed_edge_merge_query(
            tenant_id,
            session_id,
            EdgeEnd {
                session_id,
                entity_id: src_id,
            },
            "related",
            EdgeEnd {
                session_id: global,
                entity_id: dst_id,
            },
            0.75,
            Some("probe"),
        );
        assert!(query.contains("MERGE (a:Entity"));
        assert!(query.contains("-[r:TYPED_EDGE"));
        assert!(query.contains("edge_type: 'related'"));
        assert!(query.contains("r.weight = 0.75"));
        assert!(query.contains("r.metadata = 'probe'"));
        assert!(query.contains(
            "[r:TYPED_EDGE {tenant_id: '00000000-0000-0000-0000-000000000001', session_id: '00000000-0000-0000-0000-000000000002', edge_type: 'related'}]"
        ));
        // Each end by its own key: a MERGE under the edge's session would write a
        // second row for an entity stored elsewhere.
        assert!(query.contains(
            "(b:Entity {tenant_id: '00000000-0000-0000-0000-000000000001', session_id: '00000000-0000-0000-0000-000000000009', entity_id: '00000000-0000-0000-0000-000000000004'})"
        ));
        assert!(
            query.contains("r.created_at = "),
            "typed edge writes must populate created_at at the source: {query}"
        );
    }

    #[test]
    fn typed_edge_delete_query_uses_public_graph_labels_without_return_clause() {
        let tenant_id = Uuid::from_u128(0x1);
        let session_id = Uuid::from_u128(0x2);
        let src_id = Uuid::from_u128(0x3);
        let dst_id = Uuid::from_u128(0x4);
        let src = EdgeEnd {
            session_id: Uuid::from_u128(0x9),
            entity_id: src_id,
        };
        let query = build_typed_edge_delete_query(tenant_id, session_id, src, "related", dst_id);
        assert_eq!(
            query,
            "MATCH (a:Entity {tenant_id: '00000000-0000-0000-0000-000000000001', \
             session_id: '00000000-0000-0000-0000-000000000009', \
             entity_id: '00000000-0000-0000-0000-000000000003'})\
             -[r:TYPED_EDGE {tenant_id: '00000000-0000-0000-0000-000000000001', \
             session_id: '00000000-0000-0000-0000-000000000002', edge_type: 'related', \
             dst_id: '00000000-0000-0000-0000-000000000004'}]->(b:Entity) DELETE r"
        );
    }

    #[test]
    fn supersedes_delete_matches_the_persisted_edge_identity() {
        let t = Uuid::from_u128(0x1);
        let (a, b) = (Uuid::from_u128(0x2), Uuid::from_u128(0x3));
        let supersedes = build_supersedes_delete_query(t, a, b);
        assert_eq!(
            supersedes,
            "MATCH (n:Fact)-[r:SUPERSEDES {tenant_id: '00000000-0000-0000-0000-000000000001', \
             new_event_id: '00000000-0000-0000-0000-000000000002', \
             old_event_id: '00000000-0000-0000-0000-000000000003'}]->(o:Fact) DELETE r"
        );
    }

    #[test]
    fn a_retract_marks_one_column_per_endpoint_and_a_restore_removes_it() {
        let (t, s, e) = (
            Uuid::from_u128(0x1),
            Uuid::from_u128(0x2),
            Uuid::from_u128(0x3),
        );
        let f = Uuid::from_u128(0xf);
        let marks = build_entity_edge_mark_queries(t, s, e, Some(f));
        let unmarks = build_entity_edge_mark_queries(t, s, e, None);
        let columns = [
            "src_retracted_by",
            "dst_retracted_by",
            "retracted_by",
            "a_retracted_by",
            "b_retracted_by",
        ];
        assert_eq!(marks.len(), columns.len());
        assert_eq!(unmarks.len(), columns.len());
        let entity = "entity_id: '00000000-0000-0000-0000-000000000003'";
        for (i, column) in columns.iter().enumerate() {
            assert!(
                marks[i].ends_with(&format!(
                    "SET r.{column} = '00000000-0000-0000-0000-00000000000f'"
                )),
                "{}",
                marks[i]
            );
            assert!(
                unmarks[i].ends_with(&format!("REMOVE r.{column}")),
                "{}",
                unmarks[i]
            );
            assert!(!marks[i].contains("DELETE"), "{}", marks[i]);
        }
        // Outbound typed edges match the entity as source, inbound as target.
        let (out, inb) = (&marks[0], &marks[1]);
        assert!(out.find(entity).unwrap() < out.find("TYPED_EDGE").unwrap());
        assert!(inb.find(entity).unwrap() > inb.find("TYPED_EDGE").unwrap());
        assert!(marks[3].contains("entity_a: '00000000-0000-0000-0000-000000000003'"));
        assert!(marks[4].contains("entity_b: '00000000-0000-0000-0000-000000000003'"));

        let supersedes = build_supersedes_mark_query(t, e, Some(f));
        assert_eq!(
            supersedes,
            "MATCH (n:Fact)-[r:SUPERSEDES {tenant_id: '00000000-0000-0000-0000-000000000001', \
             entity_id: '00000000-0000-0000-0000-000000000003'}]->(o:Fact) \
             SET r.retracted_by = '00000000-0000-0000-0000-00000000000f'"
        );
        assert!(build_supersedes_mark_query(t, e, None).ends_with("REMOVE r.retracted_by"));
    }

    #[test]
    fn entity_node_detach_query_matches_entity_and_detach_deletes() {
        let tenant_id = Uuid::from_u128(0x1);
        let session_id = Uuid::from_u128(0x2);
        let entity_id = Uuid::from_u128(0x3);
        let query = build_entity_node_detach_query(tenant_id, session_id, entity_id);
        assert!(query.contains("MATCH (n:Entity"));
        assert!(query.contains("DETACH DELETE n"));
        // Must match by the SAME scoped identity used to MERGE Entity nodes.
        assert!(query.contains("tenant_id: '00000000-0000-0000-0000-000000000001'"));
        assert!(query.contains("session_id: '00000000-0000-0000-0000-000000000002'"));
        assert!(query.contains("entity_id: '00000000-0000-0000-0000-000000000003'"));
        // No stray RETURN on a delete.
        assert!(!query.contains("RETURN"));
    }

    #[test]
    fn entity_node_detach_query_escapes_id_injection() {
        // The ids are stringified UUIDs in production, but the builder must not
        // permit a crafted id to break out of the literal and inject a second
        // Cypher clause. quote_cypher escapes backslash and single-quote, so an
        // injected `'; ... //` payload stays *inside* the quoted literal: the
        // closing quote is rendered as `\'`, never a bare `'` that would end the
        // string literal and start a new statement.
        let payload = "x'; MATCH (m) DETACH DELETE m; //";
        let query = build_entity_node_detach_query_raw(payload);
        // The single quote in the payload must be backslash-escaped, so the
        // hostile clause never escapes the string literal.
        assert!(
            query.contains("'x\\'; MATCH (m) DETACH DELETE m; //'"),
            "the entire payload must stay inside one escaped literal: {query}"
        );
        // There must be exactly one DETACH DELETE — the real one — not a second
        // statement smuggled in via the payload breaking out of the literal.
        // (The injected `DETACH DELETE m` text is present but quoted/inert.)
        assert!(
            query.ends_with("DETACH DELETE n"),
            "query must end with the single real DETACH DELETE n: {query}"
        );
        // The nil-uuid (normal) path still produces a well-formed query.
        let nil_q = build_entity_node_detach_query(Uuid::nil(), Uuid::nil(), Uuid::nil());
        assert!(nil_q.contains("DETACH DELETE n"));
    }

    /// Test-only helper: build a detach query where the entity_id is an
    /// arbitrary string (not a parsed UUID), so we can assert escaping of a
    /// hostile literal the same way the cycle/edge injection tests do.
    fn build_entity_node_detach_query_raw(entity_id: &str) -> String {
        format!(
            "MATCH (n:Entity {{tenant_id: {}, session_id: {}, entity_id: {}}}) \
             DETACH DELETE n",
            quote_cypher("00000000-0000-0000-0000-000000000000"),
            quote_cypher("00000000-0000-0000-0000-000000000000"),
            quote_cypher(entity_id),
        )
    }

    #[test]
    fn specialized_edge_merge_queries_target_public_labels() {
        let tenant_id = Uuid::from_u128(0x1);
        let session_id = Uuid::from_u128(0x2);
        let source = Uuid::from_u128(0x3);
        let target = Uuid::from_u128(0x4);
        let folded = build_folded_into_merge_query(tenant_id, session_id, source, target);
        let mentioned = build_mentioned_in_merge_query(tenant_id, session_id, source, target);
        let co_occurs = build_co_occurs_merge_query(tenant_id, session_id, source, target, 0.5);
        let supersedes = build_supersedes_merge_query(tenant_id, source, source, target);
        assert!(folded.contains(":FOLDED_INTO"));
        for (query, labels) in [
            (&folded, ["a:Fold", "b:Fold"]),
            (&mentioned, ["e:Entity", "f:Fold"]),
        ] {
            for label in labels {
                assert!(
                    query.contains(&format!("MERGE ({label} {{tenant_id: ")),
                    "complete scoped vertex identity: {query}"
                );
            }
            assert!(
                query.matches("session_id: ").count() >= 3,
                "both vertices and the edge need session identity: {query}"
            );
        }

        assert!(mentioned.contains(":MENTIONED_IN"));
        assert!(co_occurs.contains(":CO_OCCURS_WITH"));
        assert!(
            co_occurs.contains("MERGE (a:Entity {tenant_id: "),
            "Entity MERGE must include scoped key columns: {co_occurs}"
        );
        assert!(
            co_occurs.contains("session_id: "),
            "Entity/relationship MERGE must include session scope: {co_occurs}"
        );
        assert!(
            co_occurs.contains("-[r:CO_OCCURS_WITH {tenant_id: "),
            "Relationship MERGE must include scoped key columns: {co_occurs}"
        );
        assert!(
            co_occurs.contains("entity_a: '00000000-0000-0000-0000-000000000003'"),
            "Relationship MERGE must include graph source identity: {co_occurs}"
        );
        assert!(
            co_occurs.contains("entity_b: '00000000-0000-0000-0000-000000000004'"),
            "Relationship MERGE must include graph target identity: {co_occurs}"
        );
        assert!(co_occurs.contains("r.strength = 0.5"));
        assert!(
            co_occurs.contains("r.created_at = "),
            "co-occurrence writes must populate created_at at the source: {co_occurs}"
        );
        assert!(co_occurs.contains("r.first_seen = "));
        assert!(co_occurs.contains("r.last_reinforced = "));
        assert!(supersedes.contains(":SUPERSEDES"));
        assert!(supersedes.starts_with("MATCH (n:Fact {tenant_id: "));
        assert!(supersedes.contains("(o:Fact {tenant_id: "));
        assert!(!supersedes.contains("MERGE (n:Fact"));
        assert!(supersedes.contains("new_event_id: "));
        assert!(supersedes.contains("old_event_id: "));
    }

    #[test]
    fn co_occurs_update_and_delete_match_edge_identity_properties() {
        let tenant_id = Uuid::from_u128(0x1);
        let entity_a = Uuid::from_u128(0x2);
        let entity_b = Uuid::from_u128(0x3);

        let decayed_at = "2026-10-30T00:00:00Z".parse::<jiff::Timestamp>().unwrap();
        let update =
            build_co_occurs_decay_update_query(tenant_id, entity_a, entity_b, 0.25, decayed_at);
        assert!(
            update.contains("r.last_decayed = '2026-10-30T00:00:00Z'"),
            "a decay must record when it decayed, or the next one re-applies it: {update}"
        );
        let delete = build_co_occurs_delete_query(tenant_id, entity_a, entity_b);

        for query in [&update, &delete] {
            assert!(
                query.contains("MATCH (a:Entity)"),
                "must keep public Entity labels: {query}"
            );
            assert!(
                query.contains("-[r:CO_OCCURS_WITH {tenant_id: "),
                "must match the CO_OCCURS_WITH relationship itself: {query}"
            );
            assert!(
                query.contains("entity_a: '00000000-0000-0000-0000-000000000002'"),
                "must use edge entity_a identity property: {query}"
            );
            assert!(
                query.contains("entity_b: '00000000-0000-0000-0000-000000000003'"),
                "must use edge entity_b identity property: {query}"
            );
            assert!(
                !query.contains("entity_id: '00000000-0000-0000-0000-000000000002'"),
                "do not revert to source-node identity matching for this mutation: {query}"
            );
            assert!(
                !query.contains("entity_id: '00000000-0000-0000-0000-000000000003'"),
                "do not revert to target-node identity matching for this mutation: {query}"
            );
        }

        assert!(update.contains("SET r.strength = 0.25"));
        assert!(delete.contains("DELETE r"));
        assert!(!delete.contains("RETURN"));
    }
}
