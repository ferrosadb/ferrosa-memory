//! Discover descriptive relationships as source-scoped proposals.
//! Never compile imported labels into rules or create edges from untrusted keys.
use crate::entity_extraction::EntityProposal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Profile {
    pub predicate_aliases: BTreeMap<String, Vec<crate::ontology_reasoning::Alias>>,
    pub noun_aliases: BTreeMap<String, String>,
    pub named_entities: BTreeMap<String, String>,
    pub forms: BTreeMap<String, Vec<String>>,
    pub senses: BTreeMap<String, Vec<Value>>,
    pub links: BTreeMap<String, Vec<Value>>,
    pub sources: BTreeMap<String, String>,
}

const MAX_ROWS: usize = 16;

impl Profile {
    /// Longest capitalized name at each position in the local gazetteer.
    pub fn names(&self, text: &str, limit: usize) -> Vec<(String, String)> {
        if self.named_entities.is_empty() {
            return vec![];
        }
        let mut result = Vec::new();
        for phrase in text.split(['.', ',', ';', '!', '?', '\n']) {
            let words: Vec<_> = phrase.split_whitespace().collect();
            let mut i = 0;
            while i < words.len() && result.len() < limit {
                if words[i].starts_with(char::is_uppercase) {
                    let matched = (1..=5.min(words.len() - i)).rev().find_map(|n| {
                        let name = words[i..i + n].join(" ");
                        self.named_entities
                            .get(&name.to_lowercase())
                            .map(|kind| (n, name, kind.clone()))
                    });
                    if let Some((n, name, kind)) = matched {
                        result.push((name, kind));
                        i += n;
                        continue;
                    }
                }
                i += 1;
            }
        }
        result
    }

    /// Inspect the same candidate set as the Dream and standalone workers.
    pub fn discover(&self, text: &str) -> Vec<Value> {
        let mut rows = Vec::new();
        let parsed = serde_json::from_str::<Value>(text).ok();
        let record = parsed.as_ref().and_then(Value::as_object);
        if let Some(map) = record.filter(|m| m.contains_key("@id")) {
            self.properties(map, &mut rows);
            return rows;
        }
        let content = record
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
            .unwrap_or(text);
        let speaker = record
            .and_then(|m| m.get("speaker"))
            .and_then(Value::as_str);
        for sentence in content.split_inclusive(['.', '!', '?', '\n']) {
            if rows.len() == MAX_ROWS {
                break;
            }
            let sentence = sentence.trim();
            if let Some(row) =
                speaker.and_then(|s| crate::ontology_reasoning::registry::role(sentence, s))
            {
                rows.push(row);
            } else if let Some(row) = self.clause(sentence, speaker) {
                rows.push(row);
            }
        }
        rows
    }

    fn properties(&self, map: &serde_json::Map<String, Value>, rows: &mut Vec<Value>) {
        let Some(subject) = map["@id"].as_str().filter(|id| !id.trim().is_empty()) else {
            return;
        };
        static TERMS: std::sync::LazyLock<Vec<crate::rule_palette::VocabularyTerm>> =
            std::sync::LazyLock::new(crate::rule_palette::vocabulary);
        let terms = &*TERMS;
        for (key, value) in map {
            if key.starts_with('@') && key != "@type" {
                continue;
            }
            let expanded = map
                .get("@context")
                .and_then(Value::as_str)
                .and_then(|base| {
                    matches!(
                        base.trim_end_matches('/'),
                        "https://schema.org" | "http://schema.org"
                    )
                    .then(|| format!("schema:{key}"))
                });
            let key = expanded
                .as_ref()
                .filter(|s| crate::ontology_reasoning::registry::resolve(s).is_some())
                .unwrap_or(key);
            let predicate = terms
                .iter()
                .find(|term| {
                    term.kind != "class"
                        && (term.label.eq_ignore_ascii_case(key)
                            || term.id == *key
                            || term.alt_labels.iter().any(|s| s.eq_ignore_ascii_case(key)))
                })
                .map_or(key.as_str(), |term| term.id.as_str());
            for item in value
                .as_array()
                .map_or(std::slice::from_ref(value), Vec::as_slice)
            {
                if rows.len() == MAX_ROWS {
                    return;
                }
                let object = item
                    .get("@id")
                    .or_else(|| item.get("@value"))
                    .unwrap_or(item);
                if object.is_null() || object.is_object() || object.is_array() {
                    continue;
                }
                let mut row = json!({"subject":subject,"predicate":predicate,"object":object,"surface":key,"method":"record"});
                if let Some(domain) = map.get("@type") {
                    row["observed_domain"] = domain.clone()
                }
                if let Some(range) = item.get("@type") {
                    row["observed_range"] = range.clone()
                }
                if let Some(label) = object.as_str() {
                    self.ground(&mut row, label);
                }
                rows.push(row)
            }
        }
    }

    // Deliberately narrow English SVO candidate generator. Reject ambiguous
    // boundaries, questions, denial, modal and compound clauses. No guessing
    // a sense from a spelling or asserting a probability from an edge weight.
    fn clause(&self, text: &str, speaker: Option<&str>) -> Option<Value> {
        if text.contains(['“', '”']) || text.ends_with('?') || text.contains([',', ';', ':', '"'])
        {
            return None;
        }
        let words: Vec<_> = text
            .trim_end_matches(['.', '!'])
            .split_whitespace()
            .take(19)
            .collect();
        if !(3..=18).contains(&words.len()) {
            return None;
        }
        let lower: Vec<_> = words.iter().map(|s| s.to_lowercase()).collect();
        if lower.iter().any(|s| {
            matches!(
                s.as_str(),
                "never"
                    | "not"
                    | "no"
                    | "if"
                    | "may"
                    | "might"
                    | "can"
                    | "could"
                    | "would"
                    | "should"
                    | "will"
                    | "and"
                    | "or"
                    | "but"
                    | "without"
                    | "cannot"
            ) || s.ends_with("n't")
                || s.ends_with("n’t")
                || s.ends_with("’ll")
                || s.ends_with("'ll")
        }) {
            return None;
        }
        let mut matches = lower
            .iter()
            .enumerate()
            .skip(1)
            .take(words.len() - 2)
            // A word following an article is part of a noun phrase, even
            // when the same spelling also names a WordNet verb.
            .filter(|(i, _)| !matches!(lower[i - 1].as_str(), "a" | "an" | "the"))
            .filter_map(|(i, w)| self.forms.get(w).map(|roots| (i, roots)));
        let (index, roots) = matches.next()?;
        if matches.next().is_some() || roots.len() != 1 {
            return None;
        }
        // "I am happy to give advice" states a
        // willingness, not that advice was given.
        if lower[index - 1] == "to" {
            return None;
        }
        let predicate = &roots[0];
        if index + 2 == words.len()
            && self.senses.get(&lower[index + 1]).is_some_and(|senses| {
                !senses.is_empty()
                    && senses
                        .iter()
                        .all(|s| s["id"].as_str().is_some_and(|id| id.starts_with("wn30:r:")))
            })
        {
            // An adverb alone modifies the verb and supplies no object.
            return None;
        }
        let mut subject = words[..index].join(" ");
        if subject.eq_ignore_ascii_case("I") {
            subject = speaker?.to_string()
        }
        let object = words[index + 1..].join(" ");
        let mut row = json!({"subject":subject,"predicate":predicate,"object":object,
            "surface":words[index],"method":"lexical","evidence":text});
        self.annotate(&mut row, predicate, &object);
        Some(row)
    }

    fn annotate(&self, row: &mut Value, predicate: &str, object: &str) {
        if let Some(senses) = self.senses.get(predicate) {
            row["senses"] = json!(
                senses
                    .iter()
                    .filter(|s| s["id"].as_str().is_some_and(|id| id.starts_with("wn30:v:")))
                    .take(8)
                    .collect::<Vec<_>>()
            );
        }
        self.ground(row, object);
    }

    fn ground(&self, row: &mut Value, object: &str) {
        let normalized = object.to_lowercase();
        let term = normalized
            .split_once(' ')
            .filter(|(s, _)| matches!(*s, "a" | "an" | "the"))
            .map_or(normalized.as_str(), |(_, t)| t);
        if let Some(links) = self.links.get(term) {
            row["object_links"] = json!(links.iter().take(8).collect::<Vec<_>>());
        }
        if let Some(senses) = self.senses.get(term) {
            row["object_senses"] = json!(senses.iter().take(8).collect::<Vec<_>>());
        }
    }

    pub(crate) fn proposal(
        &self,
        source: &crate::types::EntityEntry,
        hash: &str,
    ) -> Option<EntityProposal> {
        let rows = self.discover(&source.context_snippet);
        if rows.is_empty() {
            return None;
        }
        Some(EntityProposal {
            name: format!(
                "ontology observations {} {}",
                source.session_id, source.entity_id
            ),
            entity_type: "ontology_proposal".into(),
            properties: json!({"candidates":rows,"sources":self.sources,"status":"proposed","source_hash":hash}),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn vocabulary_drives_unrelated_domains_and_preserves_alternatives() {
        let p = json!({"forms":{"pollinates":["pollinate"]},"senses":{"pollinate":[{"id":"wn30:v:1"},{"id":"wn30:v:2"}]},"links":{"orchids":[{"relation":"/r/RelatedTo","target":"/c/en/flower"}]}});
        let profile: Profile = serde_json::from_value(p.clone()).unwrap();
        let rows = profile.discover("Bees pollinateS orchids.");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["predicate"], "pollinate");
        assert_eq!(rows[0]["object"], "orchids");
        assert_eq!(rows[0]["senses"], p["senses"]["pollinate"]);
        assert_eq!(rows[0]["object_links"], p["links"]["orchids"]);
        assert!(
            profile
                .discover("Bees never pollinateS orchids.")
                .is_empty()
        );
        assert!(profile.discover("Bees pollinateS orchids?").is_empty());
    }

    #[test]
    fn rejects_adverb_objects_and_handles_speaker_and_negation() {
        let profile:Profile=serde_json::from_value(json!({"forms":{"grew":["grow"],"grow":["grow"]},"senses":{"rapidly":[{"id":"wn30:r:1"}]}})).unwrap();
        assert!(profile.discover("Crystals grew rapidly.").is_empty());
        assert!(profile.discover("I do not grow corn.").is_empty());
        let rows = profile.discover(r#"{"speaker":"Rae","content":"I grow corn."}"#);
        assert_eq!(rows[0]["subject"], "Rae");
        assert_eq!(rows[0]["predicate"], "grow");
    }

    #[test]
    fn an_infinitive_is_not_an_observed_action() {
        let profile: Profile =
            serde_json::from_value(json!({"forms":{"give":["give"],"gave":["give"]}})).unwrap();
        for text in [
            "I am happy to give advice.",
            "Ada is ready to give a lecture.",
        ] {
            assert!(profile.discover(text).is_empty(), "{text}");
        }
        assert_eq!(profile.discover("Ada gave advice.")[0]["predicate"], "give");
    }

    /// A profile holds dictionaries. It never carries weights to run here.
    #[test]
    fn a_profile_with_model_weights_is_refused() {
        let weights = r#"{"learned":{"pos":{"1":[0]},"arcs":{}}}"#;
        assert!(serde_json::from_str::<Profile>(weights).is_err());
    }

    #[test]
    fn open_metadata_predicates_coexist_with_dublin_core() {
        let rows = Profile::default()
            .discover(r#"{"@id":"plate:73","creator":"River","lab:annealsAt":"380 K"}"#);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|r| r["subject"] == "plate:73"
            && r["predicate"] == "dcterms:creator"
            && r["object"] == "River"));
        assert!(
            rows.iter()
                .any(|r| r["predicate"] == "lab:annealsAt" && r["object"] == "380 K")
        );
    }
}
