// Intentionally uses the scylla LegacySession API, like the other live tests.
#![allow(deprecated)]
//! The tenant registry against a real Ferrosa node (enterprise memory tenants,
//! M1).
//!
//! The unit tests run the registry logic against MockStorage. This checks the
//! part only Ferrosa can answer: that migration 73 applies, that
//! `INSERT … IF NOT EXISTS` really refuses to overwrite (adoption and the
//! gateway's registration both depend on it), and that a row this build cannot
//! classify is an error rather than a default.
//!
//! Run:
//!   scripts/start-test-cluster.sh
//!   FERROSA_TEST_CQL_PORT=19542 cargo nextest run --profile needs_cluster \
//!     -p ferrosa-memory-core --test tenant_registry_live

mod needs_cluster {
    use std::sync::Arc;

    use ferrosa_memory_core::migration::{MIGRATIONS, qualify_ddl, split_cql};
    use ferrosa_memory_core::tenant_registry::{
        CqlTenantRegistry, TenantKind, TenantRegistration, TenantStatus,
    };
    use ferrosa_memory_core::test_cluster::TestClusterConfig;
    use scylla::{LegacySession, SessionBuilder, frame::value::CqlTimestamp};
    use uuid::Uuid;

    async fn fresh_keyspace(test: &TestClusterConfig) -> (Arc<LegacySession>, String) {
        let session = SessionBuilder::new()
            .known_node(test.contact_point())
            .build_legacy()
            .await
            .expect("connect to the test cluster");
        let keyspace = format!("fmem_registry_{}", short_suffix());
        session
            .query_unpaged(
                format!(
                    "CREATE KEYSPACE {keyspace} WITH replication = \
                 {{'class': 'SimpleStrategy', 'replication_factor': 1}}"
                ),
                (),
            )
            .await
            .expect("create the test keyspace");
        let m73 = MIGRATIONS
            .iter()
            .find(|m| m.version == 73)
            .expect("migration 73");
        for stmt in split_cql(&qualify_ddl(m73.ddl, &keyspace)) {
            session
                .query_unpaged(stmt.as_str(), ())
                .await
                .unwrap_or_else(|e| panic!("migration 73 statement failed: {e}\n{stmt}"));
        }
        (Arc::new(session), keyspace)
    }

    fn short_suffix() -> String {
        Uuid::new_v4().simple().to_string()[..16].to_string()
    }

    fn registration(tenant: Uuid, kind: TenantKind, by: &str) -> TenantRegistration {
        TenantRegistration {
            tenant_id: tenant,
            kind,
            status: TenantStatus::Active,
            // Whole milliseconds: CQL timestamps carry no finer precision.
            registered_at: jiff::Timestamp::from_millisecond(1_760_000_000_000).unwrap(),
            registered_by: by.into(),
        }
    }

    #[tokio::test]
    async fn registration_is_insert_if_absent_and_reads_back_exactly() {
        let test = TestClusterConfig::from_env_or_panic();
        let (session, keyspace) = fresh_keyspace(&test).await;
        let registry = CqlTenantRegistry::new(Arc::clone(&session), keyspace.clone());
        let tenant = Uuid::new_v4();

        let first = registry
            .insert_if_absent(&registration(tenant, TenantKind::Org, "gateway:registrar"))
            .await
            .unwrap();
        assert!(first.applied);

        let second = registry
            .insert_if_absent(&registration(
                tenant,
                TenantKind::Legacy,
                "auth-file-adoption:v1",
            ))
            .await
            .unwrap();
        assert!(
            !second.applied,
            "IF NOT EXISTS must refuse the second write"
        );
        assert_eq!(
            second.current, first.current,
            "the first registration must stand, unchanged"
        );

        assert_eq!(
            registry.get(tenant).await.unwrap(),
            Some(first.current.clone())
        );
        assert_eq!(registry.get(Uuid::new_v4()).await.unwrap(), None);
        assert_eq!(registry.list().await.unwrap(), vec![first.current]);

        registry
            .mark_adoption("auth-file-v1", 1, jiff::Timestamp::now())
            .await
            .unwrap();
    }

    /// N → M: a keyspace migrated through the whole chain reaches v73 with the
    /// registry; a deployment still at v72 (its v73 ledger row absent) gets exactly
    /// migration 73 applied on the next start, and a registry row written before
    /// survives the re-apply.
    #[tokio::test]
    async fn the_registry_migration_upgrades_v72_to_v73_preserving_rows() {
        let test = TestClusterConfig::from_env_or_panic();
        let session = SessionBuilder::new()
            .known_node(test.contact_point())
            .build_legacy()
            .await
            .expect("connect to the test cluster");
        // Ferrosa keyspace names are at most 48 characters.
        let keyspace = format!("fmem_reg_up_{}", short_suffix());
        ferrosa_memory_core::migration::run_migrations(&session, &keyspace)
            .await
            .expect("greenfield migration chain must reach the latest version");
        let session = Arc::new(session);
        let registry = CqlTenantRegistry::new(Arc::clone(&session), keyspace.clone());
        let tenant = Uuid::new_v4();
        registry
            .insert_if_absent(&registration(
                tenant,
                TenantKind::Legacy,
                "auth-file-adoption:v1",
            ))
            .await
            .unwrap();

        session
            .query_unpaged(
                format!("DELETE FROM {keyspace}.schema_version WHERE version = 73"),
                (),
            )
            .await
            .expect("rewind the ledger to v72");
        let applied = ferrosa_memory_core::migration::run_migrations(&session, &keyspace)
            .await
            .expect("v72 -> v73 must apply");
        assert_eq!(applied, 1, "exactly migration 73 is pending at v72");
        assert_eq!(
            registry.get(tenant).await.unwrap().map(|row| row.kind),
            Some(TenantKind::Legacy),
            "re-applying the additive migration must not touch existing rows"
        );

        // M2: v73 -> v74 adds the audit actor columns; the gateway's actor audit
        // insert then writes, and an old-shape row stays readable.
        session
            .query_unpaged(
                format!(
                    "INSERT INTO {keyspace}.audit_log \
                 (tenant_id, created_at, audit_id, operation, target_table, target_id, session_id) \
                 VALUES (?, ?, ?, 'upsert', 'entity_store', 'x', ?)"
                ),
                (
                    tenant,
                    CqlTimestamp(jiff::Timestamp::now().as_millisecond()),
                    Uuid::new_v4(),
                    Uuid::nil(),
                ),
            )
            .await
            .expect("an old-shape audit row");
        session
            .query_unpaged(
                format!("DELETE FROM {keyspace}.schema_version WHERE version = 74"),
                (),
            )
            .await
            .expect("rewind the ledger to v73");
        let applied = ferrosa_memory_core::migration::run_migrations(&session, &keyspace)
            .await
            .expect("v73 -> v74 must apply");
        assert_eq!(applied, 1, "exactly migration 74 is pending at v73");
        session
            .query_unpaged(
                ferrosa_memory_core::cql_storage::audit_put_with_actor_query(&keyspace),
                (
                    tenant,
                    Uuid::new_v4(),
                    "gateway:tools/call:ingest".to_string(),
                    "mcp_request".to_string(),
                    Uuid::new_v4().to_string(),
                    Uuid::nil(),
                    CqlTimestamp(jiff::Timestamp::now().as_millisecond()),
                    format!("account:{}", Uuid::new_v4()),
                    Some("dev-1".to_string()),
                    "user".to_string(),
                    Uuid::new_v4(),
                    "gateway:ent-1".to_string(),
                ),
            )
            .await
            .expect("the actor audit insert must match migration 74's columns");
        let rows = session
            .query_unpaged(
                format!("SELECT actor_sub FROM {keyspace}.audit_log WHERE tenant_id = ?"),
                (tenant,),
            )
            .await
            .unwrap()
            .rows_or_empty();
        assert_eq!(
            rows.len(),
            2,
            "both the old row and the actor row are there"
        );
    }

    /// M2: the only kind change — `legacy` to the control plane's kind — is a
    /// conditional update that cannot overwrite a real kind.
    #[tokio::test]
    async fn only_a_legacy_kind_is_promoted() {
        let test = TestClusterConfig::from_env_or_panic();
        let (session, keyspace) = fresh_keyspace(&test).await;
        let registry = CqlTenantRegistry::new(session, keyspace);
        let (adopted, org) = (Uuid::new_v4(), Uuid::new_v4());
        registry
            .insert_if_absent(&registration(
                adopted,
                TenantKind::Legacy,
                "auth-file-adoption:v1",
            ))
            .await
            .unwrap();
        registry
            .insert_if_absent(&registration(org, TenantKind::Org, "gateway"))
            .await
            .unwrap();

        assert!(
            registry
                .promote_legacy(adopted, TenantKind::Org)
                .await
                .unwrap()
        );
        assert_eq!(
            registry.get(adopted).await.unwrap().unwrap().kind,
            TenantKind::Org
        );
        assert!(
            !registry
                .promote_legacy(adopted, TenantKind::Group)
                .await
                .unwrap()
        );
        assert!(
            !registry
                .promote_legacy(org, TenantKind::Personal)
                .await
                .unwrap()
        );
        assert_eq!(
            registry.get(org).await.unwrap().unwrap().kind,
            TenantKind::Org
        );
    }

    #[tokio::test]
    async fn a_row_with_an_unknown_kind_is_an_error_not_a_default() {
        let test = TestClusterConfig::from_env_or_panic();
        let (session, keyspace) = fresh_keyspace(&test).await;
        let tenant = Uuid::new_v4();
        session
            .query_unpaged(
                format!(
                    "INSERT INTO {keyspace}.tenant_registry \
                 (tenant_id, kind, status, registered_at, registered_by) \
                 VALUES (?, 'team', 'active', ?, 'future-build')"
                ),
                (
                    tenant,
                    CqlTimestamp(jiff::Timestamp::now().as_millisecond()),
                ),
            )
            .await
            .unwrap();
        let registry = CqlTenantRegistry::new(session, keyspace);
        let error = registry.list().await.unwrap_err();
        assert!(error.to_string().contains("team"), "{error}");
        let error = registry.get(tenant).await.unwrap_err();
        assert!(error.to_string().contains("team"), "{error}");
    }
}
