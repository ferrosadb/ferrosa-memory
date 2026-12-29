//! Live coverage for typed edges between a session's entity and one of a shared
//! type, which is stored under the tenant's global session.
//!
//! The graph writes an empty `entity_store` row for an end it does not find
//! where it is told to look. `MockStorage` keeps edges apart from entities and
//! cannot show that, so these tests read the rows back from a real cluster.
//!
//! Run against the isolated test cluster (never the memory cluster):
//!   scripts/start-test-cluster.sh
//!   FERROSA_TEST_CQL_PORT=19542 cargo nextest run --profile needs_cluster \
//!     -p ferrosa-memory-core --test shared_type_edges_live

mod needs_cluster {
    use std::sync::Arc;

    use ferrosa_memory_core::config::FerrosaCqlConfig;
    use ferrosa_memory_core::cql_storage::{CqlStorage, connect_admin_session};
    use ferrosa_memory_core::graph::{GraphClient, GraphConfig};
    use ferrosa_memory_core::hybrid_search::{
        FusionConfig, SearchFilter, SearchScope, hybrid_search,
    };
    use ferrosa_memory_core::scope::tenant_global_session_uuid;
    use ferrosa_memory_core::storage::Storage;
    use ferrosa_memory_core::test_cluster::TestClusterConfig;
    use ferrosa_memory_core::types::{EntityEntry, TenantContext, TypedEdge};
    use scylla::SessionBuilder;
    use uuid::Uuid;

    struct Live {
        storage: CqlStorage,
        graph: Arc<GraphClient>,
        ctx: TenantContext,
        session: Uuid,
        keyspace: &'static str,
    }

    impl Live {
        /// A fresh keyspace migrated by the production runner, and both clients.
        async fn new(keyspace: &'static str) -> Self {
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
            let storage = CqlStorage::connect(&config)
                .await
                .expect("CqlStorage connects to the migrated keyspace");
            let graph = Arc::new(
                GraphClient::connect(&GraphConfig {
                    http_url: cfg.graph_url.clone(),
                    username: "ferrosa_admin".into(),
                    password: "ferrosa_admin".into(),
                    keyspace: keyspace.into(),
                })
                .await
                .expect("connect the graph"),
            );
            Self {
                storage: storage.with_graph_client(graph.clone()),
                graph,
                ctx: TenantContext {
                    tenant_id: Uuid::new_v4(),
                    session_origin: "shared-type-edges-live".into(),
                },
                session: Uuid::new_v4(),
                keyspace,
            }
        }

        fn global(&self) -> Uuid {
            tenant_global_session_uuid(self.ctx.tenant_id)
        }

        async fn entity(&self, session_id: Uuid, entity_type: &str, name: &str) -> Uuid {
            let entity_id = Uuid::new_v4();
            self.storage
                .entity_put(
                    &self.ctx,
                    &EntityEntry {
                        tenant_id: self.ctx.tenant_id,
                        entity_id,
                        session_id,
                        entity_name: name.into(),
                        entity_type: entity_type.into(),
                        context_snippet: format!("{name} in full"),
                        confidence: 1.0,
                        created_at: jiff::Timestamp::now(),
                        ..Default::default()
                    },
                )
                .await
                .expect("store an entity");
            entity_id
        }

        async fn link(&self, src_id: Uuid, dst_id: Uuid) {
            let edge = TypedEdge {
                tenant_id: self.ctx.tenant_id,
                session_id: self.session,
                src_id,
                edge_type: "depends_on".into(),
                dst_id,
                weight: 1.0,
                metadata: None,
                created_at: jiff::Timestamp::now(),
            };
            self.storage
                .put_typed_edge_through(&self.graph, &self.ctx, &edge)
                .await
                .expect("write the edge");
        }

        /// The empty row an edge used to leave in its own session.
        async fn leave_placeholder(&self, entity_id: Uuid) {
            self.storage
                .typed_session()
                .query_unpaged(
                    format!(
                        "INSERT INTO {}.entity_store (tenant_id, session_id, entity_id) \
                         VALUES (?, ?, ?)",
                        self.keyspace
                    ),
                    (self.ctx.tenant_id, self.session, entity_id),
                )
                .await
                .expect("write a placeholder row");
        }

        async fn has_row(&self, session_id: Uuid, entity_id: Uuid) -> bool {
            self.storage
                .typed_session()
                .query_unpaged(
                    format!(
                        "SELECT entity_id FROM {}.entity_store \
                         WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
                        self.keyspace
                    ),
                    (self.ctx.tenant_id, session_id, entity_id),
                )
                .await
                .expect("read entity_store")
                .into_rows_result()
                .expect("rows")
                .rows_num()
                > 0
        }

        /// Visible edges out of `src_id` in the test's session.
        async fn links_from(&self, src_id: Uuid) -> usize {
            self.storage
                .typed_edge_list_from(&self.ctx, self.session, src_id)
                .await
                .expect("list edges")
                .len()
        }

        async fn set_retracted(&self, entity_id: Uuid, mark: Option<Uuid>) {
            self.storage
                .entity_edges_set_retracted(&self.ctx, self.session, entity_id, mark)
                .await
                .expect("mark the edges");
        }

        async fn unlink(&self, src_id: Uuid, dst_id: Uuid) -> bool {
            self.storage
                .delete_typed_edge_through(
                    &self.graph,
                    &self.ctx,
                    self.session,
                    src_id,
                    "depends_on",
                    dst_id,
                )
                .await
                .expect("delete the edge")
        }

        async fn name_seen_from_session(&self, entity_id: Uuid) -> String {
            ferrosa_memory_core::item_locator::find_entity(
                &self.storage,
                &self.ctx,
                self.session,
                entity_id,
            )
            .await
            .expect("look the entity up")
            .expect("the entity is found from the edge's session")
            .entity_name
        }
    }

    #[tokio::test]
    async fn a_link_to_a_shared_type_writes_no_second_row_in_either_direction() {
        let live = Live::new("shared_type_edges_put").await;
        let project = live
            .entity(live.session, "project", "Crane telemetry")
            .await;
        let decision = live.entity(live.global(), "decision", "Use MQTT").await;

        live.link(project, decision).await;
        live.link(decision, project).await;

        assert!(!live.has_row(live.session, decision).await);
        assert!(!live.has_row(live.global(), project).await);
        assert_eq!(
            live.name_seen_from_session(project).await,
            "Crane telemetry"
        );
        assert_eq!(live.name_seen_from_session(decision).await, "Use MQTT");
        let related = live
            .graph
            .find_related_entities(live.ctx.tenant_id, project, live.session, 1)
            .await
            .unwrap();
        assert_eq!(related, [decision.to_string()]);
    }

    #[tokio::test]
    async fn search_follows_a_link_to_a_shared_type() {
        let live = Live::new("shared_type_edges_search").await;
        let project = live
            .entity(live.session, "project", "Crane telemetry")
            .await;
        let decision = live.entity(live.global(), "decision", "Use MQTT").await;
        live.link(project, decision).await;

        let everywhere = SearchFilter {
            scope: SearchScope::Both,
            ..Default::default()
        };
        let found = hybrid_search(
            &live.storage,
            &live.ctx,
            live.session,
            "Crane telemetry",
            None,
            10,
            None,
            None,
            None,
            &FusionConfig::default(),
            Some(&everywhere),
        )
        .await
        .expect("search");
        assert!(
            found.iter().any(|hit| hit.id == decision),
            "the linked decision is found through the project: {found:?}"
        );
    }

    /// Databases written before the fix hold the empty rows. They stay, and the
    /// entity's own row is the one that is read.
    #[tokio::test]
    async fn a_placeholder_never_hides_the_entity() {
        let live = Live::new("shared_type_edges_placeholder").await;
        let decision = live.entity(live.global(), "decision", "Use MQTT").await;
        live.leave_placeholder(decision).await;
        // One the locator does not list, so the entity has to be scanned for.
        let elsewhere = Uuid::new_v4();
        let project = live.entity(elsewhere, "project", "Crane telemetry").await;
        live.leave_placeholder(project).await;
        live.storage
            .typed_session()
            .query_unpaged(
                format!(
                    "DELETE FROM {}.item_locator WHERE tenant_id = ? AND item_id = ?",
                    live.keyspace
                ),
                (live.ctx.tenant_id, project),
            )
            .await
            .expect("forget where the project is");

        assert_eq!(live.name_seen_from_session(decision).await, "Use MQTT");
        assert_eq!(
            live.name_seen_from_session(project).await,
            "Crane telemetry"
        );
        assert!(live.has_row(live.session, decision).await);
        assert!(live.has_row(live.session, project).await);
    }

    /// Retracting, restoring and deleting reach an edge whose other end is in
    /// the global session, whichever way it points.
    #[tokio::test]
    async fn an_edge_across_sessions_is_retracted_restored_and_deleted() {
        let live = Live::new("shared_type_edges_forget").await;
        let project = live
            .entity(live.session, "project", "Crane telemetry")
            .await;
        let decision = live.entity(live.global(), "decision", "Use MQTT").await;
        live.link(project, decision).await;
        live.link(decision, project).await;

        live.set_retracted(project, Some(Uuid::new_v4())).await;
        assert_eq!(live.links_from(project).await, 0);
        assert_eq!(live.links_from(decision).await, 0);

        live.set_retracted(project, None).await;
        assert_eq!(live.links_from(project).await, 1);
        assert_eq!(live.links_from(decision).await, 1);

        assert!(live.unlink(project, decision).await);
        assert!(live.unlink(decision, project).await);
        assert_eq!(live.links_from(project).await, 0);
        assert_eq!(live.links_from(decision).await, 0);
        assert!(!live.unlink(decision, project).await, "already gone");
        assert!(!live.has_row(live.session, decision).await);
    }

    /// Deleting an entity for good leaves a link that another session has to
    /// it. That link can still be deleted, and leaves no empty row behind.
    #[tokio::test]
    async fn an_edge_whose_source_is_gone_is_deleted() {
        let live = Live::new("shared_type_edges_orphan").await;
        let project = live
            .entity(live.session, "project", "Crane telemetry")
            .await;
        let decision = live.entity(live.global(), "decision", "Use MQTT").await;
        live.link(decision, project).await;
        live.storage
            .delete_entity_node(&live.ctx, live.global(), decision)
            .await
            .expect("delete the node");
        live.storage
            .entity_delete(&live.ctx, live.global(), decision)
            .await
            .expect("delete the row");
        assert_eq!(live.links_from(decision).await, 1, "the orphan");

        assert!(live.unlink(decision, project).await);
        assert_eq!(live.links_from(decision).await, 0);
        for session in [live.session, live.global()] {
            assert!(!live.has_row(session, decision).await);
        }
        assert_eq!(
            live.name_seen_from_session(project).await,
            "Crane telemetry"
        );
    }
}
