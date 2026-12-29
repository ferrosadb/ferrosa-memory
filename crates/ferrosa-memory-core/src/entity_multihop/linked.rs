//! One bounded follow-up from grounded turns. These are retrieval hints,
//! never assertions that two mentions describe the same event.
use super::*;
use std::cmp::Reverse;
use std::collections::BTreeSet;

const MAX_EXTRA: usize = 12;
const MAX_READ: usize = 64;

pub(super) fn topics(query: &str, names: &[String]) -> HashSet<String> {
    let mut words = content_terms(query);
    words.retain(|w| {
        !names.iter().any(|n| n.eq_ignore_ascii_case(w))
            && !w.chars().all(|c| c.is_ascii_digit())
            && !matches!(w.as_str(), "likely" | "probably")
    });
    words
}

fn labels(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.len() >= 3 && s.starts_with(char::is_uppercase))
        .map(str::to_lowercase)
        .filter(|s| !is_stopword(s))
}

// Each key is a named participant. Values are the topics that participant
// must independently mention to support the follow-up.
pub(super) fn anchors(
    entries: &[EntityEntry],
    names: &[String],
    terms: &HashSet<String>,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut result = BTreeMap::<String, BTreeSet<String>>::new();
    for e in entries.iter().filter(|e| e.state.is_retrievable()) {
        let Some(msg) = parse_message_context(e) else {
            continue;
        };
        let Some(name) = msg
            .speaker
            .map(|s| s.to_lowercase())
            .filter(|s| names.contains(s))
        else {
            continue;
        };
        let Some(text) = msg.content else { continue };
        if overlap(terms, &text) > 0 {
            let words = content_terms(&text);
            for label in labels(&text)
                .filter(|t| !terms.contains(t) && !names.contains(t))
                .take(8)
            {
                result
                    .entry(name.clone())
                    .or_default()
                    .insert(label.clone());
                let other = result.entry(label.clone()).or_default();
                other.extend(
                    words
                        .iter()
                        .filter(|t| {
                            t.len() >= 5
                                && **t != label
                                && !terms.contains(*t)
                                && !names.contains(*t)
                        })
                        .cloned(),
                );
            }
        }
    }
    result
}

// Search the already loaded session rows again. A new speaker must be
// mentioned by a grounded seed and independently match the query topic
// or share another content word with that same seed.
pub(super) fn additional<'a>(
    entries: &'a [EntityEntry],
    selected: &[EntityEntry],
    names: &[String],
    terms: &HashSet<String>,
    links: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<&'a EntityEntry> {
    let seen: HashSet<_> = selected.iter().map(|e| e.entity_id).collect();
    let mut hits = Vec::new();
    for e in entries
        .iter()
        .filter(|e| e.state.is_retrievable() && !seen.contains(&e.entity_id))
    {
        let Some(msg) = parse_message_context(e) else {
            continue;
        };
        let (Some(speaker), Some(text)) = (msg.speaker, msg.content) else {
            continue;
        };
        let name = speaker.to_lowercase();
        let direct = names.contains(&name);
        if !direct && !links.contains_key(&name) {
            continue;
        }
        let words = content_terms(&text);
        let relevance = terms.intersection(&words).count();
        let shared = links
            .get(&name)
            .is_some_and(|topics| words.iter().any(|term| topics.contains(term)));
        if relevance > 0 || shared {
            hits.push((Reverse((relevance, shared)), e.entity_id, e));
        }
    }
    hits.sort_by_key(|(score, id, _)| (*score, *id));
    hits.into_iter()
        .take(MAX_EXTRA)
        .map(|(_, _, e)| e)
        .collect()
}

pub(super) async fn follow<S: Storage + ?Sized>(
    lookup: Lookup<'_, S>,
    indexed: &mut IndexedCandidates,
    selected: &mut Vec<EntityEntry>,
    max_scan: usize,
    snapshot: Option<&turns::Snapshot>,
) {
    let Lookup {
        storage,
        ctx,
        session_id: session,
        query,
    } = lookup;
    let terms = topics(query, &indexed.names);
    if terms.is_empty() {
        return;
    }
    let links = anchors(selected, &indexed.names, &terms);
    let keys: Vec<_> = links
        .keys()
        .filter(|key| !indexed.names.contains(key))
        .take(MAX_ENTITY_NAMES)
        .cloned()
        .collect();
    let budget = max_scan.saturating_sub(indexed.scanned).min(MAX_READ);
    if budget > 0
        && !keys.is_empty()
        && let Some(indexes) = index_read(
            crate::dream_pipeline::load_speaker_indexes(storage, ctx, session, &keys).await,
            "linked speaker",
            session,
        )
    {
        let mut seen: HashSet<_> = indexed.entries.iter().map(|e| e.entity_id).collect();
        let ids: Vec<_> = indexes
            .into_iter()
            .filter(|idx| keys.contains(&idx.speaker))
            .flat_map(|idx| idx.entity_ids)
            .filter(|id| seen.insert(*id))
            .take(budget)
            .collect();
        if !ids.is_empty()
            && let Some(rows) = index_read(
                candidate_rows(storage, ctx, session, &ids, snapshot).await,
                "linked evidence",
                session,
            )
        {
            indexed.scanned += ids.len();
            indexed.entries.extend(rows.into_iter().filter(|e| {
                e.tenant_id == ctx.tenant_id
                    && e.session_id == session
                    && ids.contains(&e.entity_id)
            }));
        }
    }
    let extra = additional(&indexed.entries, selected, &indexed.names, &terms, &links);
    selected.extend(extra.into_iter().cloned());
}
