//! Hard evidence is scoped to a particular revision and mention. Datalog
//! supplies the inverse arcs. A work queue enforces arc consistency without
//! materializing day x day joins, then we normalize once per mention.
use super::*;
use std::collections::VecDeque;

#[derive(serde::Deserialize)]
struct Link {
    src_mention_id: Uuid,
    dst_mention_id: Uuid,
}

#[derive(Clone, Copy)]
enum Relation {
    Before,
    After,
    Same,
}

fn arcs(
    input: &FactSet,
    count: usize,
    facts: &mut FactSet,
) -> HashMap<Uuid, Vec<(Uuid, Relation)>> {
    let mut result = HashMap::<Uuid, Vec<_>>::new();
    if count == 0 {
        return result;
    }
    static RULES: std::sync::LazyLock<Vec<super::super::DatalogRule>> =
        std::sync::LazyLock::new(|| {
            "
 event_precedes(A,B) :- event_before_mention(A,B).
 event_precedes(B,A) :- event_after_mention(A,B).
 event_follows(B,A) :- event_precedes(A,B).
 event_coincides(A,B) :- event_same_day_mention(A,B).
 event_coincides(B,A) :- event_same_day_mention(A,B).
 "
            .trim()
            .lines()
            .map(|line| {
                super::super::parse_rule(line.trim()).expect("static event constraint rule")
            })
            .collect()
        });
    let (derived, _, complete) = super::super::evaluate_checked(
        &RULES,
        input,
        8,
        count.saturating_mul(5),
        jiff::Timestamp::now(),
    )
    .expect("positive rules stratify");
    assert!(complete.is_settled(), "at most two arcs per input");
    for (name, rel) in [
        ("event_precedes", Relation::Before),
        ("event_follows", Relation::After),
        ("event_coincides", Relation::Same),
    ] {
        for row in derived.get(name).into_iter().flatten() {
            if let [Term::Const(a), Term::Const(b)] = row.as_slice() {
                facts.insert(name, row.clone());
                result.entry(*b).or_default().push((*a, rel));
            }
        }
    }
    result
}

// A bare weekday can bound a specific calendar week, never a month
// containing multiple occurrences or an already-narrowed posterior.
fn bound_date(raw: &str, m: &Mention) -> Option<Date> {
    if matches!(m.label.as_str(), "last_week" | "next_week") {
        let names = [
            "Monday",
            "Tuesday",
            "Wednesday",
            "Thursday",
            "Friday",
            "Saturday",
            "Sunday",
        ];
        if let Some(index) = names.iter().position(|s| raw.eq_ignore_ascii_case(s)) {
            return m.days.get(index).copied();
        }
    }
    raw.parse::<Date>().ok().filter(|d| d.to_string() == raw)
}
pub(super) fn solve(
    facts: &mut FactSet,
    ms: &[Mention],
    edges: &[TypedEdge],
) -> HashMap<Uuid, Vec<Date>> {
    let mut days: HashMap<_, _> = ms.iter().map(|m| (m.id, m.days.clone())).collect();
    narrow(facts, ms, edges, &mut days);
    days
}

// The original domain stays on the mention for interpreting weekdays.
// Only the posterior shrinks between passes over disk-backed edge pages.
pub(super) fn narrow(
    facts: &mut FactSet,
    ms: &[Mention],
    edges: &[TypedEdge],
    days: &mut HashMap<Uuid, Vec<Date>>,
) {
    let index: HashMap<_, _> = ms.iter().map(|m| ((m.source, m.id), m)).collect();
    let mut input = FactSet::new();
    let mut count = 0;
    let mut damaged = 0;
    for e in edges {
        if e.weight != 1.
            || e.src_id == e.dst_id
            || !facts.contains("node", &[Term::Const(e.src_id)])
        {
            continue;
        }
        let Some(raw) = e.metadata.as_deref() else {
            continue;
        };
        match e.edge_type.as_str() {
            "event_before" | "event_after" | "event_same_day" => {
                let Ok(link) = serde_json::from_str::<Link>(raw) else {
                    damaged += 1;
                    continue;
                };
                if !index.contains_key(&(e.src_id, link.src_mention_id))
                    || !index.contains_key(&(e.dst_id, link.dst_mention_id))
                {
                    continue;
                }
                let name = format!("{}_mention", e.edge_type);
                let args = vec![
                    Term::Const(link.src_mention_id),
                    Term::Const(link.dst_mention_id),
                ];
                input.insert(&name, args.clone());
                facts.insert(&name, args);
                count += 1;
            }
            "event_date_before" | "event_date_after" | "confirms_event_date" => {
                let Ok(c) = serde_json::from_str::<Confirmation>(raw) else {
                    damaged += 1;
                    continue;
                };
                let Some(m) = index.get(&(e.dst_id, c.mention_id)) else {
                    continue;
                };
                let id = Term::Const(m.id);
                let witness = Term::Const(e.src_id);
                let kind = e.edge_type.as_str();
                let limit = if kind == "confirms_event_date" {
                    resolve_date(&c.date, &m.days)
                } else {
                    bound_date(&c.date, m)
                };
                facts.insert(
                    "event_date_constraint",
                    vec![
                        id.clone(),
                        witness.clone(),
                        Term::ConstStr(kind.into()),
                        Term::ConstStr(c.date),
                    ],
                );
                let domain = days.get_mut(&m.id).unwrap();
                let Some(bound) = limit else {
                    domain.clear();
                    continue;
                };
                match kind {
                    "event_date_before" => domain.retain(|d| *d < bound),
                    "event_date_after" => domain.retain(|d| *d > bound),
                    _ => {
                        facts.insert(
                            "event_date_support",
                            vec![id, witness, Term::ConstStr(bound.to_string())],
                        );
                        domain.retain(|d| *d == bound);
                    }
                }
            }
            _ => {}
        }
    }
    if damaged > 0 {
        tracing::warn!(damaged, "event links with unreadable details were left out");
    }
    propagate(days, arcs(&input, count, facts));
}

fn propagate(days: &mut HashMap<Uuid, Vec<Date>>, graph: HashMap<Uuid, Vec<(Uuid, Relation)>>) {
    let mut queue: VecDeque<_> = graph.keys().copied().collect();
    let mut queued: HashSet<_> = queue.iter().copied().collect();
    while let Some(id) = queue.pop_front() {
        queued.remove(&id);
        let other = days[&id].clone();
        for &(target, rel) in &graph[&id] {
            let domain = days.get_mut(&target).unwrap();
            let previous = domain.len();
            domain.retain(|d| match rel {
                Relation::Before => other.last().is_some_and(|end| d < end),
                Relation::After => other.first().is_some_and(|start| d > start),
                Relation::Same => other.binary_search(d).is_ok(),
            });
            if previous != domain.len() && queued.insert(target) {
                queue.push_back(target);
            }
        }
    }
}
