//! Extractive summaries are private search indexes. Only current, live
//! source rows can leave this module, never a generated personal fact.
use super::*;
use crate::{entity_multihop::turns::Snapshot, hybrid_search::SearchResult};
use std::collections::{BTreeMap, BTreeSet};
pub(super) const KIND: &str = "dream_synthesis_v1";

#[derive(Serialize, Deserialize)]
struct Cue {
    source: Uuid,
    revision: String,
    at: Option<Timestamp>,
    mentions: u32,
}
#[derive(Default, Serialize, Deserialize)]
struct Digest {
    topics: BTreeMap<String, Cue>,
}

fn key(turn: &ConversationTurn, persona: bool) -> Option<String> {
    if persona {
        return (!turn.speaker.trim().is_empty()).then(|| format!("speaker:{}", turn.speaker));
    }
    Some(format!("day:{}", turn.timestamp?.to_string().get(..10)?))
}
fn revision(row: &EntityEntry) -> String {
    crate::entity_extraction::content_hash(&row.context_snippet)
}
impl Digest {
    fn observe(&mut self, row: &EntityEntry, turn: &ConversationTurn, persona: bool) {
        let lower = turn.text.to_lowercase();
        // Keep a self-report even when it is followed by a question. A
        // caption is useful episode evidence but never a self-report.
        let statements;
        let text = if persona {
            statements = lower
                .split("[automatic image caption:")
                .next()
                .unwrap_or_default()
                .split_inclusive(['.', '!', '?', '\n'])
                .filter(|s| {
                    !s.ends_with('?')
                        && s.split(|c: char| !c.is_alphanumeric())
                            .any(|v| matches!(v, "i" | "my" | "mine" | "our" | "we"))
                })
                .collect::<Vec<_>>()
                .join(" ");
            statements.as_str()
        } else {
            lower.as_str()
        };
        let words = text
            .split(|c: char| !c.is_alphanumeric())
            .collect::<BTreeSet<_>>();
        let hash = revision(row);
        for word in words {
            if word.len() < 4
                || matches!(
                    word,
                    "that"
                        | "this"
                        | "have"
                        | "what"
                        | "with"
                        | "your"
                        | "from"
                        | "just"
                        | "really"
                        | "about"
                        | "automatic"
                        | "image"
                        | "caption"
                        | "they"
                        | "like"
                        | "been"
                        | "there"
                        | "would"
                        | "some"
                        | "were"
                        | "when"
                        | "which"
                        | "their"
                        | "also"
                        | "thanks"
                        | "more"
                )
            {
                continue;
            }
            // Bounded heavy hitters per group. Discard weak terms, never turns.
            if self.topics.len() >= 64 && !self.topics.contains_key(word) {
                self.topics.retain(|_, v| {
                    v.mentions -= 1;
                    v.mentions > 0
                });
                continue;
            }
            let cue = self.topics.entry(word.into()).or_insert_with(|| Cue {
                source: row.entity_id,
                revision: hash.clone(),
                at: turn.timestamp,
                mentions: 0,
            });
            cue.mentions = cue.mentions.saturating_add(1);
            if turn.timestamp >= cue.at {
                cue.source = row.entity_id;
                cue.revision.clone_from(&hash);
                cue.at = turn.timestamp;
            }
        }
    }
}
async fn publish<S: Storage + ?Sized>(
    db: &S,
    ctx: &TenantContext,
    sid: Uuid,
    k: &str,
    d: &Digest,
) -> Result<()> {
    let row = index_entity(
        ctx,
        sid,
        index_id(KIND, sid, k),
        KIND,
        KIND.into(),
        serde_json::to_value(d)?,
    );
    write_index_entity(db, ctx, &row).await
}
pub(super) async fn build<S: Storage + ?Sized>(
    db: &S,
    ctx: &TenantContext,
    sid: Uuid,
    scratch: &index_stream::Scratch,
) -> Result<()> {
    for (persona, sql) in [
        (
            false,
            "SELECT body FROM source WHERE stamp IS NOT NULL ORDER BY stamp,turn,id",
        ),
        (
            true,
            "SELECT body FROM source WHERE speaker IS NOT NULL ORDER BY speaker,stamp,turn,id",
        ),
    ] {
        let start = std::time::Instant::now();
        let mut pages = scratch.pages(sql);
        let mut current = String::new();
        let mut digest = Digest::default();
        let mut written = 0;
        while let Some(page) = pages.recv().await {
            for row in page? {
                let Some(turn) = conversation_turn_from_entry(&row) else {
                    continue;
                };
                let Some(k) = key(&turn, persona) else {
                    continue;
                };
                if k != current {
                    if !current.is_empty() {
                        publish(db, ctx, sid, &current, &digest).await?;
                        written += 1;
                    }
                    current = k;
                    digest = Digest::default();
                }
                digest.observe(&row, &turn, persona);
            }
        }
        if !current.is_empty() {
            publish(db, ctx, sid, &current, &digest).await?;
            written += 1;
        }
        measure::count(
            if persona {
                "index.personas"
            } else {
                "index.episodes"
            },
            |m| {
                m.observe(start, false);
                m.kept += written;
            },
        );
    }
    Ok(())
}

#[derive(Default, Serialize)]
pub(crate) struct Expansion {
    seeds: usize,
    turns: usize,
    keys: usize,
    digests: usize,
    topics: usize,
    direct: usize,
    votes: usize,
    stale: usize,
    pub(crate) appended: usize,
    #[serde(skip)]
    pub(crate) novel: BTreeSet<Uuid>,
}

pub(crate) async fn expand<S: Storage + ?Sized>(
    db: &S,
    ctx: &TenantContext,
    sid: Uuid,
    snapshot: &Snapshot,
    query: &str,
    pool: &mut Vec<SearchResult>,
) -> Result<Expansion> {
    let mut trace = Expansion::default();
    let mut keys = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for hit in pool.iter() {
        trace.seeds += 1;
        let Some(row) = snapshot.turn(hit.id) else {
            continue;
        };
        if !seen.contains(&hit.id)
            && let Some(turn) = conversation_turn_from_entry(row)
        {
            seen.insert(hit.id);
            trace.turns += 1;
            keys.extend([key(&turn, false), key(&turn, true)].into_iter().flatten());
            if trace.turns == 8 {
                break;
            }
        }
    }
    let q = query.to_lowercase();
    let words = q
        .split(|c: char| !c.is_alphanumeric())
        .collect::<BTreeSet<_>>();
    let mut votes = BTreeMap::new();
    let ids = keys
        .iter()
        .map(|k| index_id(KIND, sid, k))
        .collect::<Vec<_>>();
    trace.keys = ids.len();
    for e in db.entity_get_batch(ctx, sid, &ids).await? {
        if !ids.contains(&e.entity_id)
            || e.entity_type != KIND
            || e.session_id != sid
            || e.tenant_id != ctx.tenant_id
        {
            continue;
        }
        let d: Digest = serde_json::from_value(e.properties)?;
        trace.digests += 1;
        trace.topics += d.topics.len();
        for (word, cue) in d.topics {
            let direct = words.contains(word.as_str());
            trace.direct += usize::from(direct);
            if !direct && cue.mentions < 2 {
                continue;
            }
            let score = (direct, cue.mentions);
            let val = votes.entry(cue.source).or_insert((score, cue.revision));
            val.0 = val.0.max(score);
        }
    }
    let mut ids = votes.keys().copied().collect::<Vec<_>>();
    ids.sort_by_key(|id| std::cmp::Reverse(votes[id].0));
    let before = pool.len();
    trace.votes = ids.len();
    for row in snapshot.lookup(&ids) {
        if !row.state.is_retrievable() || revision(&row) != votes[&row.entity_id].1 {
            trace.stale += 1;
            continue;
        }
        if !pool[..before].iter().any(|hit| hit.id == row.entity_id) {
            trace.novel.insert(row.entity_id);
        }
        let mut hit = crate::entity_multihop::entry_to_result(&row);
        hit.source = "dream_synthesis".into();
        pool.push(hit);
    }
    trace.appended = pool.len() - before;
    Ok(trace)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nap_questions_and_third_party_comments_are_not_preferences() {
        let mut profile = Digest::default();
        let mut episode = Digest::default();
        for (i, text) in [
            "Do I want music?",
            "They enjoy music.",
            "I prefer cycling. Do you enjoy music?",
            "My cycling gear arrived.",
        ]
        .iter()
        .enumerate()
        {
            let row=EntityEntry{entity_id:Uuid::from_u128(i as u128+1),context_snippet:serde_json::json!({"speaker":"Sam","content":text,"timestamp":"2025-01-02T01:00:00Z"}).to_string(),..Default::default()};
            let turn = conversation_turn_from_entry(&row).unwrap();
            assert_eq!(key(&turn, true).unwrap(), "speaker:Sam");
            assert_eq!(key(&turn, false).unwrap(), "day:2025-01-02");
            profile.observe(&row, &turn, true);
            episode.observe(&row, &turn, false);
        }
        assert!(!profile.topics.contains_key("music"));
        assert_eq!(episode.topics["music"].mentions, 3);
        assert_eq!(profile.topics["cycling"].mentions, 2);
        assert_eq!(profile.topics["cycling"].source, Uuid::from_u128(4));
    }
}
