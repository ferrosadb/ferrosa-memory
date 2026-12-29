//! Structured evidence has one versioned source per observation. Reuse the
//! existing witness checks before retrieval or Datalog projection.
use super::*;
use frames::Detail;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Observation {
    id: Uuid,
    offset: usize,
    detail: Detail,
}

impl Observation {
    pub(super) fn participant(&self) -> Option<&str> {
        match &self.detail {
            Detail::Event { recipient } => Some(recipient),
            _ => None,
        }
    }
}

/// Speaker and text of a stored dialogue row.
pub(super) fn dialogue(row: &EntityEntry) -> Option<(String, String)> {
    if !row.state.is_retrievable() {
        return None;
    }
    let data: Value = serde_json::from_str(&row.context_snippet).ok()?;
    let speaker = data["speaker"].as_str()?.trim();
    let content = data["content"].as_str()?;
    if data.get("@id").is_some()
        || speaker.is_empty()
        || speaker.len() > 256
        || speaker.contains([':', '\n', '\r'])
        || content.trim().is_empty()
        || content.len() > 8192
    {
        return None;
    }
    Some((speaker.into(), content.into()))
}

pub(super) fn extract(e: &EntityEntry, claims: &mut Vec<Claim>) {
    let Some((speaker, text)) = dialogue(e) else {
        return;
    };
    let hash = content_hash(&e.context_snippet);
    for frame in frames::parse(&text, &speaker) {
        let id = Uuid::new_v5(
            &e.entity_id,
            format!("frame:{hash}:{}", frame.offset).as_bytes(),
        );
        let object = match &frame.detail {
            Detail::Group { .. } => format!("urn:mention:{id}"),
            Detail::Event { .. } => norm(&frame.item),
        };
        claims.push(Claim {
            surprise: 0,
            subject: norm(&frame.actor),
            predicate: frame.predicate,
            object,
            spellings: BTreeMap::new(),
            witnesses: vec![(e.entity_id, hash.clone())],
            observation: Some(Observation {
                id,
                offset: frame.offset,
                detail: frame.detail,
            }),
        });
    }
}

#[derive(Default)]
pub(super) struct Bound {
    minimum: u32,
    exact: BTreeSet<u32>,
}

pub(super) type Counts = BTreeMap<(String, String), Bound>;
pub(super) fn project(claims: &[Claim], facts: &mut FactSet, counts: &mut Counts) {
    let num = |n: f64| Term::ConstFloat(ordered_float::OrderedFloat(n));
    for c in claims {
        let Some(o) = &c.observation else { continue };
        let Some((source, _)) = c.witnesses.first() else {
            continue;
        };
        let id = Term::Const(o.id);
        let actor = Term::ConstStr(c.subject.clone());
        let pred = Term::ConstStr(c.predicate.clone());
        facts.insert(
            "ontology_observation",
            vec![id.clone(), Term::Const(*source), num(o.offset as f64)],
        );
        match &o.detail {
            Detail::Event { recipient } => {
                facts.insert("ontology_event", vec![id.clone(), pred]);
                for (role, value) in [
                    ("agent", c.subject.clone()),
                    ("item", c.object.clone()),
                    ("recipient", norm(recipient)),
                ] {
                    facts.insert(
                        "ontology_role",
                        vec![
                            id.clone(),
                            Term::ConstStr(role.into()),
                            Term::ConstStr(value),
                        ],
                    );
                }
            }
            Detail::Group {
                role,
                minimum,
                exact,
            } => {
                facts.insert(
                    "ontology_count_evidence",
                    vec![
                        actor.clone(),
                        pred.clone(),
                        id.clone(),
                        Term::ConstStr(role.clone()),
                        num(*minimum as f64),
                        Term::ConstStr(if *exact { "exact" } else { "minimum" }.into()),
                    ],
                );
                if *minimum > 0 {
                    facts.insert("ontology_anonymous", vec![actor, pred, id]);
                }
                let b = counts
                    .entry((c.subject.clone(), c.predicate.clone()))
                    .or_default();
                b.minimum = b.minimum.max(*minimum);
                if *exact {
                    b.exact.insert(*minimum);
                }
            }
        }
    }
}
pub(super) fn finish(counts: Counts, facts: &mut FactSet) {
    let num = |n: f64| Term::ConstFloat(ordered_float::OrderedFloat(n));
    for ((subject, predicate), b) in counts {
        let mut tuple = terms(&[&subject, &predicate]);
        if b.exact.len() > 1 || b.exact.first().is_some_and(|x| *x < b.minimum) {
            facts.insert("ontology_count_conflict", tuple);
            continue;
        }
        tuple.push(num(b.minimum as f64));
        facts.insert("ontology_minimum", tuple.clone());
        if !b.exact.is_empty() {
            facts.insert("ontology_exact_count", tuple);
        }
    }
}
