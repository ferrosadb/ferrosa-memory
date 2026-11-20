// Intentionally uses the scylla LegacySession API, like the other live tests.
#![allow(deprecated)]
//! The CQL grant reader against a REAL, auth-enabled Ferrosa node carrying the
//! control-plane schema of ferrosa-dbaas migrations 42–45
//! (`fixtures/dbaas-d1-contract-ddl.cql`), connected as a login that holds
//! ONLY the `memory_grant_reader` role (t_aacb1ac7).
//!
//! Outside the default run (module `needs_auth_node`); without
//! `FMEM_GRANTS_TEST_CQL` it fails naming the variable. It refuses any endpoint
//! not on loopback, because it creates roles and writes control-plane rows:
//!
//! ```text
//! docker run -d --name fmem-grant-reader-test -p 127.0.0.1:29642:9042 \
//!   -e FERROSA_CQL_BIND=0.0.0.0:9042 -e FERROSA_CQL_BROADCAST=127.0.0.1:29642 \
//!   -e FERROSA_AUTH_ENABLED=true -e FERROSA_MODE=development \
//!   -e FERROSA_CLUSTER_MODE=standalone ghcr.io/ferrosadb/ferrosa:<tag>
//! FMEM_GRANTS_TEST_CQL=127.0.0.1:29642 FMEM_GRANTS_TEST_ADMIN_USER=ferrosa_admin \
//!   FMEM_GRANTS_TEST_ADMIN_PASS=ferrosa_admin cargo nextest run --profile needs_auth_node \
//!   -p ferrosa-memory-core --test control_plane_grants_live
//! ```

mod grant_contract_fixture;

mod needs_auth_node {
    use super::grant_contract_fixture;
    use ferrosa_memory_core::control_plane_cql::CqlControlPlaneGrants;
    use ferrosa_memory_core::control_plane_grants::{ControlPlaneGrants, SuperadminAccessEvent};
    use ferrosa_memory_core::migration::split_cql;
    use grant_contract_fixture as fx;
    use scylla::{LegacySession, SessionBuilder};
    use serde_json::Value;
    use uuid::Uuid;

    const DDL: &str = include_str!("fixtures/dbaas-d1-contract-ddl.cql");

    fn endpoint() -> String {
        let endpoint = std::env::var("FMEM_GRANTS_TEST_CQL")
            .expect("FMEM_GRANTS_TEST_CQL=127.0.0.1:<port> must be set (see the module docs)");
        assert!(
            endpoint.starts_with("127.0.0.1:"),
            "refusing a non-loopback endpoint {endpoint}: this test creates roles and control rows"
        );
        endpoint
    }

    fn env(name: &str) -> String {
        std::env::var(name).unwrap_or_else(|_| panic!("{name} must be set (see the module docs)"))
    }

    async fn session(user: &str, password: &str) -> LegacySession {
        SessionBuilder::new()
            .known_node(endpoint())
            .user(user, password)
            .build_legacy()
            .await
            .unwrap_or_else(|e| panic!("connect as {user}: {e}"))
    }

    /// The real serving factory must retain the runtime identity even when the
    /// same configuration carries administrative migration credentials.
    #[tokio::test]
    async fn serving_factory_keeps_runtime_identity_with_admin_credentials_configured() {
        let admin = session(
            &env("FMEM_GRANTS_TEST_ADMIN_USER"),
            &env("FMEM_GRANTS_TEST_ADMIN_PASS"),
        )
        .await;
        let suffix = Uuid::new_v4().simple().to_string();
        let role = format!("runtime_{}", &suffix[..12]);
        let forbidden = format!("forbidden_{}", &suffix[..12]);
        exec(
            &admin,
            &format!("CREATE ROLE {role} WITH PASSWORD = '{suffix}' AND LOGIN = true"),
        )
        .await
        .unwrap();
        let mut config = ferrosa_memory_core::config::parse_config(&format!(
            "[ferrosa]\ncontact_points = [\"{}\"]\n",
            endpoint()
        ))
        .unwrap()
        .ferrosa;
        config.username = role.clone();
        config.password = suffix;
        config.admin_username = Some(env("FMEM_GRANTS_TEST_ADMIN_USER"));
        config.admin_password = Some(env("FMEM_GRANTS_TEST_ADMIN_PASS"));
        let serving = ferrosa_memory_core::cql_storage::connect_serving_session(&config)
            .await
            .unwrap();
        let result = serving
            .query_unpaged(format!("CREATE ROLE {forbidden} WITH LOGIN = true"), ())
            .await;
        if result.is_ok() {
            exec(&admin, &format!("DROP ROLE {forbidden}"))
                .await
                .unwrap();
        }
        exec(&admin, &format!("DROP ROLE {role}")).await.unwrap();
        assert!(
            matches!(
                result,
                Err(scylla::transport::errors::QueryError::DbError(
                    scylla::transport::errors::DbError::Unauthorized,
                    _
                ))
            ),
            "serving must remain runtime-only when admin config exists: {result:?}"
        );
    }

    #[tokio::test]
    async fn bad_credentials_inside_connection_pool_failure_are_permanent() {
        let role = format!("invalid_{}", Uuid::new_v4().simple());
        let error = SessionBuilder::new()
            .known_node(endpoint())
            .user(role, "invalid-fixture-password")
            .build()
            .await
            .expect_err("the disposable node must enforce authentication");
        let error = anyhow::Error::new(error).context("opening a configured serving session");
        assert!(
            !ferrosa_memory_core::startup_retry::is_transient_startup_error(&error),
            "a typed authentication refusal inside a broken pool must not trigger transient retries: {error:?}"
        );
    }

    #[tokio::test]
    async fn transport_probe_observes_authenticated_nonadministrative_session() {
        let (admin, login, password) = provision().await;
        let serving = SessionBuilder::new()
            .known_node(endpoint())
            .user(&login, password)
            .build()
            .await
            .unwrap();
        let config = ferrosa_memory_core::config::parse_config(&format!(
            "[ferrosa]\ncontact_points = [\"{}\"]\nkeyspace = \"desktop060_readiness_fixture\"\n",
            endpoint()
        ))
        .unwrap()
        .ferrosa;
        let result = ferrosa_memory_core::readiness::probe_cql_readiness(
            &serving,
            &config,
            std::time::Duration::from_secs(2),
        )
        .await;
        assert_eq!(result.checks.database_transport, Some(true));
        drop(serving);
        exec(&admin, &format!("DROP ROLE {login}")).await.unwrap();
    }

    async fn exec(session: &LegacySession, statement: &str) -> Result<(), String> {
        session
            .query_unpaged(statement, ())
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Readiness must verify the serving contract and recover when grants are repaired.
    #[tokio::test]
    async fn readiness_checks_application_and_registry_grants_and_recovers_without_reconnect() {
        use ferrosa_memory_core::readiness::{ProbeStage, probe_cql_readiness};
        let (admin, login, password) = provision().await;
        let keyspace = format!("readiness_{}", Uuid::new_v4().simple());
        exec(&admin, &format!("CREATE KEYSPACE {keyspace} WITH replication = {{'class': 'SimpleStrategy', 'replication_factor': 1}}"))
            .await.unwrap();
        exec(&admin, &format!("CREATE TABLE {keyspace}.entity_store (tenant_id uuid, session_id uuid, entity_id uuid, PRIMARY KEY ((tenant_id, session_id), entity_id))"))
            .await.unwrap();
        exec(
            &admin,
            &format!("CREATE TABLE {keyspace}.tenant_registry (tenant_id uuid PRIMARY KEY)"),
        )
        .await
        .unwrap();
        let serving = SessionBuilder::new()
            .known_node(endpoint())
            .user(&login, password)
            .build()
            .await
            .unwrap();
        let config = ferrosa_memory_core::config::parse_config(&format!(
            "[ferrosa]\ncontact_points = [\"{}\"]\nkeyspace = \"{keyspace}\"\n",
            endpoint()
        ))
        .unwrap()
        .ferrosa;
        let budget = std::time::Duration::from_secs(2);
        let denied = probe_cql_readiness(&serving, &config, budget).await;
        assert_eq!(denied.checks.database_transport, Some(true));
        assert!(
            !denied.is_ready(),
            "system-table success cannot hide denied application reads"
        );
        assert_eq!(denied.stage, ProbeStage::ApplicationRead);
        assert_eq!(denied.checks.application_read, Some(false));
        assert_eq!(denied.checks.registry_read, None);
        exec(
            &admin,
            &format!("GRANT SELECT ON TABLE {keyspace}.entity_store TO {login}"),
        )
        .await
        .unwrap();
        let registry_denied = probe_cql_readiness(&serving, &config, budget).await;
        assert!(!registry_denied.is_ready());
        assert_eq!(registry_denied.stage, ProbeStage::RegistryRead);
        assert_eq!(registry_denied.checks.application_read, Some(true));
        assert_eq!(registry_denied.checks.registry_read, Some(false));
        exec(
            &admin,
            &format!("GRANT SELECT ON TABLE {keyspace}.tenant_registry TO {login}"),
        )
        .await
        .unwrap();
        let repaired = probe_cql_readiness(&serving, &config, budget).await;
        assert!(
            repaired.is_ready(),
            "grant repair must recover on the same session: {repaired:?}"
        );
        assert_eq!(repaired.stage, ProbeStage::Ready);
        assert_eq!(repaired.checks.metadata, Some(true));
        // A successful startup must not latch readiness after a serving grant is
        // revoked. Observe failure and repair again on this same established pool.
        exec(
            &admin,
            &format!("REVOKE SELECT ON TABLE {keyspace}.tenant_registry FROM {login}"),
        )
        .await
        .unwrap();
        let lost_after_ready = probe_cql_readiness(&serving, &config, budget).await;
        assert!(!lost_after_ready.is_ready());
        assert_eq!(lost_after_ready.stage, ProbeStage::RegistryRead);
        assert_eq!(lost_after_ready.checks.application_read, Some(true));
        exec(
            &admin,
            &format!("GRANT SELECT ON TABLE {keyspace}.tenant_registry TO {login}"),
        )
        .await
        .unwrap();
        assert!(
            probe_cql_readiness(&serving, &config, budget)
                .await
                .is_ready()
        );
        drop(serving);
        exec(&admin, &format!("DROP KEYSPACE {keyspace}"))
            .await
            .unwrap();
        exec(&admin, &format!("DROP ROLE {login}")).await.unwrap();
    }

    #[tokio::test]
    async fn serving_registry_pages_are_bounded_and_cover_each_registration() {
        use ferrosa_memory_core::tenant_registry::CqlTenantRegistry;
        let (admin, login, password) = provision().await;
        let keyspace = format!("registry_pages_{}", Uuid::new_v4().simple());
        exec(&admin, &format!("CREATE KEYSPACE {keyspace} WITH replication = {{'class': 'SimpleStrategy', 'replication_factor': 1}}"))
            .await.unwrap();
        exec(&admin, &format!("CREATE TABLE {keyspace}.tenant_registry (tenant_id uuid PRIMARY KEY, kind text, status text, registered_at timestamp, registered_by text)"))
            .await.unwrap();
        let typed_admin = ferrosa_memory_core::cql_storage::share_typed_session(&admin);
        let mut expected = std::collections::BTreeSet::new();
        for n in 1..=37 {
            let id = Uuid::from_u128(n);
            expected.insert(id);
            typed_admin.query_unpaged(format!("INSERT INTO {keyspace}.tenant_registry (tenant_id, kind, status, registered_at, registered_by) VALUES (?, ?, ?, ?, ?)"),
                (id, "org", "active", chrono::DateTime::<chrono::Utc>::from_timestamp_millis(0).unwrap(), "gateway:fixture"))
                .await.unwrap();
        }
        exec(
            &admin,
            &format!("GRANT SELECT ON TABLE {keyspace}.tenant_registry TO {login}"),
        )
        .await
        .unwrap();
        let serving = std::sync::Arc::new(session(&login, &password).await);
        let registry = CqlTenantRegistry::new(serving, keyspace.clone());
        let mut cursor = None;
        let mut seen = std::collections::BTreeSet::new();
        let mut completed = false;
        for _ in 0..8 {
            let page = registry.page(cursor.clone(), 7).await.unwrap();
            assert!(page.rows.len() <= 7);
            for row in page.rows {
                assert!(seen.insert(row.tenant_id), "cursor repeated a registration");
                assert_eq!(row.registered_by, "gateway:fixture");
            }
            if page.next.is_none() {
                completed = true;
                break;
            }
            assert_ne!(page.next, cursor);
            cursor = page.next;
        }
        assert!(completed, "bounded fixture must reach the terminal cursor");
        assert_eq!(seen, expected);
        assert!(registry.page(None, 0).await.is_err());
        drop(registry);
        exec(&admin, &format!("DROP KEYSPACE {keyspace}"))
            .await
            .unwrap();
        exec(&admin, &format!("DROP ROLE {login}")).await.unwrap();
    }

    /// Characterize the tenant-only entity predicate against migration 009's
    /// existing index. This is a schema/query-shape guard, not a measurement of the
    /// production Storage adapter's complete projection or server rows examined.
    #[tokio::test]
    async fn entity_tenant_index_preserves_complete_results_and_truthful_scan_counts() {
        let (admin, login, password) = provision().await;
        let keyspace = format!("entity_cost_{}", Uuid::new_v4().simple());
        exec(&admin, &format!("CREATE KEYSPACE {keyspace} WITH replication = {{'class': 'SimpleStrategy', 'replication_factor': 1}}"))
            .await.unwrap();
        // The composite partition key and tenant index match migrations 002/009.
        exec(&admin, &format!("CREATE TABLE {keyspace}.entity_store (tenant_id uuid, session_id uuid, entity_id uuid, description text, PRIMARY KEY ((tenant_id, session_id), entity_id))"))
            .await.unwrap();
        exec(
            &admin,
            &format!("CREATE INDEX idx_entity_by_tenant ON {keyspace}.entity_store (tenant_id)"),
        )
        .await
        .unwrap();
        let typed_admin = ferrosa_memory_core::cql_storage::share_typed_session(&admin);
        let mut expected = std::collections::BTreeSet::new();
        for (tenant, population) in [(1u128, 17u128), (2, 47), (3, 83)] {
            for n in 0..population {
                let entity = Uuid::from_u128(tenant * 10_000 + n);
                let session = Uuid::from_u128(tenant * 100 + n % 2);
                if tenant == 1 {
                    expected.insert((entity, session));
                }
                typed_admin.query_unpaged(format!("INSERT INTO {keyspace}.entity_store (tenant_id, session_id, entity_id, description) VALUES (?, ?, ?, ?)"),
                    (Uuid::from_u128(tenant), session, entity, format!("tenant{tenant} row{n} {}", "x".repeat(256))))
                    .await.unwrap();
            }
        }
        exec(
            &admin,
            &format!("GRANT SELECT ON TABLE {keyspace}.entity_store TO {login}"),
        )
        .await
        .unwrap();
        let serving = SessionBuilder::new()
            .known_node(endpoint())
            .user(&login, password)
            .build()
            .await
            .unwrap();
        let select = format!(
            "SELECT entity_id, session_id, description FROM {keyspace}.entity_store WHERE tenant_id = {} ALLOW FILTERING",
            Uuid::from_u128(1)
        );
        let indexed_plan = fixture_explain(&serving, &select).await;
        assert!(
            !indexed_plan.contains("FullScan"),
            "existing tenant index must be used: {indexed_plan}"
        );
        let indexed_before = fixture_scan_count(&typed_admin, &keyspace, "entity_store").await;
        let indexed = fixture_entity_reads(&serving, &select, &expected).await;
        let indexed_after = fixture_scan_count(&typed_admin, &keyspace, "entity_store").await;
        assert_eq!(
            indexed_after, indexed_before,
            "indexed reads must not be counted as full scans"
        );

        // A deliberate index withdrawal is a negative control on this owned table.
        // All repeated scans must remain counted despite warning deduplication.
        exec(
            &admin,
            &format!("DROP INDEX {keyspace}.idx_entity_by_tenant"),
        )
        .await
        .unwrap();
        let scanned_plan = fixture_explain(&serving, &select).await;
        assert!(
            scanned_plan.contains("FullScan"),
            "index withdrawal must change the plan: {scanned_plan}"
        );
        let scanned_before = fixture_scan_count(&typed_admin, &keyspace, "entity_store").await;
        let scanned = fixture_entity_reads(&serving, &select, &expected).await;
        let scanned_after = fixture_scan_count(&typed_admin, &keyspace, "entity_store").await;
        assert_eq!(
            scanned_after - scanned_before,
            3,
            "every execution must advance the plan counter"
        );
        assert_eq!(
            indexed.0, scanned.0,
            "plan changes must preserve logical materialization"
        );
        let report = serde_json::json!({
            "fixture_rows":147, "fixture_tenants":3, "sessions_per_tenant":2,
            "returned_rows_per_execution":17, "executions_per_plan":3,
            "projection":"entity_id, session_id, description",
            "predicate":"tenant_id = ? ALLOW FILTERING",
            "indexed_plan":indexed_plan, "scanned_plan":scanned_plan,
            "indexed_scan_counter_delta":indexed_after-indexed_before,
            "scanned_scan_counter_delta":scanned_after-scanned_before,
            "returned_logical_bytes_per_execution":indexed.0,
            "indexed_elapsed_us":indexed.1, "scanned_elapsed_us":scanned.1,
            "server_rows_examined":null,
            "limitation":"Controlled schema/query-shape characterization, not production full projection, wire-byte, RSS or server-row cost measurement"
        });
        if let Ok(path) = std::env::var("FMEM_QUERY_COST_REPORT") {
            std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
        }
        drop(serving);
        exec(&admin, &format!("DROP KEYSPACE {keyspace}"))
            .await
            .unwrap();
        exec(&admin, &format!("DROP ROLE {login}")).await.unwrap();
    }

    /// Attribute the actual tenant/state predicate used by the consolidation
    /// producer before proposing another index or a queue schema change.
    #[tokio::test]
    async fn consolidation_queue_predicate_reports_actual_plan_and_complete_sessions() {
        let (admin, login, password) = provision().await;
        let keyspace = format!("queue_cost_{}", Uuid::new_v4().simple());
        exec(&admin, &format!("CREATE KEYSPACE {keyspace} WITH replication = {{'class': 'SimpleStrategy', 'replication_factor': 1}}"))
            .await.unwrap();
        exec(&admin, &format!("CREATE TABLE {keyspace}.consolidation_requests (tenant_id uuid, session_id uuid, state text, lease_expires_at timestamp, PRIMARY KEY ((tenant_id, session_id)))"))
            .await.unwrap();
        exec(&admin, &format!("CREATE INDEX consolidation_requests_state_idx ON {keyspace}.consolidation_requests (state)"))
            .await.unwrap();
        let typed_admin = ferrosa_memory_core::cql_storage::share_typed_session(&admin);
        let mut expected = std::collections::BTreeSet::new();
        for (tenant, population) in [(1u128, 17u128), (2, 47), (3, 83)] {
            for n in 0..population {
                let source_session = Uuid::from_u128(tenant * 10_000 + n);
                if tenant == 1 {
                    expected.insert(source_session);
                }
                typed_admin.query_unpaged(format!("INSERT INTO {keyspace}.consolidation_requests (tenant_id, session_id, state) VALUES (?, ?, ?)"),
                    (Uuid::from_u128(tenant), source_session, "pending"))
                    .await.unwrap();
            }
        }
        exec(
            &admin,
            &format!("GRANT SELECT ON TABLE {keyspace}.consolidation_requests TO {login}"),
        )
        .await
        .unwrap();
        let serving = SessionBuilder::new()
            .known_node(endpoint())
            .user(&login, password)
            .build()
            .await
            .unwrap();
        let select = format!(
            "SELECT session_id FROM {keyspace}.consolidation_requests WHERE tenant_id = {} AND state = 'pending' ALLOW FILTERING",
            Uuid::from_u128(1)
        );
        let plan = fixture_explain(&serving, &select).await;
        let before = fixture_scan_count(&typed_admin, &keyspace, "consolidation_requests").await;
        let mut elapsed_us = Vec::with_capacity(3);
        for _ in 0..3 {
            let started = std::time::Instant::now();
            let result = serving
                .query_unpaged(select.as_str(), ())
                .await
                .unwrap()
                .into_rows_result()
                .unwrap();
            let mut seen = std::collections::BTreeSet::new();
            for row in result.rows::<(Uuid,)>().unwrap() {
                assert!(seen.insert(row.unwrap().0), "duplicate queue session");
            }
            elapsed_us.push(started.elapsed().as_micros());
            assert_eq!(
                seen, expected,
                "queued sessions must be complete and tenant isolated"
            );
        }
        let after = fixture_scan_count(&typed_admin, &keyspace, "consolidation_requests").await;
        assert_eq!(
            after - before,
            if plan.contains("FullScan") { 3 } else { 0 },
            "executed scans must agree with the observed plan, independent of warning deduplication"
        );
        let report = serde_json::json!({
            "fixture_rows":147, "fixture_tenants":3, "queued_sessions_for_target_tenant":17,
            "predicate":"tenant_id = ? AND state = 'pending' ALLOW FILTERING",
            "existing_index":"consolidation_requests_state_idx(state)",
            "plan":plan, "executions":3, "scan_counter_delta":after-before,
            "returned_uuid_bytes_per_execution":17*16, "elapsed_us":elapsed_us,
            "server_rows_examined":null,
            "limitation":"Controlled producer query-shape characterization, not the complete worker or server-row cost measurement"
        });
        if let Ok(path) = std::env::var("FMEM_QUEUE_COST_REPORT") {
            std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
        }
        drop(serving);
        exec(&admin, &format!("DROP KEYSPACE {keyspace}"))
            .await
            .unwrap();
        exec(&admin, &format!("DROP ROLE {login}")).await.unwrap();
    }

    async fn fixture_explain(session: &scylla::Session, select: &str) -> String {
        session
            .query_unpaged(format!("EXPLAIN {select}"), ())
            .await
            .unwrap()
            .into_rows_result()
            .unwrap()
            .rows::<(String,)>()
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .0
    }

    async fn fixture_scan_count(session: &scylla::Session, keyspace: &str, table: &str) -> i64 {
        session.query_unpaged("SELECT keyspace, table_name, predicate_column, operator, count, last_seen_ms FROM system_observability.full_scan_reasons", ())
            .await.unwrap().into_rows_result().unwrap()
            .rows::<(String, String, String, String, i64, i64)>().unwrap()
            .map(Result::unwrap)
            .filter(|row| row.0 == keyspace && row.1 == table && row.2 == "tenant_id" && row.3 == "=")
            .map(|row| row.4).sum()
    }

    async fn fixture_entity_reads(
        session: &scylla::Session,
        select: &str,
        expected: &std::collections::BTreeSet<(Uuid, Uuid)>,
    ) -> (Vec<usize>, Vec<u128>) {
        let mut logical_bytes = Vec::with_capacity(3);
        let mut elapsed_us = Vec::with_capacity(3);
        for _ in 0..3 {
            let started = std::time::Instant::now();
            let result = session
                .query_unpaged(select, ())
                .await
                .unwrap()
                .into_rows_result()
                .unwrap();
            let mut seen = std::collections::BTreeSet::new();
            let mut bytes = 0usize;
            for row in result.rows::<(Uuid, Uuid, String)>().unwrap() {
                let (entity, source_session, description) = row.unwrap();
                assert!(
                    seen.insert((entity, source_session)),
                    "duplicate entity result"
                );
                assert!(
                    description.starts_with("tenant1 "),
                    "cross-tenant materialization"
                );
                bytes += 32 + description.len();
            }
            elapsed_us.push(started.elapsed().as_micros());
            assert_eq!(
                &seen, expected,
                "both sessions must be complete and isolated"
            );
            logical_bytes.push(bytes);
        }
        (logical_bytes, elapsed_us)
    }

    /// Apply migrations 42–45 (idempotent except Ferrosa's CREATE ROLE IF NOT
    /// EXISTS, t_ba7fd88a: on a node that already has the role, that one
    /// statement's "already exists" is the state we want), then create a login
    /// that holds ONLY `memory_grant_reader` — what E1 provisions.
    async fn provision() -> (LegacySession, String, String) {
        let admin = session(
            &env("FMEM_GRANTS_TEST_ADMIN_USER"),
            &env("FMEM_GRANTS_TEST_ADMIN_PASS"),
        )
        .await;
        for statement in split_cql(DDL) {
            if let Err(error) = exec(&admin, &statement).await {
                let role_exists = statement
                    .starts_with("CREATE ROLE IF NOT EXISTS memory_grant_reader")
                    && error.contains("already exists");
                assert!(role_exists, "D1 DDL failed: {error}\n{statement}");
            }
        }
        let login = format!("fmem_grants_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let password = Uuid::new_v4().to_string();
        exec(
            &admin,
            &format!("CREATE ROLE {login} WITH PASSWORD = '{password}' AND LOGIN = true"),
        )
        .await
        .expect("create the reader login");
        exec(&admin, &format!("GRANT memory_grant_reader TO {login}"))
            .await
            .expect("grant the reader role to the login");
        (admin, login, password)
    }

    fn reader(login: &str, password: &str) -> CqlControlPlaneGrants {
        let config = ferrosa_memory_core::config::parse_config(&format!(
            "[ferrosa]\ncontact_points = [\"{}\"]\n",
            endpoint()
        ))
        .expect("config")
        .ferrosa;
        CqlControlPlaneGrants::new(config, login.to_string(), password.to_string())
    }

    const STATE_INSERT: &str = "INSERT INTO control.memory_tenant_authority \
    (tenant_id, record_kind, record_id, authority_version, revocation_epoch, status, kind, \
     owner_org, owner_account, grant_count) VALUES (?, 'state', ?, ?, ?, ?, ?, ?, ?, ?)";
    const GRANT_INSERT: &str = "INSERT INTO control.memory_tenant_grants \
    (tenant_id, principal_type, principal_id, access_right, expires_at, authority_version) \
    VALUES (?, ?, ?, ?, ?, ?)";

    /// Write one fixture case's rows with fresh ids. Expiries are shifted by the
    /// distance from the fixture's `now` to the real now, so "a second ago" and
    /// "in a second" keep their meaning for the reader, which uses the clock.
    async fn write_case(
        admin: &LegacySession,
        ids: &fx::Ids,
        case: &Value,
        shift: chrono::Duration,
    ) -> (Uuid, Uuid) {
        let tenant = ids.uuid("tenant");
        let account = ids.uuid(case["standing"]["account"].as_str().expect("account"));
        let row = fx::tenant_row(ids, &case["tenant"]);
        if let Some(row) = &row {
            admin
                .query_unpaged(
                    STATE_INSERT,
                    (
                        tenant,
                        Uuid::nil(),
                        row.authority_version,
                        row.revocation_epoch,
                        row.status.clone(),
                        row.kind.clone(),
                        row.owner_org,
                        row.owner_account,
                        row.grant_count,
                    ),
                )
                .await
                .expect("state row");
        }
        for grant in fx::grant_rows(ids, &case["grants"]) {
            admin
                .query_unpaged(
                    GRANT_INSERT,
                    (
                        tenant,
                        grant.principal_type,
                        grant.principal_id,
                        grant.access_right,
                        grant.expires_at.map(|at| at + shift),
                        grant.authority_version,
                    ),
                )
                .await
                .expect("grant row");
        }
        let owner_org = row.as_ref().and_then(|r| r.owner_org);
        write_standing(admin, ids, &case["standing"], account, owner_org).await;
        (account, tenant)
    }

    async fn write_standing(
        admin: &LegacySession,
        ids: &fx::Ids,
        standing: &Value,
        account: Uuid,
        owner_org: Option<Uuid>,
    ) {
        let roles = standing["org_roles"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        for (org, role) in roles {
            let org = ids.uuid(&org);
            admin
            .query_unpaged(
                "INSERT INTO control.org_authority_by_account (account_id, org_id, role, authority_version) VALUES (?, ?, ?, 7)",
                (account, org, role.as_str().expect("role").to_string()),
            )
            .await
            .expect("org role");
            admin
            .query_unpaged(
                "INSERT INTO control.organization_authority (org_id, record_kind, record_id, authority_version) VALUES (?, 'state', ?, 7)",
                (org, Uuid::nil()),
            )
            .await
            .expect("org state");
        }
        let org = owner_org.unwrap_or_else(Uuid::new_v4);
        for group in standing["groups"].as_array().into_iter().flatten() {
            admin
            .query_unpaged(
                "INSERT INTO control.actor_group_members_by_principal (tenant_id, principal_kind, principal_id, group_id) VALUES (?, 'user', ?, ?)",
                (org, account, ids.uuid(group.as_str().expect("group"))),
            )
            .await
            .expect("group membership");
        }
        for domain in standing["security_domains"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let domain = ids.uuid(domain.as_str().expect("domain"));
            admin
            .query_unpaged(
                "INSERT INTO control.security_domain_members_by_principal (owner_org, member_type, member_id, domain_id, authority_version) VALUES (?, 'account', ?, ?, 3)",
                (org, account, domain),
            )
            .await
            .expect("domain membership");
            admin
            .query_unpaged(
                "INSERT INTO control.security_domain_authority (domain_id, record_kind, record_id, authority_version, status, owner_org) VALUES (?, 'state', ?, 3, 'active', ?)",
                (domain, Uuid::nil(), org),
            )
            .await
            .expect("domain state");
        }
        if standing["platform_admin"].as_bool() == Some(true) {
            admin
                .query_unpaged(
                    "INSERT INTO control.accounts (account_id, is_admin) VALUES (?, true)",
                    (account,),
                )
                .await
                .expect("platform admin");
        }
    }

    /// Every parity case, written to the real control tables and read back by the
    /// CQL reader as the `memory_grant_reader` login, must give the fixture's
    /// answer — the same answer the hermetic parity test pins.
    #[tokio::test]
    async fn every_parity_case_round_trips_through_the_real_reader() {
        let (admin, login, password) = provision().await;
        let fixture = fx::load();
        let reader = reader(&login, &password);
        let mut checked = 0;
        for case in fixture["cases"].as_array().expect("cases") {
            let name = case["name"].as_str().expect("name");
            let ids = fx::Ids::fresh(&fixture);
            let shift = chrono::Utc::now() - fx::now(&fixture);
            let (account, tenant) = write_case(&admin, &ids, case, shift).await;
            let answer = reader
                .account_access(account, &[tenant])
                .await
                .unwrap_or_else(|e| {
                    panic!("{name}: the reader must read the contract tables: {e}")
                });
            let actual = answer[&tenant]
                .as_ref()
                .map(|a| a.access.map(|access| (access.right, access.basis)))
                .map_err(|refusal| refusal.code().to_string());
            assert_eq!(
                actual,
                fx::expected(&case["expect"]),
                "parity case {name:?}"
            );
            if let Ok(served) = &answer[&tenant] {
                assert_eq!(
                    served.audit_required,
                    fx::expected_audit(&case["expect"]),
                    "audit in parity case {name:?}"
                );
            }
            checked += 1;
        }
        assert!(checked >= 15);
    }

    /// The super-admin audit row is written as the reader login into
    /// `audit.memory_access_events` (migration 45), and the login cannot write
    /// the control plane's own `audit.events`.
    #[tokio::test]
    async fn the_superadmin_audit_is_appended_to_the_memory_access_table_only() {
        let (admin, login, password) = provision().await;
        let reader = reader(&login, &password);
        let event = SuperadminAccessEvent {
            tenant_id: Uuid::new_v4(),
            account_id: Uuid::new_v4(),
            operation: "tools/call:search".into(),
            jti: Uuid::new_v4(),
            device: Some("dev-1".into()),
        };
        reader
            .append_superadmin_audit(&event)
            .await
            .expect("the reader login may append its audit row");
        let rows = admin
        .query_unpaged(
            "SELECT event_type, actor, payload FROM audit.memory_access_events WHERE tenant_id = ? AND year_month = ?",
            (event.tenant_id, chrono::Utc::now().format("%Y-%m").to_string()),
        )
        .await
        .expect("read back")
        .rows_typed::<(String, String, String)>()
        .expect("rows")
        .collect::<Result<Vec<_>, _>>()
        .expect("decode");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "tenant.superadmin_access");
        assert_eq!(rows[0].1, format!("account:{}", event.account_id));
        let payload: Value = serde_json::from_str(&rows[0].2).unwrap();
        assert_eq!(payload["jti"], event.jti.to_string());

        let as_reader = session(&login, &password).await;
        let forbidden = as_reader
        .query_unpaged(
            "INSERT INTO audit.events (tenant_id, year_month, event_id, event_type, actor, payload) VALUES (?, '2026-10', ?, 'x', 'y', 'z')",
            (
                Uuid::new_v4(),
                scylla::frame::value::CqlTimeuuid::from(Uuid::now_v1(&[1, 2, 3, 4, 5, 6])),
            ),
        )
        .await;
        assert!(
            forbidden.is_err(),
            "the reader login must not write audit.events"
        );
        let grant_write = exec(
        &as_reader,
        "INSERT INTO control.memory_tenant_grants (tenant_id, principal_type, principal_id, access_right, authority_version) VALUES (00000000-0000-0000-0000-000000000001, 'account', 'x', 'admin', 1)",
    )
    .await;
        assert!(
            grant_write.is_err(),
            "the reader login must not write grants"
        );
    }

    /// A stale org-role projection (its version is not the org authority's) is
    /// no role at all: deny-safe.
    #[tokio::test]
    async fn a_stale_org_role_projection_grants_nothing() {
        let (admin, login, password) = provision().await;
        let (org, tenant, account) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        admin
            .query_unpaged(
                STATE_INSERT,
                (
                    tenant,
                    Uuid::nil(),
                    1_i64,
                    1_i64,
                    "active",
                    "org",
                    Some(org),
                    None::<Uuid>,
                    0_i32,
                ),
            )
            .await
            .unwrap();
        admin
        .query_unpaged(
            "INSERT INTO control.org_authority_by_account (account_id, org_id, role, authority_version) VALUES (?, ?, 'owner', 4)",
            (account, org),
        )
        .await
        .unwrap();
        admin
        .query_unpaged(
            "INSERT INTO control.organization_authority (org_id, record_kind, record_id, authority_version) VALUES (?, 'state', ?, 5)",
            (org, Uuid::nil()),
        )
        .await
        .unwrap();
        let answer = reader(&login, &password)
            .account_access(account, &[tenant])
            .await
            .unwrap();
        assert_eq!(
            answer[&tenant].as_ref().unwrap().access,
            None,
            "a stale owner role must not make the account an org manager"
        );
    }

    /// Answers are reused for up to 30 s, then re-read: a revocation reaches this
    /// server within the cache bound.
    #[tokio::test]
    async fn a_cached_answer_is_reused_and_a_new_reader_sees_the_revocation() {
        let (admin, login, password) = provision().await;
        let (tenant, account) = (Uuid::new_v4(), Uuid::new_v4());
        admin
            .query_unpaged(
                STATE_INSERT,
                (
                    tenant,
                    Uuid::nil(),
                    1_i64,
                    1_i64,
                    "active",
                    "org",
                    Some(Uuid::new_v4()),
                    None::<Uuid>,
                    1_i32,
                ),
            )
            .await
            .unwrap();
        admin
            .query_unpaged(
                GRANT_INSERT,
                (
                    tenant,
                    "account",
                    account.to_string(),
                    "write",
                    None::<chrono::DateTime<chrono::Utc>>,
                    1_i64,
                ),
            )
            .await
            .unwrap();
        let cached = reader(&login, &password);
        let first = cached.account_access(account, &[tenant]).await.unwrap();
        assert!(first[&tenant].as_ref().unwrap().access.is_some());

        // Revoke: the grant row goes and the state row's count follows.
        admin
        .query_unpaged(
            "DELETE FROM control.memory_tenant_grants WHERE tenant_id = ? AND principal_type = 'account' AND principal_id = ?",
            (tenant, account.to_string()),
        )
        .await
        .unwrap();
        admin
            .query_unpaged(
                STATE_INSERT,
                (
                    tenant,
                    Uuid::nil(),
                    2_i64,
                    2_i64,
                    "active",
                    "org",
                    Some(Uuid::new_v4()),
                    None::<Uuid>,
                    0_i32,
                ),
            )
            .await
            .unwrap();
        let again = cached.account_access(account, &[tenant]).await.unwrap();
        assert_eq!(
            again[&tenant], first[&tenant],
            "within 30 s the cached answer stands"
        );
        let fresh = reader(&login, &password)
            .account_access(account, &[tenant])
            .await
            .unwrap();
        assert_eq!(
            fresh[&tenant].as_ref().unwrap().access,
            None,
            "a fresh read sees the revocation"
        );
    }

    /// A login without the reader role cannot read the contract tables, and the
    /// reader reports that as unavailable — the request is refused, never served.
    #[tokio::test]
    async fn a_login_without_the_reader_role_is_unavailable_not_permissive() {
        let (admin, _, _) = provision().await;
        let login = format!("fmem_norole_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let password = Uuid::new_v4().to_string();
        exec(
            &admin,
            &format!("CREATE ROLE {login} WITH PASSWORD = '{password}' AND LOGIN = true"),
        )
        .await
        .unwrap();
        let error = reader(&login, &password)
            .account_access(Uuid::new_v4(), &[Uuid::new_v4()])
            .await
            .unwrap_err();
        assert!(error.0.contains("reading tenant"), "{error}");
    }
}
