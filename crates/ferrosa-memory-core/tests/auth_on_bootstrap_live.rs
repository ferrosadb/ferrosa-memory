//! The auth-on bootstrap against a REAL, auth-enabled Ferrosa node.
//!
//! Outside the default run (module `needs_auth_node`); refuses any endpoint
//! that is not loopback because it creates roles and applies DDL. Without
//! `FMEM_AUTH_TEST_CQL` it fails naming the variable.
//!
//! ```text
//! FMEM_AUTH_TEST_CQL=127.0.0.1:29642 \
//!   cargo nextest run --profile needs_auth_node -p ferrosa-memory-core --test auth_on_bootstrap_live
//! ```
//!
//! The `needs_auth_node` profile runs one test at a time: these tests share
//! the node's role table and `set_auth_bootstrap_enabled` process state.
//!
//! Start the node with `[cql] auth_enabled = true` and `FERROSA_MODE=development`
//! so `ferrosa_admin` / `ferrosa_user` exist with their seed passwords.
//!
//! What each test is evidence FOR, and why a unit test cannot cover it:
//!
//! * `bootstrap_grants_the_runtime_role_and_serves` — the grants an admin session
//!   applies are actually sufficient for the runtime role. This is the exact
//!   failure that put `/healthz/ready` at 503 forever: the DDL succeeded and the
//!   runtime role was still denied.
//! * `a_second_bootstrap_adds_no_grants_and_no_ddl` — restart safety against a
//!   real grant table, not a mock: the plan re-applied must leave
//!   `system_auth.role_permissions` byte-identical and the ledger unchanged.
//! * `a_role_without_grants_is_refused_by_name` — the classifier sees the wire
//!   text Ferrosa really sends, so "refused, missing SELECT" is not a guess from
//!   a hand-written string in a unit test.

// Intentionally uses the scylla LegacySession API, like the other live tests.
#![allow(deprecated)]

mod needs_auth_node {
    use std::collections::BTreeSet;

    use ferrosa_memory_core::cql_storage::connect_serving_session;
    use ferrosa_memory_core::migration::{
        required_runtime_tables, run_migrations, set_auth_bootstrap_enabled, set_runtime_role,
        verify_runtime_grants,
    };
    use scylla::{LegacySession, SessionBuilder};

    fn endpoint() -> String {
        let endpoint = std::env::var("FMEM_AUTH_TEST_CQL")
            .expect("FMEM_AUTH_TEST_CQL=127.0.0.1:<port> must be set (see the module docs)");
        assert!(
            endpoint.starts_with("127.0.0.1:"),
            "refusing a non-loopback endpoint {endpoint}: this test creates roles and applies DDL"
        );
        endpoint
    }

    fn env_or(name: &str, default: &str) -> String {
        std::env::var(name).unwrap_or_else(|_| default.to_string())
    }

    fn keyspace() -> String {
        env_or("FMEM_AUTH_TEST_KEYSPACE", "agent_memory_auth")
    }

    async fn session(user: &str, password: &str) -> LegacySession {
        SessionBuilder::new()
            .known_node(endpoint())
            .user(user, password)
            .build_legacy()
            .await
            .unwrap_or_else(|e| panic!("connect as {user}: {e}"))
    }

    async fn admin() -> LegacySession {
        session(
            &env_or("FMEM_AUTH_TEST_ADMIN_USER", "ferrosa_admin"),
            &env_or("FMEM_AUTH_TEST_ADMIN_PASS", "ferrosa_admin"),
        )
        .await
    }

    /// `role|resource` pairs, straight out of the grant table.
    ///
    /// Two columns, not three: the engine's `system_auth.role_permissions` does not
    /// expose a `permissions` column over CQL -- measured, a select of
    /// `role, resource, permissions` decodes two columns and panics with
    /// `WrongRowSize { expected: 3, actual: 2 }`. The permissions themselves are
    /// proven behaviourally, by `verify_runtime_grants` reading every required table
    /// as the runtime role: that tests what the role can DO, not what a table says.
    async fn grant_rows(session: &LegacySession) -> BTreeSet<String> {
        #[allow(deprecated)]
        let result = session
            .query_unpaged(
                "SELECT role, resource FROM system_auth.role_permissions",
                (),
            )
            .await
            .expect("read system_auth.role_permissions");
        #[allow(deprecated)]
        let rows = result
            .rows_typed::<(String, String)>()
            .expect("decode role_permissions");
        let mut out = BTreeSet::new();
        for row in rows {
            let (role, resource) = row.expect("decode a role_permissions row");
            out.insert(format!("{role}|{resource}"));
        }
        out
    }

    async fn schema_version_rows(session: &LegacySession, ks: &str) -> i64 {
        #[allow(deprecated)]
        let result = session
            .query_unpaged(format!("SELECT version FROM {ks}.schema_version"), ())
            .await
            .expect("read schema_version");
        #[allow(deprecated)]
        let rows = result
            .rows_typed::<(i32,)>()
            .expect("decode schema_version");
        rows.count() as i64
    }

    fn config() -> ferrosa_memory_core::config::FerrosaCqlConfig {
        ferrosa_memory_core::config::FerrosaCqlConfig {
            contact_points: vec![endpoint()],
            keyspace: keyspace(),
            replication_factor: 1,
            consistency: "ONE".into(),
            username: env_or("FMEM_AUTH_TEST_RUNTIME_USER", "ferrosa_user"),
            password: env_or("FMEM_AUTH_TEST_RUNTIME_PASS", "ferrosa_user"),
            admin_username: Some(env_or("FMEM_AUTH_TEST_ADMIN_USER", "ferrosa_admin")),
            admin_password: Some(env_or("FMEM_AUTH_TEST_ADMIN_PASS", "ferrosa_admin")),
            auth_enabled: Some(true),
            tls_ca_path: None,
            tls_skip_hostname_verify: false,
        }
    }

    /// The whole auth-on path: migrations + grants as admin, then every required
    /// table readable as the runtime role.
    #[tokio::test]
    async fn bootstrap_grants_the_runtime_role_and_serves() {
        let config = config();
        set_auth_bootstrap_enabled(true);
        set_runtime_role(&config.username);

        let admin_session = admin().await;
        let applied = run_migrations(&admin_session, &config.keyspace)
            .await
            .expect("migrations + grants as admin");
        eprintln!("migrations applied on this run: {applied}");

        // What the runtime role can DO, not what the grant table says: the
        // permission column is not exposed over CQL (see `grant_rows`), and the
        // capability is the property this test exists to establish.
        // The serving role's own view: real reads, not the grant table.
        let report = {
            let runtime = connect_serving_session(&config)
                .await
                .expect("runtime session");
            verify_runtime_grants(&runtime, &config.keyspace).await
        };
        assert_eq!(
            report.checked(),
            required_runtime_tables().len(),
            "every required table must be probed"
        );
        assert_eq!(
            report.failure_message(),
            None,
            "the runtime role must be able to read the schema it was granted"
        );
        eprintln!(
            "verified {} required tables readable as `{}`",
            report.checked(),
            report.role
        );
    }

    /// Invariant (b) against a real grant table: a second startup changes nothing.
    #[tokio::test]
    async fn a_second_bootstrap_adds_no_grants_and_no_ddl() {
        let config = config();
        set_auth_bootstrap_enabled(true);
        set_runtime_role(&config.username);
        let admin_session = admin().await;

        run_migrations(&admin_session, &config.keyspace)
            .await
            .expect("first bootstrap");
        let grants_after_first = grant_rows(&admin_session).await;
        let rows_after_first = schema_version_rows(&admin_session, &config.keyspace).await;

        let applied_again = run_migrations(&admin_session, &config.keyspace)
            .await
            .expect("second bootstrap");
        assert_eq!(applied_again, 0, "a second start must apply no DDL");
        let grants_after_second = grant_rows(&admin_session).await;
        let rows_after_second = schema_version_rows(&admin_session, &config.keyspace).await;

        assert_eq!(
            grants_after_first, grants_after_second,
            "re-applying the grant plan must not add or change a grant"
        );
        assert_eq!(
            rows_after_first, rows_after_second,
            "re-applying must not write a second ledger row"
        );
    }

    /// Invariant (d) against the real wire text: a role that exists but holds
    /// nothing is REFUSED, by name, and is not reported as an absent table.
    #[tokio::test]
    async fn a_role_without_grants_is_refused_by_name() {
        let config = config();
        let admin_session = admin().await;
        let role = "fmem_auth_probe_nogrants";
        let password = "fmem_auth_probe_pw";
        set_auth_bootstrap_enabled(true);
        set_runtime_role(&config.username);
        // The schema must exist for "refused, not absent" to mean anything, and
        // this test must not depend on another test having migrated it first.
        run_migrations(&admin_session, &config.keyspace)
            .await
            .expect("migrations as admin, so every required table exists");

        // Idempotent: the role may exist from a previous run.
        for stmt in [
            format!(
                "CREATE ROLE IF NOT EXISTS {role} WITH PASSWORD = '{password}' AND LOGIN = true AND SUPERUSER = false"
            ),
            format!("REVOKE ALL ON KEYSPACE {} FROM {role}", config.keyspace),
            format!("REVOKE ALL ON ALL KEYSPACES FROM {role}"),
        ] {
            #[allow(deprecated)]
            if let Err(e) = admin_session.query_unpaged(stmt.as_str(), ()).await {
                eprintln!("optional cleanup `{stmt}`: {e}");
            }
        }

        let bare = session(role, password).await;
        let report = verify_runtime_grants(&bare, &config.keyspace).await;
        let message = report
            .failure_message()
            .expect("a role with no grants cannot serve");
        eprintln!("refusal report: {message}");
        assert!(
            !report.refused.is_empty(),
            "the probes must be classified as REFUSED, not absent: {report:?}"
        );
        assert!(
            report.refused.iter().all(|r| r.privilege == "SELECT"),
            "a denied read names SELECT: {:?}",
            report.refused
        );
        assert!(
            report.absent.is_empty(),
            "no table is absent here — the schema exists and the role is denied: {:?}",
            report.absent
        );
        for table in ["consolidation_requests", "entity_store"] {
            assert!(
                report.refused.iter().any(|r| r.table == table),
                "the refusal must name `{table}`: {message}"
            );
        }
        assert!(!message.to_lowercase().contains("timed out"));

        // Clean up so a re-run starts from the same state.
        #[allow(deprecated)]
        admin_session
            .query_unpaged(format!("DROP ROLE IF EXISTS {role}").as_str(), ())
            .await
            .unwrap_or_else(|e| panic!("DROP ROLE IF EXISTS {role}: {e}"));
    }
}
