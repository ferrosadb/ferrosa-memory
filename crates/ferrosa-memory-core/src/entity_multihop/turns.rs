//! First-page ranking for session dialogue. Candidate generators vote
//! on the same live turns. Only the final order consumes the reader budget.
use super::*;
use serde_json::{Value, json};

mod bridge;
mod events;
mod evidence;
pub(crate) mod passages;
pub(crate) mod reader;
mod references;
mod snapshot;
mod speaker;
pub(crate) mod windows;
use crate::settings::TurnFeature;
pub use snapshot::Cache;
pub(crate) use snapshot::Snapshot;

/// Whether `[search] turn_features` lists `feature`.
pub(crate) fn on(feature: TurnFeature) -> bool {
    crate::settings::current().search.has(feature)
}

struct Turn<'a> {
    row: &'a EntityEntry,
    priority: bool,
    speaker_bonus: f64,
    fused: f64,
    passage_score: Option<f64>,
    id: &'a str,
    semantic: f64,
    sources: BTreeMap<&'static str, usize>,
}

impl Turn<'_> {
    fn score(&self) -> f64 {
        // The weighted option caps attribution at one first-place vote.
        if self.priority {
            self.speaker_bonus + self.fused
        } else {
            self.fused
        }
    }
}

fn valid(v: &[f32]) -> bool {
    v.iter().any(|x| *x != 0.) && v.iter().all(|x| x.is_finite())
}

fn index<'a>(
    snapshot: &'a Snapshot,
    query: &str,
    vector: &[f32],
) -> Option<BTreeMap<String, Turn<'a>>> {
    let mut turns = BTreeMap::new();
    let speaker_bonus = if on(TurnFeature::WeightedSpeaker) {
        1. / 61.
    } else {
        0.5
    };
    let mut speakers = HashMap::new();
    for feature in &snapshot.features {
        let row = &snapshot.rows[feature.position];
        let id = &feature.id;
        let priority = *speakers
            .entry(&feature.speaker)
            .or_insert_with(|| speaker::mentioned(query, &feature.speaker));
        let passage_score = feature
            .vector
            .as_ref()
            .map(|v| crate::context_segment::cosine(vector, v));
        let semantic = row
            .entity_embedding
            .as_deref()
            .filter(|v| v.len() == vector.len() && valid(v))
            .map_or(0., |v| crate::context_segment::cosine(vector, v));
        turns.insert(
            id.clone(),
            Turn {
                id,
                priority,
                speaker_bonus,
                fused: 0.,
                passage_score,
                row,
                semantic,
                sources: BTreeMap::new(),
            },
        );
    }

    // Monitored events may only have a Dream passage embedding. It can
    // nominate that source directly without inventing a second vector vote.
    turns
        .values()
        .any(|t| t.semantic > 0. || t.passage_score.is_some_and(|score| score > 0.))
        .then_some(turns)
}

fn nominate(
    turns: &mut BTreeMap<String, Turn>,
    name: &'static str,
    score: fn(&Turn) -> f64,
    depth: usize,
) {
    let mut ordered: Vec<_> = turns.values_mut().filter(|t| score(t) > 0.).collect();
    ordered.sort_by(|a, b| score(b).total_cmp(&score(a)).then(a.id.cmp(b.id)));
    for (r, t) in ordered.into_iter().take(depth).enumerate() {
        t.sources.insert(name, r);
    }
}

fn expand(turns: &mut BTreeMap<String, Turn>, pool: &[SearchResult]) {
    let mut ranks = BTreeMap::new();
    for (pos, hit) in pool.iter().enumerate() {
        let Ok(data) = serde_json::from_str::<Value>(&hit.content) else {
            continue;
        };
        if let Some(ids) = data["source_message_ids"].as_array() {
            for id in ids.iter().filter_map(Value::as_str) {
                if let Some(t) = turns.get_mut(id) {
                    t.sources.entry("expanded").or_insert(pos);
                }
            }
            continue;
        }
        let Some(t) = data["id"].as_str().and_then(|id| turns.get_mut(id)) else {
            continue;
        };
        if t.row.entity_id != hit.id || t.row.context_snippet != hit.content {
            continue;
        }
        let name = match hit.source.as_str() {
            "ontology_multihop" => "ontology",
            "entity_multihop" => "multihop",
            "dream_synthesis" => "synthesis",
            "dream_profile" => "profile",
            "possible_profile" => "possible_profile",
            _ => "direct",
        };
        let r = ranks.entry(name).or_insert(0);
        t.sources.entry(name).or_insert(*r);
        *r += 1;
    }
}

#[cfg(test)]
fn rank(
    rows: Vec<EntityEntry>,
    pool: &[SearchResult],
    query: &str,
    vector: &[f32],
    limit: usize,
) -> Option<(Vec<SearchResult>, Value)> {
    rank_snapshot(&Snapshot::parse(rows), pool, query, vector, limit)
}

fn fuse(turns: &mut BTreeMap<String, Turn>) {
    for t in turns.values_mut() {
        t.fused = 0.;
    }
    for name in [
        "direct",
        "expanded",
        "semantic",
        "multihop",
        "ontology",
        "passage",
        "synthesis",
        "profile",
        "possible_profile",
        "window",
    ] {
        let mut list: Vec<_> = turns
            .values_mut()
            .filter(|t| t.sources.contains_key(name))
            .collect();
        list.sort_unstable_by_key(|t| (t.sources[name], t.id));
        for (pos, turn) in list.into_iter().enumerate() {
            // An uncertain identity is a lead only. Never double count it
            // when the same turn is also linked by a stable identifier.
            let weight = if name == "possible_profile" {
                if turn.sources.contains_key("profile") {
                    continue;
                }
                0.25
            } else {
                1.
            };
            turn.fused += weight / (61. + pos as f64);
        }
    }
}

#[cfg(test)]
fn rank_snapshot(
    snapshot: &Snapshot,
    pool: &[SearchResult],
    query: &str,
    vector: &[f32],
    limit: usize,
) -> Option<(Vec<SearchResult>, Value)> {
    let turns = initial_votes(snapshot, pool, query, vector, limit)?;
    finish(snapshot, turns, query, limit)
}
fn initial_votes<'a>(
    snapshot: &'a Snapshot,
    pool: &[SearchResult],
    query: &str,
    vector: &[f32],
    limit: usize,
) -> Option<BTreeMap<String, Turn<'a>>> {
    if !valid(vector) || limit == 0 {
        return None;
    }
    let mut turns = index(snapshot, query, vector)?;
    expand(&mut turns, pool);
    let depth = limit
        .saturating_mul(4)
        .clamp(40, 200)
        .max(limit.min(crate::hybrid_search::MAX_TURN_CANDIDATES));
    nominate(&mut turns, "semantic", |t| t.semantic, depth);
    nominate(
        &mut turns,
        "passage",
        |t| t.passage_score.unwrap_or(0.),
        depth,
    );
    windows::vote(snapshot, &mut turns, vector, depth);
    fuse(&mut turns);
    Some(turns)
}
fn finish<'a>(
    snapshot: &'a Snapshot,
    turns: BTreeMap<String, Turn<'a>>,
    query: &str,
    limit: usize,
) -> Option<(Vec<SearchResult>, Value)> {
    let mut candidates: Vec<_> = turns
        .into_values()
        .filter(|t| !t.sources.is_empty())
        .collect();
    candidates.sort_by(|a, b| {
        if a.priority == b.priority {
            b.fused.total_cmp(&a.fused)
        } else {
            b.score().total_cmp(&a.score())
        }
        .then(a.id.cmp(b.id))
    });
    let mut report = json!({"candidates":candidates.len()});
    if crate::models::current().reranker.is_some() {
        let scores = candidates
            .iter()
            .map(|t| (t.row.entity_id, t.passage_score.unwrap_or(t.semantic)))
            .collect::<HashMap<_, _>>();
        report["combined_scores"] = json!(scores);
    }
    #[cfg(test)]
    {
        report["sources"] = nominations(&candidates);
    }
    if on(TurnFeature::Events) {
        let hits = events::select(snapshot, candidates, query, limit, &mut report);
        return Some((hits, report));
    }
    let hits = candidates
        .into_iter()
        .take(limit)
        .map(|t| {
            let mut hit = entry_to_result(t.row);
            hit.score = t.score();
            hit.source = "turn_rerank".into();
            hit.hint = calendar(t.row);
            hit
        })
        .collect();
    Some((hits, report))
}

/// Which turns each candidate generator named, best first.
#[cfg(test)]
fn nominations(candidates: &[Turn<'_>]) -> Value {
    let mut sources = BTreeMap::<_, Vec<_>>::new();
    for turn in candidates {
        for (name, position) in &turn.sources {
            sources
                .entry(*name)
                .or_default()
                .push((*position, turn.id, turn.row.entity_id));
        }
    }
    let sources: BTreeMap<_, Vec<_>> = sources
        .into_iter()
        .map(|(name, mut hits)| {
            hits.sort_unstable();
            (name, hits.into_iter().map(|(_, _, id)| id).collect())
        })
        .collect();
    json!(sources)
}

/// The date a turn's own words resolve to, from the day it was sent.
fn calendar(row: &EntityEntry) -> Option<String> {
    let msg = parse_message_context(row)?;
    let stamp = msg.timestamp.or_else(|| message_timestamp(row))?;
    crate::temporal::relative_date_hint(&stamp, msg.content.as_deref()?)
}

async fn scan<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    max_scan: usize,
    include_passages: bool,
) -> Option<(Vec<EntityEntry>, HashMap<Uuid, EntityEntry>)> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let load = storage.entity_stream_session(ctx.clone(), session, 64, tx);
    let collect = async move {
        let mut rows = vec![];
        let mut vectors = HashMap::new();
        let mut count = 0;
        while let Some(batch) = rx.recv().await {
            let batch = match batch {
                Ok(batch) => batch,
                Err(error) => {
                    tracing::warn!(%error, "turn scan failed; using ordinary search");
                    return None;
                }
            };
            for r in batch {
                if r.tenant_id != ctx.tenant_id
                    || r.session_id != session
                    || !matches!(r.scope, crate::types::EntityScope::Session)
                {
                    continue;
                }
                if r.entity_type == passages::KIND
                    || r.entity_type == windows::KIND && windows::enabled()
                {
                    if !include_passages {
                        continue;
                    }
                    if vectors.len() >= max_scan.saturating_mul(2) {
                        return None;
                    }
                    vectors.insert(r.entity_id, r);
                    continue;
                }
                if r.state.is_retrievable() && r.context_snippet.contains("\"speaker\"") {
                    // The explicit scan budget applies to source turns, not
                    // Dream internals and unrelated derived entities.
                    count += 1;
                    if count > max_scan {
                        return None;
                    }
                    rows.push(r);
                }
            }
        }
        Some((rows, vectors))
    };
    let (_, rows) = tokio::join!(load, collect);
    rows
}
#[cfg(test)]
mod tests;
