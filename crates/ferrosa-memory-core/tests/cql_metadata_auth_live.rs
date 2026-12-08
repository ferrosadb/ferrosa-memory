//! Characterize the pinned driver's metadata refresh under least privilege.
//! Correctness: a disposable auth-enforcing node accepts application SELECTs
//! while the exact optional metadata query exposes its authorization failure.
//! Last revised: 2026-11-02
//! Last changed: Added active DT-84 characterization through the real factory.

mod needs_auth_node {
    use ferrosa_memory_core::{config::parse_config, cql_storage::connect_session};
    use scylla::SessionBuilder;

    #[tokio::test]
    async fn serving_metadata_refresh_preserves_least_privilege_application_reads() {
        let endpoint = std::env::var("FMEM_GRANTS_TEST_CQL")
            .expect("FMEM_GRANTS_TEST_CQL must name a disposable auth-enabled node");
        assert!(
            endpoint.starts_with("127.0.0.1:"),
            "disposable loopback only"
        );
        let admin = SessionBuilder::new()
            .known_node(&endpoint)
            .user("ferrosa_admin", "ferrosa_admin")
            .fetch_schema_metadata(false)
            .build()
            .await
            .expect("admin fixture login");
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let role = format!("metadata_{}", &suffix[..12]);
        let keyspace = format!("metadata_{}", &suffix[..12]);
        for query in [
            format!(
                "CREATE KEYSPACE {keyspace} WITH replication = {{'class': 'SimpleStrategy', 'replication_factor': 1}}"
            ),
            format!("CREATE TABLE {keyspace}.probe (id int PRIMARY KEY, value text)"),
            format!("INSERT INTO {keyspace}.probe (id,value) VALUES (1,'readable')"),
            format!("CREATE ROLE {role} WITH PASSWORD = '{suffix}' AND LOGIN = true"),
            format!("GRANT SELECT ON KEYSPACE {keyspace} TO {role}"),
        ] {
            admin
                .query_unpaged(query, ())
                .await
                .expect("provision disposable least-privilege role");
        }
        let config = parse_config(&format!("[ferrosa]\ncontact_points = [\"{endpoint}\"]\n"))
            .unwrap()
            .ferrosa;
        let serving = connect_session(&config, &role, &suffix)
            .await
            .expect("serving session establishes despite initial dummy metadata");
        // The product factory still returns the legacy API. Refresh uses its real
        // resources; typed probes use the same pinned driver and identity without
        // adding deprecated query calls to new regression coverage.
        let probe = SessionBuilder::new()
            .known_node(&endpoint)
            .user(&role, &suffix)
            .build()
            .await
            .unwrap();
        probe
            .query_unpaged(
                format!("SELECT value FROM {keyspace}.probe WHERE id = 1"),
                (),
            )
            .await
            .expect("application SELECT remains usable");
        let refresh = serving.refresh_metadata().await;
        println!("METADATA_REFRESH={refresh:?}");
        let query =
            "select keyspace_name, table_name, partitioner from system_schema.scylla_tables";
        let optional = probe.query_unpaged(query, ()).await;
        println!("METADATA_QUERY={query}; REQUEST_OPCODE=0x07; RESULT={optional:?}");
        let error = optional.expect_err("optional metadata query must fail on historical engine");
        let bad = SessionBuilder::new()
            .known_node(&endpoint)
            .user("desktop_metadata_invalid_role", "invalid")
            .build()
            .await;
        assert!(
            bad.is_err(),
            "negative control: authentication must be enforced"
        );
        admin
            .query_unpaged(format!("DROP KEYSPACE {keyspace}"), ())
            .await
            .unwrap();
        admin
            .query_unpaged(format!("DROP ROLE {role}"), ())
            .await
            .unwrap();
        assert!(
            refresh.is_ok(),
            "serving metadata refresh must succeed without administrative grants: {refresh:?}; optional query: {error:?}"
        );
    }
}
