//! What the model found, turned into entities and relations.
use crate::engine::ENTITIES;
use model_http::Failure;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// A relation to look for and the names of its roles.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Relation {
    pub name: String,
    pub roles: Vec<String>,
}

/// One span as an engine reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct Mention {
    /// [`ENTITIES`] or the name of a relation.
    pub task: String,
    /// The entity label or the relation role.
    pub field: String,
    /// Which instance of the relation this belongs to. GLiNER2.5 does not
    /// tell instances apart and has only 0.
    pub slot: usize,
    pub text: String,
    pub score: f32,
    /// UTF-8 byte offsets, end excluded.
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Entity {
    pub label: String,
    pub text: String,
    pub score: f64,
    pub start: usize,
    pub end: usize,
}

/// What found a relation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Gliner,
    /// [`crate::tagger`], which gives every relation the score 1.
    Tagger,
}

/// The span that fills one role of one relation.
#[derive(Debug, PartialEq, Serialize)]
pub struct Filler {
    pub name: String,
    pub slot: usize,
    pub role: String,
    pub text: String,
    pub score: f64,
    pub start: usize,
    pub end: usize,
    pub source: Source,
}

/// A stretch of the text, as UTF-8 byte offsets, end excluded.
#[derive(Debug, PartialEq, Serialize)]
pub struct Range {
    pub start: usize,
    pub end: usize,
}

/// Split the mentions into entities and complete relations.
///
/// # Errors
///
/// A span does not match the text at its offsets, or its score is not a
/// probability. Either means the model went wrong, and the reply would be too.
pub fn sort(
    text: &str,
    relations: &[Relation],
    mentions: Vec<Mention>,
) -> Result<(Vec<Entity>, Vec<Filler>), Failure> {
    for m in &mentions {
        if text.get(m.start..m.end) != Some(m.text.as_str()) {
            let detail = format!("{}..{} is not the span it reports", m.start, m.end);
            return Err(Failure::model("GLiNER returned a misplaced span", detail));
        }
        if !(0.0..=1.0).contains(&m.score) {
            let detail = format!("the score is {}", m.score);
            return Err(Failure::model("GLiNER returned a bad score", detail));
        }
    }
    let mut fillers = Vec::new();
    for relation in relations {
        fillers.extend(complete(relation, &mentions));
    }
    let entities = mentions.into_iter().filter(|m| m.task == ENTITIES);
    let entities = entities.map(|m| Entity {
        label: m.field,
        text: m.text,
        score: m.score.into(),
        start: m.start,
        end: m.end,
    });
    Ok((entities.collect(), fillers))
}

/// The instances of `relation` that leave no doubt about who fills which role.
///
/// The model scores each role on its own. With two heads and two tails it does
/// not say which belong together, so nothing is returned rather than a guess.
/// An instance also needs every role, and a different span for each.
fn complete(relation: &Relation, mentions: &[Mention]) -> Vec<Filler> {
    let found: Vec<_> = mentions
        .iter()
        .filter(|m| m.task == relation.name)
        .collect();
    let slots: BTreeSet<_> = found.iter().map(|m| m.slot).collect();
    let mut fillers = Vec::new();
    for slot in slots {
        let group: Vec<_> = found.iter().filter(|m| m.slot == slot).collect();
        let once = |role: &String| group.iter().filter(|m| m.field == *role).count() == 1;
        let spans: BTreeSet<_> = group.iter().map(|m| (m.start, m.end)).collect();
        let unambiguous = group.len() == relation.roles.len() && relation.roles.iter().all(once);
        if !unambiguous || spans.len() != group.len() {
            continue;
        }
        fillers.extend(group.into_iter().map(|m| Filler {
            name: relation.name.clone(),
            slot,
            role: m.field.clone(),
            text: m.text.clone(),
            score: m.score.into(),
            start: m.start,
            end: m.end,
            source: Source::Gliner,
        }));
    }
    fillers
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relation(roles: &[&str]) -> Relation {
        Relation {
            name: "works_for".into(),
            roles: roles.iter().map(|r| (*r).to_owned()).collect(),
        }
    }

    fn mention(text: &str, task: &str, field: &str, name: &str, slot: usize) -> Mention {
        let start = text.find(name).unwrap();
        Mention {
            task: task.into(),
            field: field.into(),
            slot,
            text: name.into(),
            score: 0.95,
            start,
            end: start + name.len(),
        }
    }

    fn fillers(text: &str, roles: &[&str], found: &[(&str, &str, usize)]) -> Vec<Filler> {
        let mentions = found
            .iter()
            .map(|(field, name, slot)| mention(text, "works_for", field, name, *slot))
            .collect();
        sort(text, &[relation(roles)], mentions).unwrap().1
    }

    const PAIR: &[&str] = &["head", "tail"];
    const TWO: &str = "Kim works for Ray. Sam works for Pat.";

    #[test]
    fn offsets_are_half_open_utf8_bytes() {
        let text = "Zoë works for Café.";
        let out = fillers(text, PAIR, &[("head", "Zoë", 0), ("tail", "Café", 0)]);
        assert_eq!((out[0].start, out[0].end), (0, 4));
        assert_eq!((out[1].start, out[1].end), (15, 20));
    }

    #[test]
    fn a_span_that_is_not_in_the_text_is_an_error() {
        let text = "Zoë works for Café.";
        let head = mention(text, "works_for", "head", "Zoë", 0);
        let shifted = |end| Mention {
            end,
            ..head.clone()
        };
        for end in [3, 5, 99] {
            let error = sort(text, &[relation(PAIR)], vec![shifted(end)]).unwrap_err();
            assert!(error.message().contains("misplaced"), "{end}");
        }
    }

    #[test]
    fn a_score_that_is_not_a_probability_is_an_error() {
        let text = "Kim";
        for score in [f32::NAN, f32::INFINITY, -0.1, 1.1] {
            let mut entity = mention(text, ENTITIES, "person", "Kim", 0);
            entity.score = score;
            let error = sort(text, &[], vec![entity]).unwrap_err();
            assert!(error.message().contains("bad score"), "{score}");
        }
    }

    #[test]
    fn ambiguous_reflexive_and_partial_bindings_make_no_relation() {
        let ambiguous = [
            ("head", "Kim", 0),
            ("tail", "Ray", 0),
            ("head", "Sam", 0),
            ("tail", "Pat", 0),
        ];
        assert!(fillers(TWO, PAIR, &ambiguous).is_empty());
        assert!(fillers(TWO, PAIR, &ambiguous[..3]).is_empty());
        assert!(fillers(TWO, PAIR, &ambiguous[..1]).is_empty());
        let reflexive = [("head", "Kim", 0), ("tail", "Kim", 0)];
        assert!(fillers(TWO, PAIR, &reflexive).is_empty());
    }

    #[test]
    fn numbered_instances_are_kept_apart() {
        let found = [
            ("head", "Kim", 0),
            ("tail", "Ray", 0),
            ("head", "Sam", 1),
            ("tail", "Pat", 1),
            ("head", "Kim", 2),
        ];
        let out = fillers(TWO, PAIR, &found);
        let names: Vec<_> = out.iter().map(|f| (f.slot, f.text.as_str())).collect();
        assert_eq!(names, [(0, "Kim"), (0, "Ray"), (1, "Sam"), (1, "Pat")]);
    }

    #[test]
    fn any_number_of_roles_works() {
        let roles = ["who", "verb", "object"];
        let found = [
            ("who", "Kim", 0),
            ("verb", "works", 0),
            ("object", "Ray", 0),
        ];
        assert_eq!(fillers(TWO, &roles, &found).len(), 3);
        assert!(fillers(TWO, &roles, &found[..2]).is_empty());
        assert_eq!(fillers(TWO, &["who"], &found[..1]).len(), 1);
    }

    #[test]
    fn entities_are_separate_and_keep_the_exact_score() {
        let mentions = vec![
            mention(TWO, ENTITIES, "person", "Kim", 0),
            mention(TWO, "works_for", "head", "Kim", 0),
        ];
        let (entities, fillers) = sort(TWO, &[relation(PAIR)], mentions).unwrap();
        assert!(fillers.is_empty());
        assert_eq!(entities.len(), 1);
        assert_eq!(entities[0].label, "person");
        assert_eq!(entities[0].score, f64::from(0.95_f32));
    }
}
