// Uses the scylla 0.15 LegacySession API, as every live test in this crate does.
#![allow(deprecated)]
//! Live coverage for the consolidation request lease (migration 076).
//!
//! The lease is a set of conditional updates, and `MockStorage` models them
//! with an in-memory map, so it cannot see whether the engine evaluates each
//! `IF` the way the code assumes. These tests run the real `CqlStorage`
//! statements against a fresh keyspace migrated by the production runner.
//!
//! Run against the isolated test cluster (never the memory cluster):
//!   scripts/start-test-cluster.sh
//!   FERROSA_TEST_CQL_PORT=19542 cargo nextest run --profile needs_cluster \
//!     -p ferrosa-memory-core --test consolidation_lease_live

mod needs_cluster {
    use ferrosa_memory_core::config::FerrosaCqlConfig;
    use ferrosa_memory_core::cql_storage::CqlStorage;
    use ferrosa_memory_core::storage::Storage;
    use ferrosa_memory_core::test_cluster::TestClusterConfig;
    use ferrosa_memory_core::types::{
        ConsolidationRequestState, ConsolidationResult, TenantContext,
    };
    use scylla::SessionBuilder;
    use uuid::Uuid;

    /// A fresh keyspace migrated by the production runner, so migration 076's DDL
    /// is exercised exactly as a deployment applies it.
    async fn migrated_storage(name: &str) -> CqlStorage {
        let cfg = TestClusterConfig::from_env_or_panic();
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
            .expect("every migration through 076 applies to a fresh keyspace");
        CqlStorage::connect(&FerrosaCqlConfig {
            tls_ca_path: None,
            tls_skip_hostname_verify: false,
            contact_points: vec![cfg.contact_point()],
            keyspace: name.to_owned(),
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

    fn ctx() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "consolidation-lease-live".into(),
        }
    }

    fn success() -> ConsolidationResult {
        ConsolidationResult {
            status: "success".into(),
            entities_processed: 1,
            connections_created: 0,
            error: None,
        }
    }

    /// GAP-25: a write during a leased run leaves the request pending again.
    #[tokio::test]
    async fn a_write_during_a_leased_run_requeues_the_request() {
        let storage = migrated_storage("consolidation_lease_live_requeue").await;
        let ctx = ctx();
        let session_id = Uuid::new_v4();
        let expires = jiff::Timestamp::now()
            .checked_add(jiff::Span::new().minutes(5))
            .expect("timestamp arithmetic stays in range");

        storage
            .consolidation_request_upsert(&ctx, session_id)
            .await
            .expect("create the request");
        assert!(
            storage
                .consolidation_request_claim(&ctx, session_id, "replica-a@1", expires)
                .await
                .expect("claim"),
            "a fresh pending request must be claimable"
        );

        // A write lands while replica-a holds the lease.
        storage
            .consolidation_request_upsert(&ctx, session_id)
            .await
            .expect("a mid-run write must record itself");
        let marked = storage
            .consolidation_request_get(&ctx, session_id)
            .await
            .expect("read")
            .expect("row exists");
        assert_eq!(marked.state, ConsolidationRequestState::Leased);
        assert!(
            marked.rerun_requested(),
            "the mid-run write must move the generation past the claimed one"
        );

        storage
            .consolidation_request_complete(&ctx, session_id, "replica-a@1", success(), None)
            .await
            .expect("the holder completes its run");

        let after = storage
            .consolidation_request_get(&ctx, session_id)
            .await
            .expect("read")
            .expect("row exists");
        assert_eq!(
            after.state,
            ConsolidationRequestState::Pending,
            "the mid-run write must be consolidated by another run"
        );
        assert!(!after.rerun_requested());
        assert!(
            storage
                .consolidation_request_claim(&ctx, session_id, "replica-b@2", expires)
                .await
                .expect("claim the re-queued request"),
            "the re-queued request must be claimable"
        );
    }

    /// GAP-25 (Q-SYNC-09/10): writes racing a completion are never lost.
    ///
    /// Every write here starts after the claim, so whatever the interleaving the
    /// request must end pending: a write before the completion makes it re-queue,
    /// one after it reopens the closed row. When a write was three unchecked
    /// statements, a completion landing between the reopen and the mark left the
    /// row completed with the write unconsolidated.
    #[tokio::test]
    async fn writes_racing_a_completion_leave_the_request_pending() {
        let storage = migrated_storage("consolidation_lease_live_race").await;
        let ctx = ctx();
        let session_id = Uuid::new_v4();
        let expires = jiff::Timestamp::now()
            .checked_add(jiff::Span::new().minutes(5))
            .expect("timestamp arithmetic stays in range");

        storage
            .consolidation_request_upsert(&ctx, session_id)
            .await
            .expect("create the request");
        assert!(
            storage
                .consolidation_request_claim(&ctx, session_id, "replica-a@1", expires)
                .await
                .expect("claim")
        );

        let writes = futures_util::future::join_all(
            (0..8).map(|_| storage.consolidation_request_upsert(&ctx, session_id)),
        );
        let complete = storage.consolidation_request_complete(
            &ctx,
            session_id,
            "replica-a@1",
            success(),
            None,
        );
        let (written, completed) = tokio::join!(writes, complete);
        written
            .into_iter()
            .collect::<anyhow::Result<Vec<()>>>()
            .expect("every racing write is recorded");
        completed.expect("the holder completes its run");

        let after = storage
            .consolidation_request_get(&ctx, session_id)
            .await
            .expect("read")
            .expect("row exists");
        assert_eq!(
            after.state,
            ConsolidationRequestState::Pending,
            "writes after the claim must be consolidated by another run: {after:?}"
        );
    }

    /// GAP-25: with no mid-run write, completion closes the request.
    #[tokio::test]
    async fn a_run_with_no_concurrent_write_completes() {
        let storage = migrated_storage("consolidation_lease_live_complete").await;
        let ctx = ctx();
        let session_id = Uuid::new_v4();
        let expires = jiff::Timestamp::now()
            .checked_add(jiff::Span::new().minutes(5))
            .expect("timestamp arithmetic stays in range");

        storage
            .consolidation_request_upsert(&ctx, session_id)
            .await
            .expect("create the request");
        assert!(
            storage
                .consolidation_request_claim(&ctx, session_id, "replica-a@1", expires)
                .await
                .expect("claim")
        );
        storage
            .consolidation_request_complete(&ctx, session_id, "replica-a@1", success(), None)
            .await
            .expect("complete");
        let after = storage
            .consolidation_request_get(&ctx, session_id)
            .await
            .expect("read")
            .expect("row exists");
        assert_eq!(after.state, ConsolidationRequestState::Completed);
    }

    /// GAP-23: the versioned takeover and renewal work against the engine.
    ///
    /// The `lease_version = ?` condition binds `null` on a row no versioned binary
    /// has touched and an `int` afterwards; both must evaluate as the code
    /// assumes, or every takeover (or every renewal) is silently refused.
    #[tokio::test]
    async fn a_takeover_and_renewal_follow_the_lease_version() {
        let storage = migrated_storage("consolidation_lease_live_version").await;
        let ctx = ctx();
        let session_id = Uuid::new_v4();
        let future = jiff::Timestamp::now()
            .checked_add(jiff::Span::new().minutes(5))
            .expect("timestamp arithmetic stays in range");

        storage
            .consolidation_request_upsert(&ctx, session_id)
            .await
            .expect("create the request");
        // A holder whose lease lapsed long ago (well past the skew margin).
        let lapsed = jiff::Timestamp::now()
            .checked_sub(jiff::Span::new().minutes(2))
            .expect("timestamp arithmetic stays in range");
        assert!(
            storage
                .consolidation_request_claim(&ctx, session_id, "replica-a@1", lapsed)
                .await
                .expect("claim")
        );
        let held = storage
            .consolidation_request_get(&ctx, session_id)
            .await
            .expect("read")
            .expect("row exists");
        assert_eq!(
            held.lease_version,
            Some(1),
            "a claim sets the first version"
        );

        // The holder renews: the version moves, and the lease is live again.
        assert!(
            storage
                .consolidation_request_renew(&ctx, session_id, "replica-a@1", future)
                .await
                .expect("renew"),
            "the holder must be able to renew on the version it read"
        );
        let renewed = storage
            .consolidation_request_get(&ctx, session_id)
            .await
            .expect("read")
            .expect("row exists");
        assert_eq!(renewed.lease_version, Some(2));
        assert!(
            !storage
                .consolidation_request_claim(&ctx, session_id, "replica-b@2", future)
                .await
                .expect("claim a live lease"),
            "a renewed lease must not be taken over"
        );

        // Let it lapse again (a holder that stopped renewing), then take it over.
        let session_b = Uuid::new_v4();
        storage
            .consolidation_request_upsert(&ctx, session_b)
            .await
            .expect("create the second request");
        assert!(
            storage
                .consolidation_request_claim(&ctx, session_b, "replica-a@1", lapsed)
                .await
                .expect("claim")
        );
        assert!(
            storage
                .consolidation_request_claim(&ctx, session_b, "replica-b@2", future)
                .await
                .expect("take over"),
            "a lease lapsed past the skew margin must be taken over"
        );
        assert!(
            !storage
                .consolidation_request_renew(&ctx, session_b, "replica-a@1", future)
                .await
                .expect("renew after takeover"),
            "the old holder's renewal must be refused after a takeover"
        );

        // Inside the skew margin, no takeover.
        let session_c = Uuid::new_v4();
        storage
            .consolidation_request_upsert(&ctx, session_c)
            .await
            .expect("create the third request");
        let just_lapsed = jiff::Timestamp::now()
            .checked_sub(jiff::Span::new().seconds(5))
            .expect("timestamp arithmetic stays in range");
        assert!(
            storage
                .consolidation_request_claim(&ctx, session_c, "replica-a@1", just_lapsed)
                .await
                .expect("claim")
        );
        assert!(
            !storage
                .consolidation_request_claim(&ctx, session_c, "replica-b@2", future)
                .await
                .expect("claim inside the margin"),
            "a lease 5s past expiry is inside the skew margin"
        );
    }
}
