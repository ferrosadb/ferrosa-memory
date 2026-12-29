//! Retrieval-track scoring: evidence recall@k, counted in source messages.
//!
//! A hit is either a raw turn (its JSON content carries `id`) or a semantic
//! chunk (its JSON content carries `source_message_ids`). A chunk covering
//! three turns retrieves all three, because that is what a reader sees. The
//! number of distinct messages retrieved is reported next to recall, so a
//! gain bought with wider chunks is visible rather than hidden.
//! Correctness: distinguish requested reranking from observed application without changing recall.
//! Last revised: 2026-12-14
//! Last changed: Record graph activity and reranking per question.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::dataset::category_name;

/// Where a hit's message ids came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HitKind {
    Turn,
    Chunk,
    /// The hit named no source message. Counted, so a run full of these is
    /// visible instead of reading as low recall.
    Unattributed,
}

/// Source message ids for one search hit.
///
/// `entity_to_message` maps ingested entity ids back to dialog ids, for hit
/// shapes whose content is not the ingest envelope.
pub fn hit_message_ids(
    hit: &Value,
    entity_to_message: &HashMap<String, String>,
) -> (HitKind, Vec<String>) {
    if let Some(content) = hit.get("content").and_then(Value::as_str)
        && let Ok(parsed) = serde_json::from_str::<Value>(content)
    {
        if let Some(ids) = parsed.get("source_message_ids").and_then(Value::as_array) {
            let ids: Vec<String> = ids
                .iter()
                .filter_map(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .collect();
            if !ids.is_empty() {
                return (HitKind::Chunk, ids);
            }
        }
        if let Some(id) = parsed.get("id").and_then(Value::as_str) {
            return (HitKind::Turn, vec![id.to_string()]);
        }
    }
    if let Some(ids) = hit
        .get("metadata")
        .and_then(|metadata| metadata.get("source_message_ids"))
        .and_then(Value::as_array)
    {
        let ids: Vec<String> = ids
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        if !ids.is_empty() {
            return (HitKind::Chunk, ids);
        }
    }
    for key in ["id", "entity_id", "document_id"] {
        if let Some(message) = hit
            .get(key)
            .and_then(Value::as_str)
            .and_then(|id| entity_to_message.get(id))
        {
            return (HitKind::Turn, vec![message.clone()]);
        }
    }
    (HitKind::Unattributed, Vec::new())
}

/// One question's retrieval result, written one per line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuestionRow {
    pub id: String,
    pub history_id: String,
    pub category: u8,
    pub evidence: Vec<String>,
    /// Distinct message ids in the top-k hits, in rank order.
    pub retrieved: Vec<String>,
    pub hits: usize,
    pub chunk_hits: usize,
    pub unattributed_hits: usize,
    /// None when the question has no evidence annotation.
    pub recall: Option<f64>,
    pub latency_seconds: f64,
    /// Missing observations stay unknown when replaying older runs.
    #[serde(default)]
    pub activity: SearchActivity,
    /// Optional annotations attached to live turns. Never copy the full conversation here.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reader_notes: BTreeMap<String, String>,
}

/// Count actual contributions separately from the switches in the manifest.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchActivity {
    pub rerank_applied: Option<bool>,
    pub judge_model: Option<String>,
    pub judge_provider: Option<String>,
    pub failed_batches: Option<usize>,
    pub judge_batches: Option<usize>,
    pub entity_selected: Option<u64>,
    pub frontier_candidates: Option<u64>,
}

impl SearchActivity {
    pub fn from_reply(value: &Value) -> Self {
        let frontier_candidates = value
            .pointer("/candidate_fanout/sources")
            .and_then(Value::as_array)
            .map(|sources| {
                sources
                    .iter()
                    .filter(|s| {
                        s["source"].as_str().is_some_and(|name| {
                            name.starts_with("datalog_frontier:") || name == "datalog_frontier"
                        })
                    })
                    .filter_map(|s| s["candidates"].as_u64())
                    .sum()
            });
        let reranker = &value["reranker"];
        let batches = reranker["batches"].as_array();
        Self {
            judge_model: reranker["model"].as_str().map(str::to_owned),
            judge_provider: reranker["provider"].as_str().map(str::to_owned),
            failed_batches: batches.map(|items| {
                items
                    .iter()
                    .filter(|batch| !batch["error"].is_null())
                    .count()
            }),
            judge_batches: batches.map(Vec::len),
            rerank_applied: value.pointer("/reranker/applied").and_then(Value::as_bool),
            entity_selected: value
                .pointer("/entity_multihop/selected")
                .and_then(Value::as_u64),
            frontier_candidates,
        }
    }
}

/// Score one question's ranked hits at cut-off `k`.
pub fn score_question(
    evidence: &[String],
    ranked_hits: &[Value],
    k: usize,
    entity_to_message: &HashMap<String, String>,
) -> (Vec<String>, usize, usize, Option<f64>) {
    let mut seen = BTreeSet::new();
    let mut retrieved = Vec::new();
    let mut chunk_hits = 0;
    let mut unattributed = 0;
    for hit in ranked_hits.iter().take(k) {
        let (kind, ids) = hit_message_ids(hit, entity_to_message);
        match kind {
            HitKind::Chunk => chunk_hits += 1,
            HitKind::Unattributed => unattributed += 1,
            HitKind::Turn => {}
        }
        for id in ids {
            if seen.insert(id.clone()) {
                retrieved.push(id);
            }
        }
    }
    let recall = recall(evidence, &seen);
    (retrieved, chunk_hits, unattributed, recall)
}

/// Fraction of distinct evidence ids retrieved. Evidence ids that name no
/// turn stay in the denominator: they are unrecallable, and dropping them
/// would quietly flatter the score.
pub fn recall(evidence: &[String], retrieved: &BTreeSet<String>) -> Option<f64> {
    let distinct: BTreeSet<&String> = evidence.iter().collect();
    if distinct.is_empty() {
        return None;
    }
    let found = distinct
        .iter()
        .filter(|id| retrieved.contains(**id))
        .count();
    Some(found as f64 / distinct.len() as f64)
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Aggregate {
    pub questions: usize,
    pub scored: usize,
    pub mean_recall: Option<f64>,
    pub mean_retrieved: f64,
    pub chunk_hit_share: f64,
    pub unattributed_hits: usize,
}

fn aggregate<'a>(rows: impl Iterator<Item = &'a QuestionRow>) -> Aggregate {
    let mut out = Aggregate::default();
    let (mut recall_sum, mut retrieved_sum, mut hits, mut chunk_hits) =
        (0.0, 0usize, 0usize, 0usize);
    for row in rows {
        out.questions += 1;
        retrieved_sum += row.retrieved.len();
        hits += row.hits;
        chunk_hits += row.chunk_hits;
        out.unattributed_hits += row.unattributed_hits;
        if let Some(recall) = row.recall {
            out.scored += 1;
            recall_sum += recall;
        }
    }
    out.mean_recall = (out.scored > 0).then(|| recall_sum / out.scored as f64);
    if out.questions > 0 {
        out.mean_retrieved = retrieved_sum as f64 / out.questions as f64;
    }
    if hits > 0 {
        out.chunk_hit_share = chunk_hits as f64 / hits as f64;
    }
    out
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub overall: Aggregate,
    /// Keyed `"<n> <name>"`, e.g. `"2 temporal"`.
    pub by_category: BTreeMap<String, Aggregate>,
    pub by_conversation: BTreeMap<String, Aggregate>,
}

pub fn category_key(category: u8) -> String {
    format!("{category} {}", category_name(category))
}

pub fn summarize(rows: &[QuestionRow]) -> Summary {
    let mut categories: BTreeSet<u8> = BTreeSet::new();
    let mut conversations: BTreeSet<&str> = BTreeSet::new();
    for row in rows {
        categories.insert(row.category);
        conversations.insert(&row.history_id);
    }
    Summary {
        overall: aggregate(rows.iter()),
        by_category: categories
            .into_iter()
            .map(|category| {
                (
                    category_key(category),
                    aggregate(rows.iter().filter(|row| row.category == category)),
                )
            })
            .collect(),
        by_conversation: conversations
            .into_iter()
            .map(|id| {
                (
                    id.to_string(),
                    aggregate(rows.iter().filter(|row| row.history_id == id)),
                )
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn turn(id: &str) -> Value {
        json!({"id": "e", "content": json!({"id": id, "content": "t"}).to_string()})
    }

    fn chunk(ids: &[&str]) -> Value {
        json!({"id": "c", "content": json!({"source_message_ids": ids, "text": "t"}).to_string()})
    }

    #[test]
    fn search_activity_distinguishes_unknown_from_zero_and_counts_typed_frontiers() {
        assert_eq!(
            SearchActivity::from_reply(&json!({})),
            SearchActivity::default()
        );
        let observed = SearchActivity::from_reply(&json!({
            "reranker":{"applied":false,"model":"test","batches":[{"error":"timeout"},{"error":null}]},
            "entity_multihop":{"selected":0},
            "candidate_fanout":{"sources":[
                {"source":"datalog_frontier:before","candidates":2},
                {"source":"entity_ann","candidates":10}
            ]}
        }));
        assert_eq!(observed.frontier_candidates, Some(2));
        assert_eq!(observed.entity_selected, Some(0));
        assert_eq!(observed.rerank_applied, Some(false));
        assert_eq!(observed.failed_batches, Some(1));
        assert_eq!(observed.judge_batches, Some(2));
        assert_eq!(observed.judge_model.as_deref(), Some("test"));
    }

    #[test]
    fn a_chunk_retrieves_every_source_message_it_carries() {
        let evidence = vec!["D1:2".to_string(), "D1:3".to_string()];
        let hits = [chunk(&["D1:1", "D1:2", "D1:3"])];
        let (retrieved, chunks, unattributed, recall) =
            score_question(&evidence, &hits, 10, &HashMap::new());
        assert_eq!(retrieved, ["D1:1", "D1:2", "D1:3"]);
        assert_eq!((chunks, unattributed), (1, 0));
        assert_eq!(recall, Some(1.0));
    }

    #[test]
    fn hits_past_k_do_not_count() {
        let evidence = vec!["D2:1".to_string()];
        let hits = [turn("D1:1"), turn("D2:1")];
        let (_, _, _, recall) = score_question(&evidence, &hits, 1, &HashMap::new());
        assert_eq!(recall, Some(0.0));
    }

    #[test]
    fn duplicate_hits_do_not_inflate_recall_or_breadth() {
        let evidence = vec!["D1:1".to_string(), "D1:9".to_string()];
        let hits = [turn("D1:1"), chunk(&["D1:1"]), turn("D1:1")];
        let (retrieved, _, _, recall) = score_question(&evidence, &hits, 10, &HashMap::new());
        assert_eq!(retrieved, ["D1:1"]);
        assert_eq!(recall, Some(0.5));
    }

    #[test]
    fn a_hit_with_no_source_is_counted_as_unattributed() {
        let hits = [json!({"id": "x", "content": "plain text"})];
        let (_, _, unattributed, recall) =
            score_question(&["D1:1".to_string()], &hits, 10, &HashMap::new());
        assert_eq!(unattributed, 1);
        assert_eq!(recall, Some(0.0));
    }

    #[test]
    fn entity_ids_map_back_to_dialog_ids() {
        let map = HashMap::from([("uuid-1".to_string(), "D3:4".to_string())]);
        let (kind, ids) = hit_message_ids(&json!({"id": "uuid-1", "content": "x"}), &map);
        assert_eq!((kind, ids), (HitKind::Turn, vec!["D3:4".to_string()]));
    }

    #[test]
    fn unrecallable_evidence_stays_in_the_denominator() {
        let retrieved = BTreeSet::from(["D1:1".to_string()]);
        assert_eq!(recall(&["D1:1".into(), "D".into()], &retrieved), Some(0.5));
        assert_eq!(recall(&[], &retrieved), None);
    }

    #[test]
    fn summary_splits_by_category_and_conversation() {
        let row = |id: &str, history: &str, category: u8, recall: Option<f64>| QuestionRow {
            id: id.into(),
            history_id: history.into(),
            category,
            evidence: vec![],
            retrieved: vec!["a".into(), "b".into()],
            hits: 2,
            chunk_hits: 1,
            unattributed_hits: 0,
            recall,
            latency_seconds: 0.1,
            reader_notes: Default::default(),
            activity: Default::default(),
        };
        let rows = [
            row("q1", "c1", 1, Some(1.0)),
            row("q2", "c1", 2, Some(0.0)),
            row("q3", "c2", 2, None),
        ];
        let summary = summarize(&rows);
        assert_eq!(summary.overall.scored, 2);
        assert_eq!(summary.overall.mean_recall, Some(0.5));
        assert_eq!(summary.by_category["2 temporal"].questions, 2);
        assert_eq!(summary.by_category["2 temporal"].mean_recall, Some(0.0));
        assert_eq!(summary.by_conversation["c2"].mean_recall, None);
        assert_eq!(summary.overall.chunk_hit_share, 0.5);
    }
}
