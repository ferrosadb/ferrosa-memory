//! Tests of events and counts read from statements, with contradictions and denials.

use super::*;
use serde_json::json;
fn message(n: u128, text: &str) -> EntityEntry {
    EntityEntry {
        entity_id: Uuid::from_u128(n),
        context_snippet: json!({"speaker":"Ray","content":text}).to_string(),
        ..Default::default()
    }
}
#[test]
fn event_keeps_recipient_and_source() {
    let claims = build(
        &Profile::default(),
        &[message(1, "I recommended Hamlet to Nina.")],
    );
    let mut f = FactSet::new();
    project(&claims, &mut f);
    assert!(f.get("ontology_event").is_some());
    assert!(!rank(&claims, "Which title was recommended to Nina?").is_empty());
}
#[test]
fn parent_count_is_a_bound_not_a_sum() {
    let claims = build(
        &Profile::default(),
        &[
            message(1, "My son loves music."),
            message(2, "My son sings."),
        ],
    );
    let mut f = FactSet::new();
    project(&claims, &mut f);
    assert!(f.contains(
        "ontology_minimum",
        &[
            Term::ConstStr("ray".into()),
            Term::ConstStr("parent_of".into()),
            Term::ConstFloat(ordered_float::OrderedFloat(1.))
        ]
    ));
    assert!(f.get("ontology_exact_count").is_none());
}

#[test]
fn contradictory_counts_keep_evidence_but_withhold_exact_answers() {
    let claims = build(
        &Profile::default(),
        &[
            message(1, "I have exactly three children."),
            message(2, "I have exactly two children."),
        ],
    );
    let mut facts = FactSet::new();
    project(&claims, &mut facts);
    assert!(facts.get("ontology_count_conflict").is_some());
    assert!(facts.get("ontology_exact_count").is_none());
    assert!(facts.get("ontology_minimum").is_none());
}

#[test]
fn later_batch_can_deny_an_earlier_claim() {
    let p = Profile::default();
    let mut builder = Builder::default();
    let none = BTreeMap::new;
    let first = [message(1, "My son is Max.")];
    builder.push(&p, &first, none()).unwrap();
    let mut denial = message(2, "Ray is not my parent.");
    denial.context_snippet = json!({"speaker":"Max","content":"Ray is not my parent."}).to_string();
    builder.push(&p, &[denial], none()).unwrap();
    assert!(builder.finish().is_empty());
}
