//! Entity attrs and edge metadata as Datalog facts.
//!
//! Correctness: Correct when every scalar attr of an entity is the fact
//! `attr(E, K, V)`, every scalar edge-metadata field is
//! `edge_attr(S, Type, D, K, V)`, an array of scalars is one fact per element,
//! and every value that cannot be a fact (a nested object or array, metadata
//! that is not a JSON object) is COUNTED in the load report rather than
//! dropped without a trace.
//!
//! Test list:
//! - [x] A string, number, bool and null attr each project with their type.
//! - [x] A UUID-looking string attr stays a string, not an entity id.
//! - [x] An array of scalars is one fact per element.
//! - [x] Nested values are counted, not projected.
//! - [x] Edge metadata projects as `edge_attr`; unparseable metadata is counted.
//! - [x] Through the real `ingest_many` write path, the entity and the edge
//!   with its metadata land in the partition the fact loader reads.

use ferrosa_memory_core::datalog;
use ferrosa_memory_core::dispatch::{SessionState, dispatch};
use ferrosa_memory_core::storage::Storage;
use ferrosa_memory_core::storage::mock::MockStorage;
use ferrosa_memory_core::types::{EntityEntry, MemoryState, TenantContext, Term, TypedEdge};
use serde_json::json;
use uuid::Uuid;

fn test_ctx() -> TenantContext {
    TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "test".into(),
    }
}

fn s(value: &str) -> Term {
    Term::ConstStr(value.into())
}

async fn put_entity(
    store: &MockStorage,
    ctx: &TenantContext,
    session_id: Uuid,
    properties: serde_json::Value,
) -> Uuid {
    let id = Uuid::new_v4();
    store
        .entity_put(
            ctx,
            &EntityEntry {
                tenant_id: ctx.tenant_id,
                entity_id: id,
                session_id,
                entity_name: "host-a".into(),
                entity_type: "host".into(),
                context_snippet: "a host".into(),
                confidence: 1.0,
                state: MemoryState::Active,
                created_at: jiff::Timestamp::now(),
                properties,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    id
}

#[tokio::test]
async fn scalar_attrs_project_with_their_types() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session_id = Uuid::new_v4();
    let parent = Uuid::new_v4();
    let e = put_entity(
        &store,
        &ctx,
        session_id,
        json!({
            "os": "linux",
            "cores": 8,
            "kvm": true,
            "retired_at": null,
            "parent": parent.to_string(),
        }),
    )
    .await;

    let (facts, report) = datalog::load_session_facts_reported(&store, &ctx, session_id)
        .await
        .unwrap();
    let id = Term::Const(e);
    assert!(facts.contains("attr", &[id.clone(), s("os"), s("linux")]));
    assert!(facts.contains("attr", &[id.clone(), s("cores"), Term::float(8.0)]));
    assert!(facts.contains("attr", &[id.clone(), s("kvm"), s("true")]));
    assert!(facts.contains("attr", &[id.clone(), s("retired_at"), Term::ConstNull]));
    // A UUID-looking string is still a string: the loader must not decide it
    // names an entity, and a rule joining it to `node(P)` must say so itself.
    assert!(facts.contains("attr", &[id.clone(), s("parent"), s(&parent.to_string())]));
    assert!(!facts.contains("attr", &[id, s("parent"), Term::Const(parent)]));
    assert!(report.is_clean(), "nothing was skipped: {report:?}");
}

#[tokio::test]
async fn an_array_of_scalars_is_one_fact_per_element_and_nesting_is_counted() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session_id = Uuid::new_v4();
    let e = put_entity(
        &store,
        &ctx,
        session_id,
        json!({
            "capabilities": ["kvm", "sev", 3],
            "mixed": ["ok", {"deep": 1}, [1, 2]],
            "nested": {"a": 1},
        }),
    )
    .await;

    let (facts, report) = datalog::load_session_facts_reported(&store, &ctx, session_id)
        .await
        .unwrap();
    let id = Term::Const(e);
    for value in [s("kvm"), s("sev"), Term::float(3.0)] {
        assert!(facts.contains("attr", &[id.clone(), s("capabilities"), value]));
    }
    assert!(facts.contains("attr", &[id.clone(), s("mixed"), s("ok")]));
    let attr_rows = facts.get("attr").map_or(0, |rows| rows.len());
    assert_eq!(attr_rows, 4, "only the scalars become facts");
    // `{"deep":1}` and `[1,2]` inside `mixed`, and the object under `nested`.
    assert_eq!(report.nested_attr_values, 3, "{report:?}");
    assert!(!report.is_clean());
}

#[tokio::test]
async fn edge_metadata_projects_as_edge_attr_and_bad_metadata_is_counted() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session_id = Uuid::new_v4();
    let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    for (dst, metadata) in [
        (
            b,
            Some(r#"{"example:predicate":"runs_on","since":2024,"tags":["x","y"],"n":{"k":1}}"#),
        ),
        (c, Some("plain text, not json")),
    ] {
        store
            .typed_edge_put(
                &ctx,
                &TypedEdge {
                    tenant_id: ctx.tenant_id,
                    session_id,
                    src_id: a,
                    edge_type: "example_link".into(),
                    dst_id: dst,
                    weight: 1.0,
                    metadata: metadata.map(str::to_string),
                    created_at: jiff::Timestamp::now(),
                },
            )
            .await
            .unwrap();
    }

    let (facts, report) = datalog::load_session_facts_reported(&store, &ctx, session_id)
        .await
        .unwrap();
    let edge = |k: &str, v: Term| vec![Term::Const(a), s("example_link"), Term::Const(b), s(k), v];
    assert!(facts.contains("edge_attr", &edge("example:predicate", s("runs_on"))));
    assert!(facts.contains("edge_attr", &edge("since", Term::float(2024.0))));
    assert!(facts.contains("edge_attr", &edge("tags", s("x"))));
    assert!(facts.contains("edge_attr", &edge("tags", s("y"))));
    assert_eq!(facts.get("edge_attr").map_or(0, |rows| rows.len()), 4);
    assert_eq!(report.nested_edge_metadata_values, 1, "{report:?}");
    assert_eq!(report.unparseable_edge_metadata, 1, "{report:?}");
}

/// What a placement rule needs, end to end over the real ingest path: attrs and the
/// edge's `example:predicate` written by `ingest_many` with `scope: "tenant"`
/// are readable as facts from the tenant partition.
#[tokio::test]
async fn ingest_many_writes_land_where_the_fact_loader_reads_them() {
    let store = MockStorage::new();
    let ctx = test_ctx();
    let session = SessionState::default();
    let caller_session = Uuid::new_v4();
    let (host, vm) = (Uuid::new_v4(), Uuid::new_v4());

    let result = dispatch(
        "tools/call",
        json!({
            "name": "ingest_many",
            "arguments": {
                "session_id": caller_session.to_string(),
                "entities": [
                    {"id": host, "name": "host-a", "entity_type": "host",
                     "context": "a host", "attrs": {"kvm": true}},
                    {"id": vm, "name": "vm-1", "entity_type": "vm",
                     "context": "a vm", "attrs": {"vcpus": 2}},
                ],
                "edges": [
                    {"src_id": vm, "dst_id": host, "edge_type": "example_link",
                     "metadata": {"example:predicate": "runs_on"}},
                ],
                "options": {"scope": "tenant", "embed_missing": false},
            }
        }),
        &store,
        &ctx,
        &session,
    )
    .await
    .expect("ingest_many succeeds");
    let text = result["content"][0]["text"].as_str().unwrap();
    let body: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(body["entities"]["inserted"], 2, "{body}");
    assert_eq!(body["edges"]["inserted"], 1, "{body}");

    let tenant = ferrosa_memory_core::scope::tenant_global_session_uuid(ctx.tenant_id);
    let (facts, report) = datalog::load_session_facts_reported(&store, &ctx, tenant)
        .await
        .unwrap();
    assert!(report.is_clean(), "{report:?}");
    assert!(facts.contains("attr", &[Term::Const(host), s("kvm"), s("true")]));
    assert!(facts.contains("attr", &[Term::Const(vm), s("vcpus"), Term::float(2.0)]));
    assert!(facts.contains(
        "edge",
        &[Term::Const(vm), s("example_link"), Term::Const(host)]
    ));
    assert!(facts.contains(
        "edge_attr",
        &[
            Term::Const(vm),
            s("example_link"),
            Term::Const(host),
            s("example:predicate"),
            s("runs_on"),
        ]
    ));
}
