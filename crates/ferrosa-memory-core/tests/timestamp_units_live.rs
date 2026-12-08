// Uses the scylla 0.15 LegacySession API, as every live test in this crate does.
#![allow(deprecated)]
//! Timestamp columns hold epoch MILLISECONDS after a write (t_35925d6d).
//!
//! The backup has never completed clean: its Python driver cannot decode
//! co_occurs_with.{created_at,first_seen,last_reinforced},
//! context_segments.{start_time,end_time,created_at} and
//! entity_warmth.{last_accessed_at,updated_at} ("date value out of range",
//! i.e. past year 9999 in ms). The first suspect was a writer storing µs or ns
//! where CQL wants ms. These tests rule that out: each writes through the
//! production path and reads the column back RAW, as the i64 the server
//! stores. The out-of-range cells on the memory cluster turned out to be
//! misframed rows whose KEYS are shifted bytes too — a ferrosa storage bug
//! (t_78c7f689), not a unit error here. These stay as the guard that no writer
//! regresses into one.
//!
//! Run against the isolated test cluster (never the memory cluster):
//!   scripts/start-test-cluster.sh
//!   export $(scripts/start-test-cluster.sh --env)
//!   cargo nextest run --profile needs_cluster -p ferrosa-memory-core --test timestamp_units_live

mod needs_cluster {
    use ferrosa_memory_core::config::FerrosaCqlConfig;
    use ferrosa_memory_core::context_segment::ContextSegment;
    use ferrosa_memory_core::cql_storage::CqlStorage;
    use ferrosa_memory_core::graph::{GraphClient, GraphConfig};
    use ferrosa_memory_core::storage::Storage;
    use ferrosa_memory_core::test_cluster::TestClusterConfig;
    use ferrosa_memory_core::types::{DecayZone, TenantContext, WarmthEntry};
    use scylla::frame::response::result::CqlValue;
    use scylla::{LegacySession, SessionBuilder};
    use uuid::Uuid;

    /// A stored value this far from the write's wall clock is not milliseconds.
    const ONE_DAY_MS: i64 = 86_400_000;

    fn cluster() -> TestClusterConfig {
        TestClusterConfig::from_env_or_panic()
    }

    async fn migrated(cfg: &TestClusterConfig, keyspace: &str) -> (LegacySession, CqlStorage) {
        let session = SessionBuilder::new()
            .known_node(cfg.contact_point())
            .build_legacy()
            .await
            .expect("connect to the test cluster");
        session
            .query_unpaged(format!("DROP KEYSPACE IF EXISTS {keyspace}"), ())
            .await
            .expect("drop a leftover test keyspace");
        ferrosa_memory_core::migration::run_migrations(&session, keyspace)
            .await
            .expect("every migration applies to a fresh keyspace");
        let storage = CqlStorage::connect(&FerrosaCqlConfig {
            tls_ca_path: None,
            tls_skip_hostname_verify: false,
            contact_points: vec![cfg.contact_point()],
            keyspace: keyspace.to_owned(),
            replication_factor: 1,
            consistency: "ONE".into(),
            username: "ferrosa_user".into(),
            password: "ferrosa_user".into(),
            admin_username: None,
            admin_password: None,
            auth_enabled: None,
        })
        .await
        .expect("CqlStorage connects to the migrated keyspace");
        (session, storage)
    }

    /// The raw epoch values of `columns` in the single row `select` returns.
    async fn raw_timestamps(
        session: &LegacySession,
        select: String,
        values: impl scylla::serialize::row::SerializeRow,
        columns: usize,
    ) -> Vec<i64> {
        let result = session
            .query_unpaged(select.as_str(), values)
            .await
            .unwrap_or_else(|e| panic!("{select}: {e}"));
        let rows = result.rows.expect("a SELECT returns rows");
        assert_eq!(rows.len(), 1, "{select} must return the one row written");
        let row = &rows[0];
        (0..columns)
            .map(|i| match &row.columns[i] {
                Some(CqlValue::Timestamp(ts)) => ts.0,
                other => panic!("{select} column {i}: expected a timestamp, got {other:?}"),
            })
            .collect()
    }

    fn assert_millis_near(label: &str, values: &[i64], written_at_ms: i64) {
        for (i, v) in values.iter().enumerate() {
            assert!(
                (v - written_at_ms).abs() < ONE_DAY_MS,
                "{label} column {i} stored {v}, but the write happened at {written_at_ms} ms: \
                 the stored value is not epoch milliseconds (x{:.0})",
                *v as f64 / written_at_ms as f64
            );
        }
    }

    fn ctx() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "stdio".into(),
        }
    }

    #[tokio::test]
    async fn entity_warmth_timestamps_are_stored_as_milliseconds() {
        let cfg = cluster();
        let ks = "ts_units_warmth";
        let (session, storage) = migrated(&cfg, ks).await;
        let ctx = ctx();
        let entity_id = Uuid::new_v4();
        let now = jiff::Timestamp::now();
        storage
            .warmth_put(
                &ctx,
                &WarmthEntry {
                    tenant_id: ctx.tenant_id,
                    entity_id,
                    session_id: Uuid::new_v4(),
                    warmth: 1.0,
                    pagerank: 0.0,
                    reputation: 0.0,
                    last_accessed_at: now,
                    access_count: 1,
                    decay_zone: DecayZone::Knowledge,
                    updated_at: now,
                    decayed_at: None,
                },
            )
            .await
            .expect("warmth_put");
        let raw = raw_timestamps(
            &session,
            format!(
                "SELECT last_accessed_at, updated_at FROM {ks}.entity_warmth \
                 WHERE tenant_id = ? AND entity_id = ?"
            ),
            (ctx.tenant_id, entity_id),
            2,
        )
        .await;
        assert_millis_near("entity_warmth", &raw, now.timestamp_millis());
    }

    #[tokio::test]
    async fn context_segment_timestamps_are_stored_as_milliseconds() {
        let cfg = cluster();
        let ks = "ts_units_segments";
        let (session, storage) = migrated(&cfg, ks).await;
        let ctx = ctx();
        let session_id = Uuid::new_v4();
        let segment_id = Uuid::new_v4();
        let now = jiff::Timestamp::now();
        storage
            .context_segment_put(
                &ctx,
                &ContextSegment {
                    tenant_id: ctx.tenant_id,
                    session_id,
                    segment_id,
                    source_session: session_id,
                    source_fold_id: None,
                    conversation_id: "ts-units".into(),
                    segment_index: 0,
                    start_turn: 0,
                    end_turn: 1,
                    start_time: Some(now),
                    end_time: Some(now),
                    segment_text: "a segment".into(),
                    segment_summary: None,
                    bm25_text: "segment".into(),
                    segment_embedding: None,
                    token_count: 2,
                    content_hash: format!("sha256:{segment_id}"),
                    prev_segment_id: None,
                    next_segment_id: None,
                    created_at: now,
                },
            )
            .await
            .expect("context_segment_put");
        let raw = raw_timestamps(
            &session,
            format!(
                "SELECT start_time, end_time, created_at FROM {ks}.context_segments \
                 WHERE tenant_id = ? AND session_id = ? AND segment_id = ?"
            ),
            (ctx.tenant_id, session_id, segment_id),
            3,
        )
        .await;
        assert_millis_near("context_segments", &raw, now.timestamp_millis());
    }

    #[tokio::test]
    async fn co_occurs_edge_timestamps_are_stored_as_milliseconds() {
        let cfg = cluster();
        let ks = "ts_units_cooccurs";
        let (session, _storage) = migrated(&cfg, ks).await;
        let graph = GraphClient::connect(&GraphConfig {
            http_url: cfg.graph_url.clone(),
            username: "ferrosa_admin".into(),
            password: "ferrosa_admin".into(),
            keyspace: ks.into(),
        })
        .await
        .expect("graph connect");
        let (tenant_id, session_id) = (Uuid::new_v4(), Uuid::new_v4());
        let (entity_a, entity_b) = (Uuid::new_v4(), Uuid::new_v4());
        let now = jiff::Timestamp::now();
        graph
            .put_co_occurs_edge(tenant_id, session_id, entity_a, entity_b, 0.5)
            .await
            .expect("put_co_occurs_edge");
        let raw = raw_timestamps(
            &session,
            format!(
                "SELECT created_at, first_seen, last_reinforced FROM {ks}.co_occurs_with \
                 WHERE tenant_id = ? AND entity_a = ? ALLOW FILTERING"
            ),
            (tenant_id, entity_a),
            3,
        )
        .await;
        assert_millis_near("co_occurs_with", &raw, now.timestamp_millis());
    }
}
