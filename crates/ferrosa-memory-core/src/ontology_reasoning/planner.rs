//! Fixed Datalog templates over source-grounded facts. Lexical matches
//! nominate evidence. They never create asserted relations.
use super::*;
use serde_json::json;
mod chronology;
pub(super) mod extraction;
mod lexicon;
mod navigation;
pub(crate) mod packet;
pub(super) mod paths;
pub(crate) mod reader;
pub(crate) use packet::{live, respond};

#[derive(Default, Serialize)]
pub(crate) struct Plan {
    #[serde(skip)]
    question: String,
    pub(crate) hops: usize,
    pub(crate) adaptive: bool,
    #[serde(skip)]
    pub(crate) answering: bool,
    /// The hits are in the reranker's order.
    #[serde(skip)]
    pub(crate) ranked: bool,
    #[serde(skip)]
    pub(super) routes: Vec<Vec<Uuid>>,
    #[serde(skip)]
    matched: BTreeSet<Uuid>,
    intent: &'static str,
    spans: BTreeMap<String, BTreeSet<String>>,
    model: bool,
    dictionary: bool,
    words: BTreeSet<String>,
    lexicon: lexicon::Lexicon,
}

fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric()).filter(|s| {
        s.len() >= 3
            && !matches!(
                *s,
                "the"
                    | "who"
                    | "why"
                    | "what"
                    | "where"
                    | "which"
                    | "when"
                    | "how"
                    | "his"
                    | "her"
                    | "their"
                    | "has"
                    | "have"
                    | "does"
                    | "did"
                    | "had"
                    | "was"
                    | "were"
                    | "and"
                    | "for"
                    | "can"
                    | "all"
                    | "are"
                    | "that"
                    | "with"
                    | "from"
                    | "about"
                    | "this"
                    | "not"
                    | "any"
                    | "while"
                    | "done"
                    | "both"
                    | "during"
                    | "after"
                    | "before"
                    | "over"
                    | "each"
                    | "there"
                    | "other"
                    | "into"
                    | "some"
                    | "been"
                    | "than"
                    | "they"
                    | "she"
                    | "him"
                    | "through"
                    | "could"
                    | "would"
            )
    })
}
impl Plan {
    pub(crate) async fn build(q: &str) -> Self {
        // Without extracted spans the question is read by its words alone, and
        // `model: false` in the plan says so.
        let (spans, ok) = if crate::models::current().extractor.is_none() {
            (BTreeMap::new(), false)
        } else {
            match extraction::spans(q).await {
                Ok(spans) => (spans, true),
                Err(error) => {
                    tracing::warn!(%error, "question extraction failed; using its words");
                    (BTreeMap::new(), false)
                }
            }
        };
        let mut p = Self::parse(q, spans);
        p.model = ok;
        if let Some(root) = crate::settings::current().search.wordnet_dir.clone() {
            let words = p.words.clone();
            let read = tokio::task::spawn_blocking(move || lexicon::Lexicon::read(&root, &words));
            match read.await {
                Ok(Ok(lex)) => {
                    p.dictionary = true;
                    p.lexicon = lex;
                }
                Ok(Err(error)) => tracing::warn!(%error, "[search] wordnet_dir is unreadable"),
                Err(error) => tracing::warn!(%error, "reading [search] wordnet_dir failed"),
            }
        }
        p
    }
    fn parse(q: &str, spans: BTreeMap<String, BTreeSet<String>>) -> Self {
        let question = norm(q);
        let intent = match question.split_whitespace().next() {
            Some("where") => "locations",
            Some("when") => "time",
            Some("why") => "causes",
            Some("who") => "people",
            Some("how") if question.starts_with("how many ") => "count",
            _ if question.split_whitespace().any(|word| {
                matches!(
                    word,
                    "motivated"
                        | "triggered"
                        | "caused"
                        | "prompted"
                        | "drove"
                        | "led"
                        | "reason"
                        | "cause"
                )
            }) =>
            {
                "causes"
            }
            _ => "enumerate",
        };
        let mut words: BTreeSet<String> = tokens(&question).map(String::from).collect();
        for name in ["person", "organization", "date"]
            .iter()
            .filter_map(|k| spans.get(*k))
            .flatten()
        {
            for w in tokens(name) {
                words.remove(w);
            }
        }
        Self {
            question,
            spans,
            words,
            intent,
            ..Default::default()
        }
    }
    pub(crate) fn variants(&self) -> Vec<String> {
        let names = self.names().cloned().collect::<Vec<_>>().join(" ");
        let mut variants = vec![];
        for terms in [&self.lexicon.synonyms, &self.lexicon.antonyms] {
            if !terms.is_empty() {
                let terms = terms.iter().take(8).cloned().collect::<Vec<_>>().join(" ");
                variants.push(format!("{names} {terms}").trim().to_owned());
            }
        }
        variants
    }
    pub(crate) fn perspectives(&self) -> Vec<String> {
        let who = self.names().cloned().collect::<Vec<_>>().join(" ");
        let topic = self.words.iter().cloned().collect::<Vec<_>>().join(" ");
        let mut queries = Vec::new();
        if !who.is_empty() {
            queries.push(format!("{who} preferences interests experiences"));
        }
        if !topic.is_empty() {
            queries.push(topic.clone());
            queries.push(
                format!("{who} {topic} recent changes exceptions")
                    .trim()
                    .to_owned(),
            );
        }
        queries
    }
    fn names(&self) -> impl Iterator<Item = &String> {
        ["person", "organization"]
            .into_iter()
            .filter_map(|k| self.spans.get(k))
            .flatten()
    }
    fn anchored(&self, s: &str) -> bool {
        if self.names().next().is_some() {
            self.names().any(|x| x == s)
        } else {
            !s.is_empty() && mentions(&self.question, s)
        }
    }
    fn matches(&self, c: &Claim, terms: &BTreeSet<String>) -> bool {
        let words = terms.iter().map(String::as_str).collect();
        let predicate = c
            .predicate
            .strip_prefix("ev:proposal:")
            .unwrap_or(&c.predicate);
        (!predicate.starts_with("ev:")
            && (predicate_match(&words, predicate) || registry::query_match(&words, predicate)))
            || terms.iter().any(|w| mentions(&c.object, w))
    }
    // Only query-selected bindings become seeds. The final join keeps the
    // subject and witness variables shared across all conditions.
    fn prove(&self, claims: &[Claim]) -> anyhow::Result<FactSet> {
        let mut f = FactSet::new();
        project_edges(claims, &mut f);
        for c in claims {
            for name in [&c.subject, &c.object] {
                if self.anchored(name) {
                    f.insert("asked", terms(&[name]));
                }
            }
            if self.matches(c, &self.words) {
                f.insert("direct", c.tuple());
            }
            if self.matches(c, &self.lexicon.synonyms) {
                f.insert("similar", c.tuple());
            }
            if self.matches(c, &self.lexicon.antonyms) {
                f.insert("opposing", c.tuple());
            }
        }
        let rules = [
            "topic(S,P,O) :- asked(S), ontology_relation(S,P,O).",
            "topic(S,P,O) :- asked(O), ontology_relation(S,P,O).",
            "direct_hit(S,P,O,I) :- topic(S,P,O), direct(S,P,O), ontology_support(S,P,O,I).",
            "alias_hit(S,P,O,I) :- topic(S,P,O), similar(S,P,O), ontology_support(S,P,O,I).",
            "contrast(S,P,O,I) :- topic(S,P,O), opposing(S,P,O), ontology_support(S,P,O,I).",
        ]
        .into_iter()
        .map(datalog::parse_rule)
        .collect::<anyhow::Result<Vec<_>>>()?;
        let (result, _, status) =
            datalog::evaluate_checked(&rules, &f, 8, 16000, jiff::Timestamp::now())?;
        anyhow::ensure!(status.is_settled(), "incomplete evidence plan");
        Ok(result)
    }
    pub(super) fn order(&self, claims: &[Claim], base: Vec<usize>) -> Vec<usize> {
        let f = match self.prove(claims) {
            Ok(f) => f,
            Err(error) => {
                tracing::warn!(%error, claims = claims.len(), "evidence plan failed; keeping the search order");
                return base;
            }
        };
        let mut order = base;
        let mut seen = order.iter().copied().collect::<BTreeSet<_>>();
        let mut priority = vec![];
        for (i, c) in claims.iter().enumerate() {
            let mut tuple = c.tuple();
            let mut best = 4;
            for (id, _) in &c.witnesses {
                tuple.push(Term::Const(*id));
                if let Some(pos) = ["direct_hit", "alias_hit", "contrast"]
                    .iter()
                    .position(|k| f.contains(k, &tuple))
                {
                    best = best.min(pos);
                }
                tuple.pop();
            }
            if best < 4 && seen.insert(i) {
                order.push(i);
            }
            priority.push((best, std::cmp::Reverse(c.surprise)));
        }
        order.sort_by_key(|&i| priority[i]);
        order
    }
}
#[cfg(test)]
mod tests;
