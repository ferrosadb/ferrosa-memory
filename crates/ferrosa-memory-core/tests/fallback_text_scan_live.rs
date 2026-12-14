//! Module: The bounded lexical fallback scan and the guarded content FTS leg
//! against an isolated Ferrosa cluster.
//! Correctness: Correct when the CQL paged scan stops at `cap` hits without
//! reporting truncation, reports a row-budget stop when rows remain unread, and
//! the content FTS query still answers when routed through the fulltext guard.
//! Last revised: 2026-09-15
//! Last changed: Added with the search-latency fix for a failing fulltext index.
//!
//! Run:
//!   scripts/start-test-cluster.sh
//!   export $(scripts/start-test-cluster.sh --env)
//!   cargo nextest run --profile needs_cluster -p ferrosa-memory-core --test fallback_text_scan_live

mod needs_cluster {
    use ferrosa_memory_core::config::FerrosaCqlConfig;
    use ferrosa_memory_core::cql_storage::CqlStorage;
    use ferrosa_memory_core::storage::{Storage, TextScanBudget, TextScanStop};
    use ferrosa_memory_core::test_cluster::TestClusterConfig;
    use ferrosa_memory_core::types::{EntityEntry, TenantContext};
    use std::time::Duration;
    use uuid::Uuid;

    async fn connect(test: TestClusterConfig) -> CqlStorage {
        let username =
            std::env::var("FERROSA_TEST_USERNAME").unwrap_or_else(|_| "ferrosa_user".into());
        let password =
            std::env::var("FERROSA_TEST_PASSWORD").unwrap_or_else(|_| "ferrosa_user".into());
        let config = FerrosaCqlConfig {
            tls_ca_path: None,
            tls_skip_hostname_verify: false,
            contact_points: vec![test.contact_point()],
            keyspace: test.keyspace,
            replication_factor: 1,
            consistency: "ONE".into(),
            username,
            password,
            admin_username: None,
            admin_password: None,
            auth_enabled: None,
        };
        // Greenfield keyspace: migrate on a bare session before CqlStorage
        // prepares its statements against the tables.
        let session = ferrosa_memory_core::cql_storage::connect_session(
            &config,
            &config.username,
            &config.password,
        )
        .await
        .expect("connect a bare session to the isolated Ferrosa test cluster");
        ferrosa_memory_core::migration::run_migrations(&session, &config.keyspace)
            .await
            .expect("migrate the test keyspace");
        CqlStorage::connect(&config)
            .await
            .expect("connect to the isolated Ferrosa test cluster")
    }

    fn budget(max_rows: usize) -> TextScanBudget {
        TextScanBudget {
            max_rows,
            deadline: tokio::time::Instant::now() + Duration::from_secs(30),
        }
    }

    #[tokio::test]
    async fn cql_fallback_scan_pages_stops_and_reports_truncation() {
        let test = TestClusterConfig::from_env_or_panic();
        let storage = connect(test).await;
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "fallback-text-scan-live".into(),
        };
        let session_id = Uuid::new_v4();
        let token = format!("scanlive{}", Uuid::new_v4().simple());
        let mut ids = Vec::new();
        for i in 0..30 {
            let entity_id = Uuid::new_v4();
            let snippet = if i % 10 == 3 {
                format!("fallback scan sentinel {token} number {i}")
            } else {
                format!("filler row {i}")
            };
            storage
                .entity_put(
                    &ctx,
                    &EntityEntry {
                        tenant_id: ctx.tenant_id,
                        entity_id,
                        session_id,
                        entity_name: format!("scan fixture {i}"),
                        entity_type: "concept".into(),
                        context_snippet: snippet,
                        confidence: 1.0,
                        created_at: jiff::Timestamp::now(),
                        ..Default::default()
                    },
                )
                .await
                .expect("write scan fixture");
            ids.push(entity_id);
        }

        let found = storage
            .entity_text_scan_bounded(&ctx, session_id, &token, 2, budget(1_000))
            .await;
        let all = storage
            .entity_text_scan_bounded(&ctx, session_id, &token, 10, budget(1_000))
            .await;
        let truncated = storage
            .entity_text_scan_bounded(&ctx, session_id, &token, 10, budget(5))
            .await;
        let content = storage
            .entity_find_content_fts(&ctx, session_id, &token, 10)
            .await;
        for id in &ids {
            // Best-effort cleanup of this run's unique tenant; a failure is
            // reported, not hidden, and does not mask the assertions below.
            if let Err(error) = storage.entity_delete(&ctx, session_id, *id).await {
                eprintln!("cleanup: deleting scan fixture {id} failed: {error}");
            }
        }

        let found = found.expect("scan with cap 2");
        assert_eq!(found.hits.len(), 2, "stops at cap: {found:?}");
        assert_eq!(found.stopped, None, "reaching cap is not truncation");
        assert!(found.rows_scanned <= 30);
        assert!(
            found
                .hits
                .iter()
                .all(|e| e.entity_embedding.is_none() && e.context_snippet.contains(&token)),
            "hits carry the snippet and no embedding"
        );

        let all = all.expect("scan of the whole session");
        assert_eq!(all.hits.len(), 3, "{all:?}");
        assert_eq!(all.rows_scanned, 30);
        assert_eq!(all.stopped, None);

        let truncated = truncated.expect("scan with a 5-row budget");
        assert_eq!(truncated.rows_scanned, 5);
        assert_eq!(truncated.stopped, Some(TextScanStop::RowBudget));

        let content = content.expect("guarded content FTS must still answer on a healthy cluster");
        println!(
            "live scan: cap2 rows_scanned={}, full rows_scanned={}, content FTS hits={}",
            found.rows_scanned,
            all.rows_scanned,
            content.len()
        );
    }
}
