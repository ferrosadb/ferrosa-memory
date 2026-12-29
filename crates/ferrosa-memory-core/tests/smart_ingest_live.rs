//! Live coverage for what `smart_ingest` finds and records, where the database
//! decides and `MockStorage` cannot show it.
//!
//! - The index on entity names answers equality with names that only sound the
//!   same, so the lookups by exact name have to compare them.
//! - Servers that record one replacement at once must end up with one history,
//!   which rests on a conditional insert.
//!
//! Run against the isolated test cluster (never the memory cluster):
//!   scripts/start-test-cluster.sh
//!   FERROSA_TEST_CQL_PORT=19542 cargo nextest run --profile needs_cluster \
//!     -p ferrosa-memory-core --test smart_ingest_live

mod needs_cluster {
    use ferrosa_memory_core::config::FerrosaCqlConfig;
    use ferrosa_memory_core::cql_storage::{CqlStorage, connect_admin_session};
    use ferrosa_memory_core::smart_ingest::{IngestConfig, IngestDecision, smart_ingest};
    use ferrosa_memory_core::storage::Storage;
    use ferrosa_memory_core::test_cluster::TestClusterConfig;
    use ferrosa_memory_core::types::{MemoryState, TemporalEvent, TenantContext};
    use scylla::SessionBuilder;
    use uuid::Uuid;

    /// Storage on a fresh keyspace migrated by the production runner.
    async fn storage(keyspace: &str) -> CqlStorage {
        let cfg = TestClusterConfig::from_env_or_panic();
        SessionBuilder::new()
            .known_node(cfg.contact_point())
            .build()
            .await
            .expect("connect to the test cluster")
            .query_unpaged(format!("DROP KEYSPACE IF EXISTS {keyspace}"), ())
            .await
            .expect("drop a leftover test keyspace");
        let config = FerrosaCqlConfig {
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
        };
        let admin = connect_admin_session(&config)
            .await
            .expect("connect as administrator");
        ferrosa_memory_core::migration::run_migrations(&admin, keyspace)
            .await
            .expect("every migration applies to a fresh keyspace");
        CqlStorage::connect(&config)
            .await
            .expect("CqlStorage connects to the migrated keyspace")
    }

    fn tenant() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "smart-ingest-live".into(),
        }
    }

    /// Ingest under `name` and return the id of the entry that was created.
    async fn created(store: &CqlStorage, ctx: &TenantContext, session: Uuid, name: &str) -> Uuid {
        let decision = smart_ingest(
            store,
            ctx,
            session,
            &format!("what {name} said"),
            "project",
            None,
            None,
            &IngestConfig::default(),
            Some(name),
            None,
        )
        .await
        .expect("ingest");
        match decision {
            IngestDecision::Created { entity_id, .. } => entity_id,
            other => panic!("expected {name:?} to be created, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_name_that_sounds_the_same_or_is_forgotten_is_free() {
        let store = storage("smart_ingest_names").await;
        let ctx = tenant();
        let (here, elsewhere) = (Uuid::new_v4(), Uuid::new_v4());
        let robert = created(&store, &ctx, elsewhere, "Robert").await;

        let find = async |name| {
            store
                .entity_find_by_exact_name_any_session(&ctx, name, "project")
                .await
                .expect("look the name up in every session")
        };
        assert!(find("Rupert").await.is_none(), "Robert only sounds like it");
        let rupert = created(&store, &ctx, here, "Rupert").await;
        let other = find("Robert").await.expect("Robert");
        assert_eq!(
            (other.entity_id, &*other.context_snippet),
            (robert, "what Robert said")
        );

        // Twice: two forgotten entries of one name are not ambiguous.
        let mut current = rupert;
        for _ in 0..2 {
            store
                .entity_update_state(&ctx, here, current, MemoryState::Unavailable)
                .await
                .expect("retract");
            let left = find("Rupert").await.expect("the forgotten one");
            assert_eq!(left.state, MemoryState::Unavailable);
            current = created(&store, &ctx, here, "Rupert").await;
            let in_session = store
                .entity_find_by_exact_name(&ctx, here, "Rupert", "project")
                .await
                .expect("look the name up in its session");
            for found in [find("Rupert").await, in_session] {
                assert_eq!(found.map(|e| e.entity_id), Some(current));
            }
        }
    }

    /// Servers that record one replacement at once each say it ended now. All
    /// of them have to go on with the time that was stored.
    #[tokio::test]
    async fn a_fact_stored_by_several_at_once_is_stored_once() {
        let store = storage("smart_ingest_history").await;
        let ctx = tenant();
        let stored_at = jiff::Timestamp::now();
        let fact = TemporalEvent {
            tenant_id: ctx.tenant_id,
            entity_id: Uuid::new_v4(),
            event_time: stored_at,
            event_id: Uuid::new_v4(),
            fact_text: "replaced".into(),
            supersedes_id: None,
            valid_until: None,
            source_session: Uuid::nil(),
            confidence: 1.0,
        };
        let store_ended = async |seconds: i64| {
            let ended = stored_at + jiff::SignedDuration::from_secs(seconds);
            let fact = TemporalEvent {
                valid_until: Some(ended),
                ..fact.clone()
            };
            store
                .temporal_put_if_absent(&ctx, &fact)
                .await
                .expect("store the fact")
        };
        let (a, b, c, d) = tokio::join!(
            store_ended(1),
            store_ended(2),
            store_ended(3),
            store_ended(4)
        );
        assert!(a.is_some());
        assert_eq!([b, c, d], [a, a, a]);
        assert_eq!(store_ended(5).await, a, "a later one changes nothing");
        let facts = store.temporal_list_all(&ctx).await.expect("list the facts");
        assert_eq!(facts.len(), 1, "{facts:?}");
        assert_eq!(facts[0].valid_until, a);

        // A conditional insert must not outlive a later delete.
        store
            .temporal_delete_by_entity(&ctx, fact.entity_id)
            .await
            .expect("delete the facts");
        let left = store.temporal_list_all(&ctx).await.expect("list the facts");
        assert!(left.is_empty(), "{left:?}");
    }
}
