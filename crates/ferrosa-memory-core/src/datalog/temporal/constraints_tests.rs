//! Tests that date bounds intersect, spread along links, and keep their sources.

use super::*;

fn mention(text: &str) -> Mention {
    let mut out = vec![];
    extract(
        &EntityEntry {
            entity_id: Uuid::new_v4(),
            context_snippet: text.into(),
            ..Default::default()
        },
        "2022-04-18".parse().unwrap(),
        &mut out,
    );
    out.remove(0)
}
fn evidence(m: &Mention, kind: &str, date: &str) -> TypedEdge {
    TypedEdge {
        tenant_id: Uuid::nil(),
        session_id: Uuid::nil(),
        src_id: Uuid::new_v4(),
        dst_id: m.source,
        edge_type: kind.into(),
        weight: 1.,
        metadata: Some(serde_json::json!({"mention_id":m.id,"date":date}).to_string()),
        created_at: jiff::Timestamp::now(),
    }
}
fn solve(ms: &[Mention], edges: &[TypedEdge]) -> FactSet {
    let mut f = FactSet::new();
    for e in edges {
        f.insert("node", vec![Term::Const(e.src_id)]);
    }
    project(&mut f, ms, edges);
    f
}
#[test]
fn intersect_strict_bounds_and_keep_provenance() {
    let m = mention("last week");
    let a = evidence(&m, "event_date_after", "2022-04-12");
    let b = evidence(&m, "event_date_before", "2022-04-15");
    let ms = [m];
    let f = solve(&ms, &[a.clone(), a.clone(), b.clone()]);
    assert_eq!(f.get("possible_event_date").unwrap().len(), 2);
    for d in ["2022-04-13", "2022-04-14"] {
        assert!(f.contains(
            "possible_event_date",
            &[
                Term::Const(ms[0].source),
                Term::Const(ms[0].id),
                Term::ConstStr(d.into()),
                Term::ConstFloat(OrderedFloat(0.5))
            ]
        ));
    }
    assert_eq!(f.get("event_date_constraint").unwrap().len(), 2);
    let c = evidence(&ms[0], "confirms_event_date", "4/13");
    assert_eq!(
        solve(&ms, &[a, b, c])
            .get("possible_event_date")
            .unwrap()
            .len(),
        1
    );
}
fn link(a: &Mention, b: &Mention, kind: &str) -> TypedEdge {
    let mut e = evidence(b, kind, "");
    e.src_id = a.source;
    e.metadata = Some(serde_json::json!({"src_mention_id":a.id,"dst_mention_id":b.id}).to_string());
    e
}
#[test]
fn propagate_across_chain_and_reject_cycle() {
    let ms = [
        mention("last week"),
        mention("last week"),
        mention("last week"),
    ];
    let mut es = vec![
        link(&ms[1], &ms[0], "event_after"),
        link(&ms[1], &ms[2], "event_same_day"),
        evidence(&ms[2], "confirms_event_date", "4/12"),
    ];
    let f = solve(&ms, &es);
    assert_eq!(f.get("possible_event_date").unwrap().len(), 3);
    assert!(f.contains(
        "possible_event_date",
        &[
            Term::Const(ms[0].source),
            Term::Const(ms[0].id),
            Term::ConstStr("2022-04-11".into()),
            Term::ConstFloat(OrderedFloat(1.))
        ]
    ));
    es.push(link(&ms[2], &ms[0], "event_before"));
    let f = solve(&ms, &es);
    assert!(f.get("possible_event_date").is_none());
    assert_eq!(f.get("event_date_conflict").unwrap().len(), 3);
}
#[test]
fn weak_and_misbound_evidence_do_not_collapse() {
    let ms = [mention("last week"), mention("last week")];
    let mut e = evidence(&ms[0], "confirms_event_date", "4/13");
    e.weight = 0.4;
    let mut wrong = evidence(&ms[1], "event_date_after", "2022-04-15");
    wrong.dst_id = ms[0].source;
    assert_eq!(
        solve(&ms, &[e, wrong])
            .get("possible_event_date")
            .unwrap()
            .len(),
        14
    );
}

#[test]
fn weekday_is_sparse_and_does_not_assert_tense() {
    let m = mention("I will leave on Friday.");
    let e = evidence(&m, "event_date_after", "2022-04-18");
    let ms = [m];
    let result = solve(&ms, &[]);
    let candidates = result.get("possible_event_date").unwrap();
    assert_eq!(candidates.len(), 2);
    for row in candidates {
        assert_eq!(row[3], Term::ConstFloat(OrderedFloat(0.5)));
    }
    let resolved = solve(&ms, &[e]);
    assert!(resolved.contains(
        "possible_event_date",
        &[
            Term::Const(ms[0].source),
            Term::Const(ms[0].id),
            Term::ConstStr("2022-04-22".into()),
            Term::ConstFloat(OrderedFloat(1.))
        ]
    ));
}

#[test]
fn weekday_bounds_in_one_week_isolate_wednesday() {
    let m = mention("last week");
    let es = [
        evidence(&m, "event_date_before", "Thursday"),
        evidence(&m, "event_date_after", "Tuesday"),
    ];
    let f = solve(&[m], &es);
    let mut rows = f.get("possible_event_date").unwrap().iter();
    let row = rows.next().unwrap();
    assert_eq!(row[2], Term::ConstStr("2022-04-13".to_owned()));
    assert_eq!(row[3], Term::ConstFloat(OrderedFloat(1.)));
    assert!(rows.next().is_none());
}
