// Uses the scylla 0.15 LegacySession API, as every live test in this crate does.
#![allow(deprecated)]
//! Live coverage for `fold_complete` against the migrated schema (t_8a131564).
//!
//! On 0.54.0-nightly every consolidation `fold_complete` failed with
//! `SerializationError: Failed to serialize query arguments (String, String,
//! ...)`: the statement bound Rust types the migrated `trajectory_folds`
//! columns do not accept, so no fold ever completed. `MockStorage` cannot see
//! a bind-type mismatch; only the real driver against the real schema can.
//!
//! Run against the isolated test cluster (never the memory cluster):
//!   scripts/start-test-cluster.sh
//!   FERROSA_TEST_CQL_PORT=19542 cargo nextest run --profile needs_cluster -p ferrosa-memory-core \
//!     --test fold_complete_live

mod needs_cluster {
    use ferrosa_memory_core::config::FerrosaCqlConfig;
    use ferrosa_memory_core::cql_storage::CqlStorage;
    use ferrosa_memory_core::storage::Storage;
    use ferrosa_memory_core::test_cluster::TestClusterConfig;
    use ferrosa_memory_core::types::{FoldEntry, FoldStatus, TenantContext};
    use scylla::SessionBuilder;
    use uuid::Uuid;

    /// The width every `vector<float, N>` column in the migrated schema declares.
    const EMBEDDING_DIMENSIONS: usize = 768;

    fn cluster() -> TestClusterConfig {
        TestClusterConfig::from_env_or_panic()
    }

    /// A fresh keyspace migrated by the production runner, then a `CqlStorage`
    /// on it, which prepares every statement against that schema.
    async fn storage_on_migrated_keyspace(cfg: &TestClusterConfig, keyspace: &str) -> CqlStorage {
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
        CqlStorage::connect(&FerrosaCqlConfig {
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
        .expect("CqlStorage connects to the migrated keyspace")
    }

    #[tokio::test]
    async fn fold_complete_binds_against_the_migrated_schema() {
        let cfg = cluster();
        let storage = storage_on_migrated_keyspace(&cfg, "fold_complete_live").await;
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "stdio".into(),
        };
        let session_id = Uuid::new_v4();
        let fold_id = Uuid::new_v4();
        storage
            .fold_put(
                &ctx,
                &FoldEntry {
                    session_id,
                    fold_id,
                    tenant_id: ctx.tenant_id,
                    depth: 0,
                    parent_fold_id: None,
                    raw_trajectory: "a trajectory long enough to fold".into(),
                    fold_summary: None,
                    fold_embedding: None,
                    token_count: 6,
                    compression_ratio: None,
                    status: FoldStatus::Active,
                    created_at: jiff::Timestamp::now(),
                    folded_at: None,
                },
            )
            .await
            .expect("fold_put");

        let embedding: Vec<f32> = (0..EMBEDDING_DIMENSIONS)
            .map(|i| i as f32 / EMBEDDING_DIMENSIONS as f32)
            .collect();
        storage
            .fold_complete(
                &ctx,
                session_id,
                fold_id,
                "the summary",
                embedding.clone(),
                0.25,
            )
            .await
            .expect("fold_complete must bind against the migrated trajectory_folds schema");

        let fold = storage
            .fold_get(&ctx, session_id, fold_id)
            .await
            .expect("fold_get")
            .expect("the fold exists");
        assert!(
            matches!(fold.status, FoldStatus::Folded),
            "{:?}",
            fold.status
        );
        assert_eq!(fold.fold_summary.as_deref(), Some("the summary"));
        // 0.25 is exact in f32, so the narrowing to the `float` column is lossless here.
        assert_eq!(fold.compression_ratio, Some(0.25));
        assert!(fold.folded_at.is_some(), "folded_at is set");
        assert_eq!(fold.fold_embedding.as_deref(), Some(embedding.as_slice()));
    }
}
