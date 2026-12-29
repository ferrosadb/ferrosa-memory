//! Descriptive predicates only. Stable keys and IRIs are identifiers.
//! Query cues are never accepted as equivalent ontology properties.
use super::*;
use std::sync::LazyLock;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Definition {
    pub domain: String,
    pub range: String,
    pub ids: Vec<String>,
    pub forms: Vec<String>,
    pub inverse: Option<String>,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub queries: Vec<String>,
    #[serde(default)]
    pub lemmas: Vec<String>,
    pub implies: Option<String>,
    #[serde(default)]
    pub transitive: bool,
}
#[derive(Deserialize)]
struct Registry {
    namespaces: BTreeMap<String, String>,
    predicates: BTreeMap<String, Definition>,
}
static REGISTRY: LazyLock<Registry> = LazyLock::new(|| {
    serde_json::from_str(include_str!("relations.json")).expect("embedded relationship registry")
});

pub(crate) fn definitions() -> &'static BTreeMap<String, Definition> {
    &REGISTRY.predicates
}

static LOOKUP: LazyLock<BTreeMap<String, &'static str>> = LazyLock::new(|| {
    let mut names = BTreeMap::new();
    for (key, d) in definitions() {
        names.insert(key.clone(), key.as_str());
        for lemma in &d.lemmas {
            names.insert(lemma.clone(), key.as_str());
        }
        for id in &d.ids {
            let (prefix, local) = id.split_once(':').unwrap();
            names.insert(id.clone(), key.as_str());
            let iri = format!("{}{local}", REGISTRY.namespaces[prefix]);
            if prefix == "schema" {
                names.insert(iri.replacen("https:", "http:", 1), key.as_str());
            }
            names.insert(iri, key.as_str());
        }
    }
    names
});

pub(crate) fn resolve(raw: &str) -> Option<&'static str> {
    LOOKUP.get(raw).copied()
}

// How a claim is compared with denials ([`denial::covered`]). A denial applies
// to the same relation in either orientation. Keep the source predicate
// spelling on observations for existing callers.
pub(super) fn identity(key: &(String, String, String)) -> (String, String, String) {
    let (s, p, o) = key;
    let Some(name) = resolve(p) else {
        return denial::claim(key);
    };
    let forward = (s.clone(), name.to_string(), o.clone());
    if let Some(inverse) = &definitions()[name].inverse {
        return forward.min((o.clone(), inverse.clone(), s.clone()));
    }
    denial::claim(&forward)
}

// A role describes the named object relative to the speaker. For example
// "my father" means the speaker is the child. Avoid pronoun guessing,
// partial clauses, unnamed relatives, hearsay and hypothetical statements.
pub(crate) fn role(sentence: &str, speaker: &str) -> Option<Value> {
    static ROLE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
 r"^(?:(?i:my) ([a-z]+) is (\p{Lu}[\p{L}'’-]+)|(\p{Lu}[\p{L}'’-]+) is my ([a-z]+))[.!]?$").unwrap()
    });
    let captures = ROLE.captures(sentence)?;
    let (role, name) = if let Some(role) = captures.get(1) {
        (role.as_str(), &captures[2])
    } else {
        (&captures[4], &captures[3])
    };
    if name.eq_ignore_ascii_case(speaker)
        || matches!(
            norm(name).as_str(),
            "he" | "she"
                | "who"
                | "this"
                | "that"
                | "it"
                | "they"
                | "we"
                | "you"
                | "there"
                | "here"
                | "the"
                | "someone"
                | "everyone"
                | "nobody"
                | "home"
                | "dead"
                | "sick"
                | "away"
                | "gone"
        )
    {
        return None;
    }
    let (key, _) = definitions()
        .iter()
        .find(|(_, d)| d.roles.iter().any(|s| s == role))?;
    Some(
        serde_json::json!({"subject":speaker,"predicate":key,"object":name,"method":"explicit_role","evidence":sentence}),
    )
}

pub(super) fn query_match(words: &BTreeSet<&str>, raw: &str) -> bool {
    let Some(key) = resolve(raw) else {
        return false;
    };
    let d = &definitions()[key];
    std::iter::once(d)
        .chain(d.inverse.iter().map(|v| &definitions()[v]))
        .any(|item| {
            item.forms
                .iter()
                .chain(&item.roles)
                .chain(&item.queries)
                .any(|cue| predicate_match(words, cue))
        })
}

pub(super) fn views(claim: &Claim, facts: &mut FactSet) {
    let Some(key) = resolve(&claim.predicate) else {
        return;
    };
    let d = &definitions()[key];
    let mut emit = |s: &str, p: &str, o: &str| {
        let tuple = terms(&[s, p, o]);
        facts.insert("ontology_view", tuple.clone());
        for (id, _) in &claim.witnesses {
            let mut proof = tuple.clone();
            proof.push(Term::Const(*id));
            facts.insert("ontology_view_support", proof);
        }
    };
    emit(&claim.subject, key, &claim.object);
    if let Some(inv) = &d.inverse {
        emit(&claim.object, inv, &claim.subject);
    }
}

// Only requested descriptive closure is evaluated. No arbitrary user labels
// become executable rules. Preserve the direct evidence in ontology_view.
pub(crate) fn closure(facts: &mut FactSet) -> anyhow::Result<()> {
    let mut input = FactSet::new();
    let direct = facts
        .get("ontology_view")
        .into_iter()
        .flatten()
        .map(Vec::as_slice);
    let edges = facts
        .get("ontology_edge")
        .into_iter()
        .flatten()
        .filter_map(|row| match row.as_slice() {
            [_, _, _, Term::ConstFloat(weight)] if weight.0 == 1.0 => Some(&row[..3]),
            _ => None,
        });
    for tuple in direct.chain(edges) {
        let [a, Term::ConstStr(p), b] = tuple else {
            continue;
        };
        let Some(d) = definitions().get(p) else {
            continue;
        };
        if a == b {
            continue;
        }
        if d.transitive {
            input.insert("ontology_step", tuple.to_vec());
        }
        if let Some(parent) = &d.implies {
            input.insert(
                "ontology_step",
                vec![a.clone(), Term::ConstStr(parent.clone()), b.clone()],
            );
        }
    }
    if input.get("ontology_step").is_none() {
        return Ok(());
    }
    let rules = [
        "ontology_closure(A,P,B) :- ontology_step(A,P,B).",
        "ontology_closure(A,P,C) :- ontology_closure(A,P,B), ontology_step(B,P,C), A != C.",
    ]
    .map(datalog::parse_rule)
    .into_iter()
    .collect::<anyhow::Result<Vec<_>>>()?;
    let (result, _, status) =
        datalog::evaluate_checked(&rules, &input, 64, 16000, jiff::Timestamp::now())?;
    anyhow::ensure!(status.is_settled(), "incomplete relationship closure");
    for row in result.get("ontology_closure").into_iter().flatten() {
        facts.insert("ontology_closure", row.clone());
    }
    Ok(())
}

pub(crate) fn edge(facts: &mut FactSet, e: &crate::types::TypedEdge) {
    let Some(key) = resolve(&e.edge_type) else {
        return;
    };
    if !(0.0..=1.0).contains(&e.weight)
        || ![e.src_id, e.dst_id]
            .iter()
            .all(|id| facts.contains("node", &[Term::Const(*id)]))
    {
        return;
    }
    let mut emit = |a: Uuid, p: &str, b: Uuid| {
        facts.insert(
            "ontology_edge",
            vec![
                Term::Const(a),
                Term::ConstStr(p.into()),
                Term::Const(b),
                Term::ConstFloat(ordered_float::OrderedFloat(e.weight)),
            ],
        );
    };
    emit(e.src_id, key, e.dst_id);
    if let Some(inv) = &definitions()[key].inverse {
        emit(e.dst_id, inv, e.src_id);
    }
}
