// Intentionally uses the scylla 0.15 LegacySession API — deprecated but stable for this migration.
#![allow(deprecated)]
//! Ferrosa/scylla compatibility tests.
//!
//! Fixed tests and remaining open issues. All cases target the isolated
//! test cluster (FERROSA_TEST_CQL_PORT / FERROSA_TEST_KEYSPACE) so the
//! suite behaves identically whether the local main cluster has auth
//! enabled or not. CI exports the same envs.
//!
//! Run:
//!   scripts/start-test-cluster.sh
//!   export $(scripts/start-test-cluster.sh --env)
//!   cargo test -p ferrosa-memory-core --test ferrosa_bugs -- --ignored --nocapture

use ferrosa_memory_core::cql_storage::build_col_map;
use ferrosa_memory_core::test_cluster::TestClusterConfig;
use scylla::{
    LegacySession, SessionBuilder,
    frame::value::CqlTimestamp,
    statement::{Consistency, query::Query},
};
use uuid::Uuid;

/// Returns the test cluster config or `None` when the harness env isn't
/// wired. Callers should early-return when `None` so the suite stays
/// useful for explicit `--ignored` invocations without a live cluster.
fn test_cluster() -> Option<TestClusterConfig> {
    TestClusterConfig::from_env_or_skip()
}

async fn connect_test_cluster(cfg: &TestClusterConfig) -> LegacySession {
    #[allow(deprecated)]
    SessionBuilder::new()
        .known_node(cfg.contact_point())
        .build_legacy()
        .await
        .expect("session build failed")
}

async fn connect_test_cluster_maybe_auth(cfg: &TestClusterConfig) -> LegacySession {
    let mut builder = SessionBuilder::new().known_node(cfg.contact_point());
    if let (Ok(username), Ok(password)) = (
        std::env::var("FERROSA_TEST_USERNAME"),
        std::env::var("FERROSA_TEST_PASSWORD"),
    ) {
        builder = builder.user(username, password);
    }
    #[allow(deprecated)]
    builder.build_legacy().await.expect("session build failed")
}

fn local_quorum_query(cql: impl Into<String>) -> Query {
    let mut query = Query::new(cql);
    query.set_consistency(Consistency::LocalQuorum);
    query
}

#[test]
fn phonetic_regression_queries_use_local_quorum() {
    let query = local_quorum_query("SELECT entity_name FROM entity_store");

    assert_eq!(query.get_consistency(), Some(Consistency::LocalQuorum));
}

// ---- FIXED: Vector PREPARE + ANN ----

/// Creates a test-only vector table. Each test gets a distinct table so
/// parallel ignored tests cannot drop each other's fixture.
async fn recreate_test_vector_blob(s: &LegacySession, ks: &str, table: &str) {
    #[allow(deprecated)]
    s.query_unpaged(format!("DROP TABLE IF EXISTS {ks}.{table}"), ())
        .await
        .expect("DROP TABLE test vector fixture");
    #[allow(deprecated)]
    s.query_unpaged(
        format!(
            "CREATE TABLE {ks}.{table} \
             (id uuid PRIMARY KEY, embedding vector<float, 4>)"
        ),
        (),
    )
    .await
    .expect("CREATE TABLE test_vector_blob");
}

#[tokio::test]
#[ignore]
async fn fixed_vector_prepare() {
    let Some(cfg) = test_cluster() else { return };
    let s = connect_test_cluster(&cfg).await;
    let ks = &cfg.keyspace;
    let table = "test_vector_blob_prepare";
    recreate_test_vector_blob(&s, ks, table).await;
    s.prepare(format!(
        "INSERT INTO {ks}.{table} (id, embedding) VALUES (?, ?)"
    ))
    .await
    .expect("PREPARE on vector column");
}

#[tokio::test]
#[ignore]
async fn fixed_vector_ann_query() {
    let Some(cfg) = test_cluster() else { return };
    let s = connect_test_cluster(&cfg).await;
    let ks = &cfg.keyspace;
    let table = "test_vector_blob_ann";
    recreate_test_vector_blob(&s, ks, table).await;
    s.prepare(format!(
        "SELECT id FROM {ks}.{table} ORDER BY embedding ANN OF ? LIMIT 5"
    ))
    .await
    .expect("ANN query PREPARE");
}

// ---- OPEN: COUNT(*) column name ----

#[tokio::test]
#[ignore]
async fn open_count_column_name() {
    let Some(cfg) = test_cluster() else { return };
    let s = connect_test_cluster(&cfg).await;
    let ks = &cfg.keyspace;
    let prepared = s
        .prepare(format!(
            "SELECT COUNT(*) FROM {ks}.entity_store WHERE tenant_id = ? AND session_id = ?"
        ))
        .await
        .expect("PREPARE");
    #[allow(deprecated)]
    let result = s
        .execute_unpaged(&prepared, (Uuid::new_v4(), Uuid::new_v4()))
        .await
        .expect("EXECUTE");
    let col_map = build_col_map(result.col_specs());
    let rows = result.rows_or_empty();
    let count: i64 = ferrosa_memory_core::cql_storage::cql_get::<i64>(&rows[0], &col_map, "count")
        .expect("column should be 'count'");
    assert_eq!(count, 0);
}

// ---- OPEN: SUBSCRIBE ----

#[tokio::test]
#[ignore]
async fn open_subscribe() {
    let Some(cfg) = test_cluster() else { return };
    let s = connect_test_cluster(&cfg).await;
    let ks = &cfg.keyspace;
    #[allow(deprecated)]
    s.query_unpaged(
        format!("SUBSCRIBE SELECT * FROM {ks}.memo_cache EVERY '5s'"),
        (),
    )
    .await
    .expect("SUBSCRIBE should work");
}

// ---- DEBUG: retrieve_entities dynamic QUERY path ----

#[tokio::test]
#[ignore]
async fn debug_dynamic_query_with_bind_values() {
    let Some(cfg) = test_cluster() else { return };
    let s = connect_test_cluster(&cfg).await;
    let ks = &cfg.keyspace;
    let tid = Uuid::new_v4();
    let sid = Uuid::new_v4();
    let eid = Uuid::new_v4();

    // Insert via prepared (known working)
    let ins = s
        .prepare(format!(
            "INSERT INTO {ks}.entity_store \
             (tenant_id, session_id, entity_id, entity_name, entity_type, \
              context_snippet, confidence, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
        ))
        .await
        .expect("PREPARE insert");
    #[allow(deprecated)]
    s.execute_unpaged(
        &ins,
        (
            tid,
            sid,
            eid,
            "test-entity".to_string(),
            "concept".to_string(),
            "test context".to_string(),
            1.0_f32,
            CqlTimestamp(jiff::Timestamp::now().as_millisecond()),
        ),
    )
    .await
    .expect("EXECUTE insert");

    eprintln!("  inserted entity {eid} in partition ({tid}, {sid})");

    // Now try the EXACT query that entity_find_phonetic uses (dynamic QUERY + bind values)
    let query = format!(
        "SELECT entity_id, entity_name, entity_type, source_fold_id, \
         context_snippet, confidence, created_at \
         FROM {ks}.entity_store WHERE tenant_id = ? AND session_id = ? ALLOW FILTERING"
    );
    eprintln!("  sending dynamic QUERY with positional bind values...");
    #[allow(deprecated)]
    let result = s
        .query_unpaged(query, (tid, sid))
        .await
        .expect("dynamic QUERY with bind values should work");

    let col_map = build_col_map(result.col_specs());
    let rows = result.rows_or_empty();
    eprintln!("  got {} rows", rows.len());
    assert!(!rows.is_empty(), "should find the inserted entity");

    let name: String =
        ferrosa_memory_core::cql_storage::cql_get::<String>(&rows[0], &col_map, "entity_name")
            .expect("entity_name column");
    assert_eq!(name, "test-entity");
    eprintln!("  entity_name = {name} — dynamic QUERY path works!");
}

#[tokio::test]
#[ignore]
async fn debug_query_bind_values_vs_inline() {
    let Some(cfg) = test_cluster() else { return };
    let s = connect_test_cluster(&cfg).await;
    let ks = &cfg.keyspace;
    let tid = Uuid::parse_str("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").unwrap();
    let sid = Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap();

    // Insert with inline values (no bind markers)
    #[allow(deprecated)]
    s.query_unpaged(
        format!(
            "INSERT INTO {ks}.entity_store \
             (tenant_id, session_id, entity_id, entity_name, entity_type, \
              context_snippet, confidence, created_at) \
             VALUES (aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee, 11111111-2222-3333-4444-555555555555, \
                     66666666-7777-8888-9999-aaaaaaaaaaaa, 'inline-test', 'concept', \
                     'ctx', 1.0, 1711036800000)"
        ),
        (),
    )
    .await
    .expect("INSERT with inline values");
    eprintln!("  inserted with inline values");

    // 1) Read back with inline values (no bind markers)
    #[allow(deprecated)]
    let result = s
        .query_unpaged(
            format!(
                "SELECT entity_name FROM {ks}.entity_store \
                 WHERE tenant_id = aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee \
                 AND session_id = 11111111-2222-3333-4444-555555555555"
            ),
            (),
        )
        .await
        .expect("inline QUERY");
    let rows = result.rows_or_empty();
    eprintln!("  inline query: {} rows", rows.len());

    // 2) Read back with bind values
    #[allow(deprecated)]
    let result2 = s
        .query_unpaged(
            format!(
                "SELECT entity_name FROM {ks}.entity_store \
                 WHERE tenant_id = ? AND session_id = ?"
            ),
            (tid, sid),
        )
        .await
        .expect("bind value QUERY");
    let rows2 = result2.rows_or_empty();
    eprintln!("  bind value query: {} rows", rows2.len());

    // 3) Read back via prepared + execute
    let prep = s
        .prepare(format!(
            "SELECT entity_name FROM {ks}.entity_store \
             WHERE tenant_id = ? AND session_id = ?"
        ))
        .await
        .expect("PREPARE");
    #[allow(deprecated)]
    let result3 = s.execute_unpaged(&prep, (tid, sid)).await.expect("EXECUTE");
    let rows3 = result3.rows_or_empty();
    eprintln!("  prepared+execute: {} rows", rows3.len());

    assert!(!rows.is_empty(), "inline query should find data");
    assert!(
        !rows2.is_empty(),
        "bind value query should find data (QUERY frame bind values broken?)"
    );
    assert!(!rows3.is_empty(), "prepared+execute should find data");
}

// ---- OPEN: Secondary index queries return only first page ----
//
// On a table with ~20K rows, secondary index queries return only ~3,500 rows
// (first result page) instead of all matching rows. Full table scan returns all.
//
// Observed on Ferrosa. May be:
// a) Ferrosa not auto-paging secondary index queries
// b) Interaction between ALLOW FILTERING and secondary index result sets
//
// Impact: edge_list_all returned 3,521/17,604 rows, causing the viz to show
// a sparse graph. edge_list_session returned 0/17,604 before adding a
// session_id secondary index (ddl/018_edge_session_indexes.cql).
//
// Requires: co_occurs_with table with >5000 rows (run consolidation first).
// Run: cargo test -p ferrosa-memory-core --test ferrosa_bugs -- --ignored open_secondary_index_paging --nocapture

#[tokio::test]
#[ignore]
async fn open_secondary_index_paging() {
    let Some(cfg) = test_cluster() else { return };
    let s = connect_test_cluster(&cfg).await;
    let ks = &cfg.keyspace;
    let tid = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
    let sid = Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap();

    // Full table scan — ground truth
    #[allow(deprecated)]
    let r_all = s
        .query_unpaged(format!("SELECT entity_a FROM {ks}.co_occurs_with"), ())
        .await
        .expect("full scan");
    let total = r_all.rows_or_empty().len();
    eprintln!("  full scan (no WHERE): {total} rows");
    if total < 5000 {
        eprintln!("  SKIP: need >5000 rows to trigger paging. Run consolidation first.");
        return;
    }

    // Query 1: secondary index on tenant_id (idx_co_occurs_by_tenant)
    #[allow(deprecated)]
    let r_tenant = s
        .query_unpaged(
            format!(
                "SELECT entity_a FROM {ks}.co_occurs_with \
                 WHERE tenant_id = ? ALLOW FILTERING"
            ),
            (tid,),
        )
        .await
        .expect("tenant filter");
    let tenant_rows = r_tenant.rows_or_empty().len();
    eprintln!("  WHERE tenant_id (indexed): {tenant_rows} rows");

    // Query 2: secondary indexes on both columns
    #[allow(deprecated)]
    let r_both = s
        .query_unpaged(
            format!(
                "SELECT entity_a FROM {ks}.co_occurs_with \
                 WHERE session_id = ? AND tenant_id = ? ALLOW FILTERING"
            ),
            (sid, tid),
        )
        .await
        .expect("session+tenant filter");
    let both_rows = r_both.rows_or_empty().len();
    eprintln!("  WHERE session_id + tenant_id (both indexed): {both_rows} rows");

    // BUG: tenant_id-only query returns first page (~3500 rows) instead of all
    assert_eq!(
        tenant_rows, both_rows,
        "tenant_id-only query returned {tenant_rows} rows but combined query returned \
         {both_rows} — secondary index queries return inconsistent result counts. \
         Expected both to return the same number of matching rows."
    );
}

// ---- FIXED: Phonetic index ----

#[tokio::test]
#[ignore]
async fn fixed_phonetic_match() {
    let Some(cfg) = test_cluster() else { return };
    let s = connect_test_cluster_maybe_auth(&cfg).await;
    let ks = &cfg.keyspace;
    // This test runs concurrently with the other live suites under nextest.
    // Give every invocation a private partition so a previous run cannot make
    // an absent fresh write look healthy (or leave a stale tombstone behind).
    let tenant_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    let entity_id = Uuid::new_v4();
    let created_at = jiff::Timestamp::now().as_millisecond();
    #[allow(deprecated)]
    s.query_unpaged(
        local_quorum_query(format!(
            "INSERT INTO {ks}.entity_store \
             (tenant_id, session_id, entity_id, entity_name, entity_type, context_snippet, confidence, created_at) \
             VALUES ({tenant_id}, {session_id}, {entity_id}, \
                     'John Smith', 'person', 'test', 0.9, {created_at})"
        )),
        (),
    )
    .await
    .expect("INSERT");

    #[allow(deprecated)]
    let exact = s
        .query_unpaged(
            local_quorum_query(format!(
                "SELECT entity_name FROM {ks}.entity_store \
                 WHERE tenant_id = {tenant_id} AND session_id = {session_id} \
                 AND entity_id = {entity_id}"
            )),
            (),
        )
        .await
        .expect("exact read after INSERT");
    assert!(
        !exact.rows_or_empty().is_empty(),
        "exact read must see the newly inserted phonetic fixture"
    );

    #[allow(deprecated)]
    let result = s
        .query_unpaged(
            local_quorum_query(format!(
                "SELECT entity_name FROM {ks}.entity_store \
                 WHERE tenant_id = {tenant_id} \
                 AND session_id = {session_id} \
                 AND entity_name = 'Jon Smyth'"
            )),
            (),
        )
        .await
        .expect("phonetic query");
    let rows = result.rows_or_empty();
    assert!(
        !rows.is_empty(),
        "phonetic match should find 'John Smith' for 'Jon Smyth'"
    );
}

/// The document-term existence precheck must not require terms that
/// `fts_match` itself strips. Ferrosa's fulltext analyzer removes its English
/// stop words (e.g. "were") from the query before matching; the precheck must
/// therefore not demand that such a term exist in `document_terms`, or a
/// matching query silently returns no documents whenever the stop word is
/// absent from the session's corpus.
#[tokio::test]
#[ignore = "requires live Ferrosa test cluster; run with --ignored and FERROSA_TEST_CQL_PORT set"]
async fn fixed_document_search_survives_fts_stopword_absent_from_corpus() {
    use ferrosa_memory_core::config::FerrosaCqlConfig;
    use ferrosa_memory_core::cql_storage::CqlStorage;
    use ferrosa_memory_core::storage::Storage;
    use ferrosa_memory_core::types::{DocumentChunk, TenantContext};

    let Some(cfg) = test_cluster() else { return };
    let config = FerrosaCqlConfig {
        tls_ca_path: None,
        tls_skip_hostname_verify: false,
        contact_points: vec![cfg.contact_point()],
        keyspace: cfg.keyspace.clone(),
        replication_factor: 1,
        consistency: "ONE".into(),
        username: "ferrosa_user".into(),
        password: "ferrosa_user".into(),
        admin_username: None,
        admin_password: None,
    };
    let storage = CqlStorage::connect(&config)
        .await
        .expect("CQL connection to live test cluster");

    let tenant_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    let ctx = TenantContext {
        tenant_id,
        session_origin: "stdio".to_string(),
    };

    // Corpus deliberately contains "reports" and "emitted" but NOT "were".
    let now = jiff::Timestamp::now();
    let chunk = DocumentChunk {
        tenant_id,
        session_id,
        document_id: Uuid::new_v4(),
        chunk_id: Uuid::new_v4(),
        ordinal: 0,
        source_doc_id: "doc-1".into(),
        title: "latency report".into(),
        section_path: "/".into(),
        semantic_kind: "paragraph".into(),
        content: "Quarterly latency reports emitted by the ingest pipeline.".into(),
        bm25_text: "quarterly latency reports emitted by the ingest pipeline".into(),
        chunk_embedding: None,
        token_count: 8,
        content_hash: "hash-1".into(),
        prev_chunk_id: None,
        next_chunk_id: None,
        overlap_from_prev: false,
        overlap_to_next: false,
        metadata: serde_json::Value::Null,
        created_at: now,
        updated_at: now,
    };
    storage
        .document_chunk_put(&ctx, &chunk)
        .await
        .expect("document_chunk_put");

    // "were" is an fts-analyzer stop word: fts_match strips it and requires
    // only "reports emitted", which the chunk contains. The precheck must not
    // turn the absent-from-corpus "were" into an empty result.
    let hits = storage
        .document_chunk_search_bm25(&ctx, session_id, "reports were emitted", 5)
        .await
        .expect("document_chunk_search_bm25");
    assert!(
        !hits.is_empty(),
        "document search must match on the analyzer-required terms; \
         an fts-stopword absent from the corpus must not empty the result"
    );
}

/// Ghost rows with NULL required fields must not crash row-scanning queries.
///
/// The Python CQL loader can create rows where clustering columns (entity_id,
/// src_id) are NULL. These ghost rows caused entity_list_session,
/// entity_find_phonetic, and typed_edge_list_session to return Err, which
/// broke the viz snapshot and all entity writes (via dedup check).
///
/// This test inserts ghost rows into both entity_store and typed_edges,
/// then verifies that CqlStorage methods skip them gracefully.
#[tokio::test]
#[ignore = "requires live Ferrosa test cluster; run with --ignored and FERROSA_TEST_CQL_PORT set"]
async fn ghost_rows_do_not_crash_queries() {
    use ferrosa_memory_core::config::FerrosaCqlConfig;
    use ferrosa_memory_core::cql_storage::CqlStorage;
    use ferrosa_memory_core::storage::Storage;
    use ferrosa_memory_core::types::TenantContext;

    let Some(cfg) = test_cluster() else { return };
    let config = FerrosaCqlConfig {
        tls_ca_path: None,
        tls_skip_hostname_verify: false,
        contact_points: vec![cfg.contact_point()],
        keyspace: cfg.keyspace.clone(),
        replication_factor: 1,
        consistency: "ONE".into(),
        username: "ferrosa_user".into(),
        password: "ferrosa_user".into(),
        admin_username: None,
        admin_password: None,
    };
    let storage = match CqlStorage::connect(&config).await {
        Ok(s) => s,
        Err(_) => {
            eprintln!("SKIP: no CQL connection");
            return;
        }
    };
    let ks = &cfg.keyspace;

    let tenant_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    let ctx = TenantContext {
        tenant_id,
        session_origin: "stdio".to_string(),
    };

    // Insert a valid entity
    let valid_id = Uuid::new_v4();
    let session = storage.session();
    let inserted_at = CqlTimestamp(jiff::Timestamp::now().as_millisecond());
    #[allow(deprecated)]
    session
        .query_unpaged(
            format!(
                "INSERT INTO {ks}.entity_store \
                 (tenant_id, session_id, entity_id, entity_name, entity_type, \
                  context_snippet, confidence, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
            ),
            (
                tenant_id,
                session_id,
                valid_id,
                "valid-entity".to_string(),
                "concept".to_string(),
                "a real entity".to_string(),
                1.0_f32,
                inserted_at,
            ),
        )
        .await
        .expect("insert valid entity");

    // Insert a ghost entity row (NULL entity_name via incomplete insert)
    #[allow(deprecated)]
    session
        .query_unpaged(
            format!(
                "INSERT INTO {ks}.entity_store \
                 (tenant_id, session_id, entity_id, confidence, created_at) \
                 VALUES (?, ?, ?, ?, ?)"
            ),
            (tenant_id, session_id, Uuid::new_v4(), 0.5_f32, inserted_at),
        )
        .await
        .expect("insert ghost entity");

    // Insert a valid typed edge
    #[allow(deprecated)]
    session
        .query_unpaged(
            format!(
                "INSERT INTO {ks}.typed_edges \
                 (tenant_id, session_id, src_id, edge_type, dst_id, weight, metadata, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
            ),
            (
                tenant_id,
                session_id,
                valid_id,
                "contains".to_string(),
                Uuid::new_v4(),
                0.9_f64,
                "".to_string(),
                inserted_at,
            ),
        )
        .await
        .expect("insert valid edge");

    // Insert a ghost typed edge (NULL edge_type)
    #[allow(deprecated)]
    session
        .query_unpaged(
            format!(
                "INSERT INTO {ks}.typed_edges \
                 (tenant_id, session_id, src_id, edge_type, dst_id, weight, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)"
            ),
            (
                tenant_id,
                session_id,
                Uuid::new_v4(),
                "".to_string(),
                Uuid::new_v4(),
                0.0_f64,
                inserted_at,
            ),
        )
        .await
        .expect("insert ghost edge");

    // entity_list_session must not crash — should return the valid entity only
    let entities = storage
        .entity_list_session(&ctx, session_id)
        .await
        .expect("entity_list_session should not crash on ghost rows");
    assert!(
        entities.iter().any(|e| e.entity_name == "valid-entity"),
        "should find the valid entity, got: {:?}",
        entities.iter().map(|e| &e.entity_name).collect::<Vec<_>>()
    );

    // entity_find_phonetic must not crash
    let matches = storage
        .entity_find_phonetic(&ctx, session_id, "valid")
        .await
        .expect("entity_find_phonetic should not crash on ghost rows");
    assert!(
        matches.iter().any(|e| e.entity_name == "valid-entity"),
        "phonetic search should find valid-entity"
    );

    // typed_edge_list_session must not crash — should return the valid edge only
    let edges = storage
        .typed_edge_list_session(&ctx, session_id)
        .await
        .expect("typed_edge_list_session should not crash on ghost rows");
    assert_eq!(
        edges.len(),
        1,
        "should have 1 valid edge, got {}",
        edges.len()
    );
    assert_eq!(edges[0].edge_type, "contains");

    // Cleanup
    #[allow(deprecated)]
    let _ = session
        .query_unpaged(
            format!(
                "DELETE FROM {ks}.entity_store WHERE tenant_id = {tenant_id} AND session_id = {session_id}"
            ),
            (),
        )
        .await;
    #[allow(deprecated)]
    let _ = session
        .query_unpaged(
            format!(
                "DELETE FROM {ks}.typed_edges WHERE tenant_id = {tenant_id} AND session_id = {session_id}"
            ),
            (),
        )
        .await;
}

// ---- OPEN: Fulltext index returns inserted rows ----

#[tokio::test]
#[ignore = "requires live Ferrosa test cluster; run with --ignored and FERROSA_TEST_CQL_PORT set"]
async fn open_fulltext_index_returns_inserted_rows() {
    let Some(cfg) = test_cluster() else { return };
    let session = connect_test_cluster_maybe_auth(&cfg).await;
    let ks = &cfg.keyspace;
    let suffix = Uuid::new_v4().simple().to_string();
    let table = format!("fts_probe_{}", &suffix[..16]);
    let index = format!("idx_{table}_body_fts");
    let tenant_id = Uuid::new_v4();
    let row_id = Uuid::new_v4();
    let token = format!("ferrosaftstdd{}", &suffix[..16]);

    #[allow(deprecated)]
    session
        .query_unpaged(format!("DROP TABLE IF EXISTS {ks}.{table}"), ())
        .await
        .expect("DROP TABLE fulltext probe");
    #[allow(deprecated)]
    session
        .query_unpaged(
            format!(
                "CREATE TABLE {ks}.{table} \
                 (tenant_id uuid, id uuid, body text, PRIMARY KEY ((tenant_id), id))"
            ),
            (),
        )
        .await
        .expect("CREATE TABLE fulltext probe");
    #[allow(deprecated)]
    session
        .query_unpaged(
            format!("CREATE INDEX {index} ON {ks}.{table} (body) USING 'fulltext'"),
            (),
        )
        .await
        .expect("CREATE fulltext index");
    #[allow(deprecated)]
    session
        .query_unpaged(
            format!("INSERT INTO {ks}.{table} (tenant_id, id, body) VALUES (?, ?, ?)"),
            (tenant_id, row_id, format!("{token} native fts probe body")),
        )
        .await
        .expect("INSERT fulltext probe row");

    #[allow(deprecated)]
    let result = session
        .query_unpaged(
            format!(
                "SELECT id, body FROM {ks}.{table} \
                 WHERE tenant_id = ? AND body = fts_match('{token}') \
                 LIMIT 5 ALLOW FILTERING"
            ),
            (tenant_id,),
        )
        .await
        .expect("SELECT fulltext probe");
    let rows = result.rows_or_empty();

    assert_eq!(
        rows.len(),
        1,
        "fulltext index should return the row inserted after CREATE INDEX; \
         zero rows means native FTS is not usable for ferrosa-memory lexical recall"
    );
}
