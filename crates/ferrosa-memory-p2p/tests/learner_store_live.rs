//! The learner pack apply store against a real Ferrosa node (migration 077).
//!
//! The unit tests run the store over `MockStorage`, which cannot show what
//! Ferrosa does with the two LWT shapes the flip uses: `INSERT ... IF NOT
//! EXISTS` for a pack's first apply and `UPDATE ... IF applied_version = ?`
//! after it. This checks that both refuse a stale writer and report it in
//! `[applied]`, that the applied pack reads back whole through the pointer
//! (several chunk rows), and that recovery removes dead staging.
//!
//! Run against the isolated test cluster (never the memory cluster):
//!   scripts/start-test-cluster.sh
//!   FERROSA_TEST_CQL_PORT=19542 cargo nextest run --profile needs_cluster \
//!     -p ferrosa-memory-sync --test learner_store_live

mod needs_cluster {
    use std::sync::Arc;

    use ferrosa_memory_core::config::FerrosaCqlConfig;
    use ferrosa_memory_core::cql_storage::{CqlStorage, connect_ddl_session};
    use ferrosa_memory_core::learner_pack::LearnerPackPointer;
    use ferrosa_memory_core::storage::Storage;
    use ferrosa_memory_core::test_cluster::TestClusterConfig;
    use ferrosa_memory_core::types::{EntityEntry, TenantContext};
    use ferrosa_memory_p2p::learner_ingest::{
        IngestError, PackApplyStore, StagedPack, apply_staged,
    };
    use ferrosa_memory_p2p::learner_store::StoragePackApplyStore;
    use uuid::Uuid;

    fn cluster() -> TestClusterConfig {
        TestClusterConfig::from_env_or_panic()
    }

    /// A keyspace no earlier run used, migrated by the production runner through
    /// the production DDL session, then a `CqlStorage` on it.
    async fn storage(cfg: &TestClusterConfig, prefix: &str) -> Arc<CqlStorage> {
        // 16 hex digits keeps the name inside CQL's 48-character limit.
        let keyspace = format!("{prefix}_{}", &Uuid::new_v4().simple().to_string()[..16]);
        let config = FerrosaCqlConfig {
            tls_ca_path: None,
            tls_skip_hostname_verify: false,
            contact_points: vec![cfg.contact_point()],
            keyspace: keyspace.clone(),
            replication_factor: 1,
            consistency: "ONE".into(),
            username: "ferrosa_user".into(),
            password: "ferrosa_user".into(),
            admin_username: None,
            admin_password: None,
            auth_enabled: None,
        };
        let ddl = connect_ddl_session(&config, false)
            .await
            .expect("connect to the test cluster");
        ferrosa_memory_core::migration::run_migrations(&ddl, &keyspace)
            .await
            .expect("every migration applies to a fresh keyspace");
        let storage = CqlStorage::connect(&config)
            .await
            .expect("CqlStorage connects to the migrated keyspace");
        Arc::new(storage)
    }

    fn ctx() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "learner-store-live".into(),
        }
    }

    fn pack(pack_id: Uuid, version: u64, snippet_bytes: usize) -> StagedPack {
        StagedPack {
            pack_id,
            pack_version: version,
            entities: vec![EntityEntry {
                entity_id: Uuid::from_u128(u128::from(version)),
                entity_name: format!("v{version}"),
                entity_type: "concept".into(),
                context_snippet: "x".repeat(snippet_bytes),
                ..Default::default()
            }],
            folds: vec![],
            temporal: vec![],
            edges: vec![],
            provenance: vec![],
            ttl_expires_at: None,
            remote_id: Uuid::from_u128(42),
        }
    }

    fn pointer(staged: &StagedPack) -> LearnerPackPointer {
        LearnerPackPointer {
            pack_version: staged.pack_version,
            content_digest: staged.content_digest().expect("digest").0,
        }
    }

    #[tokio::test]
    async fn applied_pointer_lwts_refuse_a_stale_writer() {
        let cfg = cluster();
        let storage = storage(&cfg, "fmem_learner_lwt").await;
        let ctx = ctx();
        let pack_id = Uuid::new_v4();
        let (v1, v2, v3) = (
            pack(pack_id, 1, 8),
            pack(pack_id, 2, 8),
            pack(pack_id, 3, 8),
        );

        // First apply: INSERT IF NOT EXISTS. A second writer that also read
        // "nothing applied" must lose.
        assert!(
            storage
                .learner_pack_applied_cas(&ctx, pack_id, None, &pointer(&v1))
                .await
                .expect("insert")
        );
        assert!(
            !storage
                .learner_pack_applied_cas(&ctx, pack_id, None, &pointer(&v2))
                .await
                .expect("second insert"),
            "IF NOT EXISTS let a second first-apply through"
        );

        // Later applies: UPDATE IF applied_version = <read>. A writer that read
        // v1 after the pointer moved to v3 must lose, and v3 must survive.
        assert!(
            storage
                .learner_pack_applied_cas(&ctx, pack_id, Some(1), &pointer(&v3))
                .await
                .expect("update")
        );
        assert!(
            !storage
                .learner_pack_applied_cas(&ctx, pack_id, Some(1), &pointer(&v2))
                .await
                .expect("stale update"),
            "IF applied_version = 1 let a stale writer through"
        );
        let applied = storage
            .learner_pack_applied_get(&ctx, pack_id)
            .await
            .expect("read")
            .expect("pointer");
        assert_eq!(applied, pointer(&v3));
    }

    #[tokio::test]
    async fn store_applies_reads_back_and_recovers_against_ferrosa() {
        let cfg = cluster();
        let storage = storage(&cfg, "fmem_learner_store").await;
        let ctx = ctx();
        let pack_id = Uuid::new_v4();
        let store = StoragePackApplyStore::open(Arc::clone(&storage), ctx.clone())
            .await
            .expect("open");

        // ~1.3 MB: three chunk rows.
        let v2 = pack(pack_id, 2, 1_300_000);
        let first = apply_staged(&store, &v2).await.expect("apply v2");
        assert!(!first.idempotent_noop);
        assert!(
            apply_staged(&store, &v2)
                .await
                .expect("re-send")
                .idempotent_noop
        );
        let read = store
            .applied_pack(pack_id)
            .await
            .expect("read")
            .expect("v2");
        assert_eq!(
            read.content_digest().expect("digest"),
            v2.content_digest().expect("digest")
        );

        let mut forged = v2.clone();
        forged.remote_id = Uuid::from_u128(7);
        assert!(matches!(
            apply_staged(&store, &forged).await,
            Err(IngestError::VersionConflict { version: 2, .. })
        ));
        assert!(matches!(
            apply_staged(&store, &pack(pack_id, 1, 8)).await,
            Err(IngestError::ReplayRejected { applied: 2, .. })
        ));

        // A v3 staged and committed by a writer that died before its sweep
        // leaves the forged v2 staging behind; reopening removes it.
        store.stage(&forged).await.expect("stage forged v2");
        let v3 = pack(pack_id, 3, 8);
        store.stage(&v3).await.expect("stage v3");
        assert!(
            storage
                .learner_pack_applied_cas(&ctx, pack_id, Some(2), &pointer(&v3))
                .await
                .expect("commit v3")
        );
        drop(store);
        let store = StoragePackApplyStore::open(Arc::clone(&storage), ctx.clone())
            .await
            .expect("reopen");
        let left: Vec<u64> = storage
            .learner_pack_stage_list(&ctx, pack_id)
            .await
            .expect("list")
            .into_iter()
            .map(|s| s.key.pack_version)
            .collect();
        assert_eq!(left, vec![3], "recovery left dead staging: {left:?}");
        assert_eq!(
            store
                .last_applied(pack_id)
                .await
                .expect("read")
                .map(|a| a.pack_version),
            Some(3)
        );
    }
}
