//! Contract tests for bounded MCP tool-catalog discovery.
//! Correctness: Correct when every surface uses the same normalized selection,
//! versioned cursor, semantic entry boundary, and caller-visible byte ceiling.
//! Last revised: 2026-08-12
//! Last changed: Covered bounded compact/schema pages and restart guidance.

use ferrosa_memory_core::dispatch::tool_catalog::{
    CatalogDetail, CatalogError, CatalogQuery, CatalogSurface, CatalogVisibility,
    MAX_CATALOG_RESPONSE_BYTES, build_catalog_page,
};
use ferrosa_memory_core::dispatch::{SessionState, dispatch, dispatch_modern};
use ferrosa_memory_core::storage::mock::MockStorage;
use ferrosa_memory_core::types::TenantContext;
use serde_json::{Value, json};
use uuid::Uuid;

// Test list:
// - [x] Compact discovery is the all_tools default.
// - [x] Exact names select schema detail without scanning unrelated entries.
// - [x] Lexical query and exact categories filter before pagination.
// - [x] Cursors bind version, surface, visibility, detail, and normalized filters.
// - [x] Stale cursors include safe restart arguments.
// - [x] Pages split only between entries and final encoded results stay <= 16 KiB.
// - [x] A single oversized entry fails without cursor progress.
// - [x] Every page includes an actionable continuation or completion hint.

#[test]
fn all_tools_query_defaults_to_compact_discovery() {
    // Given an empty all_tools request,
    let query = CatalogQuery::for_surface(
        CatalogSurface::AllTools,
        CatalogVisibility::Full,
        serde_json::json!({}),
    )
    .expect("an empty all_tools request is valid");

    // Then discovery is compact and the protocol budget is exactly 16 KiB.
    assert_eq!(query.detail(), CatalogDetail::Compact);
    assert_eq!(MAX_CATALOG_RESPONSE_BYTES, 16_384);
}

#[test]
fn exact_names_force_schema_detail_and_exclude_unrequested_entries() {
    let query = CatalogQuery::for_surface(
        CatalogSurface::AllTools,
        CatalogVisibility::Full,
        json!({"detail": "compact", "names": ["all_tools", "stats"]}),
    )
    .expect("exact-name lookup is valid");

    assert_eq!(query.detail(), CatalogDetail::Schema);
    let page = build_catalog_page(&[], &query).expect("requested schemas exist");
    let tools = page["tools"].as_array().expect("tools array");
    let names = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("public tool name"))
        .collect::<Vec<_>>();

    assert_eq!(names, ["all_tools", "stats"]);
    assert!(tools.iter().all(|tool| tool["inputSchema"].is_object()));
    assert_eq!(page["has_more"], false);
}

#[test]
fn lexical_and_category_filters_apply_before_page_admission() {
    let lexical = CatalogQuery::for_surface(
        CatalogSurface::AllTools,
        CatalogVisibility::Full,
        json!({"query": "MeMoRy"}),
    )
    .expect("case-normalized lexical query is valid");
    let lexical_page = build_catalog_page(&[], &lexical).expect("lexical page");
    let lexical_tools = lexical_page["tools"].as_array().expect("tools array");
    assert!(!lexical_tools.is_empty());
    assert!(lexical_tools.iter().all(|tool| {
        ["name", "category", "summary"].iter().any(|field| {
            tool[*field]
                .as_str()
                .is_some_and(|value| value.to_lowercase().contains("memory"))
        })
    }));

    let category = CatalogQuery::for_surface(
        CatalogSurface::AllTools,
        CatalogVisibility::Full,
        json!({"categories": ["graph"]}),
    )
    .expect("exact category query is valid");
    let category_page = build_catalog_page(&[], &category).expect("category page");
    let category_tools = category_page["tools"].as_array().expect("tools array");
    assert!(!category_tools.is_empty());
    assert!(
        category_tools
            .iter()
            .all(|tool| tool["category"] == "graph")
    );
}

#[test]
fn cursor_binds_surface_visibility_detail_and_normalized_filters() {
    let first_query = CatalogQuery::for_surface(
        CatalogSurface::AllTools,
        CatalogVisibility::Full,
        json!({"detail": "schema", "query": "MEMORY"}),
    )
    .expect("first query");
    let first_page = build_catalog_page(&[], &first_query).expect("first page");
    let cursor = first_page["next_cursor"]
        .as_str()
        .expect("schema search spans pages");

    let normalized_resume = CatalogQuery::for_surface(
        CatalogSurface::AllTools,
        CatalogVisibility::Full,
        json!({"detail": "schema", "query": "memory", "cursor": cursor}),
    )
    .expect("normalized resume query");
    build_catalog_page(&[], &normalized_resume).expect("case normalization preserves cursor");

    for changed in [
        CatalogQuery::for_surface(
            CatalogSurface::AllTools,
            CatalogVisibility::Full,
            json!({"detail": "compact", "query": "memory", "cursor": cursor}),
        )
        .unwrap(),
        CatalogQuery::for_surface(
            CatalogSurface::LegacyToolsList,
            CatalogVisibility::Full,
            json!({"detail": "schema", "query": "memory", "cursor": cursor}),
        )
        .unwrap(),
        CatalogQuery::for_surface(
            CatalogSurface::AllTools,
            CatalogVisibility::Tier1,
            json!({"detail": "schema", "query": "memory", "cursor": cursor}),
        )
        .unwrap(),
        CatalogQuery::for_surface(
            CatalogSurface::AllTools,
            CatalogVisibility::Full,
            json!({"detail": "schema", "query": "graph", "cursor": cursor}),
        )
        .unwrap(),
    ] {
        let error = build_catalog_page(&[], &changed).expect_err("changed cursor scope must fail");
        assert_eq!(error.data()["code"], "CURSOR_QUERY_MISMATCH");
        assert!(error.data()["restart_arguments"].is_object());
    }
}

#[test]
fn stale_cursor_supplies_safe_restart_arguments() {
    let first_query = CatalogQuery::for_surface(
        CatalogSurface::AllTools,
        CatalogVisibility::Full,
        json!({"detail": "schema"}),
    )
    .unwrap();
    let first_page = build_catalog_page(&["person".into()], &first_query).unwrap();
    let cursor = first_page["next_cursor"].as_str().expect("next cursor");
    let resume = CatalogQuery::for_surface(
        CatalogSurface::AllTools,
        CatalogVisibility::Full,
        json!({"detail": "schema", "cursor": cursor}),
    )
    .unwrap();

    let error = build_catalog_page(&["person".into(), "project".into()], &resume)
        .expect_err("catalog version change must stale the cursor");
    assert_eq!(error.data()["code"], "STALE_CURSOR");
    assert_eq!(
        error.data()["restart_arguments"],
        json!({"detail": "schema"})
    );
    assert!(error.data()["hint"].as_str().unwrap().contains("Restart"));
}

#[test]
fn oversized_single_entry_fails_without_a_continuation_cursor() {
    let query = CatalogQuery::for_surface(
        CatalogSurface::AllTools,
        CatalogVisibility::Full,
        json!({"detail": "schema", "categories": ["entities"]}),
    )
    .unwrap();
    let oversized_type = "x".repeat(MAX_CATALOG_RESPONSE_BYTES * 2);

    let error = build_catalog_page(&[oversized_type], &query)
        .expect_err("one definition larger than the budget cannot make progress");
    assert!(matches!(error, CatalogError::EntryTooLarge { .. }));
    let data = error.data();
    assert_eq!(data["code"], "ENTRY_TOO_LARGE");
    assert!(data.get("cursor").is_none());
}

fn context() -> TenantContext {
    TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "tool-catalog-contract".into(),
    }
}

#[tokio::test]
async fn all_tools_pages_are_bounded_searchable_and_restartable() {
    // Given the real public catalog and a broad lexical search,
    let storage = MockStorage::new();
    let session = SessionState::default();
    let ctx = context();
    let mut arguments = json!({"query": "memory"});
    let mut seen = Vec::new();

    loop {
        // When the caller requests the current page,
        let result = dispatch(
            "tools/call",
            json!({"name": "all_tools", "arguments": arguments}),
            &storage,
            &ctx,
            &session,
        )
        .await
        .expect("catalog page succeeds");

        // Then the actual CallToolResult stays under the hard final-result cap.
        assert!(serde_json::to_vec(&result).unwrap().len() <= MAX_CATALOG_RESPONSE_BYTES);
        let page: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap())
            .expect("text fallback contains the complete bounded page");
        let structured = &result["structuredContent"];
        assert_eq!(page["catalog_version"], structured["catalog_version"]);
        assert_eq!(page["next_cursor"], structured["next_cursor"]);
        assert!(structured["tools"].is_null());
        assert!(page["hint"].is_object());
        for tool in page["tools"].as_array().unwrap() {
            seen.push(tool["name"].as_str().unwrap().to_string());
            assert!(tool["category"].is_string());
            assert!(tool["summary"].is_string());
            assert!(tool["schema_digest"].is_string());
        }
        if !page["has_more"].as_bool().unwrap() {
            assert!(page["hint"]["schema_lookup_arguments"].is_object());
            break;
        }
        arguments = page["hint"]["next_arguments"].clone();
    }

    seen.sort();
    seen.dedup();
    assert!(!seen.is_empty());
}

#[tokio::test]
async fn tools_list_uses_protocol_cursor_and_never_returns_full_catalog_at_once() {
    let storage = MockStorage::new();
    let session = SessionState::default();
    let ctx = context();
    let first = dispatch(
        "tools/list",
        json!({"include_all": true}),
        &storage,
        &ctx,
        &session,
    )
    .await
    .unwrap();

    assert!(serde_json::to_vec(&first).unwrap().len() <= MAX_CATALOG_RESPONSE_BYTES);
    assert!(first["tools"].as_array().unwrap().len() < 95);
    assert!(first["nextCursor"].is_string());
    assert!(first["_meta"]["paginationHint"].is_object());
    assert_eq!(
        first["_meta"]["paginationHint"]["next_arguments"]["include_all"],
        true
    );
}

#[tokio::test]
async fn tools_list_traversal_is_complete_stable_and_duplicate_free() {
    let storage = MockStorage::new();
    let session = SessionState::default();
    let ctx = context();
    let mut params = json!({"include_all": true});
    let mut names = Vec::new();

    loop {
        let page = dispatch("tools/list", params, &storage, &ctx, &session)
            .await
            .unwrap();
        assert!(serde_json::to_vec(&page).unwrap().len() <= MAX_CATALOG_RESPONSE_BYTES);
        names.extend(
            page["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap().to_string()),
        );
        if page["nextCursor"].is_null() {
            assert!(page["_meta"]["paginationHint"]["schema_lookup_arguments"].is_object());
            break;
        }
        params = page["_meta"]["paginationHint"]["next_arguments"].clone();
    }

    let mut unique = names.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(names.len(), unique.len());
    assert!(names.len() >= 95);
    assert!(names.contains(&"all_tools".to_string()));
    assert!(names.contains(&"search".to_string()));
}

#[tokio::test]
async fn modern_all_tools_counts_its_complete_call_result_envelope() {
    let storage = MockStorage::new();
    let session = SessionState::default();
    let ctx = context();
    let result = dispatch_modern(
        "tools/call",
        json!({"name": "all_tools", "arguments": {"detail": "schema"}}),
        &storage,
        &ctx,
        &session,
    )
    .await
    .unwrap();

    assert!(serde_json::to_vec(&result).unwrap().len() <= MAX_CATALOG_RESPONSE_BYTES);
    assert_eq!(result["resultType"], "complete");
    assert!(result["structuredContent"]["next_cursor"].is_string());
    assert!(result["structuredContent"]["hint"]["next_arguments"].is_object());
    assert!(result["structuredContent"]["tools"].is_null());
}
