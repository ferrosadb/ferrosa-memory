//! Rule evaluation must not fail open (t_c16aac9a).
//!
//! An unstratifiable rule set used to be answered with the initial facts, and a
//! budget-truncated fixpoint with a prefix, so "refused" and "cut short" both
//! looked like "nothing matched". These tests pin the new contract: refused at
//! write time, an error at evaluation time, and a DENY with a reason for every
//! caller that decides something.

use ferrosa_memory_core::dispatch::{SessionState, dispatch};
use ferrosa_memory_core::remotes::policy::{PolicyAction, PolicyFact, RemotePolicy};
use ferrosa_memory_core::sharing::ShareGrant;
use ferrosa_memory_core::storage::Storage;
use ferrosa_memory_core::storage::mock::MockStorage;
use ferrosa_memory_core::tiers::Tier;
use ferrosa_memory_core::types::{FactSet, TenantContext, Term};
use serde_json::json;
use uuid::Uuid;

fn ctx() -> TenantContext {
    TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "http:agent".into(),
    }
}

async fn put_rule(
    store: &MockStorage,
    ctx: &TenantContext,
    rule_id: &str,
    body: &str,
) -> Result<serde_json::Value, (i32, String)> {
    dispatch(
        "tools/call",
        json!({
            "name": "manage_rules",
            "arguments": { "action": "put", "rule_id": rule_id, "rule_body": body }
        }),
        store,
        ctx,
        &SessionState::default(),
    )
    .await
}

/// (a) A rule recursive through its own negation is refused when it is
/// written, with the named reason, and is not stored.
#[tokio::test]
async fn an_unstratifiable_rule_is_refused_at_write_time() {
    let store = MockStorage::new();
    let ctx = ctx();
    let (_, message) = put_rule(
        &store,
        &ctx,
        "paradox",
        "paradox(X, X) :- co_occurs(X, _), not paradox(X, X).",
    )
    .await
    .expect_err("an unstratifiable rule must be refused on write");
    assert!(message.contains("unstratifiable_rule_set"), "{message}");
    assert!(
        store.rule_get(&ctx, "paradox").await.unwrap().is_none(),
        "a refused rule must not be stored"
    );
}

/// (a) A stratifiable rule is still accepted, so the check is not a blanket
/// refusal of negation.
#[tokio::test]
async fn a_stratified_negated_rule_is_still_accepted() {
    let store = MockStorage::new();
    let ctx = ctx();
    put_rule(
        &store,
        &ctx,
        "shareable",
        r#"shareable(E, E) :- tier(E, _), not tagged(E, "secret")."#,
    )
    .await
    .expect("a stratified negation is valid");
}

/// (c) A share whose evaluation is cut short by its budget shares NOTHING,
/// with a reason, rather than whatever prefix was derived.
#[test]
fn a_truncated_share_is_refused_not_answered_with_a_prefix() {
    let seed = Uuid::new_v4();
    let mut graph = FactSet::new();
    graph.insert(
        "tier",
        vec![Term::Const(seed), Term::ConstStr("knowledge".into())],
    );
    for _ in 0..200 {
        let other = Uuid::new_v4();
        graph.insert(
            "tier",
            vec![Term::Const(other), Term::ConstStr("knowledge".into())],
        );
        graph.insert(
            "edge",
            vec![
                Term::Const(seed),
                Term::ConstStr("relates".into()),
                Term::Const(other),
            ],
        );
    }
    let grant = ShareGrant::new([seed], 1, Tier::Knowledge);
    // Room for the graph and a handful of derivations, not for the answer.
    let outcome = grant.resolve(&graph, 420);
    let error = outcome.expect_err("a prefix must not be shared as the answer");
    assert!(error.to_string().contains("share refused"), "{error}");
}

/// (c) Remote policy denies, with a named reason, when its evaluation is cut
/// short — never answers from a prefix.
#[test]
fn a_truncated_remote_policy_denies_with_a_reason() {
    let mut facts = Vec::new();
    for index in 0..1100 {
        let remote = format!("remote-{index}");
        facts.push(PolicyFact::remote(remote.clone()));
        facts.push(PolicyFact::grant(remote, PolicyAction::Read, "notes"));
    }
    let policy = RemotePolicy::from_facts(facts);
    let decision = policy.can_query("remote-7", "notes");
    assert!(!decision.allowed, "{decision:?}");
    assert!(
        decision
            .reasons
            .iter()
            .any(|reason| reason.code == "policy_evaluation_refused"),
        "the denial must say the policy was not fully evaluated: {decision:?}"
    );
}
