//! Tests of family and named relationships: direction, inverses and denials.

use super::*;
use serde_json::json;

fn row(n: u128, value: Value) -> EntityEntry {
    EntityEntry {
        entity_id: Uuid::from_u128(n),
        context_snippet: value.to_string(),
        ..Default::default()
    }
}
#[test]
fn named_family_and_structured_object_have_directed_views() {
    let entries = [
        row(1, json!({"speaker":"Kai","content":"My daughter is Mia."})),
        row(
            2,
            json!({"@id":"Pump","http://purl.org/dc/terms/isPartOf":{"@id":"Motor"}}),
        ),
    ];
    let p: Profile = serde_json::from_value(json!({})).unwrap();
    let claims = build(&p, &entries);
    let mut facts = FactSet::new();
    project(&claims, &mut facts);
    for triple in [
        ["kai", "parent_of", "mia"],
        ["mia", "child_of", "kai"],
        ["pump", "part_of", "motor"],
        ["motor", "has_part", "pump"],
    ] {
        assert!(
            facts.contains("ontology_view", &terms(&triple)),
            "{triple:?}"
        );
    }
    assert!(!facts.contains("ontology_view", &terms(&["mia", "parent_of", "kai"])));
}

#[test]
fn registry_identifiers_round_trip_and_inverses_agree() {
    let defs = registry::definitions();
    let mut roles = BTreeSet::new();
    for (k, d) in defs {
        for id in &d.ids {
            assert_eq!(registry::resolve(id), Some(k.as_str()));
        }
        if let Some(inv) = &d.inverse {
            assert_eq!(defs[inv].inverse.as_ref(), Some(k));
            assert_eq!(defs[inv].domain, d.range);
            assert_eq!(defs[inv].range, d.domain);
        }
        for role in &d.roles {
            assert!(roles.insert(role));
        }
    }
}
#[test]
fn lineage_is_transitive_without_inventing_parentage_or_friendship() {
    let entries = [
        row(
            1,
            json!({"@id":"A","schema:children":"B","rel:friendOf":"D"}),
        ),
        row(2, json!({"@id":"B","schema:children":"C"})),
        row(3, json!({"@id":"D","rel:friendOf":"E"})),
        row(4, json!({"speaker":"A","content":"Blair is my friend."})),
    ];
    let claims = build(&Profile::default(), &entries);
    let mut f = FactSet::new();
    project(&claims, &mut f);
    registry::closure(&mut f).unwrap();
    assert!(f.contains("ontology_closure", &terms(&["a", "ancestor_of", "c"])));
    assert!(f.contains("ontology_closure", &terms(&["c", "descendant_of", "a"])));
    assert!(!f.contains("ontology_view", &terms(&["a", "parent_of", "c"])));
    assert!(!f.contains("ontology_closure", &terms(&["a", "friend_of", "e"])));
    assert!(f.contains("ontology_view", &terms(&["d", "friend_of", "a"])));
    assert!(f.contains("ontology_view", &terms(&["a", "considers_friend", "blair"])));
    assert!(!f.contains("ontology_view", &terms(&["blair", "considers_friend", "a"])));
    let mut proof = terms(&["b", "child_of", "a"]);
    proof.push(Term::Const(Uuid::from_u128(1)));
    assert!(f.contains("ontology_view_support", &proof));
}
#[test]
fn named_roles_keep_direction_and_abstain_on_incomplete_statements() {
    for (text, predicate) in [
        ("Mia is my father.", "child_of"),
        ("My sister is Mia.", "sibling_of"),
        ("Mia is my son.", "parent_of"),
        ("Mia is my foe.", "considers_enemy"),
    ] {
        let v = registry::role(text, "Sam").unwrap();
        assert_eq!(v["predicate"], predicate);
        assert_eq!(v["object"], "Mia");
    }
    for text in [
        "My daughter is sick.",
        "Mia is not my sister.",
        "Mia is my sister?",
        "My daughter went away.",
        "My friend is here.",
        "She is my daughter.",
        "I hope Mia is my daughter.",
        "My daughter is Mia or Eva.",
    ] {
        assert!(registry::role(text, "Sam").is_none(), "{text}");
    }
}

#[tokio::test]
async fn weighted_edges_are_scoped_and_only_certain_edges_chain() {
    use crate::{storage::MockStorage, types::TypedEdge};
    let store = MockStorage::default();
    let ctx = TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "test".into(),
    };
    let sid = Uuid::new_v4();
    for i in 1..=4 {
        let mut r = row(i, json!({"content":"entity"}));
        r.tenant_id = ctx.tenant_id;
        r.session_id = sid;
        store.entity_put(&ctx, &r).await.unwrap();
    }
    for i in 1..=3 {
        store
            .typed_edge_put(
                &ctx,
                &TypedEdge {
                    tenant_id: ctx.tenant_id,
                    session_id: sid,
                    src_id: Uuid::from_u128(i),
                    dst_id: Uuid::from_u128(i + 1),
                    edge_type: "schema:children".into(),
                    weight: if i == 3 { 0.5 } else { 1.0 },
                    metadata: None,
                    created_at: jiff::Timestamp::now(),
                },
            )
            .await
            .unwrap();
    }
    let out = datalog::evaluate_caller_rules(
        &store,
        &ctx,
        sid,
        &[
            "kids(A,B,W) :- ontology_edge(A,\"child_of\",B,W).".into(),
            "lineage(A,B) :- ontology_closure(A,\"ancestor_of\",B).".into(),
        ],
        &["kids".into(), "lineage".into()],
        &crate::config::DatalogConfig::default(),
        jiff::Timestamp::now(),
    )
    .await
    .unwrap();
    let id = |n| Term::Const(Uuid::from_u128(n));
    assert!(out.results["kids"].tuples.contains(&vec![
        id(4),
        id(3),
        Term::ConstFloat(ordered_float::OrderedFloat(0.5))
    ]));
    assert!(out.results["lineage"].tuples.contains(&vec![id(1), id(3)]));
    assert!(!out.results["lineage"].tuples.contains(&vec![id(1), id(4)]));
    let normal = datalog::load_session_facts(&store, &ctx, sid)
        .await
        .unwrap();
    assert!(normal.get("ontology_edge").is_none());
}

#[test]
fn schema_context_and_query_cues_use_original_statement() {
    let entries = [
        row(
            1,
            json!({"@context":"https://schema.org","@id":"Kai","children":{"@id":"Mia"}}),
        ),
        row(2, json!({"@id":"Kai","schema:owns":"Bike"})),
    ];
    let claims = build(&Profile::default(), &entries);
    let order = rank(&claims, "Who are Kai's children?");
    assert_eq!(claims[order[0]].object, "mia");
    assert!(registry::query_match(
        &BTreeSet::from(["daughter"]),
        "schema:children"
    ));
}

#[test]
fn denials_block_inverse_and_alias_promotions() {
    let claims = build(
        &Profile::default(),
        &[
            row(1, json!({"speaker":"Kai","content":"My son is Max."})),
            row(
                2,
                json!({"speaker":"Max","content":"Kai is not my parent."}),
            ),
            row(3, json!({"@id":"Kai","schema:owns":"Bike"})),
            row(4, json!({"speaker":"Kai","content":"I do not own Bike."})),
        ],
    );
    assert!(claims.is_empty(), "{claims:?}");
}
