//! Expert-system rule loading contract tests.

use jiff::Timestamp;
use ferrosa_memory_core::config::DatalogConfig;
use ferrosa_memory_core::datalog;
use ferrosa_memory_core::dispatch::{SessionState, dispatch};
use ferrosa_memory_core::expert_system;
use ferrosa_memory_core::storage::Storage;
use ferrosa_memory_core::storage::mock::MockStorage;
use ferrosa_memory_core::types::{
    ApprovalDecision, ArtifactKind, RuleEntry, RuleState, TenantContext, TypedEdge,
};
use serde_json::{Value, json};
use uuid::Uuid;

/// A request reaching a running server, which installed the single-approver
/// default at startup before it served anything.
fn test_ctx() -> TenantContext {
    ferrosa_memory_core::enhanced_security::install_single_approver_for_tests();
    TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "test".into(),
    }
}

fn unwrap_tool_result(result: Value) -> Value {
    result
        .get("content")
        .and_then(|v| v.as_array())
        .and_then(|items| {
            items
                .first()
                .and_then(|item| item.get("text"))
                .and_then(|text| text.as_str())
        })
        .map(|text| serde_json::from_str(text).expect("tool result is valid json"))
        .expect("tool result present")
}

fn active_rule(ctx: &TenantContext, rule_id: &str, family: &str, rule_body: &str) -> RuleEntry {
    RuleEntry {
        tenant_id: ctx.tenant_id,
        rule_id: rule_id.to_string(),
        version: 1,
        name: rule_id.to_string(),
        family: family.to_string(),
        state: RuleState::Active,
        rule_body: rule_body.to_string(),
        rule_weight: 1.0,
        incremental: false,
        created_at: jiff::Timestamp::now(),
        updated_at: jiff::Timestamp::now(),
    }
}

/// Submit, then approve as a person on the control channel. The submission is
/// recorded from `ctx` (an agent); the approval can only come from a
/// `HumanApprover` (t_1e3244f0).
async fn approve_rule(store: &MockStorage, ctx: &TenantContext, rule_id: &str) {
    expert_system::record_approval(
        store,
        ctx,
        ArtifactKind::Rule,
        rule_id,
        ApprovalDecision::Proposed,
        Some("submitted in test".to_string()),
        "test".to_string(),
        None,
        None,
    )
    .await
    .unwrap();
    let version = store
        .rule_get(ctx, rule_id)
        .await
        .unwrap()
        .expect("a rule is stored before it is approved")
        .version;
    let version = i64::from(version);
    expert_system::record_human_approval(
        store,
        ctx,
        &expert_system::HumanApprover::control_device(Uuid::new_v4()),
        expert_system::ApprovalTarget::Rule { rule_id, version },
        ApprovalDecision::Approved,
        "approved in test",
    )
    .await
    .unwrap();
}

/// T-U-005
/// Given synthetic built-ins and stored rules
/// When the effective rule loader builds the runtime set
/// Then all inference consumers see one merged source-tagged view.
#[tokio::test]
async fn tu005_effective_loader_merges_synthetic_and_stored_rules() {
    let store = MockStorage::new();
    let ctx = test_ctx();

    store
        .rule_put(
            &ctx,
            &active_rule(
                &ctx,
                "custom-reachable-shortcut",
                "reachable",
                r#"reachable(X, Z) :- edge(X, "shortcut", Z)."#,
            ),
        )
        .await
        .unwrap();
    approve_rule(&store, &ctx, "custom-reachable-shortcut").await;

    let rules = datalog::load_effective_rule_entries(&store, &ctx, Some("reachable"))
        .await
        .unwrap();

    assert!(
        rules
            .iter()
            .any(|rule| rule.source == datalog::RuleSource::Builtin)
    );
    assert!(rules.iter().any(|rule| {
        rule.source == datalog::RuleSource::Registry
            && rule.entry.rule_id == "custom-reachable-shortcut"
    }));
}

#[tokio::test]
async fn effective_loader_without_family_includes_registry_rules_across_families() {
    let store = MockStorage::new();
    let ctx = test_ctx();

    store
        .rule_put(
            &ctx,
            &active_rule(
                &ctx,
                "custom-twohop-shortcut",
                "twohop",
                r#"twohop(X, Z) :- edge(X, "shortcut", Y), edge(Y, "shortcut", Z), X != Z."#,
            ),
        )
        .await
        .unwrap();
    approve_rule(&store, &ctx, "custom-twohop-shortcut").await;

    let rules = datalog::load_effective_rule_entries(&store, &ctx, None)
        .await
        .unwrap();

    assert!(rules.iter().any(|rule| {
        rule.source == datalog::RuleSource::Registry
            && rule.entry.rule_id == "custom-twohop-shortcut"
    }));
}

/// T-U-006
/// Given draft, deprecated, and approved rules
/// When the runtime loader returns the default active set
/// Then only approved active rules are loaded.
#[tokio::test]
async fn tu006_runtime_loader_filters_to_approved_active_rules() {
    let store = MockStorage::new();
    let ctx = test_ctx();

    let approved = active_rule(
        &ctx,
        "custom-approved-rule",
        "related",
        r#"related(X, Z) :- edge(X, "shortcut", Z)."#,
    );
    let proposed = active_rule(
        &ctx,
        "custom-proposed-rule",
        "related",
        r#"related(X, Z) :- edge(X, "backchannel", Z)."#,
    );
    store.rule_put(&ctx, &approved).await.unwrap();
    store.rule_put(&ctx, &proposed).await.unwrap();
    approve_rule(&store, &ctx, &approved.rule_id).await;

    let rules = datalog::load_effective_rule_entries(&store, &ctx, Some("related"))
        .await
        .unwrap();

    assert!(
        rules
            .iter()
            .any(|entry| entry.entry.rule_id == approved.rule_id)
    );
    assert!(
        !rules
            .iter()
            .any(|entry| entry.entry.rule_id == proposed.rule_id)
    );
}

/// T-C-002
/// Effective rule loader contract: all inference entry points share one runtime source of truth.
#[tokio::test]
async fn tc002_all_inference_paths_share_one_rule_loader() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session = SessionState::default();

    store
        .rule_put(
            &ctx,
            &active_rule(
                &ctx,
                "custom-reachable-shortcut",
                "reachable",
                r#"reachable(X, Z) :- edge(X, "shortcut", Z)."#,
            ),
        )
        .await
        .unwrap();
    approve_rule(&store, &ctx, "custom-reachable-shortcut").await;

    let expected = datalog::load_effective_rule_entries(&store, &ctx, Some("reachable"))
        .await
        .unwrap();

    let params = json!({
        "name": "manage_rules",
        "arguments": {
            "action": "list",
            "family": "reachable",
            "source": "effective"
        }
    });
    let result = dispatch("tools/call", params, &store, &ctx, &session)
        .await
        .unwrap();
    let result = unwrap_tool_result(result);

    assert_eq!(result["count"].as_u64().unwrap(), expected.len() as u64);
    let rules = result["rules"].as_array().unwrap();
    assert!(rules.iter().any(|rule| rule["source"] == "builtin"));
    assert!(rules.iter().any(|rule| rule["source"] == "registry"));
}

#[tokio::test]
async fn query_predicate_uses_registered_active_rules() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session_id = Uuid::new_v4();
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    let c = Uuid::new_v4();

    store
        .typed_edge_put(
            &ctx,
            &TypedEdge {
                tenant_id: ctx.tenant_id,
                session_id,
                src_id: a,
                edge_type: "shortcut".into(),
                dst_id: b,
                weight: 1.0,
                metadata: None,
                created_at: jiff::Timestamp::now(),
            },
        )
        .await
        .unwrap();
    store
        .typed_edge_put(
            &ctx,
            &TypedEdge {
                tenant_id: ctx.tenant_id,
                session_id,
                src_id: b,
                edge_type: "shortcut".into(),
                dst_id: c,
                weight: 1.0,
                metadata: None,
                created_at: jiff::Timestamp::now(),
            },
        )
        .await
        .unwrap();
    store
        .rule_put(
            &ctx,
            &active_rule(
                &ctx,
                "custom-twohop-shortcut",
                "twohop",
                r#"twohop(X, Z) :- edge(X, "shortcut", Y), edge(Y, "shortcut", Z), X != Z."#,
            ),
        )
        .await
        .unwrap();
    approve_rule(&store, &ctx, "custom-twohop-shortcut").await;

    let results = datalog::query_predicate(
        &store,
        &ctx,
        session_id,
        "twohop",
        &DatalogConfig::default(),
    )
    .await
    .unwrap();

    assert!(results.iter().any(|fact| {
        fact.pred == "twohop" && fact.src_id == a.to_string() && fact.dst_id == c.to_string()
    }));
}

#[tokio::test]
async fn manage_rules_put_invalidates_all_cache_keys_for_affected_predicate() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session = SessionState::default();

    let affected = vec![ferrosa_memory_core::types::DerivedFact {
        src_id: Uuid::new_v4().to_string(),
        pred: "related".into(),
        dst_id: Uuid::new_v4().to_string(),
        confidence: 0.9,
        rule_id: "builtin:related:1".into(),
        support_count: 1,
        provenance: vec![],
    }];
    let unaffected = vec![ferrosa_memory_core::types::DerivedFact {
        src_id: Uuid::new_v4().to_string(),
        pred: "cluster".into(),
        dst_id: Uuid::new_v4().to_string(),
        confidence: 0.9,
        rule_id: "builtin:cluster:1".into(),
        support_count: 1,
        provenance: vec![],
    }];

    store
        .derived_cache_put(&ctx, "related:session-a", &affected)
        .await
        .unwrap();
    store
        .derived_cache_put(&ctx, "consolidation:session-a", &affected)
        .await
        .unwrap();
    store
        .derived_cache_put(&ctx, "cluster:session-a", &unaffected)
        .await
        .unwrap();

    let params = json!({
        "name": "manage_rules",
        "arguments": {
            "action": "put",
            "rule_id": "custom-related-1",
            "rule_body": r#"related(X, Z) :- edge(X, "shortcut", Z)."#
        }
    });
    let result = dispatch("tools/call", params, &store, &ctx, &session)
        .await
        .unwrap();
    let result = unwrap_tool_result(result);

    assert_eq!(result["action"], "put");
    assert!(
        store
            .derived_cache_get(&ctx, "related:session-a")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .derived_cache_get(&ctx, "consolidation:session-a")
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .derived_cache_get(&ctx, "cluster:session-a")
            .await
            .unwrap()
            .len(),
        1
    );
}

/// T-P-001
/// Property: effective rule loading is permutation-invariant.
#[tokio::test]
async fn tp001_effective_loader_is_permutation_invariant() {
    let ctx = test_ctx();

    let store_a = MockStorage::new();
    for (rule_id, family, body) in [
        (
            "custom-related-a",
            "related",
            r#"related(X, Z) :- edge(X, "shortcut", Z)."#,
        ),
        (
            "custom-related-b",
            "related",
            r#"related(X, Z) :- edge(X, "backchannel", Z)."#,
        ),
    ] {
        store_a
            .rule_put(&ctx, &active_rule(&ctx, rule_id, family, body))
            .await
            .unwrap();
        approve_rule(&store_a, &ctx, rule_id).await;
    }

    let store_b = MockStorage::new();
    for (rule_id, family, body) in [
        (
            "custom-related-b",
            "related",
            r#"related(X, Z) :- edge(X, "backchannel", Z)."#,
        ),
        (
            "custom-related-a",
            "related",
            r#"related(X, Z) :- edge(X, "shortcut", Z)."#,
        ),
    ] {
        store_b
            .rule_put(&ctx, &active_rule(&ctx, rule_id, family, body))
            .await
            .unwrap();
        approve_rule(&store_b, &ctx, rule_id).await;
    }

    let mut ids_a: Vec<String> =
        datalog::load_effective_rule_entries(&store_a, &ctx, Some("related"))
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.entry.rule_id)
            .collect();
    let mut ids_b: Vec<String> =
        datalog::load_effective_rule_entries(&store_b, &ctx, Some("related"))
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.entry.rule_id)
            .collect();
    ids_a.sort();
    ids_b.sort();

    assert_eq!(ids_a, ids_b);
}

// ─── Negated rules through the registry ───────────────────────────

async fn put_edge(
    store: &MockStorage,
    ctx: &TenantContext,
    session_id: Uuid,
    src: Uuid,
    edge_type: &str,
    dst: Uuid,
) {
    store
        .typed_edge_put(
            ctx,
            &TypedEdge {
                tenant_id: ctx.tenant_id,
                session_id,
                src_id: src,
                edge_type: edge_type.into(),
                dst_id: dst,
                weight: 1.0,
                metadata: None,
                created_at: jiff::Timestamp::now(),
            },
        )
        .await
        .unwrap();
}

/// The whole point of negation living in the rule *language* rather than in
/// Rust: a tenant can store an exclusion and the engine runs it.
#[tokio::test]
async fn a_negated_rule_stored_in_the_registry_is_loaded_parsed_and_evaluated() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session_id = Uuid::new_v4();
    let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());

    put_edge(&store, &ctx, session_id, a, "co_occurs", b).await;
    put_edge(&store, &ctx, session_id, b, "co_occurs", c).await;
    // b has been superseded by a.
    put_edge(&store, &ctx, session_id, a, "supersedes", b).await;

    store
        .rule_put(
            &ctx,
            &active_rule(
                &ctx,
                "custom-live",
                "live",
                "live(X, X) :- co_occurs(X, _), not supersedes(_, X).",
            ),
        )
        .await
        .unwrap();
    approve_rule(&store, &ctx, "custom-live").await;

    let results =
        datalog::query_predicate(&store, &ctx, session_id, "live", &DatalogConfig::default())
            .await
            .unwrap();

    let live: Vec<String> = results.iter().map(|r| r.src_id.clone()).collect();
    assert!(
        live.contains(&a.to_string()),
        "a co-occurs and nothing supersedes it"
    );
    assert!(
        !live.contains(&b.to_string()),
        "b is superseded, so the negated atom must exclude it"
    );

    // The absence is recorded, not silently dropped.
    let fact = results.iter().find(|r| r.src_id == a.to_string()).unwrap();
    assert!(
        fact.provenance
            .iter()
            .any(|s| s.parent_kind == "absence" && s.parent_pred == "supersedes"),
        "provenance should name the absent predicate"
    );

    // And it is never persisted: a later `supersedes` edge would falsify it,
    // and this cache is append-only.
    assert!(!fact.is_cacheable());
    let cached = store
        .derived_cache_get(&ctx, &format!("live:{session_id}"))
        .await
        .unwrap();
    assert!(
        cached.is_empty(),
        "a derivation resting on an absence must not reach the cache"
    );
}

/// A stored rule whose negation is unsafe must fail the load loudly rather
/// than silently contributing nothing to the rule set.
#[tokio::test]
async fn a_stored_rule_with_unsafe_negation_fails_the_load_and_names_the_variable() {
    let store = MockStorage::new();
    let ctx = test_ctx();

    store
        .rule_put(
            &ctx,
            &active_rule(
                &ctx,
                "custom-unsafe",
                "unsafe_neg",
                "unsafe_neg(X, X) :- co_occurs(X, _), not supersedes(Q, Z).",
            ),
        )
        .await
        .unwrap();
    // Planted: the approval path now refuses a rule that does not parse, so
    // this stands for one stored before that check.
    plant_legacy_approval(&store, &ctx, "custom-unsafe").await;

    // The load names it rather than evaluating without it…
    let loaded = datalog::load_effective_rules(&store, &ctx, Some("unsafe_neg"))
        .await
        .unwrap();
    assert!(loaded.rules.is_empty(), "an unsafe rule is never evaluated");
    let rejected = &loaded.rejected[0];
    assert_eq!(rejected.rule_id, "custom-unsafe");
    assert!(
        rejected.error.contains('Q') && rejected.error.contains('Z'),
        "got: {}",
        rejected.error
    );

    // …and a query for its predicate is an error naming it, not an empty set.
    let err = datalog::query_predicate(
        &store,
        &ctx,
        Uuid::new_v4(),
        "unsafe_neg",
        &DatalogConfig::default(),
    )
    .await
    .expect_err("unsafe negation must not answer");
    let msg = err.to_string();
    assert!(
        msg.contains("custom-unsafe") && msg.contains('Q') && msg.contains('Z'),
        "got: {msg}"
    );
}

/// Rules stored before range restriction and Q-DLOG-05 were enforced at load
/// can now fail to parse after an upgrade. One such rule must be named — in
/// the log, the query error and the effective rule listing — must withhold
/// exactly the predicates that depend on it, and must not stop any other rule
/// from loading. Nothing stored is rewritten or dropped.
#[tokio::test]
async fn a_stored_rule_that_no_longer_loads_is_named_and_isolated() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session = SessionState::default();
    let session_id = Uuid::new_v4();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    put_edge(&store, &ctx, session_id, a, "co_occurs", b).await;

    let stored = [
        // Valid, independent of the broken rule.
        ("custom-good", "good", "good(X, Y) :- co_occurs(X, Y)."),
        // Accepted by an older binary; refused now (unbound head variable Y).
        (
            "custom-legacy",
            "legacy",
            "legacy(X, Y) :- co_occurs(X, _).",
        ),
        // Valid on its own, but reads the broken predicate under negation:
        // evaluated without `legacy` it would widen, so it is withheld too.
        (
            "custom-dependant",
            "dependant",
            "dependant(X, X) :- co_occurs(X, _), not legacy(X, _).",
        ),
    ];
    for (rule_id, family, body) in stored {
        store
            .rule_put(&ctx, &active_rule(&ctx, rule_id, family, body))
            .await
            .unwrap();
        plant_legacy_approval(&store, &ctx, rule_id).await;
    }

    let loaded = datalog::load_effective_rules(&store, &ctx, None)
        .await
        .expect("one broken rule must not fail the whole load");
    assert_eq!(loaded.rejected.len(), 1);
    assert_eq!(loaded.rejected[0].rule_id, "custom-legacy");
    assert!(
        loaded.rejected[0].error.contains('Y'),
        "{:?}",
        loaded.rejected
    );
    assert!(loaded.withheld.contains("legacy"));
    assert!(loaded.withheld.contains("dependant"));
    assert!(!loaded.withheld.contains("good"));
    let heads: Vec<&str> = loaded
        .rules
        .iter()
        .map(|r| r.head.predicate.as_str())
        .collect();
    assert!(heads.contains(&"good"));
    assert!(heads.contains(&"reachable"), "built-ins still load");
    assert!(!heads.contains(&"legacy") && !heads.contains(&"dependant"));

    // The valid rule still answers.
    let good =
        datalog::query_predicate(&store, &ctx, session_id, "good", &DatalogConfig::default())
            .await
            .unwrap();
    assert_eq!(good.len(), 1);

    // A query that depends on the broken rule fails, naming it.
    for predicate in ["legacy", "dependant"] {
        let err = datalog::query_predicate(
            &store,
            &ctx,
            session_id,
            predicate,
            &DatalogConfig::default(),
        )
        .await
        .expect_err("a withheld predicate must not answer as empty");
        assert!(
            err.to_string().contains("custom-legacy"),
            "{predicate}: {err}"
        );
    }

    // Writing an unrelated rule is not blocked by the broken one.
    datalog::check_rule_write_stratifies(
        &store,
        &ctx,
        "custom-new",
        &datalog::parse_rules("newer(X, Y) :- co_occurs(X, Y).").unwrap(),
    )
    .await
    .expect("an unrelated write is not blocked by a stored rule that no longer loads");

    // The effective rule listing shows the reason beside the rule.
    let listed = unwrap_tool_result(
        dispatch(
            "tools/call",
            json!({
                "name": "manage_rules",
                "arguments": { "action": "list", "source": "effective" }
            }),
            &store,
            &ctx,
            &session,
        )
        .await
        .unwrap(),
    );
    let rows = listed["rules"].as_array().unwrap();
    let legacy = rows
        .iter()
        .find(|r| r["rule_id"] == "custom-legacy")
        .expect("a rule that no longer loads is still listed");
    assert!(
        legacy["load_error"]
            .as_str()
            .is_some_and(|e| e.contains('Y')),
        "{legacy}"
    );
    let good_row = rows.iter().find(|r| r["rule_id"] == "custom-good").unwrap();
    assert!(good_row["load_error"].is_null(), "{good_row}");
    assert_eq!(listed["load_error_count"], 1);

    // Nothing stored was rewritten or dropped.
    let still = store
        .rule_get(&ctx, "custom-legacy")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still.rule_body, "legacy(X, Y) :- co_occurs(X, _).");
    assert_eq!(still.state, RuleState::Active);
}

/// A stored rule set that cannot be stratified is an ERROR at query time, with
/// the named reason — not an empty result (t_c16aac9a).
///
/// PR #240 pinned the opposite on purpose ("derives nothing silently") until
/// `evaluate` could return a typed error. It can now, so this test moved to
/// the new contract. Such a rule can no longer be written or approved (see
/// `rule_evaluation_fails_closed_spec`); it is planted here the way one
/// approved before that check would sit in storage.
#[tokio::test]
async fn a_stored_rule_recursive_through_negation_is_an_error_at_query_time() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session_id = Uuid::new_v4();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    put_edge(&store, &ctx, session_id, a, "co_occurs", b).await;

    store
        .rule_put(
            &ctx,
            &active_rule(
                &ctx,
                "custom-paradox",
                "paradox",
                "paradox(X, X) :- co_occurs(X, _), not paradox(X, X).",
            ),
        )
        .await
        .unwrap();
    plant_legacy_approval(&store, &ctx, "custom-paradox").await;

    // It parses and loads — the rejection is the stratifier's job.
    let rules = datalog::load_effective_rules(&store, &ctx, Some("paradox"))
        .await
        .expect("an unstratifiable rule still parses")
        .rules;
    assert!(matches!(
        datalog::stratify(&rules),
        Err(ferrosa_memory_core::types::StratifyError::RecursionThroughNegation { .. })
    ));

    let error = datalog::query_predicate(
        &store,
        &ctx,
        session_id,
        "paradox",
        &DatalogConfig::default(),
    )
    .await
    .expect_err("a refused rule set must not answer as an empty result");
    assert!(
        error.to_string().contains("unstratifiable_rule_set"),
        "the refusal must be named: {error}"
    );
}

// ─── Budget truncation is an error, not an answer (t_85ee1860) ────

/// Three subjects, each with an audit trail, and the audit rules stored and
/// approved. The true answer to `no_trail` is the empty set.
async fn audited_subjects(store: &MockStorage, ctx: &TenantContext, session_id: Uuid) {
    for _ in 0..3 {
        let (subject, record, trail) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        put_edge(store, ctx, session_id, subject, "subject_of", record).await;
        put_edge(store, ctx, session_id, subject, "audited_by", trail).await;
    }
    for (rule_id, family, body) in [
        (
            "custom-has-trail",
            "has_trail",
            "has_trail(X, X) :- audited_by(X, _).",
        ),
        (
            "custom-no-trail",
            "no_trail",
            "no_trail(X, X) :- subject_of(X, _), not has_trail(X, _).",
        ),
    ] {
        store
            .rule_put(ctx, &active_rule(ctx, rule_id, family, body))
            .await
            .unwrap();
        approve_rule(store, ctx, rule_id).await;
    }
}

/// A fact budget below what the rules derive. Evaluation stops part-way, and
/// a part-way `has_trail` makes `not has_trail` hold for subjects that DO have
/// a trail: the answer would name every audited subject as un-audited. It used
/// to come back as an ordinary result; it must be refused.
#[tokio::test]
async fn a_budget_truncated_query_is_refused_rather_than_answered() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session_id = Uuid::new_v4();
    audited_subjects(&store, &ctx, session_id).await;

    let config = DatalogConfig {
        max_facts: 2,
        ..DatalogConfig::default()
    };
    let error = datalog::query_predicate(&store, &ctx, session_id, "no_trail", &config)
        .await
        .expect_err("a truncated evaluation must not be returned as an answer");
    assert!(
        error.to_string().contains("incomplete_evaluation"),
        "the refusal must say the evaluation was incomplete: {error}"
    );
}

/// A truncated evaluation must not reach the cache either: a later query
/// with an adequate budget would otherwise be served the prefix.
#[tokio::test]
async fn a_budget_truncated_query_caches_nothing() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session_id = Uuid::new_v4();
    audited_subjects(&store, &ctx, session_id).await;

    let tight = DatalogConfig {
        max_facts: 2,
        ..DatalogConfig::default()
    };
    datalog::query_predicate(&store, &ctx, session_id, "has_trail", &tight)
        .await
        .expect_err("truncated");
    assert!(
        store.derived_cache.lock().await.is_empty(),
        "a refused evaluation must write nothing to the derived cache"
    );

    let roomy = DatalogConfig::default();
    let full = datalog::query_predicate(&store, &ctx, session_id, "has_trail", &roomy)
        .await
        .expect("settles inside the default budget");
    assert_eq!(full.len(), 3, "every audited subject has a trail");
}

// ─── Dependency closure (t_f04fee14) ──────────────────────────────

/// A rule whose body names a predicate another rule derives. Querying the
/// head used to load only the head's own family, so `kvm_host` was never
/// derived and `can_host_microvm` came back empty with no error.
#[tokio::test]
async fn a_query_loads_the_rules_its_rules_depend_on() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session_id = Uuid::new_v4();
    let (host, flag, laptop) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    put_edge(&store, &ctx, session_id, host, "has_cpu_flag", flag).await;
    put_edge(&store, &ctx, session_id, laptop, "owned_by", flag).await;

    for (rule_id, family, body) in [
        (
            "custom-kvm-host",
            "kvm_host",
            "kvm_host(X, X) :- has_cpu_flag(X, _).",
        ),
        (
            "custom-can-host",
            "can_host_microvm",
            "can_host_microvm(X, X) :- kvm_host(X, _).",
        ),
    ] {
        store
            .rule_put(&ctx, &active_rule(&ctx, rule_id, family, body))
            .await
            .unwrap();
        approve_rule(&store, &ctx, rule_id).await;
    }

    let results = datalog::query_predicate(
        &store,
        &ctx,
        session_id,
        "can_host_microvm",
        &DatalogConfig::default(),
    )
    .await
    .unwrap();
    let hosts: Vec<&str> = results.iter().map(|r| r.src_id.as_str()).collect();
    assert_eq!(hosts, vec![host.to_string().as_str()]);
}

/// The closure follows negated and aggregate atoms too, and stops there: a
/// rule nothing in the query reaches is not loaded.
#[test]
fn the_dependency_closure_follows_negation_and_aggregates_and_nothing_else() {
    let rules: Vec<_> = [
        "top(X, X) :- mid(X, _), not excluded(X, _).",
        "mid(X, N) :- count(leaf(X, _), N), N > 0.",
        "leaf(X, Y) :- base(X, Y).",
        "excluded(X, X) :- banned(X, _).",
        "unrelated(X, X) :- base(X, _).",
    ]
    .iter()
    .map(|text| datalog::parse_rule(text).unwrap())
    .collect();

    let closure = datalog::dependency_closure(&rules, &["top"]);
    let mut heads: Vec<&str> = closure.iter().map(|r| r.head.predicate.as_str()).collect();
    heads.sort_unstable();
    assert_eq!(heads, vec!["excluded", "leaf", "mid", "top"]);
}

// ─── The derived cache is never stale (t_c05e67f1) ────────────────

async fn store_rule(store: &MockStorage, ctx: &TenantContext, rule_id: &str, body: &str) {
    let family = body.split('(').next().unwrap().trim();
    store
        .rule_put(ctx, &active_rule(ctx, rule_id, family, body))
        .await
        .unwrap();
    approve_rule(store, ctx, rule_id).await;
}

/// The cache used to be keyed by predicate and session alone and written
/// append-only, so a query after new facts arrived was served the answer
/// from before they arrived.
#[tokio::test]
async fn a_query_after_new_facts_sees_them() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session_id = Uuid::new_v4();
    store_rule(
        &store,
        &ctx,
        "custom-has-trail",
        "has_trail(X, X) :- audited_by(X, _).",
    )
    .await;
    let config = DatalogConfig::default();

    put_edge(
        &store,
        &ctx,
        session_id,
        Uuid::new_v4(),
        "audited_by",
        Uuid::new_v4(),
    )
    .await;
    let first = datalog::query_predicate(&store, &ctx, session_id, "has_trail", &config)
        .await
        .unwrap();
    assert_eq!(first.len(), 1);
    assert!(
        !store.derived_cache.lock().await.is_empty(),
        "a settled, positive answer is still cached"
    );
    let again = datalog::query_predicate(&store, &ctx, session_id, "has_trail", &config)
        .await
        .unwrap();
    assert_eq!(again.len(), 1, "unchanged facts are served the same answer");

    put_edge(
        &store,
        &ctx,
        session_id,
        Uuid::new_v4(),
        "audited_by",
        Uuid::new_v4(),
    )
    .await;
    let after = datalog::query_predicate(&store, &ctx, session_id, "has_trail", &config)
        .await
        .unwrap();
    assert_eq!(after.len(), 2, "the answer must include the new fact");
}

/// A rule reading the clock stops being true with no fact changing, so its
/// answer, and the answer of every rule that depends on it, is evaluated
/// live. `leased` does not read the clock itself; it reads `fresh`, which
/// does, so its own provenance carries no clock marker to stop the cache.
#[tokio::test]
async fn a_clock_dependent_answer_is_never_cached() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session_id = Uuid::new_v4();
    store_rule(
        &store,
        &ctx,
        "custom-fresh",
        r#"fresh(X, X) :- lease(X, _), now() > date("2000-01-01T00:00:00Z")."#,
    )
    .await;
    store_rule(
        &store,
        &ctx,
        "custom-leased",
        "leased(X, X) :- fresh(X, _).",
    )
    .await;
    put_edge(
        &store,
        &ctx,
        session_id,
        Uuid::new_v4(),
        "lease",
        Uuid::new_v4(),
    )
    .await;

    for _ in 0..2 {
        let results = datalog::query_predicate(
            &store,
            &ctx,
            session_id,
            "leased",
            &DatalogConfig::default(),
        )
        .await
        .unwrap();
        assert_eq!(results.len(), 1);
    }
    assert!(
        store.derived_cache.lock().await.is_empty(),
        "nothing resting on the clock may be cached"
    );
    let hits = store
        .heat_records
        .lock()
        .await
        .iter()
        .filter(|(_, hit, _)| *hit)
        .count();
    assert_eq!(hits, 0, "a clock-dependent query is never a cache hit");
}

/// The cache is all-or-nothing per answer. When part of an answer cannot be
/// cached (here a negated derivation) none of it is, because a hit returns
/// only what was stored and would silently drop the rest.
#[tokio::test]
async fn a_partly_uncacheable_answer_is_not_served_in_part() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session_id = Uuid::new_v4();
    store_rule(
        &store,
        &ctx,
        "custom-flagged-a",
        "flagged(X, X) :- reported(X, _).",
    )
    .await;
    store_rule(
        &store,
        &ctx,
        "custom-flagged-b",
        "flagged(X, X) :- subject_of(X, _), not cleared(X, _).",
    )
    .await;
    put_edge(
        &store,
        &ctx,
        session_id,
        Uuid::new_v4(),
        "reported",
        Uuid::new_v4(),
    )
    .await;
    put_edge(
        &store,
        &ctx,
        session_id,
        Uuid::new_v4(),
        "subject_of",
        Uuid::new_v4(),
    )
    .await;

    for _ in 0..2 {
        let results = datalog::query_predicate(
            &store,
            &ctx,
            session_id,
            "flagged",
            &DatalogConfig::default(),
        )
        .await
        .unwrap();
        assert_eq!(results.len(), 2, "both derivations, every time");
    }
}

/// An approval written straight to the log, as one recorded before the
/// human-only and write-time checks existed would be.
async fn plant_legacy_approval(store: &MockStorage, ctx: &TenantContext, rule_id: &str) {
    store
        .approval_append(
            ctx,
            &ferrosa_memory_core::types::ApprovalEntry {
                tenant_id: ctx.tenant_id,
                approval_id: Uuid::now_v7(),
                artifact_kind: ArtifactKind::Rule,
                artifact_ref: rule_id.to_string(),
                decision: ApprovalDecision::Approved,
                review_note: Some("approved before the checks existed".into()),
                reviewer: "legacy".into(),
                scope: "rule".into(),
                workspace_scope: None,
                session_scope: None,
                mirror_entity_id: expert_system::approval_mirror_entity_id(
                    ArtifactKind::Rule,
                    rule_id,
                ),
                reviewed_version: None,
                created_at: jiff::Timestamp::now(),
            },
        )
        .await
        .unwrap();
}

/// (a) Approval is what makes a rule effective, so it re-checks
/// stratification against the rules approved since the rule was written.
#[tokio::test]
async fn approving_a_rule_that_would_make_the_set_unstratifiable_is_refused() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    // Written directly, as a rule stored before the write-time check would be.
    store
        .rule_put(
            &ctx,
            &active_rule(
                &ctx,
                "custom-cycle",
                "cyc",
                "cyc(X, X) :- co_occurs(X, _), not cyc(X, X).",
            ),
        )
        .await
        .unwrap();
    expert_system::record_approval(
        &store,
        &ctx,
        ArtifactKind::Rule,
        "custom-cycle",
        ApprovalDecision::Proposed,
        None,
        "rule".into(),
        None,
        None,
    )
    .await
    .unwrap();
    let error = expert_system::record_human_approval(
        &store,
        &ctx,
        &expert_system::HumanApprover::control_device(Uuid::new_v4()),
        expert_system::ApprovalTarget::Rule {
            rule_id: "custom-cycle",
            version: 1,
        },
        ApprovalDecision::Approved,
        "looks fine",
    )
    .await
    .expect_err("an unstratifiable rule must not be approved into the runtime");
    assert!(
        error.to_string().contains("unstratifiable_rule_set"),
        "{error}"
    );
    assert!(
        datalog::load_effective_rule_entries(&store, &ctx, Some("cyc"))
            .await
            .unwrap()
            .iter()
            .all(|rule| rule.entry.rule_id != "custom-cycle")
    );
}

/// The tenant-facing path: `manage_rules put` validates with the same
/// `parse_rule` the loader uses, so a negated rule is accepted on write and an
/// unsafe one is refused there — at the point the tenant can still fix it,
/// rather than at load time in someone else's session.
#[tokio::test]
async fn manage_rules_put_accepts_a_negated_rule_and_refuses_an_unsafe_one() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session = SessionState::default();

    let put = |rule_id: &'static str, body: &'static str| {
        json!({
            "name": "manage_rules",
            "arguments": {
                "action": "put",
                "rule_id": rule_id,
                "rule_body": body
            }
        })
    };

    // Accepted, and stored verbatim as text.
    let ok = dispatch(
        "tools/call",
        put(
            "custom-shareable",
            r#"shareable(E, E) :- tier(E, _), not tagged(E, "secret")."#,
        ),
        &store,
        &ctx,
        &session,
    )
    .await
    .expect("a negated rule is valid syntax");
    let body = unwrap_tool_result(ok);
    assert_eq!(body["action"], "put");

    let stored = store
        .rule_get(&ctx, "custom-shareable")
        .await
        .unwrap()
        .expect("rule was stored");
    assert!(
        stored.rule_body.contains("not tagged"),
        "the negation survives the round trip as text: {}",
        stored.rule_body
    );
    // And it parses back into a rule the engine will run.
    let reparsed = ferrosa_memory_core::datalog::parse_rule(&stored.rule_body).unwrap();
    assert_eq!(reparsed.negated.len(), 1);
    assert_eq!(reparsed.negated[0].predicate, "tagged");

    // Refused at write time, naming the unbound variable.
    let err = dispatch(
        "tools/call",
        put(
            "custom-unsafe-write",
            "bad(E, E) :- tier(E, _), not tagged(Other, \"secret\").",
        ),
        &store,
        &ctx,
        &session,
    )
    .await
    .expect_err("unsafe negation must be refused on write");
    assert!(
        err.1.contains("Other"),
        "the tenant should be told which variable is unbound, got: {}",
        err.1
    );
    assert!(
        store
            .rule_get(&ctx, "custom-unsafe-write")
            .await
            .unwrap()
            .is_none(),
        "a refused rule must not be stored"
    );
}

/// A value aggregate stored through the tenant-facing tool path, same as
/// negation: accepted on write, refused on write when unsafe, and it parses
/// back into a rule the engine will run.
#[tokio::test]
async fn manage_rules_put_accepts_a_value_aggregate_and_refuses_an_unsafe_one() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session = SessionState::default();

    let put = |rule_id: &'static str, body: &'static str| {
        json!({
            "name": "manage_rules",
            "arguments": {"action": "put", "rule_id": rule_id, "rule_body": body}
        })
    };

    let ok = dispatch(
        "tools/call",
        put(
            "custom-warmth-total",
            "hot(X, X) :- node(X), sum(warmth(X, W), W, T), T > 1.0.",
        ),
        &store,
        &ctx,
        &session,
    )
    .await
    .expect("a sum aggregate is valid syntax");
    assert_eq!(unwrap_tool_result(ok)["action"], "put");

    let stored = store
        .rule_get(&ctx, "custom-warmth-total")
        .await
        .unwrap()
        .expect("rule was stored");
    let reparsed = ferrosa_memory_core::datalog::parse_rule(&stored.rule_body).unwrap();
    assert_eq!(reparsed.aggregates.len(), 1);
    assert_eq!(
        reparsed.aggregates[0].kind,
        ferrosa_memory_core::types::AggregateKind::Sum
    );
    assert_eq!(reparsed.aggregates[0].value_var.as_deref(), Some("W"));

    // A value var no inner atom binds is refused at write time.
    let err = dispatch(
        "tools/call",
        put(
            "custom-warmth-unsafe",
            "hot(X, X) :- node(X), sum(warmth(X, W), Missing, T).",
        ),
        &store,
        &ctx,
        &session,
    )
    .await
    .expect_err("an unbound value var must be refused on write");
    assert!(err.1.contains("Missing"), "got: {}", err.1);
    assert!(
        store
            .rule_get(&ctx, "custom-warmth-unsafe")
            .await
            .unwrap()
            .is_none(),
        "a refused rule must not be stored"
    );
}

/// The engine actually folds a stored value aggregate over real session facts.
#[tokio::test]
async fn a_stored_value_aggregate_folds_over_session_facts() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session_id = Uuid::new_v4();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());

    put_edge(&store, &ctx, session_id, a, "co_occurs", b).await;
    put_edge(&store, &ctx, session_id, b, "co_occurs", a).await;

    store
        .rule_put(
            &ctx,
            &active_rule(
                &ctx,
                "custom-degree",
                "degree",
                "degree(X, N) :- co_occurs(X, _), count(co_occurs(X, Y), N).",
            ),
        )
        .await
        .unwrap();
    approve_rule(&store, &ctx, "custom-degree").await;

    let results = datalog::query_predicate(
        &store,
        &ctx,
        session_id,
        "degree",
        &DatalogConfig::default(),
    )
    .await
    .unwrap();
    assert!(
        !results.is_empty(),
        "a stored aggregate rule should derive something"
    );
}

/// The completed grammar through the tenant-facing tool path: every new form
/// is accepted on write, stored as text, and parses back into a rule the
/// engine will run.
#[tokio::test]
async fn manage_rules_put_accepts_every_new_grammar_form() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session = SessionState::default();

    let cases: [(&str, &str); 5] = [
        (
            "g-mod",
            "bucket(X, X) :- node(X), warmth(X, W), W % 2 == 0.",
        ),
        (
            "g-str",
            r#"scratch(X, X) :- node(X), node_name(X, N), str_starts_with(N, "tmp_")."#,
        ),
        (
            "g-bool",
            "edge_case(X, X) :- node(X), warmth(X, W), W < 0.1 || W > 0.9.",
        ),
        (
            "g-minmax",
            "earliest(X, T) :- node(X), min(node_name(X, C), C, T).",
        ),
        ("g-head", "scaled(X, W * 100) :- warmth(X, W)."),
    ];

    for (rule_id, body) in cases {
        let params = json!({
            "name": "manage_rules",
            "arguments": {"action": "put", "rule_id": rule_id, "rule_body": body}
        });
        let ok = dispatch("tools/call", params, &store, &ctx, &session)
            .await
            .unwrap_or_else(|e| panic!("{rule_id} rejected: {}", e.1));
        assert_eq!(unwrap_tool_result(ok)["action"], "put");

        let stored = store
            .rule_get(&ctx, rule_id)
            .await
            .unwrap()
            .expect("stored");
        ferrosa_memory_core::datalog::parse_rule(&stored.rule_body)
            .unwrap_or_else(|e| panic!("{rule_id} did not survive the round trip: {e}"));
    }
}

/// Every new rejection lands at write time, naming what is wrong, where the
/// tenant can still fix it — not at load time in someone else's session.
#[tokio::test]
async fn manage_rules_put_refuses_each_new_grammar_mistake_by_name() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session = SessionState::default();

    let cases: [(&str, &str, &str); 4] = [
        (
            "bad-str",
            r#"q(X, X) :- node(X), str_startswith(X, "a")."#,
            "str_startswith",
        ),
        ("bad-head-var", "q(X, Q * 2) :- warmth(X, W).", "Q"),
        ("bad-body-arith", "q(X, X) :- warmth(X, W + 1).", "compute"),
        (
            "bad-value-var",
            "q(X, T) :- node(X), sum(warmth(X, W), Missing, T).",
            "Missing",
        ),
    ];

    for (rule_id, body, expect) in cases {
        let params = json!({
            "name": "manage_rules",
            "arguments": {"action": "put", "rule_id": rule_id, "rule_body": body}
        });
        let err = dispatch("tools/call", params, &store, &ctx, &session)
            .await
            .expect_err(&format!("{rule_id} should have been refused"));
        assert!(
            err.1.contains(expect),
            "{rule_id}: expected the message to name {expect:?}, got: {}",
            err.1
        );
        assert!(
            store.rule_get(&ctx, rule_id).await.unwrap().is_none(),
            "{rule_id}: a refused rule must not be stored"
        );
    }
}

/// A stored disjunctive rule expands at load and every alternative runs.
#[tokio::test]
async fn a_stored_disjunctive_rule_expands_and_all_alternatives_evaluate() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session_id = Uuid::new_v4();
    let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());

    put_edge(&store, &ctx, session_id, a, "co_occurs", b).await;
    put_edge(&store, &ctx, session_id, b, "supersedes", c).await;

    let params = json!({
        "name": "manage_rules",
        "arguments": {
            "action": "put",
            "rule_id": "custom-touched",
            "rule_body": "touched(X, X) :- co_occurs(X, _) ; supersedes(X, _)."
        }
    });
    let ok = dispatch("tools/call", params, &store, &ctx, &SessionState::default())
        .await
        .expect("a disjunctive rule is valid syntax");
    assert_eq!(unwrap_tool_result(ok)["action"], "put");
    approve_rule(&store, &ctx, "custom-touched").await;

    // The loader expands it: one stored row, two rules.
    let rules = datalog::load_effective_rules(&store, &ctx, Some("touched"))
        .await
        .unwrap()
        .rules;
    assert_eq!(
        rules
            .iter()
            .filter(|r| r.head.predicate == "touched")
            .count(),
        2,
        "one row, one rule per alternative"
    );

    let results = datalog::query_predicate(
        &store,
        &ctx,
        session_id,
        "touched",
        &DatalogConfig::default(),
    )
    .await
    .unwrap();
    let touched: Vec<String> = results.iter().map(|r| r.src_id.clone()).collect();
    assert!(touched.contains(&a.to_string()), "a via co_occurs");
    assert!(touched.contains(&b.to_string()), "b via supersedes");
}
