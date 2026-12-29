//! Tool-registry contract tests.
//!
//! Correctness: Correct when the registry is the single source of truth for a
//! tool's canonical name, wire name, aliases, category, tier, and write
//! classification, so the served catalog, the visibility filter, and the
//! consolidation scheduler cannot drift apart.
//!
//! The tables below are captured from the pre-registry behavior at `e2c5faf`.
//! They are the equivalence oracle for the refactor: the registry must
//! reproduce every row, and a future disagreement fails here in one place
//! instead of surfacing as a tool that is tier-1 in one list and absent in
//! another.
//!
//! Last revised: 2026-11-11
//! Last changed: Registered bounded conversation import and scoped context reads.

use std::collections::HashSet;

use ferrosa_memory_core::dispatch::registry::{RegisterError, TOOLS, ToolMeta, ToolRegistry};
use ferrosa_memory_core::dispatch::{SessionState, dispatch};
use ferrosa_memory_core::storage::mock::MockStorage;
use ferrosa_memory_core::types::TenantContext;
use serde_json::json;
use uuid::Uuid;

/// (canonical, wire, category, tier-1, write), captured from the pre-registry code.
const FROZEN: &[(&str, &str, &str, bool, bool)] = &[
    ("all_tools", "all_tools", "discovery", true, false),
    ("append_to_fold", "fold_append", "folds", false, true),
    ("batch_create_edges", "edges_add", "graph", false, true),
    ("batch_delete_edges", "edges_delete", "graph", false, true),
    (
        "batch_delete_entities",
        "entities_delete",
        "entities",
        false,
        true,
    ),
    ("batch_ingest", "ingest_batch", "entities", false, true),
    ("batch_update_edges", "edges_update", "graph", false, true),
    (
        "batch_update_entities",
        "entities_update",
        "entities",
        true,
        true,
    ),
    ("check_intentions", "check", "intentions", true, false),
    ("check_memo_cache", "memo", "sessions", false, false),
    ("complete_fold", "fold_done", "folds", false, true),
    ("complete_intention", "done", "intentions", false, true),
    ("configure", "config", "feedback", true, false),
    (
        "count_entities_by_type",
        "type_counts",
        "operations",
        false,
        false,
    ),
    ("create_edge", "edge", "graph", true, true),
    ("delete_session", "delete_session", "sessions", false, true),
    ("demote_memory", "demote", "lifecycle", false, true),
    ("describe", "describe", "operations", false, false),
    ("enrich_entities", "enrich", "enrichment", false, true),
    ("ensure_parent_tag", "tag_parent", "skills", false, false),
    // Added after the capture: read-only, so `write` is false.
    ("evaluate", "evaluate", "reasoning", false, false),
    ("explain_derived", "explain", "governance", false, false),
    ("explore_connections", "explore", "graph", false, false),
    (
        "feedback_record",
        "feedback_record",
        "remotes",
        false,
        false,
    ),
    ("find_duplicates", "duplicates", "entities", false, false),
    ("find_memory_chain", "chain", "graph", false, false),
    // Added after the capture: lists monitored folders. Read-only.
    ("folders", "folders", "operations", false, false),
    ("forget", "forget", "operations", true, false),
    ("get_chunk_context", "chunk_ctx", "sessions", true, false),
    // Additive conversation protocol reader; existing tools keep their metadata.
    ("get_context", "context", "sessions", true, false),
    ("get_context_window", "ctx_window", "sessions", false, false),
    // Added after the capture: fetch an item by the id search returned, via the
    // item locator (migration 075). Read-only, so `write` is false.
    ("get_item", "get", "search", true, false),
    (
        "get_effective_rule_set",
        "ruleset",
        "governance",
        false,
        false,
    ),
    ("get_plan_context", "plan", "sessions", false, false),
    ("get_stats", "stats", "operations", true, false),
    ("get_temporal_chain", "history", "temporal", false, false),
    ("get_turn_chain", "turn_chain", "sessions", true, false),
    ("hybrid_search", "search", "search", true, false),
    ("importance_score", "importance", "scoring", false, false),
    (
        "ingest_conversation",
        "ingest_conversation",
        "entities",
        false,
        true,
    ),
    (
        "ingest_context_segments",
        "ctx_ingest",
        "sessions",
        false,
        true,
    ),
    ("ingest_entities", "ingest_many", "entities", false, true),
    ("ingest_skill", "skill_ingest", "skills", false, false),
    ("invoke_skill", "skill", "skills", false, false),
    (
        "list_derived_cache",
        "derived_cache",
        "reasoning",
        false,
        false,
    ),
    ("list_entities", "list", "entities", true, false),
    ("list_intentions", "intentions", "intentions", false, false),
    ("manage_aliases", "aliases", "governance", false, true),
    ("manage_approvals", "approvals", "governance", false, true),
    ("manage_authority", "authority", "search", false, true),
    ("manage_claims", "claims", "governance", false, true),
    ("manage_rules", "rules", "governance", false, true),
    ("memory_metrics", "metrics", "operations", false, false),
    ("migration_status", "migrations", "operations", false, false),
    ("predict_needed", "predict", "retrieval", false, false),
    ("promote_memory", "promote", "lifecycle", false, true),
    (
        "promote_entity_scope",
        "promote_scope",
        "entities",
        false,
        true,
    ),
    (
        "promote_predicate",
        "pred_promote",
        "reasoning",
        false,
        true,
    ),
    ("pull_commit", "pull_commit", "remotes", false, false),
    ("pull_preview", "pull_preview", "remotes", false, false),
    ("query_derived", "derive", "reasoning", false, false),
    ("record_feedback", "feedback", "feedback", true, true),
    ("record_outcome", "outcome", "feedback", false, true),
    ("recursive_explore", "recurse", "retrieval", false, false),
    ("remote_add", "remote_add", "remotes", false, false),
    (
        "remote_capabilities",
        "remote_capabilities",
        "remotes",
        false,
        false,
    ),
    ("remote_detail", "remote_detail", "remotes", false, false),
    (
        "remote_explain_policy",
        "remote_explain_policy",
        "remotes",
        false,
        false,
    ),
    ("remote_health", "remote_health", "remotes", false, false),
    ("remote_list", "remote_list", "remotes", false, false),
    ("remote_remove", "remote_remove", "remotes", false, false),
    (
        "remote_update_policy",
        "remote_update_policy",
        "remotes",
        false,
        false,
    ),
    ("restore_forgotten", "restore", "operations", false, false),
    ("retrieve_entities", "find", "entities", true, false),
    ("retrieve_fold_context", "fold", "folds", false, false),
    (
        "retrieve_skills_for_context",
        "skills",
        "skills",
        false,
        false,
    ),
    (
        "run_consolidation",
        "consolidate",
        "consolidation",
        false,
        false,
    ),
    (
        "search_context_segments",
        "ctx_search",
        "sessions",
        false,
        false,
    ),
    ("session_task_cancel", "task_cancel", "sessions", true, true),
    ("session_task_complete", "task_done", "sessions", true, true),
    (
        "session_task_current",
        "task_current",
        "sessions",
        true,
        false,
    ),
    ("session_task_focus", "task_focus", "sessions", true, true),
    ("session_task_get", "task_get", "sessions", true, false),
    ("session_task_list", "task_list", "sessions", true, false),
    (
        "session_task_observe",
        "task_observe",
        "sessions",
        true,
        true,
    ),
    ("session_task_put", "task_put", "sessions", true, true),
    ("set_foresight", "set_foresight", "intentions", true, false),
    ("set_intention", "intend", "intentions", false, true),
    ("smart_ingest", "ingest", "cognitive", true, true),
    ("snooze_intention", "snooze", "intentions", false, true),
    ("spread_activation", "spread", "retrieval", false, false),
    ("start_fold", "fold_start", "folds", false, true),
    ("store_memo_result", "memo_store", "sessions", false, true),
    (
        "teach_query_stream",
        "teach_query_stream",
        "remotes",
        false,
        false,
    ),
    ("trust_update", "trust_update", "remotes", false, false),
    ("update_plan_node", "plan_update", "sessions", false, true),
    ("upsert_entity", "upsert", "entities", false, true),
    ("usage_mark", "usage_mark", "remotes", false, false),
    ("verify_skill", "skill_verify", "skills", false, false),
    ("write_plan_node", "plan_write", "sessions", false, true),
    ("write_temporal_fact", "fact", "temporal", false, true),
];

/// (alias, canonical), captured from `canonical_tool_name` including its union arms.
const FROZEN_ALIASES: &[(&str, &str)] = &[
    ("context", "get_context"),
    ("aliases", "manage_aliases"),
    ("approvals", "manage_approvals"),
    ("authority", "manage_authority"),
    ("chain", "find_memory_chain"),
    ("check", "check_intentions"),
    ("chunk_ctx", "get_chunk_context"),
    ("claims", "manage_claims"),
    ("config", "configure"),
    ("get", "get_item"),
    ("consolidate", "run_consolidation"),
    ("ctx_ingest", "ingest_context_segments"),
    ("ctx_search", "search_context_segments"),
    ("ctx_window", "get_context_window"),
    ("demote", "demote_memory"),
    ("derive", "query_derived"),
    ("derived_cache", "list_derived_cache"),
    ("done", "complete_intention"),
    ("duplicates", "find_duplicates"),
    ("edge", "create_edge"),
    ("edges_add", "batch_create_edges"),
    ("edges_delete", "batch_delete_edges"),
    ("edges_update", "batch_update_edges"),
    ("enrich", "enrich_entities"),
    ("entities_delete", "batch_delete_entities"),
    ("entities_update", "batch_update_entities"),
    ("explain", "explain_derived"),
    ("explore", "explore_connections"),
    ("fact", "write_temporal_fact"),
    ("feedback", "record_feedback"),
    ("ferrosa_memory.system.describe", "describe"),
    ("find", "retrieve_entities"),
    ("fold", "retrieve_fold_context"),
    ("fold_append", "append_to_fold"),
    ("fold_done", "complete_fold"),
    ("fold_start", "start_fold"),
    ("history", "get_temporal_chain"),
    ("importance", "importance_score"),
    ("ingest", "smart_ingest"),
    ("ingest_batch", "batch_ingest"),
    ("ingest_many", "ingest_entities"),
    ("intend", "set_intention"),
    ("intentions", "list_intentions"),
    ("list", "list_entities"),
    ("memo", "check_memo_cache"),
    ("memo_store", "store_memo_result"),
    ("metrics", "memory_metrics"),
    ("migrations", "migration_status"),
    ("outcome", "record_outcome"),
    ("plan", "get_plan_context"),
    ("plan_update", "update_plan_node"),
    ("plan_write", "write_plan_node"),
    ("pred_promote", "promote_predicate"),
    ("predict", "predict_needed"),
    ("promote", "promote_memory"),
    ("promote_scope", "promote_entity_scope"),
    ("recurse", "recursive_explore"),
    ("restore", "restore_forgotten"),
    ("rules", "manage_rules"),
    ("ruleset", "get_effective_rule_set"),
    ("search", "hybrid_search"),
    ("skill", "invoke_skill"),
    ("skill_ingest", "ingest_skill"),
    ("skill_verify", "verify_skill"),
    ("skills", "retrieve_skills_for_context"),
    ("snooze", "snooze_intention"),
    ("spread", "spread_activation"),
    ("stats", "get_stats"),
    ("system.describe", "describe"),
    ("system_describe", "describe"),
    ("tag_parent", "ensure_parent_tag"),
    ("task_cancel", "session_task_cancel"),
    ("task_current", "session_task_current"),
    ("task_done", "session_task_complete"),
    ("task_focus", "session_task_focus"),
    ("task_get", "session_task_get"),
    ("task_list", "session_task_list"),
    ("task_observe", "session_task_observe"),
    ("task_put", "session_task_put"),
    ("turn_chain", "get_turn_chain"),
    ("type_counts", "count_entities_by_type"),
    ("upsert", "upsert_entity"),
];

fn canonical(name: &str) -> &str {
    FROZEN_ALIASES
        .iter()
        .find(|(alias, _)| *alias == name)
        .map(|(_, canonical)| *canonical)
        .unwrap_or(name)
}

/// Every tool name the server actually serves, read by paging the real
/// `tools/list` surface. This is the oracle the registry must match, not the
/// registry's own table.
async fn served_catalog_names() -> Vec<String> {
    let storage = MockStorage::new();
    let session = SessionState::default();
    let ctx = TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "tool-registry-contract".into(),
    };
    let mut params = json!({ "include_all": true });
    let mut names = Vec::new();
    loop {
        let page = dispatch("tools/list", params, &storage, &ctx, &session)
            .await
            .expect("tools/list succeeds");
        for tool in page["tools"].as_array().expect("tools array") {
            let wire = tool["name"].as_str().expect("public tool name");
            names.push(canonical(wire).to_string());
        }
        match page["nextCursor"].as_str() {
            Some(cursor) => params = json!({ "include_all": true, "cursor": cursor }),
            None => break,
        }
    }
    names
}

/// Test list:
/// - [x] The registry reproduces the frozen classification exactly.
/// - [x] The registry enumerates exactly the served catalog, without duplicates.
/// - [x] Every frozen alias and wire name resolves to its canonical tool.
/// - [x] The registry refuses a duplicate canonical name and a colliding alias.
/// - [x] An unknown tool is reported absent rather than defaulting to tier-1.
/// - [x] The three legacy tables are gone from `dispatch.rs`; the registry is
///   the only source, so the lists cannot drift apart again.

#[test]
fn registry_classification_matches_the_frozen_oracle_exactly() {
    let registry = ToolRegistry::standard();
    for (name, wire, category, tier1, write) in FROZEN {
        assert!(registry.contains(name), "{name} missing from the registry");
        assert_eq!(registry.wire(name), *wire, "{name} wire name drifted");
        assert_eq!(
            registry.category(name),
            Some(*category),
            "{name} category drifted"
        );
        assert_eq!(registry.is_tier1(name), *tier1, "{name} tier drifted");
        assert_eq!(registry.is_write(name), *write, "{name} write flag drifted");
    }
}

#[tokio::test]
async fn registry_enumerates_exactly_the_served_catalog_without_duplicates() {
    let registry = ToolRegistry::standard();

    let mut from_catalog = served_catalog_names().await;
    from_catalog.sort_unstable();
    from_catalog.dedup();

    let mut from_registry: Vec<String> = registry.names().map(str::to_string).collect();
    from_registry.sort_unstable();

    assert_eq!(
        from_registry, from_catalog,
        "the registry and the served catalog must describe the same tool set"
    );
    assert_eq!(registry.len(), FROZEN.len());
}

#[test]
fn every_frozen_alias_resolves_to_its_canonical_tool() {
    let registry = ToolRegistry::standard();
    for (alias, canonical_name) in FROZEN_ALIASES {
        assert_eq!(
            registry.canonical(alias),
            *canonical_name,
            "alias {alias} no longer resolves to {canonical_name}"
        );
        assert!(
            registry.contains(alias),
            "alias {alias} resolves to {canonical_name}, which is not registered"
        );
        assert_eq!(
            registry.get(alias).map(|meta| meta.name),
            Some(*canonical_name),
            "alias {alias} resolves to the wrong registry entry"
        );
    }
}

#[test]
fn registry_refuses_duplicate_names_and_colliding_aliases() {
    let mut registry = ToolRegistry::empty();
    registry
        .register(&ToolMeta {
            name: "example",
            wire: "example",
            aliases: &["ex"],
            category: "operations",
            tier1: true,
            write: false,
        })
        .expect("the first registration succeeds");

    let duplicate = registry
        .register(&ToolMeta {
            name: "example",
            wire: "example",
            aliases: &[],
            category: "operations",
            tier1: false,
            write: false,
        })
        .expect_err("a duplicate canonical name must be refused");
    assert_eq!(duplicate, RegisterError::Duplicate { name: "example" });

    let colliding_alias = registry
        .register(&ToolMeta {
            name: "other",
            wire: "other",
            aliases: &["ex"],
            category: "operations",
            tier1: false,
            write: false,
        })
        .expect_err("a colliding alias must be refused");
    assert_eq!(
        colliding_alias,
        RegisterError::AliasCollision {
            alias: "ex",
            name: "other"
        }
    );

    let colliding_wire = registry
        .register(&ToolMeta {
            name: "third",
            wire: "ex",
            aliases: &[],
            category: "operations",
            tier1: false,
            write: false,
        })
        .expect_err("a wire name colliding with an alias must be refused");
    assert_eq!(colliding_wire, RegisterError::Duplicate { name: "third" });
}

#[test]
fn unknown_tools_are_reported_absent_rather_than_defaulting_to_tier1() {
    let registry = ToolRegistry::standard();
    assert!(!registry.contains("no_such_tool"));
    assert_eq!(registry.category("no_such_tool"), None);
    assert!(!registry.is_tier1("no_such_tool"));
    assert!(!registry.is_write("no_such_tool"));
}

#[test]
fn frozen_names_are_unique_in_both_the_oracle_and_the_registry() {
    let oracle: HashSet<&str> = FROZEN.iter().map(|(name, ..)| *name).collect();
    assert_eq!(
        oracle.len(),
        FROZEN.len(),
        "the oracle table has a duplicate name"
    );

    let registry: HashSet<&'static str> = ToolRegistry::standard().names().collect();
    assert_eq!(
        registry.len(),
        FROZEN.len(),
        "the registry has a duplicate name"
    );
}

#[test]
fn dispatch_has_no_second_classification_table() {
    // The refactor's whole point: one table. If any legacy lookup reappears in
    // `dispatch.rs`, the tables can drift apart again and this fails.
    let source = include_str!("../src/dispatch.rs");

    for legacy in [
        "fn is_tier1(name: &str) -> bool",
        "fn is_write_tool(name: &str) -> bool",
        "fn canonical_tool_name(name: &str) -> &str",
    ] {
        assert!(
            !source.contains(legacy),
            "{legacy} is a second classification table; classification lives in dispatch::registry"
        );
    }
}

#[test]
fn registry_table_declares_no_duplicate_alias() {
    let mut seen: HashSet<&str> = HashSet::new();
    for meta in TOOLS {
        for alias in meta.aliases {
            assert!(seen.insert(alias), "alias {alias} is declared twice");
        }
    }
    assert_eq!(seen.len(), FROZEN_ALIASES.len());
}

/// A removed tool gets the same answer as a name that never existed, and the
/// full catalog no longer carries it or its category.
#[tokio::test]
async fn removed_application_tools_are_unknown_tools() {
    let storage = MockStorage::new();
    let session = SessionState::default();
    let ctx = TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "tool-registry-contract".into(),
    };
    let registry = ToolRegistry::standard();

    for name in [
        "application_revision_get",
        "application_revision_append",
        "no_such_tool",
    ] {
        let error = dispatch(
            "tools/call",
            json!({ "name": name, "arguments": {} }),
            &storage,
            &ctx,
            &session,
        )
        .await
        .expect_err("an unregistered tool is refused");
        assert_eq!(error, (-32601, format!("unknown tool: {name}")));
        assert!(!registry.contains(name), "{name} is still registered");
    }
    assert!(TOOLS.iter().all(|meta| meta.category != "applications"));
}

/// Every tool the catalog advertises must reach a handler.
///
/// `registry::TOOLS`, the schema builders, and the dispatch `match` are three
/// views of the same fact and nothing forced them to agree: a tool could be
/// served in `tools/list` and answered with `METHOD_NOT_FOUND` on call. This
/// dispatches every advertised tool with no arguments and fails only on the
/// reachability error, so an argument error is an acceptable outcome and an
/// unreachable tool is not.
///
/// This is the executable form of FMEA mode 9.
#[tokio::test]
async fn every_advertised_tool_resolves_to_a_handler() {
    let storage = MockStorage::new();
    let session = SessionState::default();
    let ctx = TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "tool-registry-contract".into(),
    };

    let mut unreachable = Vec::new();
    for name in ToolRegistry::standard().names() {
        let result = dispatch(
            "tools/call",
            json!({ "name": name, "arguments": {} }),
            &storage,
            &ctx,
            &session,
        )
        .await;
        if let Err((_code, message)) = &result
            && message.contains("unknown tool")
        {
            unreachable.push(format!("{name}: {message}"));
        }
    }

    assert!(
        unreachable.is_empty(),
        "advertised tools with no reachable handler (schema without implementation): {unreachable:#?}"
    );
}
