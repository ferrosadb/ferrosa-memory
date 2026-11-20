//! Module: Board-task retrieval shared by the unified search path.
//! Correctness: a task is retrievable by any field a person would search for —
//! including `created_by`, which carries the deferral marker — and the word
//! forms a corpus actually stores ("deferred", "deferral", "deferring") reach
//! the form a person types ("defer"). Ranking is deterministic and bounded.
//!
//! Why this module exists: `agent_memory.tasks` is a forge-owned table that the
//! memory server reads but does not write. It has no embedding column and no
//! ANN or native-FTS index, so the vector legs that carry the entity and
//! document corpus cannot carry the board. What it does have is a single
//! tenant partition (measured 2026-10-18: 9,219 rows, 6.5 MB, 0.26 s for a
//! full scan on the local cluster), which is cheap enough to read once per
//! search and score in process. That is the hybrid shape available here:
//! a full-partition lexical leg, fused by the same RRF + evidence reranker the
//! rest of the corpus goes through — not a second ranker of its own.
//!
//! The one thing this module deliberately does NOT do is invent synonyms.
//! [`fold`] is a suffix fold (a small, testable analysis step), so "defer",
//! "deferred", "deferral" and "deferring" share a key. It never expands a query
//! with words the query did not contain — that would be a hand-written
//! thesaurus wearing a stemmer's clothes.

use uuid::Uuid;

/// The tenant the board's rows live under.
///
/// `agent_memory.tasks` is forge-owned, and forge writes every row under one
/// hard-coded single-user tenant (`forge/crates/tasks/src/store.rs`). That is
/// NOT the tenant a memory search runs as: measured 2026-10-18 on the local
/// cluster, the board partition holds 9,230 rows under this id and 0 under the
/// caller's memory tenant. A leg that bound the caller's tenant would scan an
/// empty partition and return nothing, which is indistinguishable from a board
/// with nothing to say — the failure this constant exists to prevent.
///
/// If forge ever becomes multi-tenant this constant is the thing that has to
/// change, in both places.
pub const BOARD_TENANT_ID: &str = "00000000-0000-0000-0000-000000000001";

/// One task row reduced to what retrieval needs.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskBoardHit {
    /// The board's own identifier (`t_000c0d8d`). Not a UUID; kept verbatim.
    pub task_id: String,
    pub title: String,
    /// A bounded projection of the body, for the result snippet.
    pub snippet: String,
    pub status: String,
    /// Who or what created the row. This is where `deferred:hook` and
    /// `deferred:manual` live: it is a retrieval field, not metadata.
    pub created_by: String,
    pub assignee: String,
    pub priority: i32,
    pub updated_at: i64,
    /// 0.0–1.0 coverage of the query's folded terms across the scored fields.
    pub score: f64,
}

/// One board task in full, as `get` returns it. Text columns forge may leave
/// null are `Option`, so an absent value is never reported as an empty one.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct BoardTask {
    pub task_id: String,
    pub title: String,
    pub body: Option<String>,
    pub status: Option<String>,
    pub assignee: Option<String>,
    pub created_by: Option<String>,
    pub priority: Option<i32>,
    pub summary: Option<String>,
    pub result: Option<String>,
    pub created_at: Option<i64>,
    pub updated_at: Option<i64>,
}

/// Whether `raw` has the shape of a board id (`t_` then letters and digits).
/// A task hit's search id is a one-way hash of this, so `get` takes the board
/// id itself.
pub fn is_board_task_id(raw: &str) -> bool {
    raw.strip_prefix("t_")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// A field offered to the scorer, with the weight its evidence carries.
///
/// Weights are relative, not absolute: the scorer divides by the largest
/// weight present, so adding a field cannot silently rescale every score.
#[derive(Debug, Clone, Copy)]
pub struct ScoredField<'a> {
    pub text: &'a str,
    pub weight: f64,
}

impl<'a> ScoredField<'a> {
    pub fn new(text: &'a str, weight: f64) -> Self {
        Self { text, weight }
    }
}

/// Suffixes folded, longest first so `ing` cannot win over `ingly`.
///
/// This is a fold, not a linguist's stemmer: it strips one or two layers of
/// the inflection English puts on a word, which is exactly the distance between
/// a query and the stored form. Words it mangles still compare equal to
/// themselves, so a wrong fold costs nothing but a missed near-match.
const SUFFIXES: &[&str] = &[
    "ingly", "ings", "ing", "edly", "ies", "ance", "ence", "ment", "ness", "tion", "sion", "ally",
    "est", "ed", "es", "al", "ly", "ive", "ous", "able", "s",
];

/// Fold one token to the form its inflections share.
///
/// `deferred`, `deferral`, `deferring` and `defer` all fold to `defer`;
/// `searched` and `searching` to `search`; `tasks` to `task`. Deterministic and
/// allocation-light enough to call per token per row.
pub fn fold(token: &str) -> String {
    let mut current = token
        .trim_matches(|character: char| !character.is_alphanumeric())
        .to_lowercase();
    // Two passes: "deferrals" loses "s" then "al". A third would start eating
    // roots ("defer" -> "def"), which is the point at which a fold stops helping.
    for _ in 0..2 {
        match strip_one_suffix(&current) {
            Some(shorter) => current = shorter,
            None => break,
        }
    }
    current
}

fn strip_one_suffix(token: &str) -> Option<String> {
    if token.chars().count() < 4 {
        return None;
    }
    // "ies" is a plural of a "-y" word: "queries" -> "query", not "queri".
    if let Some(base) = token.strip_suffix("ies")
        && base.chars().count() >= 2
    {
        return Some(format!("{base}y"));
    }
    for suffix in SUFFIXES {
        let Some(base) = token.strip_suffix(suffix) else {
            continue;
        };
        // A root shorter than three characters is not a root: "seed" must not
        // fold to "se" just because it ends in "ed".
        if base.chars().count() < 3 {
            continue;
        }
        return Some(collapse_doubled_final(base));
    }
    None
}

/// `deferr` -> `defer`. Inflection doubles the final consonant before a vowel
/// suffix; the fold has to undo that or "deferred" and "defer" never meet.
fn collapse_doubled_final(token: &str) -> String {
    let characters: Vec<char> = token.chars().collect();
    let Some(&last) = characters.last() else {
        return token.to_owned();
    };
    if characters.len() > 3
        && last.is_ascii_alphabetic()
        && !matches!(last, 'a' | 'e' | 'i' | 'o' | 'u')
        && characters.get(characters.len() - 2) == Some(&last)
    {
        return characters[..characters.len() - 1].iter().collect();
    }
    token.to_owned()
}

fn raw_tokens(text: &str) -> Vec<String> {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|token| token.chars().count() >= 2)
        .map(str::to_lowercase)
        .collect()
}

/// The distinct folded terms of a query, in the order they appear.
pub fn query_folds(query: &str) -> Vec<String> {
    let mut folds: Vec<String> = Vec::new();
    for token in raw_tokens(query) {
        let folded = fold(&token);
        if folded.is_empty() || folds.contains(&folded) {
            continue;
        }
        folds.push(folded);
    }
    folds
}

/// How well one text answers one folded query term, in `[0, 1]`.
fn field_credit(term: &str, text: &str) -> f64 {
    if text.is_empty() || term.is_empty() {
        return 0.0;
    }
    let lower = text.to_lowercase();
    let tokens = raw_tokens(&lower);
    if tokens.iter().any(|token| token == term) {
        return 1.0;
    }
    if tokens.iter().any(|token| fold(token) == term) {
        return 1.0;
    }
    // A four-character floor on the substring paths: a three-letter term like
    // "id" appears inside most words, and a prefix rule with no floor would
    // turn "defer" into a match for "definition".
    if term.chars().count() >= 4 && lower.contains(term) {
        return 0.9;
    }
    if term.chars().count() >= 4 && tokens.iter().any(|token| fold(token).starts_with(term)) {
        return 0.6;
    }
    0.0
}

/// Score one row's fields against a query.
///
/// Coverage, not a sum: a row matching one of three query terms scores 0.33
/// however many fields that one term appears in, which is what keeps a row
/// with "defer" in its title from outranking a row that answers the whole
/// query.
pub fn match_score(query_folds: &[String], fields: &[ScoredField<'_>]) -> f64 {
    if query_folds.is_empty() || fields.is_empty() {
        return 0.0;
    }
    let max_weight = fields
        .iter()
        .map(|field| field.weight)
        .fold(0.0_f64, f64::max);
    if max_weight <= 0.0 {
        return 0.0;
    }
    let mut total = 0.0;
    for term in query_folds {
        let mut best = 0.0_f64;
        for field in fields {
            let credit = field_credit(term, field.text);
            if credit > 0.0 {
                best = best.max(credit * field.weight);
            }
        }
        total += best / max_weight;
    }
    total / query_folds.len() as f64
}

/// The fields a board row is searchable by, and what each contributes.
///
/// `created_by` is weighted above title on purpose: `deferred:hook` is a
/// statement about the row's provenance that no other field records, and it is
/// how 7,275 rows on the live board say they were deferred. A title match
/// still wins on credit, because a title is what the row is about.
pub fn scored_fields<'a>(
    task_id: &'a str,
    title: &'a str,
    created_by: &'a str,
    status: &'a str,
    assignee: &'a str,
    summary: &'a str,
    body: &'a str,
) -> Vec<ScoredField<'a>> {
    vec![
        ScoredField::new(task_id, 1.2),
        ScoredField::new(title, 1.5),
        ScoredField::new(created_by, 1.35),
        ScoredField::new(status, 0.9),
        ScoredField::new(assignee, 1.0),
        ScoredField::new(summary, 1.1),
        ScoredField::new(body, 0.85),
    ]
}

/// Rank hits best-first and cut. Ties fall to the most recently updated row,
/// then the id, so the same query on the same board returns the same order.
pub fn rank(mut hits: Vec<TaskBoardHit>, limit: usize) -> Vec<TaskBoardHit> {
    hits.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| right.updated_at.cmp(&left.updated_at))
            .then_with(|| left.task_id.cmp(&right.task_id))
    });
    hits.truncate(limit);
    hits
}

/// A stable UUID for a task row.
///
/// `SearchResult.id` is a UUID and the board's id is a string, so the fused
/// pipeline needs a projection. This is a namespaced v5 hash of the task id —
/// the same task always yields the same UUID, and no entity can collide with it
/// because the namespace input is prefixed. It is not an entity id: a caller
/// that resolves it as one will find nothing, which is why `result_type` is
/// `task` and not `entity`.
pub fn result_id(task_id: &str) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("ferrosa-board:{task_id}").as_bytes(),
    )
}

/// The one-line content a fused result carries for a task row.
pub fn result_content(hit: &TaskBoardHit) -> String {
    let mut content = format!("{} {}", hit.task_id, hit.title);
    if !hit.status.is_empty() {
        content.push_str(&format!(" [{}]", hit.status));
    }
    if !hit.created_by.is_empty() && hit.created_by != "agent" {
        content.push_str(&format!(" ({})", hit.created_by));
    }
    if !hit.snippet.is_empty() {
        content.push_str(" — ");
        content.push_str(&hit.snippet);
    }
    content
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(task_id: &str, title: &str, created_by: &str, score: f64) -> TaskBoardHit {
        TaskBoardHit {
            task_id: task_id.to_owned(),
            title: title.to_owned(),
            snippet: String::new(),
            status: "triage".to_owned(),
            created_by: created_by.to_owned(),
            assignee: String::new(),
            priority: 0,
            updated_at: 0,
            score,
        }
    }

    #[test]
    fn the_deferral_word_family_folds_together() {
        for variant in [
            "defer",
            "deferred",
            "deferral",
            "deferring",
            "defers",
            "deferrals",
        ] {
            assert_eq!(fold(variant), "defer", "{variant} must fold to defer");
        }
    }

    #[test]
    fn folding_does_not_eat_short_roots() {
        assert_eq!(fold("seed"), "seed");
        assert_eq!(fold("need"), "need");
        assert_eq!(fold("is"), "is");
        assert_eq!(fold("data"), "data");
    }

    #[test]
    fn plurals_of_y_words_fold_to_the_y_form() {
        assert_eq!(fold("queries"), "query");
        assert_eq!(fold("policies"), "policy");
    }

    #[test]
    fn a_query_reaches_the_stored_inflection_through_the_fold() {
        let folds = query_folds("defer");
        let body = "the hook captured this as deferred work";
        let score = match_score(
            &folds,
            &scored_fields("t_1", "Hook capture", "agent", "triage", "", "", body),
        );
        assert!(score > 0.0, "defer must match deferred, got {score}");
    }

    #[test]
    fn created_by_is_searchable() {
        let folds = query_folds("deferred");
        let score = match_score(
            &folds,
            &scored_fields(
                "t_2",
                "Some unrelated title",
                "deferred:hook",
                "triage",
                "",
                "",
                "",
            ),
        );
        assert!(
            score > 0.0,
            "the deferral marker must be reachable, got {score}"
        );
    }

    #[test]
    fn a_title_match_outranks_a_body_match() {
        let folds = query_folds("nostril");
        let title = match_score(
            &folds,
            &scored_fields("t_3", "nostril breathing", "agent", "triage", "", "", ""),
        );
        let body = match_score(
            &folds,
            &scored_fields(
                "t_3",
                "breathing",
                "agent",
                "triage",
                "",
                "",
                "nostril breathing",
            ),
        );
        assert!(title > body, "title {title} must beat body {body}");
    }

    #[test]
    fn coverage_not_repetition_decides_a_score() {
        let folds = query_folds("deferred search");
        let one_term = match_score(
            &folds,
            &scored_fields(
                "t_4",
                "deferred deferred deferred",
                "deferred:hook",
                "triage",
                "",
                "deferred",
                "deferred",
            ),
        );
        assert!(
            one_term < 0.75,
            "one of two terms must not read as a full match: {one_term}"
        );
        let both = match_score(
            &folds,
            &scored_fields("t_5", "deferred search", "agent", "triage", "", "", ""),
        );
        assert!(both > one_term, "both {both} must beat one {one_term}");
    }

    #[test]
    fn an_unrelated_query_scores_zero() {
        let folds = query_folds("zorblax");
        assert_eq!(
            match_score(
                &folds,
                &scored_fields("t_6", "deferred", "deferred:hook", "triage", "", "", "")
            ),
            0.0
        );
    }

    #[test]
    fn ranking_is_stable_and_prefers_recent_on_a_tie() {
        let mut older = hit("t_a", "a", "agent", 0.5);
        older.updated_at = 1;
        let mut newer = hit("t_b", "b", "agent", 0.5);
        newer.updated_at = 2;
        let top = hit("t_c", "c", "agent", 0.9);
        let ranked = rank(vec![older, newer, top], 2);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].task_id, "t_c");
        assert_eq!(ranked[1].task_id, "t_b");
    }

    #[test]
    fn a_task_id_projects_to_a_stable_uuid() {
        assert_eq!(result_id("t_000c0d8d"), result_id("t_000c0d8d"));
        assert_ne!(result_id("t_000c0d8d"), result_id("t_000d6754"));
    }

    #[test]
    fn the_result_line_names_the_task_and_its_deferral_marker() {
        let mut row = hit(
            "t_000d6754",
            "Clear the fixture markers",
            "deferred:hook",
            1.0,
        );
        row.snippet = "body text".to_owned();
        let content = result_content(&row);
        assert!(content.contains("t_000d6754"));
        assert!(content.contains("deferred:hook"));
        assert!(content.contains("body text"));
    }
}
