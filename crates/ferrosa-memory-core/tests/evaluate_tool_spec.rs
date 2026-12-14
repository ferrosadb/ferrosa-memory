//! The read-only `evaluate` MCP tool (t_b8392763).
//!
//! Correctness: Correct when `evaluate` runs ONLY the caller's rules over the
//! partition the requested scope names, returns every tuple of every
//! requested predicate at its full arity, follows the rules' dependency
//! closure, honours `now()`/`date()`/`days()`, refuses a budget-truncated or
//! unstratifiable evaluation rather than answering, and writes nothing.
//!
//! Test list:
//! - [x] Tenant scope reads what `ingest_many` wrote with scope "tenant".
//! - [x] Heads of three and five arguments come back whole.
//! - [x] A rule reading another rule's head gets it (dependency closure).
//! - [x] `now()`, `date()` and `days()` evaluate against the clock.
//! - [x] A budget too small to settle is an `incomplete_evaluation` error.
//! - [x] A predicate no supplied rule derives is refused.
//! - [x] An unstratifiable or unparseable rule set is refused.
//! - [x] A raised budget is refused; a lowered one is honoured.
//! - [x] Nothing is written: no cache, heat, rule, audit or entity rows, and
//!   the session is not marked dirty.

use std::sync::atomic::Ordering;

use ferrosa_memory_core::dispatch::{SessionState, dispatch};
use ferrosa_memory_core::storage::mock::MockStorage;
use ferrosa_memory_core::types::TenantContext;
use serde_json::{Value, json};
use uuid::Uuid;

fn test_ctx() -> TenantContext {
    TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "test".into(),
    }
}

fn tool_json(result: Value) -> Value {
    let text = result["content"][0]["text"]
        .as_str()
        .expect("tool result text");
    serde_json::from_str(text).expect("tool result is json")
}

async fn call(
    store: &MockStorage,
    ctx: &TenantContext,
    session: &SessionState,
    name: &str,
    arguments: Value,
) -> Result<Value, (i32, String)> {
    dispatch(
        "tools/call",
        json!({ "name": name, "arguments": arguments }),
        store,
        ctx,
        session,
    )
    .await
    .map(tool_json)
}

struct Fleet {
    host: Uuid,
    vm: Uuid,
    laptop: Uuid,
}

/// A host with KVM running one VM, and a laptop without it, written the way
/// fai writes: `ingest_many` with `scope: "tenant"`.
async fn ingest_fleet(store: &MockStorage, ctx: &TenantContext, session: &SessionState) -> Fleet {
    let fleet = Fleet {
        host: Uuid::new_v4(),
        vm: Uuid::new_v4(),
        laptop: Uuid::new_v4(),
    };
    let yesterday = (jiff::Timestamp::now()
        .checked_sub(jiff::Span::new().hours(24))
        .expect("timestamp arithmetic stays in range"))
    .to_string();
    let last_month = (jiff::Timestamp::now()
        .checked_sub(jiff::Span::new().hours(30 * 24))
        .expect("timestamp arithmetic stays in range"))
    .to_string();
    let body = call(
        store,
        ctx,
        session,
        "ingest_many",
        json!({
            "session_id": Uuid::new_v4().to_string(),
            "entities": [
                {"id": fleet.host, "name": "host-a", "entity_type": "host", "context": "a host",
                 "attrs": {"kvm": true, "region": "lax", "seen_at": yesterday}},
                {"id": fleet.vm, "name": "vm-1", "entity_type": "vm", "context": "a vm",
                 "attrs": {"vcpus": 2}},
                {"id": fleet.laptop, "name": "laptop", "entity_type": "host", "context": "a laptop",
                 "attrs": {"kvm": false, "region": "sfo", "seen_at": last_month}},
            ],
            "edges": [
                {"src_id": fleet.vm, "dst_id": fleet.host, "edge_type": "fai_link",
                 "metadata": {"fai:predicate": "runs_on"}},
            ],
            "options": {"scope": "tenant", "embed_missing": false},
        }),
    )
    .await
    .expect("ingest_many succeeds");
    assert_eq!(body["entities"]["inserted"], 3, "{body}");
    assert_eq!(body["edges"]["inserted"], 1, "{body}");
    fleet
}

fn tuples<'a>(body: &'a Value, predicate: &str) -> &'a Vec<Value> {
    body["results"][predicate]["tuples"]
        .as_array()
        .unwrap_or_else(|| panic!("no tuples for {predicate}: {body}"))
}

#[tokio::test]
async fn tenant_scope_reads_what_fai_wrote_and_wide_heads_come_back_whole() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session = SessionState::default();
    let fleet = ingest_fleet(&store, &ctx, &session).await;

    let body = call(
        &store,
        &ctx,
        &session,
        "evaluate",
        json!({
            "scope": "tenant",
            "rules": [
                r#"runs_on(V, H, R) :- edge_attr(V, "fai_link", H, "fai:predicate", "runs_on"), attr(H, "region", R)."#,
                r#"placement(V, H, R, C, K) :- runs_on(V, H, R), attr(V, "vcpus", C), attr(H, "kvm", K)."#,
            ],
            "predicates": ["runs_on", "placement"],
        }),
    )
    .await
    .expect("evaluate succeeds");

    assert_eq!(body["complete"], true, "{body}");
    assert_eq!(body["scope"], "tenant");
    assert_eq!(
        body["session_id"],
        ferrosa_memory_core::scope::tenant_global_session_uuid(ctx.tenant_id).to_string()
    );
    assert_eq!(body["results"]["runs_on"]["arity"], 3);
    assert_eq!(
        tuples(&body, "runs_on"),
        &vec![json!([fleet.vm.to_string(), fleet.host.to_string(), "lax"])]
    );
    assert_eq!(body["results"]["placement"]["arity"], 5);
    assert_eq!(
        tuples(&body, "placement"),
        &vec![json!([
            fleet.vm.to_string(),
            fleet.host.to_string(),
            "lax",
            2.0,
            "true"
        ])]
    );
}

#[tokio::test]
async fn only_the_requested_predicates_are_returned_but_their_dependencies_are_evaluated() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session = SessionState::default();
    let fleet = ingest_fleet(&store, &ctx, &session).await;

    let body = call(
        &store,
        &ctx,
        &session,
        "evaluate",
        json!({
            "scope": "tenant",
            "rules": [
                r#"kvm_host(X, X) :- attr(X, "kvm", true)."#,
                "can_host_microvm(X, X) :- kvm_host(X, _).",
                // Not in the closure of `can_host_microvm`.
                "unrelated(X, X) :- node(X).",
            ],
            "predicates": ["can_host_microvm"],
        }),
    )
    .await
    .expect("evaluate succeeds");

    assert_eq!(
        tuples(&body, "can_host_microvm"),
        &vec![json!([fleet.host.to_string(), fleet.host.to_string()])]
    );
    assert!(body["results"].get("kvm_host").is_none(), "{body}");
    assert_eq!(body["rules_evaluated"], 2, "{body}");
}

#[tokio::test]
async fn now_date_and_days_evaluate_against_the_clock() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session = SessionState::default();
    let fleet = ingest_fleet(&store, &ctx, &session).await;

    let body = call(
        &store,
        &ctx,
        &session,
        "evaluate",
        json!({
            "scope": "tenant",
            "rules": [
                r#"recently_seen(X, X) :- attr(X, "seen_at", T), date(T) > now() - days(7)."#,
            ],
            "predicates": ["recently_seen"],
        }),
    )
    .await
    .expect("evaluate succeeds");

    assert_eq!(
        tuples(&body, "recently_seen"),
        &vec![json!([fleet.host.to_string(), fleet.host.to_string()])]
    );
    assert!(body["evaluated_at"].is_string(), "{body}");
}

#[tokio::test]
async fn a_budget_too_small_to_settle_is_refused() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session = SessionState::default();
    ingest_fleet(&store, &ctx, &session).await;

    let (_code, message) = call(
        &store,
        &ctx,
        &session,
        "evaluate",
        json!({
            "scope": "tenant",
            "rules": ["known(X, X) :- node(X)."],
            "predicates": ["known"],
            "max_facts": 2,
        }),
    )
    .await
    .expect_err("three derivations do not fit an allowance of two");
    assert!(
        message.contains("incomplete_evaluation"),
        "the refusal must say the evaluation was incomplete: {message}"
    );
}

#[tokio::test]
async fn a_lowered_budget_is_honoured_and_a_raised_one_refused() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session = SessionState::default();
    ingest_fleet(&store, &ctx, &session).await;

    let body = call(
        &store,
        &ctx,
        &session,
        "evaluate",
        json!({
            "scope": "tenant",
            "rules": ["known(X, X) :- node(X)."],
            "predicates": ["known"],
            "max_facts": 3,
        }),
    )
    .await
    .expect("three derivations fit an allowance of three");
    assert_eq!(body["results"]["known"]["count"], 3);
    assert_eq!(body["budget"]["max_facts"], 3);

    let default_max = ferrosa_memory_core::config::DatalogConfig::default().max_facts;
    let (_code, message) = call(
        &store,
        &ctx,
        &session,
        "evaluate",
        json!({
            "scope": "tenant",
            "rules": ["known(X, X) :- node(X)."],
            "predicates": ["known"],
            "max_facts": default_max + 1,
        }),
    )
    .await
    .expect_err("a caller may lower the budget, never raise it");
    assert!(message.contains("max_facts"), "{message}");
}

#[tokio::test]
async fn bad_requests_are_refused_by_name() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session = SessionState::default();

    for (arguments, expected) in [
        (
            json!({"scope": "tenant", "rules": ["a(X, X) :- node(X)."], "predicates": ["b"]}),
            "no supplied rule derives",
        ),
        (
            json!({"scope": "tenant", "rules": ["p(X, X) :- node(X), not p(X, X)."], "predicates": ["p"]}),
            "unstratifiable_rule_set",
        ),
        (
            json!({"scope": "tenant", "rules": ["not a rule"], "predicates": ["p"]}),
            "rules[0]",
        ),
        (
            json!({"scope": "tenant", "rules": ["p(X, X) :- node(X).", "p(X) :- node(X)."], "predicates": ["p"]}),
            "arity",
        ),
        (
            json!({"scope": "everywhere", "rules": ["p(X, X) :- node(X)."], "predicates": ["p"]}),
            "scope",
        ),
        (
            json!({"scope": "tenant", "rules": [], "predicates": ["p"]}),
            "rules",
        ),
    ] {
        let (_code, message) = call(&store, &ctx, &session, "evaluate", arguments.clone())
            .await
            .expect_err("must be refused");
        assert!(
            message.contains(expected),
            "{arguments} should be refused naming `{expected}`, got: {message}"
        );
    }
}

/// Session scope reads the caller's session partition, not the tenant's.
#[tokio::test]
async fn session_scope_reads_the_session_partition() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session = SessionState::default();
    let session_id = Uuid::new_v4();
    let note = Uuid::new_v4();
    call(
        &store,
        &ctx,
        &session,
        "ingest_many",
        json!({
            "session_id": session_id.to_string(),
            "entities": [{"id": note, "name": "n", "entity_type": "note", "context": "c"}],
            "options": {"scope": "session", "embed_missing": false},
        }),
    )
    .await
    .expect("ingest_many succeeds");

    let rules = json!(["known(X, X) :- node(X)."]);
    let session_body = call(
        &store,
        &ctx,
        &session,
        "evaluate",
        json!({"scope": "session", "session_id": session_id.to_string(),
               "rules": rules, "predicates": ["known"]}),
    )
    .await
    .unwrap();
    assert_eq!(session_body["results"]["known"]["count"], 1);
    let tenant_body = call(
        &store,
        &ctx,
        &session,
        "evaluate",
        json!({"scope": "tenant", "rules": rules, "predicates": ["known"]}),
    )
    .await
    .unwrap();
    assert_eq!(tenant_body["results"]["known"]["count"], 0);
}

/// Counts of every row family a read path could plausibly write.
async fn write_footprint(store: &MockStorage) -> Vec<(&'static str, usize)> {
    vec![
        ("derived_cache", store.derived_cache.lock().await.len()),
        ("heat_records", store.heat_records.lock().await.len()),
        ("rules", store.rules.lock().await.len()),
        ("approvals", store.approvals.lock().await.len()),
        ("audit_entries", store.audit_entries.lock().await.len()),
        ("entities", store.entities.lock().await.len()),
        ("typed_edges", store.typed_edges.lock().await.len()),
        ("edges", store.edges.lock().await.len()),
        ("warmth_entries", store.warmth_entries.lock().await.len()),
        ("provenance", store.provenance.lock().await.len()),
        ("ttl_track", store.ttl_track.lock().await.len()),
        (
            "materialized_edges",
            store.materialized_edges.lock().await.len(),
        ),
        (
            "promoted_predicates",
            store.promoted_predicates.lock().await.len(),
        ),
        ("feedback", store.feedback.lock().await.len()),
    ]
}

#[tokio::test]
async fn evaluate_writes_nothing() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session = SessionState::default();
    ingest_fleet(&store, &ctx, &session).await;
    session.dirty.store(false, Ordering::SeqCst);

    let before = write_footprint(&store).await;
    call(
        &store,
        &ctx,
        &session,
        "evaluate",
        json!({
            "scope": "tenant",
            "rules": [
                r#"kvm_host(X, X) :- attr(X, "kvm", true)."#,
                "unaudited(X, X) :- node(X), not kvm_host(X, _).",
            ],
            "predicates": ["kvm_host", "unaudited"],
        }),
    )
    .await
    .expect("evaluate succeeds");
    let after = write_footprint(&store).await;

    assert_eq!(before, after, "evaluate must not write any row");
    assert!(
        !session.dirty.load(Ordering::SeqCst),
        "a read-only tool must not mark the session dirty"
    );
}
