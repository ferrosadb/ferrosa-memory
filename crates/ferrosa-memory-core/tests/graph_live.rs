//! Live integration test against Ferrosa's public graph HTTP endpoint.
//!
//! Graph-owned writes should go through public Cypher mutations, not direct
//! INSERTs into graph backing tables.
//!
//! `needs_cluster` targets the isolated test cluster via
//! FERROSA_TEST_GRAPH_URL / FERROSA_TEST_KEYSPACE so the suite stays portable
//! across local dev (test cluster on 17974) and CI (same env vars exported by
//! the integration job):
//!
//!   scripts/start-test-cluster.sh
//!   export $(scripts/start-test-cluster.sh --env)
//!   cargo nextest run --profile needs_cluster -p ferrosa-memory-core --test graph_live
//!
//! `needs_auth_node` asserts graph AUTHORIZATION, which only means something
//! on a node that enforces auth. The test cluster runs with auth disabled, so
//! that test targets the auth-enforcing node instead:
//!
//!   FMEM_AUTH_TEST_CQL=127.0.0.1:29642 FMEM_AUTH_TEST_GRAPH_URL=http://127.0.0.1:29674 \
//!     cargo nextest run --profile needs_auth_node -p ferrosa-memory-core --test graph_live

async fn connect_graph(
    http_url: &str,
    keyspace: &str,
    username: &str,
    password: &str,
) -> ferrosa_memory_core::graph::GraphClient {
    ferrosa_memory_core::graph::GraphClient::connect(&ferrosa_memory_core::graph::GraphConfig {
        http_url: http_url.into(),
        username: username.into(),
        password: password.into(),
        keyspace: keyspace.into(),
    })
    .await
    .unwrap_or_else(|e| panic!("graph connect to {http_url} as {username} failed: {e}"))
}

mod needs_cluster {
    use super::connect_graph;
    use ferrosa_memory_core::graph::GraphClient;
    use ferrosa_memory_core::test_cluster::TestClusterConfig;
    use uuid::Uuid;

    async fn admin_graph() -> GraphClient {
        let cfg = TestClusterConfig::from_env_or_panic();
        connect_graph(
            &cfg.graph_url,
            &cfg.keyspace,
            "ferrosa_admin",
            "ferrosa_admin",
        )
        .await
    }

    #[tokio::test]
    async fn graph_health_check() {
        // `connect` runs the health check; reaching here means it passed.
        admin_graph().await;
    }

    #[tokio::test]
    async fn match_empty_returns_no_rows() {
        let client = admin_graph().await;
        let fake_id = Uuid::new_v4();
        let ancestors = client
            .get_fold_ancestors(fake_id, Uuid::new_v4(), 5)
            .await
            .expect("MATCH query failed");
        assert!(ancestors.is_empty());
    }

    #[tokio::test]
    async fn public_graph_write_round_trip_for_co_occurs_edges() {
        let client = admin_graph().await;
        let tenant_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let entity_a = Uuid::new_v4();
        let entity_b = Uuid::new_v4();

        client
            .put_co_occurs_edge(tenant_id, session_id, entity_a, entity_b, 0.75)
            .await
            .expect("public graph mutation should succeed");

        let related = client
            .list_co_occurs_edges(tenant_id)
            .await
            .expect("MATCH query should succeed after public write");
        assert!(
            related.iter().any(|row| row.src_id == entity_a
                && row.dst_id == entity_b
                && (row.strength - 0.75).abs() < f32::EPSILON),
            "public graph reads must observe the co-occurs write"
        );

        client
            .set_co_occurs_decayed(tenant_id, entity_a, entity_b, 0.5, jiff::Timestamp::now())
            .await
            .expect("relationship property update should succeed");
        let rows = client
            .list_co_occurs_edges(tenant_id)
            .await
            .expect("co-occurs listing should succeed");
        assert!(
            rows.iter().any(|row| row.src_id == entity_a
                && row.dst_id == entity_b
                && (row.strength - 0.5).abs() < f32::EPSILON
                && row.last_decayed.is_some()),
            "updated strength and decay time must be visible through the public graph path"
        );

        client
            .delete_co_occurs_edge(tenant_id, entity_a, entity_b)
            .await
            .expect("relationship delete should succeed");
        let rows = client
            .list_co_occurs_edges(tenant_id)
            .await
            .expect("co-occurs listing should succeed");
        assert!(
            !rows
                .iter()
                .any(|row| row.src_id == entity_a && row.dst_id == entity_b),
            "deleted relationship must no longer appear"
        );
    }

    /// A retract marks every edge of an item through the graph API (migration
    /// 78) and a restore removes the marks. Marked edges are hidden from every
    /// reader; unmarked, they come back with their properties unchanged. A
    /// hard delete still removes a SUPERSEDES edge outright.
    #[tokio::test]
    async fn retract_marks_hide_every_edge_and_unmarking_restores_them() {
        let client = admin_graph().await;
        let (tenant_id, session_id) = (Uuid::new_v4(), Uuid::new_v4());
        let (item, a, b, c, d, fold) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let (new_fact, old_fact) = (Uuid::new_v4(), Uuid::new_v4());
        client
            .put_typed_edge(tenant_id, session_id, item, "RELATES_TO", a, 0.7, None)
            .await
            .expect("typed edge out");
        client
            .put_typed_edge(tenant_id, session_id, b, "CAUSES", item, 0.3, None)
            .await
            .expect("typed edge in");
        client
            .put_mentioned_in_edge(tenant_id, session_id, item, fold)
            .await
            .expect("MENTIONED_IN write");
        client
            .put_co_occurs_edge(tenant_id, session_id, item, c, 0.6)
            .await
            .expect("CO_OCCURS_WITH as entity_a");
        client
            .put_co_occurs_edge(tenant_id, session_id, d, item, 0.4)
            .await
            .expect("CO_OCCURS_WITH as entity_b");
        let missing = client
            .put_supersedes_edge(tenant_id, item, new_fact, old_fact)
            .await
            .expect_err("missing Fact endpoints must not be invented or acknowledged");
        assert!(
            missing
                .to_string()
                .contains("requires both persisted Fact endpoints")
                || missing
                    .to_string()
                    .contains("missing required scoped key columns"),
            "{missing:#}"
        );
        // Production writes temporal facts before linking them. Persist complete
        // scoped Fact vertices, including their event_time clustering key.
        for event_id in [new_fact, old_fact] {
            client.execute_mutation(&format!(
                "MERGE (n:Fact {{tenant_id: '{tenant_id}', entity_id: '{item}', event_time: '2026-11-03T00:00:00+00:00', event_id: '{event_id}'}}) RETURN n"
            )).await.expect("persist the complete Fact endpoint");
        }
        client
            .put_supersedes_edge(tenant_id, item, new_fact, old_fact)
            .await
            .expect("SUPERSEDES write");
        let co_occurs = |rows: Vec<ferrosa_memory_core::graph::CoOccursEdgeRow>| {
            let mut rows: Vec<String> = rows.iter().map(|r| format!("{r:?}")).collect();
            rows.sort();
            rows
        };
        let count_before = client.count_edges(tenant_id).await.expect("count");
        assert_eq!(count_before, 6);
        let co_before = co_occurs(client.list_co_occurs_edges(tenant_id).await.unwrap());
        assert_eq!(co_before.len(), 2);

        let forget_id = Uuid::new_v4();
        client
            .set_entity_edges_retracted(tenant_id, session_id, item, Some(forget_id))
            .await
            .expect("mark the item's edges");
        client
            .set_supersedes_retracted(tenant_id, item, Some(forget_id))
            .await
            .expect("mark the item's SUPERSEDES");
        assert_eq!(client.count_edges(tenant_id).await.expect("count"), 0);
        assert!(
            client
                .list_co_occurs_edges(tenant_id)
                .await
                .unwrap()
                .is_empty()
        );
        for id in [item, b] {
            assert!(
                client
                    .find_related_entities(tenant_id, id, session_id, 1)
                    .await
                    .unwrap()
                    .is_empty(),
                "no typed edge of a retracted item is traversed"
            );
        }
        assert!(
            client
                .list_typed_edges_to(tenant_id, session_id, item)
                .await
                .unwrap()
                .is_empty()
        );

        client
            .set_entity_edges_retracted(tenant_id, session_id, item, None)
            .await
            .expect("unmark the item's edges");
        client
            .set_supersedes_retracted(tenant_id, item, None)
            .await
            .expect("unmark the item's SUPERSEDES");
        assert_eq!(
            client.count_edges(tenant_id).await.expect("count"),
            count_before
        );
        assert_eq!(
            co_occurs(client.list_co_occurs_edges(tenant_id).await.unwrap()),
            co_before,
            "strength and the reinforcement and decay times are unchanged"
        );
        assert_eq!(
            client
                .find_related_entities(tenant_id, item, session_id, 1)
                .await
                .unwrap(),
            vec![a.to_string()]
        );

        client
            .delete_supersedes_edge(tenant_id, new_fact, old_fact)
            .await
            .expect("SUPERSEDES delete");
        assert_eq!(
            client.count_edges(tenant_id).await.expect("count"),
            count_before - 1
        );
    }
}

mod needs_auth_node {
    use super::connect_graph;
    use ferrosa_memory_core::config::FerrosaCqlConfig;
    use ferrosa_memory_core::cql_storage::connect_session;
    use ferrosa_memory_core::migration::{
        run_migrations, set_auth_bootstrap_enabled, set_runtime_role,
    };
    use uuid::Uuid;

    fn required(name: &str) -> String {
        std::env::var(name).unwrap_or_else(|_| {
            panic!(
                "{name} is not set: this test needs the auth-enforcing node (see the module \
                 docs); it runs under `cargo nextest run --profile needs_auth_node`"
            )
        })
    }

    fn loopback(name: &str, value: &str) {
        assert!(
            value.starts_with("127.0.0.1:") || value.starts_with("http://127.0.0.1:"),
            "refusing a non-loopback {name}={value}: this test creates schema and grants"
        );
    }

    /// A dedicated SELECT-only principal may read the graph but cannot write.
    /// The configured runtime role intentionally receives broader keyspace
    /// grants from migration102, so it cannot characterize read-only denial.
    /// Admin writes and the same principal's CQL denial are positive controls.
    #[tokio::test]
    async fn a_select_only_role_is_denied_direct_graph_mutations() {
        let cql = required("FMEM_AUTH_TEST_CQL");
        let graph_url = required("FMEM_AUTH_TEST_GRAPH_URL");
        loopback("FMEM_AUTH_TEST_CQL", &cql);
        loopback("FMEM_AUTH_TEST_GRAPH_URL", &graph_url);
        let keyspace = std::env::var("FMEM_AUTH_TEST_GRAPH_KEYSPACE")
            .unwrap_or_else(|_| "agent_memory_auth_graph".into());

        set_auth_bootstrap_enabled(true);
        set_runtime_role("ferrosa_user");
        let cql_config = FerrosaCqlConfig {
            contact_points: vec![cql.clone()],
            keyspace: keyspace.clone(),
            replication_factor: 1,
            consistency: "ONE".into(),
            username: "ferrosa_admin".into(),
            password: "ferrosa_admin".into(),
            admin_username: None,
            admin_password: None,
            auth_enabled: Some(true),
            tls_ca_path: None,
            tls_skip_hostname_verify: false,
        };
        let admin_session = connect_session(&cql_config, "ferrosa_admin", "ferrosa_admin")
            .await
            .unwrap_or_else(|e| panic!("connect to {cql} as ferrosa_admin: {e:#}"));
        run_migrations(&admin_session, &keyspace)
            .await
            .expect("migrations + runtime grants as admin");

        // A fresh principal has no inherited/bootstrap grants. Modern
        // deserialization keeps the native controls on the exact same table.
        let native_admin = scylla::SessionBuilder::new()
            .known_node(&cql)
            .user("ferrosa_admin", "ferrosa_admin")
            .build()
            .await
            .expect("native admin session");
        let role = format!("graph_reader_{}", Uuid::new_v4().simple());
        let password = "owned-graph-read-only-fixture";
        native_admin.query_unpaged(format!(
            "CREATE ROLE {role} WITH PASSWORD = '{password}' AND LOGIN = true AND SUPERUSER = false"
        ), ()).await.expect("create the uniquely owned read-only principal");
        native_admin
            .query_unpaged(format!("GRANT SELECT ON KEYSPACE {keyspace} TO {role}"), ())
            .await
            .expect("grant only SELECT to the fixture principal");
        let permissions = native_admin
            .query_unpaged(format!("LIST ALL PERMISSIONS OF {role}"), ())
            .await
            .expect("effective permissions")
            .into_rows_result()
            .expect("permission rows");
        let permissions: Vec<_> = permissions
            .rows::<(String, String, String)>()
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            !permissions.is_empty(),
            "the SELECT grant must be effective"
        );
        assert!(
            permissions
                .iter()
                .all(|(owner, _, permission)| owner == &role && permission == "SELECT"),
            "unexpected effective grants: {permissions:?}"
        );
        let native_user = scylla::SessionBuilder::new()
            .known_node(&cql)
            .user(&role, password)
            .build()
            .await
            .expect("native read-only principal session");

        let tenant_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let (entity_a, entity_b) = (Uuid::new_v4(), Uuid::new_v4());

        let admin = connect_graph(&graph_url, &keyspace, "ferrosa_admin", "ferrosa_admin").await;
        admin
            .put_co_occurs_edge(tenant_id, session_id, entity_a, entity_b, 0.5)
            .await
            .expect("positive control: ferrosa_admin's public graph mutation must succeed");

        let user = connect_graph(&graph_url, &keyspace, &role, password).await;
        let visible = user
            .list_co_occurs_edges(tenant_id)
            .await
            .expect("the SELECT-only principal must be able to READ the graph it was granted");
        assert!(
            visible
                .iter()
                .any(|row| row.src_id == entity_a && row.dst_id == entity_b),
            "the SELECT-only principal must see the admin's edge: {visible:?}"
        );

        let denied = native_user.query_unpaged(format!(
            "INSERT INTO {keyspace}.co_occurs_with (entity_a, entity_b, tenant_id, session_id, strength) VALUES ({entity_b}, {entity_a}, {tenant_id}, {session_id}, 1.0)"
        ), ()).await.expect_err("same principal CQL MODIFY on the same table must be denied");
        assert!(
            matches!(
                denied,
                scylla::transport::errors::QueryError::DbError(
                    scylla::transport::errors::DbError::Unauthorized,
                    _
                )
            ),
            "typed CQL permission denial required: {denied:?}"
        );

        async fn ids(session: &scylla::Session, query: String) -> Vec<Uuid> {
            let rows = session
                .query_unpaged(query, ())
                .await
                .expect("bounded physical read")
                .into_rows_result()
                .expect("physical rows");
            let mut ids: Vec<_> = rows
                .rows::<(Uuid,)>()
                .unwrap()
                .map(|row| row.expect("UUID identity").0)
                .collect();
            ids.sort();
            ids
        }
        let nodes = format!(
            "SELECT entity_id FROM {keyspace}.entity_store WHERE tenant_id = {tenant_id} AND session_id = {session_id} LIMIT 3"
        );
        let forward = format!(
            "SELECT entity_b FROM {keyspace}.co_occurs_with WHERE entity_a = {entity_a} LIMIT 2"
        );
        let reverse = format!(
            "SELECT entity_b FROM {keyspace}.co_occurs_with WHERE entity_a = {entity_b} LIMIT 2"
        );
        let before = (
            ids(&native_admin, nodes.clone()).await,
            ids(&native_admin, forward.clone()).await,
            ids(&native_admin, reverse.clone()).await,
        );
        assert_eq!(before.0.len(), 2, "admin created both scoped vertices");
        assert_eq!(before.1, vec![entity_b]);
        assert!(before.2.is_empty(), "CQL denial left no reverse edge");
        let attempted = user
            .put_co_occurs_edge(tenant_id, session_id, entity_b, entity_a, 1.0)
            .await;
        let after = (
            ids(&native_admin, nodes).await,
            ids(&native_admin, forward).await,
            ids(&native_admin, reverse).await,
        );
        let err = attempted.expect_err("SELECT-only principal should not mutate public graph");
        assert_eq!(
            after, before,
            "denied Graph mutation changed physical vertices/edges"
        );
        assert!(
            err.to_string().contains("permission denied"),
            "expected permission denied, got: {err}"
        );
        native_admin
            .query_unpaged(format!("DROP ROLE {role}"), ())
            .await
            .expect("remove the owned fixture principal");
    }
}
