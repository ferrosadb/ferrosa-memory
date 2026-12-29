//! Query-specific reader evidence. All additions are original turns from the
//! same snapshot, subject to the normal live witness check.
use super::*;
use crate::temporal::{evidence::Row, relative};
use regex::Regex;
use std::sync::LazyLock;

static LIST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)\b(all|both|several|multiple|different|various|list|how many|where has|where have|who has|who have|who did|(?:what|which) (?:\w+ ){0,2}\w{3,}s (?:has|have|did|does|do|is|are|was|were|can)\b)\b"
).unwrap()
});
static VISUAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)\b(photos?|photographs?|images?|pictures?|depicted|pictured|shown|illustrations?|snapshots?|(?:show|share|shared|post|posted|send|sent)\b.*\b(?:paintings?|drawings?|artwork)|(?:paintings?|drawings?|artwork)\b.*\b(?:show|share|shared|post|posted|send|sent))\b"
).unwrap()
});
static REPEAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)\b(recurr\w*|repeated\w*|regularly|habitual\w*|often|persistent\w*|every (?:day|week|month|year)|multiple times|again and again)\b"
).unwrap()
});
static SIGNAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)\b(again|weekly|daily|monthly|yearly|constantly|another time|twice|ritual|routine|habit)\b"
).unwrap()
});
// A bare "keep" may be encouragement, possession, or continuity. For a
// speaker-only association require an explicit frequency in at least one turn.
static FREQUENCY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)\b(weekly|daily|monthly|yearly|twice|repeatedly|every (?:day|week|month|year)|multiple times)\b"
).unwrap()
});
fn recurrence_cue(text: &str) -> bool {
    SIGNAL.is_match(text) || REPEAT.is_match(text)
}
static PLAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)\b(plan(?:ned|ning)?|schedul(?:e|ed|ing)|arrang(?:e|ed|ing)|let['’]s|going to|off to|shall|will|agreed to|decided to|booked)\b"
).unwrap()
});

pub(super) fn visual(query: &str) -> bool {
    VISUAL.is_match(query)
}
pub(super) fn scheduled(stamp: &str, text: &str) -> Option<String> {
    let mut dates = relative::expressions(text);
    let expr = dates.next()?;
    if dates.next().is_some() {
        return None;
    }
    let clause = text[..expr.start()].rsplit(['.', '!', '?', ';']).next()?;
    let lower = clause.to_lowercase();
    if lower.split_whitespace().any(|t| {
        matches!(
            t,
            "not" | "never" | "no" | "cancelled" | "canceled" | "unlikely"
        ) || t.ends_with("n't")
            || t.ends_with("n’t")
    }) || !PLAN.is_match(clause)
        || !matches!(
            expr.as_str().to_lowercase().split_whitespace().next()?,
            "next" | "tomorrow" | "on"
        )
    {
        return None;
    }
    let day = relative::source_day(stamp)?;
    let hint = relative::relative_date_hint(stamp, text)?;
    let (_, target) = hint.split_once(": ")?;
    Some(format!(
        " [Discussion date: {day}. Proposed timing, occurrence unconfirmed: {target}]"
    ))
}

fn terms(query: &str, corpus: &bridge::Corpus, n: usize) -> HashSet<String> {
    let mut terms = content_terms(query);
    let variants = terms
        .iter()
        .filter_map(|t| t.strip_suffix('s'))
        .filter(|t| t.len() >= 4 && !t.ends_with('s'))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    terms.extend(variants);
    terms.retain(|t| {
        corpus.weight(t, n) > 0.
            && !matches!(
                t.as_str(),
                "did"
                    | "has"
                    | "who"
                    | "how"
                    | "many"
                    | "all"
                    | "can"
                    | "kind"
                    | "kinds"
                    | "his"
                    | "her"
                    | "its"
                    | "was"
                    | "are"
                    | "and"
                    | "the"
                    | "for"
                    | "had"
                    | "both"
            )
    });
    terms
}

// Prefer a new dialogue to a second copy of an already represented statement.
// Keep the initial ranking unchanged and require independent topical overlap.
fn aggregate(
    s: &Snapshot,
    rows: &[Row<'_>],
    ranked: &[usize],
    query: &str,
    page: &mut Vec<usize>,
    limit: usize,
) {
    let corpus = s.corpus.get_or_init(|| bridge::Corpus::new(&s.features));
    let topic = terms(query, corpus, rows.len());
    if topic.is_empty() {
        return;
    }
    let relevant = |i: usize| {
        let f = &s.features[i];
        !rows[i].session.is_empty()
            && speaker::mentioned(query, &f.speaker)
            && !f.terms.is_disjoint(&topic)
            && !rows[i].text.trim_end().ends_with('?')
    };
    let key = |i: usize| (s.features[i].speaker.as_str(), rows[i].session);
    let mut sessions = HashSet::new();
    let mut seen = HashSet::new();
    for &i in page.iter().filter(|&&i| relevant(i)) {
        sessions.insert(key(i));
        seen.insert((key(i).0, rows[i].text.trim().to_lowercase()));
    }
    for &i in ranked {
        if page.len() >= limit {
            break;
        }
        if !relevant(i) || sessions.contains(&key(i)) {
            continue;
        }
        if seen.insert((key(i).0, rows[i].text.trim().to_lowercase())) {
            page.push(i);
            sessions.insert(key(i));
        }
    }
}

// Link recurrence cues by a distinctive term shared across separate
// dialogues from the same speaker. Retain one witness per term, not pairs
// of every turn. This is a search signal and never a frequency assertion.
fn recurring(s: &Snapshot, rows: &[Row<'_>], query: &str, page: &mut Vec<usize>, limit: usize) {
    let corpus = s.corpus.get_or_init(|| bridge::Corpus::new(&s.features));
    let topic = terms(query, corpus, rows.len());
    let mut first = HashMap::<(&str, &str), usize>::new();
    let mut best = None;
    for (i, row) in rows.iter().enumerate() {
        let f = &s.features[i];
        if row.session.is_empty()
            || !speaker::mentioned(query, &f.speaker)
            || !recurrence_cue(row.text)
        {
            continue;
        }
        for token in &f.terms {
            let weight = corpus.weight(token, rows.len());
            if token.len() < 4
                || weight < (2.0_f64).ln()
                || SIGNAL.is_match(token)
                || REPEAT.is_match(token)
            {
                continue;
            }
            let witness = first.entry((&f.speaker, token)).or_insert(i);
            let j = *witness;
            if row.id < rows[j].id {
                *witness = i;
            }
            if rows[j].session == row.session || rows[j].text.trim() == row.text.trim() {
                continue;
            }
            let topical = !f.terms.is_disjoint(&topic) || !s.features[j].terms.is_disjoint(&topic);
            if !topical && !FREQUENCY.is_match(row.text) && !FREQUENCY.is_match(rows[j].text) {
                continue;
            }
            // Use existing Nomic passages without another embedding call.
            // Similarity can reinforce a shared term, never establish a fact.
            let similarity = reinforcement(f, &s.features[j]);
            let key = (
                topical,
                (weight * (1. + similarity)).to_bits(),
                row.id,
                rows[j].id,
                i,
                j,
            );
            if best.is_none_or(|v| key > v) {
                best = Some(key);
            }
        }
    }
    if let Some((_, _, _, _, i, j)) = best {
        append_pair(page, [i, j], limit);
    }
}

fn append_pair(page: &mut Vec<usize>, pair: [usize; 2], limit: usize) {
    let needed = pair.iter().filter(|k| !page.contains(k)).count();
    if needed <= limit.saturating_sub(page.len()) {
        for k in pair {
            if !page.contains(&k) {
                page.push(k);
            }
        }
    }
}

fn reinforcement(f: &snapshot::Feature, other: &snapshot::Feature) -> f64 {
    f.vector
        .as_ref()
        .zip(other.vector.as_ref())
        .filter(|(a, b)| !a.is_empty() && a.len() == b.len())
        .map_or(0., |(a, b)| crate::context_segment::cosine(a, b).max(0.))
}

pub(super) fn extend(
    s: &Snapshot,
    rows: &[Row<'_>],
    ranked: &[usize],
    query: &str,
    page: &mut Vec<usize>,
    limit: usize,
    report: &mut Value,
) {
    if page.len() >= limit {
        return;
    }
    if on(TurnFeature::Recurrence) && REPEAT.is_match(query) {
        let n = page.len();
        recurring(s, rows, query, page, limit);
        report["recurrence_added"] = json!(page.len() - n);
    }
    if on(TurnFeature::Aggregate) && LIST.is_match(query) {
        let n = page.len();
        aggregate(s, rows, ranked, query, page, limit);
        report["aggregate_added"] = json!(page.len() - n);
    }
}

static MONTH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)\b(?:(\d{1,2})\s+)?(january|february|march|april|may|june|july|august|september|october|november|december)\b(?:,?\s+(\d{4}))?"
).unwrap()
});

fn date_matches(query: &str, stamp: &str) -> bool {
    let Some(c) = MONTH.captures(query) else {
        return true;
    };
    let Some(day) = relative::source_day(stamp) else {
        return false;
    };
    day.strftime("%B").to_string().eq_ignore_ascii_case(&c[2])
        && c.get(1).is_none_or(|v| v.as_str().parse() == Ok(day.day()))
        && c.get(3)
            .is_none_or(|v| v.as_str().parse() == Ok(day.year()))
}

#[derive(Default)]
pub(super) struct Guide<'a> {
    pub query: &'a str,
    pub visual: bool,
    pub scheduled: bool,
    pub aggregate: bool,
    pub named: bool,
    pub images: HashSet<Uuid>,
    pub plans: HashSet<Uuid>,
}
impl<'a> Guide<'a> {
    pub fn new(query: &'a str, s: &Snapshot, hits: &[SearchResult]) -> Self {
        let visual = on(TurnFeature::Visual) && (visual(query) || LIST.is_match(query));
        let scheduled = on(TurnFeature::Scheduled) && crate::temporal::evidence::time_query(query);
        let aggregate = on(TurnFeature::Aggregate) && LIST.is_match(query);
        let mut guide = Self {
            query,
            visual,
            scheduled,
            aggregate,
            ..Default::default()
        };
        if visual || scheduled {
            guide.focus(s, hits);
        }
        guide
    }

    // Use only the already verified page. Prefer the most specific topical
    // overlap, retaining ties with real evidence. With no lexical support
    // for a picture, fall back to the first eligible ranked caption.
    fn focus(&mut self, s: &Snapshot, hits: &[SearchResult]) {
        self.named = hits
            .iter()
            .filter_map(|h| s.feature(h.id))
            .any(|f| speaker::mentioned(self.query, &f.speaker));
        let corpus = s.corpus.get_or_init(|| bridge::Corpus::new(&s.features));
        let mut words = terms(self.query, corpus, s.features.len());
        words.retain(|term| {
            !VISUAL.is_match(term)
                && !matches!(
                    term.as_str(),
                    "share"
                        | "shared"
                        | "show"
                        | "shown"
                        | "plan"
                        | "planned"
                        | "decide"
                        | "next"
                        | "time"
                        | "date"
                        | "what"
                        | "month"
                        | "year"
                        | "day"
                        | "was"
                        | "week"
                        | "last"
                        | "taken"
                )
        });
        let mut picture_score = 0.;
        let explicit_picture = self.visual && visual(self.query);
        let mut plan_score = 0.;
        let (items, rows): (Vec<_>, Vec<_>) = hits
            .iter()
            .filter_map(|hit| {
                let f = s.feature(hit.id)?;
                let d = &f.dialogue;
                let score = words
                    .intersection(&f.terms)
                    .map(|w| (1_000_000. * corpus.weight(w, s.features.len())).round() as u64)
                    .sum::<u64>() as f64;
                Some((
                    (hit, f, score),
                    Row {
                        id: &f.id,
                        session: &d.session,
                        text: &d.text,
                        stamp: &d.stamp,
                        sequence: d.sequence,
                    },
                ))
            })
            .unzip();
        let near = crate::temporal::evidence::neighbors(&rows);
        for (i, &(hit, f, own)) in items.iter().enumerate() {
            if self.named && !speaker::mentioned(self.query, &f.speaker) {
                continue;
            }
            // A pronoun may refer to the preceding turn, e.g. "Let's do
            // that next month." Adjacency only influences relevance.
            let neighbor = near[i].iter().map(|&j| items[j].2).fold(0., f64::max);
            let score = own + neighbor * 0.5;
            let row = &rows[i];
            if self.caption(&f.speaker, row.stamp) {
                if explicit_picture && has_caption(hit, None) {
                    retain_best(&mut self.images, &mut picture_score, hit.id, score);
                } else if !explicit_picture && self.named && has_caption(hit, Some(&words)) {
                    // A list may include items visible only in an attached photo.
                    // Require a direct match in the original caption.
                    self.images.insert(hit.id);
                }
            }
            if self.scheduled && score > 0. && scheduled(row.stamp, row.text).is_some() {
                retain_best(&mut self.plans, &mut plan_score, hit.id, score);
            }
        }
    }
    pub fn caption(&self, person: &str, stamp: &str) -> bool {
        self.visual
            && (!self.named || speaker::mentioned(self.query, person))
            && date_matches(self.query, stamp)
    }
}

fn has_caption(hit: &SearchResult, topics: Option<&HashSet<String>>) -> bool {
    serde_json::from_str::<Value>(&hit.content)
        .ok()
        .is_some_and(|v| {
            v["blip_caption"].as_str().is_some_and(|c| {
                !c.trim().is_empty() && topics.is_none_or(|t| !content_terms(c).is_disjoint(t))
            })
        })
}
fn retain_best(set: &mut HashSet<Uuid>, best: &mut f64, id: Uuid, score: f64) {
    if score > *best {
        set.clear();
        *best = score;
    }
    if score == *best && (score > 0. || set.is_empty()) {
        set.insert(id);
    }
}

// Group distinct, topical statements by speaker. Mark the live witnesses
// themselves, so the original date, wording and attribution stay together.
pub(super) fn group(
    s: &Snapshot,
    query: &str,
    hits: &[SearchResult],
    lines: &mut [(String, String)],
) {
    let corpus = s.corpus.get_or_init(|| bridge::Corpus::new(&s.features));
    let topic = terms(query, corpus, s.features.len());
    let mut groups = HashMap::<&str, Vec<(usize, &str)>>::new();
    let mut seen = HashSet::new();
    for (i, hit) in hits.iter().enumerate() {
        let Some(f) = s.feature(hit.id) else {
            continue;
        };
        let d = &f.dialogue;
        if d.session.is_empty()
            || !speaker::mentioned(query, &f.speaker)
            || f.terms.is_disjoint(&topic)
            || d.text.trim_end().ends_with('?')
            || !seen.insert((&f.speaker, d.text.trim().to_lowercase()))
        {
            continue;
        }
        groups.entry(&f.speaker).or_default().push((i, &d.session));
    }
    for entries in groups.values() {
        if entries.iter().all(|e| e.1 == entries[0].1) {
            continue;
        }
        for &(i, _) in entries {
            let (id, line) = &mut lines[i];
            line.push_str(&format!(" [List candidate from {id}]"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture<'a>(data: &'a [(&'a str, &'a str, &'a str)]) -> (Snapshot, Vec<Row<'a>>) {
        let s=Snapshot::parse(data.iter().enumerate().map(|(i,(speaker,session,text))|EntityEntry{
            entity_id:Uuid::from_u128(i as u128+1),
            context_snippet:json!({"id":format!("msg:{i}"),"speaker":speaker,"session_id":session,"content":text}).to_string(),
            ..Default::default()
        }).collect());
        let rows = data
            .iter()
            .map(|&(_, session, text)| Row {
                id: "",
                session,
                text,
                stamp: "",
                sequence: None,
            })
            .collect();
        (s, rows)
    }

    #[test]
    fn distinct_per_speaker_across_sessions() {
        let (s, rows) = fixture(&[
            ("Ada", "a", "I visited a museum in Paris."),
            ("Ada", "b", "I visited a museum in Paris."),
            ("Bo", "c", "I visited a museum in Tokyo."),
            ("Ada", "d", "Did you see that museum?"),
            ("Ada", "e", "I visited a museum in Dublin."),
            ("Ada", "f", "I visited a museum in Nice."),
        ]);
        let query = "Which museums has Ada visited?";
        assert!(LIST.is_match(query));
        let mut page = vec![0];
        aggregate(&s, &rows, &[0, 1, 2, 3, 4, 5], query, &mut page, 2);
        assert_eq!(page, [0, 4]);
        let hits = s.rows.iter().map(entry_to_result).collect::<Vec<_>>();
        let mut lines = (0..6)
            .map(|i| (i.to_string(), String::new()))
            .collect::<Vec<_>>();
        group(&s, query, &hits, &mut lines);
        assert_eq!(lines.iter().filter(|(_, v)| !v.is_empty()).count(), 3);
        assert!(lines[4].1.contains("from 4"));
        assert!(!LIST.is_match("What has Ada decided?"));
    }
    #[test]
    fn encouragement_and_continuity_are_not_recurrence() {
        for sentence in [
            "Keep up the good work!",
            "Keep believing in it.",
            "I still have the bike.",
            "That will keep me motivated.",
        ] {
            assert!(!recurrence_cue(sentence));
        }
        assert!(recurrence_cue("It happened again"));
        assert!(recurrence_cue("I lose it every week"));
    }
    #[test]
    fn recurrence_requires_separate_dialogues_same_speaker_and_space() {
        let (s, rows) = fixture(&[
            ("Ada", "a", "I missed the ferry again."),
            ("Ada", "a", "I miss that ferry weekly."),
            ("Bo", "b", "I miss the ferry every week."),
            ("Ada", "c", "Weekly I miss my ferry."),
            ("Bo", "d", "Try cycling."),
            ("Bo", "e", "Try walking."),
            ("Bo", "f", "Some rain."),
            ("Bo", "g", "Wind."),
            ("Bo", "h", "Sun."),
            ("Bo", "i", "Clouds."),
        ]);
        let query = "What recurring issue affects Ada?";
        let mut page = vec![4];
        recurring(&s, &rows, query, &mut page, 2);
        assert_eq!(page, [4]);
        recurring(&s, &rows, query, &mut page, 3);
        // The two statements share both "miss" and "ferry". "miss" is
        // rarer than "ferry", which also occurs in Bo's unrelated turn.
        assert_eq!(page, [4, 3, 1]);
        recurring(&s, &rows, query, &mut page, 6);
        assert_eq!(page.len(), 3);
        let mut other = vec![];
        recurring(&s, &rows, "What repeatedly affects Bo?", &mut other, 8);
        assert!(other.is_empty());
    }
    #[test]
    fn visual_intent_and_dates() {
        let query = "Which drawing did Ada share in February 2024?";
        assert!(visual(query));
        let g = Guide {
            query,
            visual: true,
            named: true,
            ..Default::default()
        };
        assert!(g.caption("Ada", "2024-02-13"));
        assert!(!g.caption("Bo", "2024-02-13"));
        assert!(!g.caption("Ada", "2023-02-13"));
        assert!(!date_matches(
            "What photo on 13 February, 2024?",
            "2024-02-14"
        ));
        assert!(!visual("Does Ada like drawing?"));
        assert!(visual("What was in the photograph?"));
    }
    #[test]
    fn focus_uses_verified_neighbors_and_avoids_unrelated_media() {
        let (s, _) = fixture(&[
            ("Ada", "a", "A violin photo"),
            ("Bo", "a", "Try the cello?"),
            ("Ada", "a", "Let's do it next month."),
            ("Ada", "b", "Let's play tennis next month."),
        ]);
        let mut hits = s.rows.iter().map(entry_to_result).collect::<Vec<_>>();
        for hit in &mut hits {
            let mut value: Value = serde_json::from_str(&hit.content).unwrap();
            value["blip_caption"] = json!("an instrument");
            value["timestamp"] = json!("2024-02-01");
            hit.content = value.to_string();
        }
        let s = Snapshot::parse(
            hits.iter()
                .map(|h| EntityEntry {
                    entity_id: h.id,
                    context_snippet: h.content.clone(),
                    ..Default::default()
                })
                .collect(),
        );
        let mut photo = Guide {
            query: "Which violin photo did Ada share?",
            visual: true,
            ..Default::default()
        };
        photo.focus(&s, &hits);
        assert_eq!(photo.images, HashSet::from([hits[0].id]));
        let mut v: Value = serde_json::from_str(&hits[0].content).unwrap();
        v["blip_caption"] = json!("a violin instrument");
        hits[0].content = v.to_string();
        let query = "What songs did Ada play on the violin?";
        assert!(LIST.is_match(query));
        let mut list = Guide {
            query,
            visual: true,
            ..Default::default()
        };
        list.focus(&s, &hits);
        assert_eq!(list.images, HashSet::from([hits[0].id]));
        assert!(has_caption(
            &hits[0],
            Some(&HashSet::from(["instrument".to_string()]))
        ));
        assert!(!has_caption(
            &hits[0],
            Some(&HashSet::from(["garden".to_string()]))
        ));
        let mut time = Guide {
            query: "When will Ada try the cello?",
            scheduled: true,
            ..Default::default()
        };
        time.focus(&s, &hits);
        assert_eq!(time.plans, HashSet::from([hits[2].id]));
    }
    #[test]
    fn discussion_and_target_are_distinct() {
        let hint = scheduled("2024-12-12", "Shall we book the ferry for next month?").unwrap();
        assert!(hint.contains("Discussion date: 2024-12-12"));
        assert!(hint.contains("2025-01-01") && hint.contains("2025-01-31"));
        assert!(
            scheduled("2024-05-06", "Let's meet next Saturday")
                .unwrap()
                .contains("ambiguous")
        );
        for text in [
            "We met yesterday",
            "We will not meet tomorrow",
            "We will meet tomorrow or next week",
            "I have a plan. Next month is busy.",
        ] {
            assert!(scheduled("2024-12-12", text).is_none(), "{text}");
        }
    }
}
