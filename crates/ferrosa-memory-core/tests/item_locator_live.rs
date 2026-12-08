// Uses the scylla 0.15 LegacySession API, as every live test in this crate does.
#![allow(deprecated)]
//! Live coverage for the item locator (migration 075).
//!
//! The dispatch tests run against `MockStorage`, which derives locations from
//! the rows it holds, so they cannot see whether the CQL write path maintains
//! the locator or whether the backfill makes pre-075 rows locatable. These
//! tests do, against a fresh keyspace migrated by the real runner.
//!
//! Run against the isolated test cluster (never the memory cluster):
//!   scripts/start-test-cluster.sh
//!   FERROSA_TEST_CQL_PORT=19542 cargo nextest run --profile needs_cluster \
//!     -p ferrosa-memory-core --test item_locator_live

mod needs_cluster {
    use ferrosa_memory_core::config::FerrosaCqlConfig;
    use ferrosa_memory_core::cql_storage::CqlStorage;
    use ferrosa_memory_core::item_locator;
    use ferrosa_memory_core::storage::Storage;
    use ferrosa_memory_core::test_cluster::TestClusterConfig;
    use ferrosa_memory_core::types::{DocumentChunk, ItemKind, ItemLocation, TenantContext};
    use scylla::{LegacySession, SessionBuilder};
    use uuid::Uuid;

    /// A fresh keyspace per test, migrated by the production runner, so migration
    /// 075's DDL is exercised exactly as a deployment applies it.
    async fn migrated_keyspace(cfg: &TestClusterConfig, name: &str) -> LegacySession {
        let session = SessionBuilder::new()
            .known_node(cfg.contact_point())
            .build_legacy()
            .await
            .expect("connect to the test cluster");
        session
            .query_unpaged(format!("DROP KEYSPACE IF EXISTS {name}"), ())
            .await
            .expect("drop a leftover test keyspace");
        ferrosa_memory_core::migration::run_migrations(&session, name)
            .await
            .expect("every migration through 075 applies to a fresh keyspace");
        session
    }

    async fn storage(cfg: &TestClusterConfig, keyspace: &str) -> CqlStorage {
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

    fn cluster() -> TestClusterConfig {
        TestClusterConfig::from_env_or_panic()
    }

    fn chunk(tenant_id: Uuid, session_id: Uuid, chunk_id: Uuid) -> DocumentChunk {
        let now = jiff::Timestamp::now();
        DocumentChunk {
            tenant_id,
            session_id,
            document_id: Uuid::new_v4(),
            chunk_id,
            ordinal: 0,
            source_doc_id: "locator-live".into(),
            title: "Locator".into(),
            section_path: "/".into(),
            semantic_kind: "paragraph".into(),
            content: "a chunk written through CqlStorage".into(),
            bm25_text: "chunk written through cqlstorage".into(),
            chunk_embedding: None,
            token_count: 5,
            content_hash: format!("sha256:{chunk_id}"),
            prev_chunk_id: None,
            next_chunk_id: None,
            overlap_from_prev: false,
            overlap_to_next: false,
            metadata: serde_json::Value::Null,
            created_at: now,
            updated_at: now,
        }
    }

    /// A chunk written through the storage layer is locatable by its id alone, and
    /// the partition the locator names is the one the row is in.
    #[tokio::test]
    async fn a_chunk_written_through_storage_is_locatable_by_id() {
        let cfg = cluster();
        let ks = "item_locator_live_write";
        let _admin = migrated_keyspace(&cfg, ks).await;
        let storage = storage(&cfg, ks).await;
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "stdio".into(),
        };
        let session_id = Uuid::new_v4();
        let chunk_id = Uuid::new_v4();

        storage
            .document_chunk_put(&ctx, &chunk(ctx.tenant_id, session_id, chunk_id))
            .await
            .expect("document_chunk_put");

        let found = storage
            .item_locate(&ctx, chunk_id)
            .await
            .expect("item_locate");
        assert_eq!(
            found,
            vec![ItemLocation {
                session_id,
                kind: ItemKind::DocumentChunk
            }]
        );
        let row = storage
            .document_chunk_get(&ctx, found[0].session_id, chunk_id)
            .await
            .expect("document_chunk_get")
            .expect("the located partition holds the row");
        assert_eq!(row.content, "a chunk written through CqlStorage");

        let other_tenant = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "stdio".into(),
        };
        assert_eq!(
            storage
                .item_locate(&other_tenant, chunk_id)
                .await
                .expect("item_locate"),
            Vec::new(),
            "an id is located only within its own tenant"
        );
    }

    /// Rows written before migration 075 have no locator row. The backfill makes
    /// them locatable, records completion, and does not rescan afterwards.
    #[tokio::test]
    async fn the_backfill_locates_rows_written_before_the_locator_existed() {
        let cfg = cluster();
        let ks = "item_locator_live_backfill";
        let admin = migrated_keyspace(&cfg, ks).await;
        let storage = storage(&cfg, ks).await;
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "stdio".into(),
        };
        let (entity_session, chunk_session, segment_session) =
            (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let (entity_id, chunk_id, segment_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());

        // Pre-075 rows: written straight to the tables, as a build without the
        // locator wrote them, so no locator row exists for any of them.
        for (cql, session_id, id) in [
            (
                format!(
                    "INSERT INTO {ks}.entity_store (tenant_id, session_id, entity_id, entity_name, \
                 entity_type, context_snippet, confidence, created_at) \
                 VALUES (?, ?, ?, 'old entity', 'concept', 'from before 075', 1.0, toTimestamp(now()))"
                ),
                entity_session,
                entity_id,
            ),
            (
                format!(
                    "INSERT INTO {ks}.document_chunks (tenant_id, session_id, chunk_id, document_id, \
                 ordinal, content, bm25_text, created_at, updated_at) \
                 VALUES (?, ?, ?, uuid(), 0, 'old chunk', 'old chunk', toTimestamp(now()), toTimestamp(now()))"
                ),
                chunk_session,
                chunk_id,
            ),
            (
                format!(
                    "INSERT INTO {ks}.context_segments (tenant_id, session_id, segment_id, \
                 segment_text, bm25_text, created_at) \
                 VALUES (?, ?, ?, 'old segment', 'old segment', toTimestamp(now()))"
                ),
                segment_session,
                segment_id,
            ),
        ] {
            admin
                .query_unpaged(cql.clone(), (ctx.tenant_id, session_id, id))
                .await
                .unwrap_or_else(|e| panic!("seeding a pre-075 row failed: {cql}\n{e}"));
        }
        let (fold_id, scene_id, fact_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let (fold_session, scene_session, fact_session, profile_session) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        for (cql, values) in [
            (
                format!(
                    "INSERT INTO {ks}.trajectory_folds (session_id, fold_id, tenant_id, depth, \
                 raw_trajectory, token_count, status, created_at) \
                 VALUES (?, ?, ?, 0, 'old fold', 2, 'folded', toTimestamp(now()))"
                ),
                (fold_session, fold_id, ctx.tenant_id),
            ),
            (
                format!(
                    "INSERT INTO {ks}.mem_scenes (session_id, scene_id, tenant_id, summary, \
                 member_count, created_at) \
                 VALUES (?, ?, ?, 'old scene', 0, toTimestamp(now()))"
                ),
                (scene_session, scene_id, ctx.tenant_id),
            ),
            (
                format!(
                    "INSERT INTO {ks}.foresight_facts (session_id, fact_id, tenant_id, content, \
                 created_at) VALUES (?, ?, ?, 'old fact', toTimestamp(now()))"
                ),
                (fact_session, fact_id, ctx.tenant_id),
            ),
        ] {
            admin
                .query_unpaged(cql.clone(), values)
                .await
                .unwrap_or_else(|e| panic!("seeding a pre-locator row failed: {cql}\n{e}"));
        }
        admin
            .query_unpaged(
                format!(
                    "INSERT INTO {ks}.mem_profiles (tenant_id, session_id, summary, scene_count, \
                 updated_at) VALUES (?, ?, 'old profile', 0, toTimestamp(now()))"
                ),
                (ctx.tenant_id, profile_session),
            )
            .await
            .expect("seeding a pre-locator profile");

        for id in [entity_id, chunk_id, segment_id] {
            assert_eq!(
                storage.item_locate(&ctx, id).await.expect("item_locate"),
                Vec::new(),
                "precondition: a pre-075 row has no locator row until the backfill runs"
            );
        }

        let first = item_locator::backfill(&admin, ks).await.expect("backfill");
        assert!(
            first.iter().all(|o| o.rows_located.is_some_and(|n| n >= 1)),
            "the first run scans every table and locates at least the seeded row: {first:?}"
        );

        for (id, session_id, kind) in [
            (entity_id, entity_session, ItemKind::Entity),
            (chunk_id, chunk_session, ItemKind::DocumentChunk),
            (segment_id, segment_session, ItemKind::ContextSegment),
            (fold_id, fold_session, ItemKind::Fold),
            (scene_id, scene_session, ItemKind::Scene),
            (fact_id, fact_session, ItemKind::Foresight),
            (
                item_locator::profile_item_id(profile_session),
                profile_session,
                ItemKind::Profile,
            ),
        ] {
            assert_eq!(
                storage.item_locate(&ctx, id).await.expect("item_locate"),
                vec![ItemLocation { session_id, kind }],
                "{} {id} must be locatable after the backfill",
                kind.as_str()
            );
        }

        let second = item_locator::backfill(&admin, ks)
            .await
            .expect("second backfill");
        assert!(
            second.iter().all(|o| o.rows_located.is_none()),
            "a completed backfill is recorded and never rescans: {second:?}"
        );
    }
}
