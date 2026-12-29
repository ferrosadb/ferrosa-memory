//! Opt-in routing for grounded session searches. No answer keys or user history.
use serde_json::{Value, json};
pub(crate) const INFERENCE: &str = "For a question explicitly asking for a prediction, likelihood, or inference, give the best supported conclusion and one short reason from the dialogue. Use common knowledge only to connect observations. Weigh contrary evidence and corrections. Never invent a personal fact. If the evidence cannot distinguish the alternatives, say so. For factual questions keep the original grounding and abstention rules.";
#[derive(Default)]
pub(super) struct Route {
    pub fast: bool,
    pub deep: bool,
    pub inference: bool,
    pub decision: Value,
}
fn inference(q: &str) -> bool {
    q.split(|c: char| !c.is_alphanumeric()).any(|s| {
        matches!(
            s,
            "might"
                | "would"
                | "likely"
                | "unlikely"
                | "probably"
                | "could"
                | "infer"
                | "possibly"
                | "suspect"
        )
    })
}
fn complex(q: &str) -> bool {
    inference(q)
        || q.split_whitespace().any(|s| {
            matches!(
                s,
                "why"
                    | "compare"
                    | "between"
                    | "before"
                    | "after"
                    | "all"
                    | "both"
                    | "summarize"
                    | "explain"
                    | "changed"
                    | "since"
            )
        })
}
/// `auto` reads the question's own words: comparisons, causes, time order and
/// inference go to the deep route, everything else to the fast one.
pub(super) fn choose(mode: &str, query: &str) -> Route {
    let lower = query.to_lowercase();
    let needs = complex(&lower);
    let deep = mode == "system2" || (mode == "auto" && needs);
    let fast = mode == "system1" || (mode == "auto" && !deep);
    Route {
        fast,
        deep,
        inference: deep && inference(&lower),
        decision: json!({"requested":mode,"selected":if deep{"system2"}else{"system1"},"complex_cue":needs}),
    }
}
pub(super) fn groups(packet: &Value) -> Value {
    let mut observations = Vec::new();
    let mut counter = Vec::new();
    if let Some(rows) = packet["results"].as_array() {
        for r in rows {
            let Some(id) = r["id"].as_str() else { continue };
            let lower = r["text"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .replace('’', "'");
            if lower
                .split(|c: char| !c.is_alphanumeric() && c != '\'')
                .any(|s| {
                    s.ends_with("n't")
                        || matches!(
                            s,
                            "never"
                                | "not"
                                | "instead"
                                | "however"
                                | "actually"
                                | "except"
                                | "but"
                                | "stopped"
                                | "correction"
                        )
                })
            {
                counter.push(id)
            } else {
                observations.push(id)
            }
        }
    }
    json!({"observations":observations,"possible_qualifiers":counter})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nap_groups_do_not_assert_contradiction() {
        let g = groups(
            &json!({"results":[{"id":"a","text":"I enjoy this."},{"id":"b","text":"Actually, I don’t anymore."}]}),
        );
        assert_eq!(g["possible_qualifiers"], json!(["b"]));
        assert_eq!(g["observations"], json!(["a"]));
    }

    #[test]
    fn nap_explicit_routes() {
        assert!(choose("system1", "Would they?").fast);
        assert!(choose("system2", "Would they?").inference);
        assert!(!choose("system2", "Who attended?").inference);
        assert!(complex("compare these"));
    }
}
