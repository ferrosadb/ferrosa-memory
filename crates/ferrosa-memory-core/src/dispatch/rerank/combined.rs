//! Listwise ranking in groups, then graph and semantic selection and a final pass.
use super::*;
use crate::hybrid_search::SearchResult;
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use uuid::Uuid;

const GROUPS: usize = 4;
const GROUP_FINALISTS: usize = 25;

/// Interleaved groups that together hold every position once.
fn groups(n: usize) -> Vec<Vec<usize>> {
    (0..n.min(GROUPS))
        .map(|start| (start..n).step_by(GROUPS).collect())
        .collect()
}

// A group is a separate listwise ranking. Compare positions across groups,
// never raw scores across requests.
fn finalists(ranked: Vec<Vec<usize>>) -> Vec<usize> {
    (0..GROUP_FINALISTS)
        .flat_map(|place| ranked.iter().filter_map(move |g| g.get(place).copied()))
        .collect()
}

fn attributed(query: &str, speaker: &str) -> bool {
    let q = query.to_lowercase();
    let s = speaker.trim().to_lowercase();
    !s.is_empty()
        && q.split(|c: char| !c.is_alphanumeric()).any(|w| {
            matches!(
                w,
                "said"
                    | "say"
                    | "mentioned"
                    | "mention"
                    | "told"
                    | "tell"
                    | "respond"
                    | "response"
                    | "reply"
                    | "replied"
                    | "react"
                    | "according"
                    | "describe"
                    | "described"
            )
        })
        && q.match_indices(&s).any(|(i, _)| {
            !q[..i].ends_with(char::is_alphanumeric)
                && !q[i + s.len()..].starts_with(char::is_alphanumeric)
        })
}

fn document(content: &str) -> String {
    let v: Value = serde_json::from_str(content).unwrap_or_default();
    let stamp = v["timestamp"]
        .as_str()
        .and_then(|s| s.get(..10))
        .unwrap_or("undated");
    let who = v["speaker"].as_str().unwrap_or("unknown");
    let mut out = format!(
        "{stamp} {who}: {}",
        v["content"].as_str().unwrap_or(content)
    );
    if let Some(c) = v["blip_caption"].as_str().filter(|x| !x.is_empty()) {
        out.push_str(&format!(" [Automatic image caption: {c}]"));
    }
    out
}

fn graph(packet: &Value, positions: &HashMap<Uuid, usize>) -> Vec<Vec<(usize, f64)>> {
    let mut graph = vec![vec![]; positions.len()];
    let pos = |v: &Value| {
        Uuid::parse_str(v.as_str()?)
            .ok()
            .and_then(|id| positions.get(&id).copied())
    };
    let mut connect = |a: &Value, b: &Value, weight: f64| {
        if let (Some(i), Some(j)) = (pos(a), pos(b))
            && i != j
        {
            graph[i].push((j, weight));
            graph[j].push((i, weight));
        }
    };
    for path in packet["paths"].as_array().into_iter().flatten() {
        if let Some(xs) = path.as_array() {
            for pair in xs.windows(2) {
                connect(&pair[0], &pair[1], 0.24);
            }
        }
    }
    for edge in packet["temporal_links"].as_array().into_iter().flatten() {
        connect(&edge["earlier"], &edge["later"], 0.12);
    }
    graph
}
fn select(texts: &[String], a: &[usize], b: &[usize], adj: &[Vec<(usize, f64)>]) -> Vec<usize> {
    let n = texts.len();
    let mut score = vec![0.0; n];
    for (r, &i) in a.iter().enumerate() {
        score[i] = 1. / (1. + r as f64 / 25.);
    }
    for (r, &i) in b.iter().enumerate() {
        score[i] += 0.38 / (1. + r as f64 / 15.);
    }
    let terms: Vec<BTreeSet<_>> = texts
        .iter()
        .map(|s| {
            s.split(|c: char| !c.is_alphanumeric())
                .filter(|s| !s.is_empty())
                .map(str::to_lowercase)
                .collect()
        })
        .collect();
    let mut out = Vec::with_capacity(a.len());
    let mut bonus = vec![0f64; n];
    let mut penalty = vec![0f64; n];
    while out.len() < a.len() {
        let utility = |i: usize| score[i] + bonus[i] - penalty[i];
        let pick = if out.is_empty() {
            a[0]
        } else {
            (0..n)
                .max_by(|&i, &j| utility(i).total_cmp(&utility(j)))
                .unwrap()
        };
        out.push(pick);
        score[pick] = f64::NEG_INFINITY;
        if a.contains(&pick) {
            for &(peer, w) in &adj[pick] {
                bonus[peer] = bonus[peer].max(w);
            }
        }
        for (i, t) in terms.iter().enumerate() {
            if !score[i].is_finite() {
                continue;
            }
            let shared = t.intersection(&terms[pick]).count();
            let union = t.len() + terms[pick].len() - shared;
            let similarity = shared as f64 / union.max(1) as f64;
            penalty[i] = penalty[i].max(similarity * similarity);
        }
    }
    out
}

fn same_exchange(query: &str, a: &Value, b: &Value) -> bool {
    a["timestamp"].is_string()
        && a["timestamp"] == b["timestamp"]
        && a["session_id"] == b["session_id"]
        && a["speaker"] != b["speaker"]
        && b["speaker"]
            .as_str()
            .is_some_and(|who| attributed(query, who))
}

fn expand_replies(
    query: &str,
    snapshot: &crate::entity_multihop::turns::Snapshot,
    rows: &[&crate::types::EntityEntry],
    ids: &HashMap<Uuid, usize>,
    order: &mut [usize],
) -> usize {
    let mut replies = 0;
    // Only use live nominated rows in the same exchange. Adjacency is
    // navigation, never evidence that the second speaker agrees.
    for pos in 0..order.len().min(24) {
        let row = rows[order[pos]];
        let Some(next) = snapshot.next_row(row.entity_id) else {
            continue;
        };
        let Some(&idx) = ids.get(&next.entity_id) else {
            continue;
        };
        if order.contains(&idx)
            || row.session_id != next.session_id
            || row.properties["generation"] != next.properties["generation"]
        {
            continue;
        }
        let parse = |s: &str| serde_json::from_str::<Value>(s).unwrap_or_default();
        let a = parse(&row.context_snippet);
        let b = parse(&next.context_snippet);
        if same_exchange(query, &a, &b) && pos + replies + 1 < order.len() {
            let end = order.len() - replies - 1;
            order[end] = idx;
            replies += 1;
            if replies == 3 {
                break;
            }
        }
    }

    replies
}

pub(in crate::dispatch) async fn apply(
    client: &RerankerClient,
    query: &str,
    snapshot: &crate::entity_multihop::turns::Snapshot,
    report: &mut Value,
    packet: &Value,
    limit: usize,
) -> Result<(Vec<SearchResult>, Value)> {
    use sha2::{Digest, Sha256};
    let t = std::time::Instant::now();
    let scores: HashMap<Uuid, f64> = serde_json::from_value(report["combined_scores"].take())?;
    let mut rows = snapshot
        .rows
        .iter()
        .filter(|r| scores.contains_key(&r.entity_id))
        .collect::<Vec<_>>();
    ensure!(
        !rows.is_empty() && rows.len() == scores.len(),
        "incomplete nomination set"
    );
    // Spread neighbouring turns across groups for every query in the same way.
    rows.sort_by_cached_key(|r| {
        Sha256::new()
            .chain_update(query.as_bytes())
            .chain_update(r.entity_id.as_bytes())
            .finalize()
    });
    let ids = rows
        .iter()
        .enumerate()
        .map(|(i, r)| (r.entity_id, i))
        .collect::<HashMap<_, _>>();
    let adj = graph(packet, &ids);
    let mut semantic = (0..rows.len()).collect::<Vec<_>>();
    semantic.sort_by(|&i, &j| scores[&rows[j].entity_id].total_cmp(&scores[&rows[i].entity_id]));
    let docs = rows
        .iter()
        .map(|r| document(&r.context_snippet))
        .collect::<Vec<_>>();
    let n = docs.len();
    let begin = std::time::Instant::now();
    let mut ranked = Vec::with_capacity(GROUPS);
    for group in groups(n) {
        ranked.push(rank(client, query, &docs, &group).await?);
    }
    let first_ms = begin.elapsed().as_millis();
    let shortlist = select(&docs, &finalists(ranked), &semantic, &adj);
    let begin = std::time::Instant::now();
    let last = rank(client, query, &docs, &shortlist).await?;
    let second_ms = begin.elapsed().as_millis();
    let head = &last[..last.len().min(3)];
    let mut indices: Vec<_> = head
        .iter()
        .chain(shortlist.iter().filter(|i| !head.contains(i)))
        .take(limit)
        .copied()
        .collect();
    let replies = if crate::settings::current().search.rerank_replies {
        expand_replies(query, snapshot, &rows, &ids, &mut indices)
    } else {
        0
    };
    let hits = indices
        .into_iter()
        .map(|i| crate::entity_multihop::entry_to_result(rows[i]))
        .collect();
    Ok((
        hits,
        json!({"model":client.endpoint().model(),"candidates":n,"replies":replies,"groups":n.min(4),"first_ms":first_ms,"second_ms":second_ms,"elapsed_ms":t.elapsed().as_millis()}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interleave_covers_uneven_groups_without_duplicating_or_dropping_the_tail() {
        for n in [1, 2, 3, 4, 5, 50, 99, 100, 101, 449, 663] {
            let mut seen: Vec<_> = groups(n).into_iter().flatten().collect();
            seen.sort_unstable();
            assert_eq!(seen, (0..n).collect::<Vec<_>>());
            let ranked = groups(n)
                .into_iter()
                .map(|mut g| {
                    g.reverse();
                    g
                })
                .collect();
            let finalists = finalists(ranked);
            assert_eq!(finalists.len(), n.min(100));
            assert_eq!(
                finalists.iter().collect::<BTreeSet<_>>().len(),
                finalists.len()
            );
        }
    }
    #[test]
    fn document_text_includes_caption_without_generated_details() {
        let text = document(
            r#"{"speaker":"Fran","timestamp":"2024-05-02T09:00:00Z","content":"Here","blip_caption":"sunset","image_details":"unverified"}"#,
        );
        assert_eq!(
            text,
            "2024-05-02 Fran: Here [Automatic image caption: sunset]"
        );
    }

    #[test]
    fn attribution_guards() {
        assert!(attributed("How did Jo react to that?", "Jo"));
        assert!(!attributed("What did Jordan say?", "Jo"));
        assert!(!attributed("Where did Jo go?", "Jo"));
    }

    #[test]
    fn attributed_reply_requires_same_exchange_and_different_speaker() {
        let a = json!({"speaker":"Lee","timestamp":"2024-12-09","session_id":"a"});
        let b = json!({"speaker":"Rae","timestamp":"2024-12-09","session_id":"a"});
        assert!(same_exchange("How did Rae respond?", &a, &b));
        assert!(!same_exchange("How did Lee respond?", &a, &a));
        for key in ["session_id", "timestamp"] {
            let mut different = b.clone();
            different[key] = json!("other");
            assert!(!same_exchange("How did Rae respond?", &a, &different));
        }
    }
}
