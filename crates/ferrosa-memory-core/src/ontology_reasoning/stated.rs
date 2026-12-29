//! Relationships that the extraction server read from the grammar of a turn.
//!
//! A server can have a relation tagger next to its model and mark what the
//! tagger found. Dream then treats a statement such as "I own a bike" like one
//! that its own sentence rules found: a claim with the sentence as evidence,
//! which a denial in another turn takes back. Relations without that mark come
//! from a model and stay retrieval hints.
use super::*;
use anyhow::Result;
use planner::extraction::{ACTION, ACTION_ROLES};

/// The `source` of a relation read from the grammar of a sentence.
const TAGGER: &str = "tagger";
/// Most statements kept from one turn.
const MAX_ROWS: usize = 16;

/// What the turn in `entry` states, as rows like those of
/// [`Profile::discover`]. Empty for a server without a tagger.
pub(super) async fn read(p: &Profile, entry: &EntityEntry) -> Result<Vec<Value>> {
    let Some((speaker, body)) = structure::dialogue(entry) else {
        return Ok(Vec::new());
    };
    let text = format!("{speaker}: {body}");
    let reply = planner::extraction::roles(&text).await?;
    Ok(rows(p, &speaker, &text, &reply))
}

fn rows(p: &Profile, speaker: &str, text: &str, reply: &Value) -> Vec<Value> {
    let mut slots = BTreeMap::<u64, [Vec<(usize, &str)>; 3]>::new();
    for span in reply["spans"].as_array().into_iter().flatten() {
        if span[0] != ACTION || span[7] != TAGGER {
            continue;
        }
        let role = ACTION_ROLES.iter().position(|role| span[2] == *role);
        let (Some(role), Some(slot), Some(words), Some(start)) =
            (role, span[1].as_u64(), span[3].as_str(), span[5].as_u64())
        else {
            continue;
        };
        slots.entry(slot).or_default()[role].push((start as usize, words));
    }
    let mut rows: Vec<_> = slots
        .into_values()
        .filter_map(|roles| {
            let [[subject], [verb], [object]] = roles.each_ref().map(Vec::as_slice) else {
                return None;
            };
            let own = matches!(subject.1, "I" | "i");
            Some(serde_json::json!({
                "subject": if own { speaker } else { subject.1 },
                "predicate": predicate(p, verb.1),
                "object": object.1,
                "surface": verb.1,
                "method": "stated",
                "evidence": sentence(text, speaker, verb.0),
            }))
        })
        .collect();
    rows.truncate(MAX_ROWS);
    rows
}

/// The verb in its base form, if the ontology knows exactly one, with the
/// particles that follow it: "signed  up for" gives "sign up for".
fn predicate(p: &Profile, verb: &str) -> String {
    let verb = norm(verb);
    let (first, particles) = verb.split_once(' ').unwrap_or((&verb, ""));
    let first = match p.forms.get(first).map(Vec::as_slice) {
        Some([base]) => base,
        _ => first,
    };
    format!("{first} {particles}").trim_end().to_owned()
}

/// The sentence around the byte at `at`, without the speaker in front.
fn sentence<'a>(text: &'a str, speaker: &str, at: usize) -> &'a str {
    let ends = |c: char| matches!(c, '.' | '!' | '?' | '\n');
    let (before, after) = text.split_at(at);
    let start = before.rfind(ends).map_or(0, |i| i + 1);
    let end = at + after.find(ends).map_or(after.len(), |i| i + 1);
    let found = text[start..end].trim();
    let spoken = found.strip_prefix(speaker).filter(|_| start == 0);
    spoken
        .and_then(|rest| rest.strip_prefix(':'))
        .map_or(found, str::trim_start)
}

/// Add what is stated to the rows of the sentence rules. The tagger reads a
/// sentence better than the word patterns do, so its reading replaces theirs.
/// A family role, as in "Bob is my father", says more than its verb.
pub(super) fn merge(rows: &mut Vec<Value>, stated: Vec<Value>) {
    let same = |a: &Value, b: &Value| a["evidence"].is_string() && a["evidence"] == b["evidence"];
    let mut stated = stated;
    stated.retain(|s| {
        !rows
            .iter()
            .any(|row| row["method"] == "explicit_role" && same(row, s))
    });
    rows.retain(|row| row["method"] != "lexical" || !stated.iter().any(|s| same(row, s)));
    rows.append(&mut stated);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The reply for `text` with each of `actions` in a slot of its own.
    fn reply(text: &str, actions: &[[&str; 3]], source: Option<&str>) -> Value {
        let mut spans = Vec::new();
        for (slot, words) in actions.iter().enumerate() {
            for (role, words) in ACTION_ROLES.iter().zip(words) {
                let at = text.find(words).unwrap();
                let mut span = vec![json!(ACTION), json!(slot), json!(role), json!(words)];
                span.extend([json!(1.0), json!(at), json!(at + words.len())]);
                span.extend(source.map(Value::from));
                spans.push(Value::Array(span));
            }
        }
        json!({ "spans": spans })
    }

    fn profile() -> Profile {
        let forms = json!({"forms":{"signed":["sign"],"saw":["see","saw"]}});
        serde_json::from_value(forms).unwrap()
    }

    #[test]
    fn a_statement_keeps_its_speaker_sentence_and_base_form() {
        let text = "Ana: Hello! I signed  up for a class. Bob saw the lake.";
        let actions = [
            ["I", "signed  up for", "a class"],
            ["Bob", "saw", "the lake"],
        ];
        let found = rows(
            &profile(),
            "Ana",
            text,
            &reply(text, &actions, Some(TAGGER)),
        );
        let short: Vec<_> = found
            .iter()
            .map(|r| {
                [&r["subject"], &r["predicate"], &r["object"], &r["evidence"]]
                    .map(|v| v.as_str().unwrap())
            })
            .collect();
        assert_eq!(
            short,
            [
                ["Ana", "sign up for", "a class", "I signed  up for a class."],
                // Two base forms: keep the word of the text.
                ["Bob", "saw", "the lake", "Bob saw the lake."],
            ]
        );
        let first = "Ana: I signed a card.";
        let found = rows(
            &profile(),
            "Ana",
            first,
            &reply(first, &[["I", "signed", "a card"]], Some(TAGGER)),
        );
        assert_eq!(found[0]["evidence"], "I signed a card.");
    }

    /// A server that names no source, or names its model, states nothing.
    #[test]
    fn only_a_tagger_states_something() {
        let text = "Ana: I signed a card.";
        let action = [["I", "signed", "a card"]];
        for source in [None, Some("gliner")] {
            let reply = reply(text, &action, source);
            assert!(rows(&profile(), "Ana", text, &reply).is_empty());
        }
        let mut partial = reply(text, &action, Some(TAGGER));
        partial["spans"].as_array_mut().unwrap().pop();
        assert!(rows(&profile(), "Ana", text, &partial).is_empty());
    }

    #[test]
    fn a_stated_sentence_replaces_a_word_pattern_but_not_a_family_role() {
        let row = |method: &str, evidence: &str| json!({"method":method,"evidence":evidence});
        let mut found = vec![
            row("explicit_role", "Bob is my father."),
            row("lexical", "Bees feed birds."),
            row("lexical", "Ana feeds bees."),
            json!({"method":"record"}),
        ];
        let stated = vec![
            row("stated", "Bob is my father."),
            row("stated", "Bees feed birds."),
        ];
        merge(&mut found, stated);
        let methods: Vec<_> = found
            .iter()
            .map(|r| r["method"].as_str().unwrap())
            .collect();
        assert_eq!(methods, ["explicit_role", "lexical", "record", "stated"]);
        assert_eq!(found[1]["evidence"], "Ana feeds bees.");
    }
}
