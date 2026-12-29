//! Bounded entity-centric multi-hop retrieval.
//!
//! Questions about a person often need evidence that does not repeat the
//! person's name ("How old is Kirsty?" -> "As an engineering student...").
//! The ordinary hybrid path ranks by query similarity and can miss those
//! turns. This module adds a deterministic second hop:
//!
//! 1. Find speakers named by the query from the caller's own session.
//! 2. Select their messages with session-diverse, query-overlap ordering.
//! 3. Reserve a bounded number of slots after the baseline top-N results.
//!
//! It is read-only, never writes memory, and only runs when the caller opts
//! in with `entity_multihop=true`. No LLM is involved.

mod linked;
mod semantic;
pub(crate) mod turns;
pub use turns::Cache as TurnCache;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::hybrid_search::SearchResult;
use crate::storage::Storage;
use crate::types::{EntityEntry, TenantContext};

pub const DEFAULT_BASELINE_KEEP: usize = 15;
pub const DEFAULT_ENTITY_SLOTS: usize = 5;
pub const DEFAULT_MAX_SCAN: usize = 5_000;
pub const MAX_ENTITY_NAMES: usize = 3;
const PER_NAME_SELECTION: usize = 20;
const CACHE_TTL: Duration = Duration::from_secs(60);

/// Only concurrent requests may share a scan. The last reader drops all rows.
#[derive(Default)]
pub struct EntityScanCache(Mutex<Option<ActiveScan>>);
struct ActiveScan {
    key: (Uuid, Uuid, usize),
    rows: std::sync::Weak<Vec<EntityEntry>>,
}

async fn scan_for_expansion<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    limit: usize,
    cache: Option<&EntityScanCache>,
) -> anyhow::Result<Arc<Vec<EntityEntry>>> {
    let key = (ctx.tenant_id, session, limit);
    let mut guard = match cache {
        Some(c) => Some(c.0.lock().await),
        None => None,
    };
    if let Some(active) = guard.as_deref().and_then(Option::as_ref)
        && active.key == key
        && let Some(rows) = active.rows.upgrade()
    {
        return Ok(rows);
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let producer = storage.entity_stream_session(ctx.clone(), session, 64, tx);
    let consume = async move {
        let mut rows = Vec::new();
        while rows.len() < limit {
            let Some(batch) = rx.recv().await else { break };
            rows.extend(
                batch?
                    .into_iter()
                    .filter(|e| {
                        e.tenant_id == ctx.tenant_id
                            && e.session_id == session
                            && e.state.is_retrievable()
                    })
                    .take(limit - rows.len()),
            );
        }
        anyhow::Ok(Arc::new(rows))
    };
    let (_, result) = tokio::join!(producer, consume);
    let rows = result?;
    if let Some(slot) = guard.as_deref_mut() {
        *slot = Some(ActiveScan {
            key,
            rows: Arc::downgrade(&rows),
        });
    }
    Ok(rows)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutePolicyEntry {
    pub route_hint: String,
    pub support: usize,
    pub success_rate: f64,
    pub avg_latency_ms: f64,
    #[serde(default)]
    pub source_counts: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RoutePolicy {
    pub version: u32,
    #[serde(default)]
    pub shapes: BTreeMap<String, RoutePolicyEntry>,
}

impl RoutePolicy {
    pub fn route_hint(&self, shape: QueryShape) -> Option<&str> {
        let key = serde_json::to_value(shape).ok()?.as_str()?.to_string();
        self.shapes.get(&key).map(|entry| entry.route_hint.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryShape {
    Direct,
    SpeakerFact,
    Temporal,
    Inference,
    Aggregation,
    StateChange,
    Spatial,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetrievalPlan {
    pub shape: QueryShape,
    pub use_multihop: bool,
    pub use_temporal_index: bool,
    pub use_spatial_index: bool,
}

impl RetrievalPlan {
    pub fn for_shape(shape: QueryShape) -> Self {
        match shape {
            QueryShape::Temporal => Self {
                shape,
                use_multihop: true,
                use_temporal_index: true,
                use_spatial_index: false,
            },
            QueryShape::Inference | QueryShape::Aggregation | QueryShape::StateChange => Self {
                shape,
                use_multihop: true,
                use_temporal_index: false,
                use_spatial_index: false,
            },
            QueryShape::Spatial => Self {
                shape,
                use_multihop: true,
                use_temporal_index: false,
                use_spatial_index: true,
            },
            QueryShape::Direct | QueryShape::SpeakerFact => Self {
                shape,
                use_multihop: false,
                use_temporal_index: false,
                use_spatial_index: false,
            },
        }
    }
}

/// Classify a query into a retrieval shape using only lexical/structural
/// cues. This is the deterministic System 1 router; a learned classifier can
/// replace it behind the same interface later.
pub fn classify_query_shape(query: &str) -> QueryShape {
    let lower = query.to_ascii_lowercase();
    if temporal_anchor(query).is_some() {
        return QueryShape::Temporal;
    }
    if [
        "anymore",
        "no longer",
        "used to",
        "still",
        "but not",
        "stopped",
    ]
    .iter()
    .any(|cue| lower.contains(cue))
    {
        return QueryShape::StateChange;
    }
    if ["where ", "located", "location", "near ", "place"]
        .iter()
        .any(|cue| lower.contains(cue))
    {
        return QueryShape::Spatial;
    }
    if is_inference_query(&lower) {
        return QueryShape::Inference;
    }
    if asks_for_a_set(&lower) {
        return QueryShape::Aggregation;
    }
    if lower.contains(" who ") || lower.starts_with("who ") {
        QueryShape::SpeakerFact
    } else {
        QueryShape::Direct
    }
}

/// True for a `what`/`which` question about a plural noun ("which
/// instruments", "what kinds of food"): it asks for a set, which needs
/// evidence gathered across turns. Structural, not a phrase list: the rule
/// is English plural morphology, so it says nothing about any topic.
fn asks_for_a_set(lower: &str) -> bool {
    const IRREGULAR_PLURALS: [&str; 4] = ["people", "children", "men", "women"];
    const NOT_NOUNS: [&str; 6] = ["is", "was", "does", "has", "this", "us"];
    const MEASURE_WORDS: [&str; 6] = ["kind", "kinds", "type", "types", "sort", "sorts"];
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '\'')
        .filter(|word| !word.is_empty())
        .collect();
    if words.contains(&"both")
        || matches!(
            words.as_slice(),
            ["how", "many" | "often", ..] | ["what" | "which", "are" | "were", ..]
        )
    {
        return true;
    }
    words.windows(2).enumerate().any(|(at, pair)| {
        if pair[0] != "what" && pair[0] != "which" {
            return false;
        }
        let mut noun = pair[1];
        if MEASURE_WORDS.contains(&noun) && words.get(at + 2) == Some(&"of") {
            match words.get(at + 3) {
                Some(next) => noun = next,
                None => return false,
            }
        }
        IRREGULAR_PLURALS.contains(&noun)
            || (noun.len() > 3
                && noun.ends_with('s')
                && !noun.ends_with("ss")
                && !NOT_NOUNS.contains(&noun))
    })
}

pub fn plan_for_query(query: &str) -> RetrievalPlan {
    RetrievalPlan::for_shape(classify_query_shape(query))
}

/// How long a cached route policy is trusted before it is read again. The
/// [`QueryPlanCache`] doc states this value; change both together.
const POLICY_TTL: Duration = Duration::from_secs(60);
/// Most sessions whose route policy is cached at once.
pub const POLICY_CACHE_CAPACITY: usize = 256;

type PolicyMap = HashMap<(Uuid, Uuid), (Instant, Arc<Option<RoutePolicy>>)>;

/// Per-session route-policy cache for the search path. It stores policies,
/// never answers, and holds at most [`POLICY_CACHE_CAPACITY`] sessions for
/// 60 seconds each.
///
/// Lock-free: readers load a snapshot, and a miss publishes a new map by
/// `rcu` (this was a `std::sync::Mutex` around an
/// unbounded map, taken twice per multihop query). Misses are rare (once
/// per session per TTL) and the map is small, so copying it on write costs
/// less than any lock the readers would contend on.
#[derive(Debug, Default)]
pub struct QueryPlanCache {
    policy: arc_swap::ArcSwap<PolicyMap>,
}

impl QueryPlanCache {
    /// The plan for `query`. Classifying a query is a few string checks, so
    /// it is computed, not cached.
    pub fn get(&self, query: &str) -> RetrievalPlan {
        plan_for_query(query)
    }

    pub fn cached_policy(&self, tenant_id: Uuid, session_id: Uuid) -> Option<Option<RoutePolicy>> {
        self.policy
            .load()
            .get(&(tenant_id, session_id))
            .filter(|(seen, _)| seen.elapsed() < POLICY_TTL)
            .map(|(_, policy)| policy.as_ref().clone())
    }

    pub fn cache_policy(&self, tenant_id: Uuid, session_id: Uuid, policy: Option<RoutePolicy>) {
        let policy = Arc::new(policy);
        let now = Instant::now();
        self.policy.rcu(|current| {
            let mut next: PolicyMap = current
                .iter()
                .filter(|(_, (seen, _))| now.saturating_duration_since(*seen) < POLICY_TTL)
                .map(|(key, value)| (*key, value.clone()))
                .collect();
            next.remove(&(tenant_id, session_id));
            while next.len() >= POLICY_CACHE_CAPACITY {
                let Some(oldest) = next
                    .iter()
                    .min_by_key(|(_, (seen, _))| *seen)
                    .map(|(key, _)| *key)
                else {
                    break;
                };
                next.remove(&oldest);
            }
            next.insert((tenant_id, session_id), (now, Arc::clone(&policy)));
            next
        });
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntityMultiHopConfig {
    pub enabled: bool,
    pub baseline_keep: usize,
    pub entity_slots: usize,
    pub max_scan: usize,
}

impl Default for EntityMultiHopConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            baseline_keep: DEFAULT_BASELINE_KEEP,
            entity_slots: DEFAULT_ENTITY_SLOTS,
            max_scan: DEFAULT_MAX_SCAN,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpansionMode {
    None,
    Inference,
    Temporal,
}

#[derive(Debug, Clone, Serialize)]
pub struct EntityMultiHopReport {
    pub enabled: bool,
    pub mode: ExpansionMode,
    pub names: Vec<String>,
    pub scanned: usize,
    pub selected: usize,
    pub baseline_keep: usize,
    pub entity_slots: usize,
    /// True when dream-built source-pointer indexes answered the second hop
    /// without a full session scan.
    pub index_used: bool,
    /// Shadow-mode recommendation from the latest dream-built route policy.
    /// It is observational only; it does not change the live route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow_route: Option<String>,
}

impl EntityMultiHopReport {
    fn disabled() -> Self {
        Self {
            enabled: false,
            mode: ExpansionMode::None,
            names: Vec::new(),
            scanned: 0,
            selected: 0,
            baseline_keep: DEFAULT_BASELINE_KEEP,
            entity_slots: DEFAULT_ENTITY_SLOTS,
            index_used: false,
            shadow_route: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct MessageContext {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    speaker: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    timestamp: Option<String>,
}

fn parse_message_context(entry: &EntityEntry) -> Option<MessageContext> {
    let value: MessageContext = serde_json::from_str(&entry.context_snippet).ok()?;
    value.content.as_ref()?;
    Some(value)
}

fn message_speaker(entry: &EntityEntry) -> Option<String> {
    let from_context = parse_message_context(entry)
        .and_then(|message| message.speaker)
        .filter(|speaker| !speaker.is_empty());
    from_context.or_else(|| {
        entry
            .properties
            .get("speaker")
            .or_else(|| {
                entry
                    .properties
                    .get("attrs")
                    .and_then(|attrs| attrs.get("speaker"))
            })
            .and_then(|speaker| speaker.as_str())
            .map(str::to_string)
    })
}

fn message_timestamp(entry: &EntityEntry) -> Option<String> {
    parse_message_context(entry)
        .and_then(|message| message.timestamp)
        .or_else(|| {
            entry
                .properties
                .get("timestamp")
                .or_else(|| {
                    entry
                        .properties
                        .get("attrs")
                        .and_then(|attrs| attrs.get("timestamp"))
                })
                .and_then(|timestamp| timestamp.as_str())
                .map(str::to_string)
        })
}

fn content_terms(text: &str) -> HashSet<String> {
    text.split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|token| token.len() >= 3)
        .map(|token| token.to_ascii_lowercase())
        .filter(|token| !is_stopword(token))
        .collect()
}

fn is_stopword(token: &str) -> bool {
    matches!(
        token,
        "about"
            | "after"
            | "again"
            | "also"
            | "because"
            | "before"
            | "being"
            | "between"
            | "could"
            | "does"
            | "doing"
            | "from"
            | "have"
            | "having"
            | "into"
            | "just"
            | "like"
            | "more"
            | "most"
            | "other"
            | "over"
            | "same"
            | "some"
            | "such"
            | "than"
            | "that"
            | "their"
            | "them"
            | "then"
            | "there"
            | "these"
            | "they"
            | "this"
            | "those"
            | "through"
            | "very"
            | "want"
            | "were"
            | "what"
            | "when"
            | "where"
            | "which"
            | "while"
            | "with"
            | "would"
            | "your"
            | "yours"
            | "will"
            | "still"
            | "really"
            | "thing"
            | "things"
            | "did"
            | "the"
            | "and"
            | "for"
            | "not"
            | "but"
            | "you"
            | "our"
            | "ours"
            | "its"
            | "was"
            | "are"
            | "who"
            | "whom"
            | "whose"
            | "why"
            | "how"
            | "can"
            | "should"
            | "has"
            | "had"
            | "her"
            | "his"
            | "him"
            | "she"
            | "he"
            | "been"
            | "get"
            | "got"
            | "going"
            | "good"
            | "great"
            | "know"
            | "make"
            | "much"
            | "said"
            | "say"
            | "says"
            | "see"
            | "sure"
            | "talk"
            | "talked"
            | "think"
            | "well"
            | "went"
            | "yeah"
            | "yes"
    )
}

fn session_sort_key(session_id: &str) -> (u8, u64, String) {
    let digits: String = session_id
        .chars()
        .rev()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    match digits.parse::<u64>() {
        Ok(value) => (0, value, session_id.to_string()),
        Err(_) => (1, 0, session_id.to_string()),
    }
}

/// Match query-mentioned speakers against the speakers present in this
/// session. This avoids treating capitalized non-person words ("May") as
/// entities and works for lower-case queries too.
pub fn detect_query_speakers(query: &str, entries: &[EntityEntry]) -> Vec<String> {
    let query_terms = content_terms(query);
    let mut speakers: Vec<String> = entries
        .iter()
        .filter_map(message_speaker)
        .map(|speaker| speaker.to_ascii_lowercase())
        .collect::<HashSet<_>>()
        .into_iter()
        .filter(|speaker| query_terms.contains(speaker))
        .collect();
    speakers.sort();
    speakers.truncate(MAX_ENTITY_NAMES);
    speakers
}

fn overlap(query_terms: &HashSet<String>, text: &str) -> usize {
    content_terms(text).intersection(query_terms).count()
}

const MONTHS: &[(&str, &str)] = &[
    ("january", "jan"),
    ("february", "feb"),
    ("march", "mar"),
    ("april", "apr"),
    ("may", "may"),
    ("june", "jun"),
    ("july", "jul"),
    ("august", "aug"),
    ("september", "sep"),
    ("october", "oct"),
    ("november", "nov"),
    ("december", "dec"),
];

fn temporal_anchor(query: &str) -> Option<(String, String)> {
    let lower = query.to_ascii_lowercase();
    let year = lower
        .split(|ch: char| !ch.is_ascii_digit())
        .find(|part| part.len() == 4)
        .and_then(|part| part.parse::<u32>().ok())
        .filter(|year| (1900..=2100).contains(year))?;
    MONTHS.iter().find_map(|(full, abbr)| {
        let has_full = lower
            .split(|ch: char| !ch.is_ascii_alphabetic())
            .any(|token| token == *full);
        let has_abbr = lower
            .split(|ch: char| !ch.is_ascii_alphabetic())
            .any(|token| token == *abbr);
        (has_full || has_abbr).then(|| (full.to_string(), year.to_string()))
    })
}

/// Cues that a question asks for a judgement: modality and hedging, in
/// general English. No topic words, because a topic does not say what kind of
/// answer is wanted.
const INFERENCE_CUES: [&str; 11] = [
    "what might",
    "what would",
    "would ",
    " likely",
    "probably",
    "considered",
    "appropriate",
    "recommend",
    "suggest",
    "in light of",
    "based on",
];

fn is_inference_query(query: &str) -> bool {
    let lower = query.to_ascii_lowercase();
    INFERENCE_CUES.iter().any(|marker| lower.contains(marker))
}

fn select_session_diverse_candidates(
    mut candidates: Vec<EntityEntry>,
    query: &str,
    limit: usize,
) -> Vec<EntityEntry> {
    if limit == 0 {
        return Vec::new();
    }
    let query_terms = content_terms(query);
    let mut groups: BTreeMap<(u8, u64, String), Vec<EntityEntry>> = BTreeMap::new();
    for entry in candidates.drain(..) {
        let session = parse_message_context(&entry)
            .and_then(|message| message.session_id)
            .unwrap_or_else(|| "unknown".to_string());
        groups
            .entry(session_sort_key(&session))
            .or_default()
            .push(entry);
    }

    let ranked: Vec<Vec<EntityEntry>> = groups
        .into_values()
        .map(|mut group| {
            group.sort_by(|left, right| {
                let left_message = parse_message_context(left);
                let right_message = parse_message_context(right);
                let left_text = left_message
                    .as_ref()
                    .and_then(|message| message.content.as_deref())
                    .unwrap_or("");
                let right_text = right_message
                    .as_ref()
                    .and_then(|message| message.content.as_deref())
                    .unwrap_or("");
                overlap(&query_terms, right_text)
                    .cmp(&overlap(&query_terms, left_text))
                    .then_with(|| left.created_at.cmp(&right.created_at))
                    .then_with(|| left.entity_id.cmp(&right.entity_id))
            });
            group
        })
        .collect();

    let mut selected = Vec::new();
    let mut index = 0;
    while selected.len() < limit && ranked.iter().any(|group| index < group.len()) {
        for group in &ranked {
            if let Some(entry) = group.get(index) {
                selected.push(entry.clone());
                if selected.len() >= limit {
                    break;
                }
            }
        }
        index += 1;
    }
    selected
}

fn select_temporal_messages(
    entries: &[EntityEntry],
    names: &[String],
    query: &str,
    month: &str,
    year: &str,
    per_name_limit: usize,
) -> Vec<EntityEntry> {
    let mut selected = Vec::new();
    for name in names {
        let candidates: Vec<EntityEntry> = entries
            .iter()
            .filter(|entry| {
                if parse_message_context(entry).is_none() && message_speaker(entry).is_none() {
                    return false;
                }
                let speaker_match = message_speaker(entry)
                    .map(|speaker| speaker.to_ascii_lowercase())
                    .as_deref()
                    == Some(name.as_str());
                let timestamp_match = message_timestamp(entry).is_some_and(|timestamp| {
                    let timestamp = timestamp.to_ascii_lowercase();
                    timestamp.contains(month) && timestamp.contains(year)
                });
                speaker_match && timestamp_match
            })
            .cloned()
            .collect();
        selected.extend(select_session_diverse_candidates(
            candidates,
            query,
            per_name_limit,
        ));
    }
    selected
}

/// Select up to `per_name_limit` messages for each named speaker, ordered by
/// query overlap within each session and round-robined across sessions. This
/// keeps broad biographical evidence instead of only the most similar turns.
pub fn select_entity_messages(
    entries: &[EntityEntry],
    names: &[String],
    query: &str,
    per_name_limit: usize,
) -> Vec<EntityEntry> {
    let mut selected = Vec::new();
    for name in names {
        let candidates: Vec<EntityEntry> = entries
            .iter()
            .filter(|entry| {
                message_speaker(entry)
                    .map(|speaker| speaker.to_ascii_lowercase())
                    .as_deref()
                    == Some(name.as_str())
            })
            .cloned()
            .collect();
        selected.extend(select_session_diverse_candidates(
            candidates,
            query,
            per_name_limit,
        ));
    }
    selected
}

fn result_source_key(result: &SearchResult) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&result.content)
        && let Some(id) = value.get("id").and_then(|value| value.as_str())
    {
        return format!("message:{id}");
    }
    format!("result:{}", result.id)
}

fn entry_source_key(entry: &EntityEntry) -> String {
    if let Some(message) = parse_message_context(entry)
        && let Some(id) = message.id
    {
        return format!("message:{id}");
    }
    format!("entity:{}", entry.entity_id)
}

pub(crate) fn entry_to_result(entry: &EntityEntry) -> SearchResult {
    SearchResult {
        fetch_id: None,
        id: entry.entity_id,
        source: "entity_multihop".to_string(),
        memory_kind: "episodic".to_string(),
        content: entry.context_snippet.clone(),
        score: 0.0,
        result_type: "entity".to_string(),
        document_id: None,
        prev_chunk_id: None,
        next_chunk_id: None,
        hint: None,
        expanded_context: Vec::new(),
    }
}

// Prefer redundant standalone turns. A date-specific query may also
// replace a lower-ranked turn from a different month, never a chunk,
// an undated hit, or a hit from the requested month.
fn replaceable_turns(
    retained: &[SearchResult],
    prefix: usize,
    expected: Option<&(String, String)>,
) -> (HashSet<String>, Vec<usize>) {
    let mut covered = HashSet::new();
    let mut turns = Vec::new();
    for (index, hit) in retained.iter().enumerate() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&hit.content) else {
            continue;
        };
        if let Some(ids) = value["source_message_ids"].as_array() {
            covered.extend(
                ids.iter()
                    .filter_map(|id| id.as_str())
                    .filter(|id| !id.is_empty())
                    .map(|id| format!("message:{id}")),
            );
        } else if index >= prefix
            && let Some(id) = value["id"].as_str()
        {
            let outside = expected.is_some_and(|anchor| {
                value["timestamp"]
                    .as_str()
                    .and_then(temporal_anchor)
                    .is_some_and(|actual| &actual != anchor)
            });
            turns.push((index, format!("message:{id}"), outside));
        }
    }
    let mut distant = Vec::new();
    let mut redundant = Vec::new();
    for (index, key, outside) in turns {
        if covered.contains(&key) {
            redundant.push(index);
        } else if outside {
            distant.push(index);
        }
    }
    distant.extend(redundant);
    (covered, distant)
}

/// Keep every unique source turn, including the entity expansion just
/// selected. A document hit can represent one turn or an entire chunk,
/// so use its source IDs rather than its result type to detect redundancy.
pub(crate) fn merge_ontology(
    mut hits: Vec<SearchResult>,
    rows: &[EntityEntry],
    limit: usize,
    cfg: &EntityMultiHopConfig,
) -> Vec<SearchResult> {
    hits.truncate(limit);
    let prefix = cfg.baseline_keep.min(hits.len());
    let (covered, mut slots) = replaceable_turns(&hits, prefix, None);
    // Prefer the lowest-ranked redundant turns. Non-dialogue entities
    // remain eligible for displacement in ordinary document searches.
    slots.reverse();
    slots.extend((prefix..hits.len()).rev().filter(|&i| {
        let hit = &hits[i];
        hit.result_type == "entity"
            && hit.document_id.is_none()
            && hit.source != "entity_multihop"
            && !serde_json::from_str::<serde_json::Value>(&hit.content)
                .is_ok_and(|v| v.get("id").is_some() || v.get("source_message_ids").is_some())
    }));
    let budget = cfg.entity_slots.min(limit - hits.len() + slots.len());
    let mut keys: HashSet<_> = hits.iter().map(result_source_key).collect();
    let mut ids: HashSet<_> = hits.iter().map(|r| r.id).collect();
    let additions: Vec<_> = rows
        .iter()
        .filter(|row| {
            let key = entry_source_key(row);
            !covered.contains(&key)
                && !ids.contains(&row.entity_id)
                && keys.insert(key)
                && ids.insert(row.entity_id)
        })
        .take(budget)
        .map(|row| {
            let mut hit = entry_to_result(row);
            hit.source = "ontology_multihop".into();
            hit
        })
        .collect();
    let remove = (hits.len() + additions.len()).saturating_sub(limit);
    let drop: HashSet<_> = slots.into_iter().take(remove).collect();
    let mut kept: Vec<_> = hits
        .into_iter()
        .enumerate()
        .filter_map(|(i, h)| (!drop.contains(&i)).then_some(h))
        .collect();
    kept.splice(prefix..prefix, additions);
    kept
}

fn merge_with_anchor(
    baseline: Vec<SearchResult>,
    entity_entries: &[EntityEntry],
    baseline_keep: usize,
    entity_slots: usize,
    limit: usize,
    anchor: Option<(String, String)>,
) -> Vec<SearchResult> {
    let mut seen = HashSet::new();
    let retained: Vec<_> = baseline
        .into_iter()
        .filter(|hit| seen.insert(result_source_key(hit)))
        .take(limit)
        .collect();
    let prefix = baseline_keep.min(retained.len());
    let (covered, mut replaceable) = replaceable_turns(&retained, prefix, anchor.as_ref());
    let budget = entity_slots.min(limit - retained.len() + replaceable.len());
    let additions: Vec<_> = entity_entries
        .iter()
        .filter(|entry| {
            let key = entry_source_key(entry);
            !covered.contains(&key) && seen.insert(key)
        })
        .take(budget)
        .map(entry_to_result)
        .collect();
    let remove = (retained.len() + additions.len()).saturating_sub(limit);
    let drop: HashSet<_> = replaceable.drain(replaceable.len() - remove..).collect();
    let mut kept: Vec<_> = retained
        .into_iter()
        .enumerate()
        .filter_map(|(i, r)| (!drop.contains(&i)).then_some(r))
        .collect();
    kept.splice(prefix..prefix, additions);
    kept
}

#[derive(Debug)]
struct IndexedCandidates {
    entries: Vec<EntityEntry>,
    names: Vec<String>,
    scanned: usize,
}

fn query_index_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = content_terms(query)
        .into_iter()
        .filter(|term| term.len() > 1 && !term.chars().all(|ch| ch.is_ascii_digit()))
        .collect();
    terms.sort();
    terms.truncate(16);
    terms
}

fn anchor_bucket(month: &str, year: &str) -> Option<String> {
    let month = MONTHS
        .iter()
        .position(|(full, _)| *full == month)
        .map(|index| index as u32 + 1)?;
    let year = year.parse::<u32>().ok()?;
    Some(format!("{year:04}-{month:02}"))
}

// Dream indexes nominate IDs. The joint ranker already owns their session
// snapshot, so reuse those rows for every hop and recheck the final page.
async fn candidate_rows<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    ids: &[Uuid],
    snapshot: Option<&turns::Snapshot>,
) -> anyhow::Result<Vec<EntityEntry>> {
    if let Some(data) = snapshot {
        return Ok(data.lookup(ids));
    }
    storage.entity_get_batch(ctx, session, ids).await
}

/// One question about one session.
pub(crate) struct Lookup<'a, S: ?Sized> {
    pub storage: &'a S,
    pub ctx: &'a TenantContext,
    pub session_id: Uuid,
    pub query: &'a str,
}

// Derived impls would require `S: Copy`.
impl<S: ?Sized> Clone for Lookup<'_, S> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<S: ?Sized> Copy for Lookup<'_, S> {}

async fn load_indexed_candidates<S: Storage + ?Sized>(
    lookup: Lookup<'_, S>,
    plan: RetrievalPlan,
    max_scan: usize,
    snapshot: Option<&turns::Snapshot>,
) -> Option<IndexedCandidates> {
    let Lookup {
        storage,
        ctx,
        session_id,
        query,
    } = lookup;
    let terms = query_index_terms(query);
    if terms.is_empty() {
        return None;
    }

    let mut names = Vec::new();
    let mut entity_ids = Vec::new();
    let mut found_index = false;
    if plan.use_temporal_index {
        // A question that names no date has no bucket to read.
        let (month, year) = temporal_anchor(query)?;
        let bucket = anchor_bucket(&month, &year);
        let indexes = index_read(
            crate::dream_pipeline::load_temporal_indexes(storage, ctx, session_id, &terms).await,
            "temporal",
            session_id,
        )?;
        // Older dream runs wrote source IDs but no entity pointers. Let the
        // caller fall back to the compatibility scan for those sessions.
        if !indexes.is_empty() && indexes.iter().any(|index| !index.entity_buckets.is_empty()) {
            found_index = true;
            for index in indexes {
                if let Some(ids) = bucket.as_ref().and_then(|b| index.entity_buckets.get(b)) {
                    entity_ids.extend(ids.iter().copied());
                    names.push(index.speaker);
                }
            }
        }
    }
    if !found_index && plan.use_spatial_index {
        let indexes = index_read(
            crate::dream_pipeline::load_spatial_indexes(storage, ctx, session_id, &terms).await,
            "spatial",
            session_id,
        )?;
        if indexes.iter().any(|index| !index.entity_ids.is_empty()) {
            found_index = true;
            for index in indexes {
                names.push(index.place);
                entity_ids.extend(index.entity_ids);
            }
        }
    }
    if !found_index {
        let indexes = index_read(
            crate::dream_pipeline::load_speaker_indexes(storage, ctx, session_id, &terms).await,
            "speaker",
            session_id,
        )?;
        if !indexes.is_empty() && indexes.iter().any(|index| !index.entity_ids.is_empty()) {
            found_index = true;
            for index in indexes {
                names.push(index.speaker);
                entity_ids.extend(index.entity_ids);
            }
        }
    }
    // Relation indexes are keyed by entity/subject name, so they can add
    // evidence for any multihop shape without a full session scan.
    if let Some(indexes) = index_read(
        crate::dream_pipeline::load_relation_indexes(storage, ctx, session_id, &terms).await,
        "relation",
        session_id,
    ) {
        for index in indexes {
            if index.entity_ids.is_empty() {
                continue;
            }
            found_index = true;
            if !index.subject_name.is_empty() {
                names.push(index.subject_name);
            }
            entity_ids.extend(index.entity_ids);
        }
    }
    if !found_index {
        return None;
    }

    names.sort();
    names.dedup();
    entity_ids.sort();
    entity_ids.dedup();
    let scanned = entity_ids.len();
    entity_ids.truncate(max_scan);
    let mut entries = index_read(
        candidate_rows(storage, ctx, session_id, &entity_ids, snapshot).await,
        "indexed entity batch",
        session_id,
    )?;
    entries.retain(|e| {
        e.session_id == session_id && e.tenant_id == ctx.tenant_id && e.state.is_retrievable()
    });
    Some(IndexedCandidates {
        entries,
        names,
        scanned,
    })
}

/// An index read on the search path. A failure degrades the query to the
/// compatibility scan (the designed fallback) and is logged, never silent.
fn index_read<T>(result: anyhow::Result<T>, index: &str, session_id: Uuid) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::warn!(%session_id, index, error = %format!("{error:#}"), "multihop index read failed; falling back to the session scan");
            None
        }
    }
}

/// The route policy is a shadow hint; without it search runs unhinted. A
/// failed read is logged so "no hint" is never mistaken for "no policy".
fn policy_unavailable(session_id: Uuid, error: &anyhow::Error) -> Option<RoutePolicy> {
    tracing::warn!(%session_id, error = %format!("{error:#}"), "route policy read failed; searching without a route hint");
    None
}

/// The page to expand, and what may be reused while expanding it.
pub(crate) struct Expansion<'a> {
    pub baseline: Vec<SearchResult>,
    pub limit: usize,
    pub config: &'a EntityMultiHopConfig,
    pub cache: Option<&'a EntityScanCache>,
    pub plan_cache: Option<&'a QueryPlanCache>,
    /// Extra candidates for a later ranking step.
    pub pool: Option<&'a mut Vec<SearchResult>>,
    pub query_embedding: Option<&'a [f32]>,
    pub snapshot: Option<&'a turns::Snapshot>,
}

#[cfg(test)]
impl<'a> Expansion<'a> {
    fn new(baseline: Vec<SearchResult>, limit: usize, config: &'a EntityMultiHopConfig) -> Self {
        Self {
            baseline,
            limit,
            config,
            cache: None,
            plan_cache: None,
            pool: None,
            query_embedding: None,
            snapshot: None,
        }
    }
}

pub(crate) async fn expand<S: Storage + ?Sized>(
    lookup: Lookup<'_, S>,
    expansion: Expansion<'_>,
) -> (Vec<SearchResult>, EntityMultiHopReport) {
    let Lookup {
        storage,
        ctx,
        session_id,
        query,
    } = lookup;
    let Expansion {
        baseline,
        limit,
        config,
        cache,
        plan_cache,
        pool,
        query_embedding,
        snapshot,
    } = expansion;
    if !config.enabled || config.entity_slots == 0 || limit == 0 {
        return (baseline, EntityMultiHopReport::disabled());
    }
    let plan = plan_cache
        .map(|cache| cache.get(query))
        .unwrap_or_else(|| plan_for_query(query));
    let policy = if let Some(cache) = plan_cache {
        match cache.cached_policy(ctx.tenant_id, session_id) {
            Some(policy) => policy,
            None => {
                match crate::dream_pipeline::load_route_policy(storage, ctx, session_id).await {
                    Ok(policy) => {
                        cache.cache_policy(ctx.tenant_id, session_id, policy.clone());
                        policy
                    }
                    // Not cached: a transient read failure must not pin "no
                    // policy" for the cache's lifetime.
                    Err(error) => policy_unavailable(session_id, &error),
                }
            }
        }
    } else {
        crate::dream_pipeline::load_route_policy(storage, ctx, session_id)
            .await
            .unwrap_or_else(|error| policy_unavailable(session_id, &error))
    };
    let shadow_route = policy
        .as_ref()
        .and_then(|policy| policy.route_hint(plan.shape))
        .map(str::to_string);
    if !plan.use_multihop {
        let mut report = EntityMultiHopReport {
            enabled: true,
            mode: ExpansionMode::None,
            names: Vec::new(),
            scanned: 0,
            selected: 0,
            baseline_keep: config.baseline_keep,
            entity_slots: config.entity_slots,
            index_used: false,
            shadow_route,
        };
        // Precise lookups retain their ordinary fallback. Only an opted-in
        // joint ranker can consider extra topical hits on this route.
        if let Some(pool) = pool
            && let Some(indexed) = load_indexed_candidates(
                lookup,
                RetrievalPlan::for_shape(QueryShape::Inference),
                config.max_scan,
                snapshot,
            )
            .await
        {
            let terms = linked::topics(query, &indexed.names);
            let hits = linked::additional(
                &indexed.entries,
                &[],
                &indexed.names,
                &terms,
                &BTreeMap::new(),
            );
            report.scanned = indexed.scanned;
            report.index_used = true;
            report.names = indexed.names;
            report.selected = hits.len();
            pool.extend(hits.into_iter().map(entry_to_result));
            report.selected +=
                semantic::extend(pool, &indexed.entries, query, query_embedding, limit);
        }
        return (baseline, report);
    }
    let mode = if plan.use_temporal_index {
        ExpansionMode::Temporal
    } else {
        ExpansionMode::Inference
    };

    if let Some(mut indexed) =
        load_indexed_candidates(lookup, plan, config.max_scan, snapshot).await
    {
        let selected_entries = match mode {
            ExpansionMode::Inference => {
                let mut selected = select_entity_messages(
                    &indexed.entries,
                    &indexed.names,
                    query,
                    PER_NAME_SELECTION,
                );
                linked::follow(
                    lookup,
                    &mut indexed,
                    &mut selected,
                    config.max_scan,
                    snapshot,
                )
                .await;
                selected
            }
            ExpansionMode::Temporal => temporal_anchor(query)
                .map(|(m, y)| {
                    select_temporal_messages(
                        &indexed.entries,
                        &indexed.names,
                        query,
                        &m,
                        &y,
                        PER_NAME_SELECTION,
                    )
                })
                .unwrap_or_default(),
            ExpansionMode::None => Vec::new(),
        };
        let names = indexed.names;
        let scanned = indexed.scanned;
        let mut selected = selected_entries.len();
        if let Some(pool) = pool {
            pool.extend(selected_entries.iter().map(entry_to_result));
            // Keep date-constrained questions on verified temporal evidence.
            if mode == ExpansionMode::Inference {
                selected += semantic::extend(pool, &indexed.entries, query, query_embedding, limit);
            }
        }
        let merged = merge_with_anchor(
            baseline,
            &selected_entries,
            config.baseline_keep,
            config.entity_slots,
            limit,
            temporal_anchor(query),
        );
        return (
            merged,
            EntityMultiHopReport {
                enabled: true,
                mode,
                names,
                scanned,
                selected,
                baseline_keep: config.baseline_keep,
                entity_slots: config.entity_slots,
                index_used: true,
                shadow_route: shadow_route.clone(),
            },
        );
    }

    // Compatibility path: sessions that have not dreamed yet (or indexes
    // written before entity pointers were added) still get the bounded scan.
    let entries = if let Some(data) = snapshot {
        data.rows.clone()
    } else {
        match scan_for_expansion(storage, ctx, session_id, config.max_scan, cache).await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error,"entity multihop scan failed; returning baseline results");
                return (baseline, EntityMultiHopReport::disabled());
            }
        }
    };
    let scanned = entries.len();
    let names = detect_query_speakers(query, &entries);
    if names.is_empty() {
        return (
            baseline,
            EntityMultiHopReport {
                enabled: true,
                mode,
                names,
                scanned,
                selected: 0,
                baseline_keep: config.baseline_keep,
                entity_slots: config.entity_slots,
                index_used: false,
                shadow_route: shadow_route.clone(),
            },
        );
    }
    let selected_entries = match mode {
        ExpansionMode::Inference => {
            let mut selected = select_entity_messages(&entries, &names, query, PER_NAME_SELECTION);
            let terms = linked::topics(query, &names);
            let links = linked::anchors(&selected, &names, &terms);
            let extra = linked::additional(&entries, &selected, &names, &terms, &links);
            selected.extend(extra.into_iter().cloned());
            selected
        }
        ExpansionMode::Temporal => {
            let Some((month, year)) = temporal_anchor(query) else {
                return (baseline, EntityMultiHopReport::disabled());
            };
            select_temporal_messages(&entries, &names, query, &month, &year, PER_NAME_SELECTION)
        }
        ExpansionMode::None => Vec::new(),
    };
    if selected_entries.is_empty() {
        return (
            baseline,
            EntityMultiHopReport {
                enabled: true,
                mode,
                names,
                scanned,
                selected: 0,
                baseline_keep: config.baseline_keep,
                entity_slots: config.entity_slots,
                index_used: false,
                shadow_route: shadow_route.clone(),
            },
        );
    }
    let selected = selected_entries.len();
    if let Some(pool) = pool {
        pool.extend(selected_entries.iter().map(entry_to_result));
    }
    let merged = merge_with_anchor(
        baseline,
        &selected_entries,
        config.baseline_keep,
        config.entity_slots,
        limit,
        temporal_anchor(query),
    );
    (
        merged,
        EntityMultiHopReport {
            enabled: true,
            mode,
            names,
            scanned,
            selected,
            baseline_keep: config.baseline_keep,
            entity_slots: config.entity_slots,
            index_used: false,
            shadow_route,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::Timestamp;

    fn entry(id: u128, speaker: &str, session: &str, message_id: &str, text: &str) -> EntityEntry {
        let context = serde_json::json!({
            "id": message_id,
            "speaker": speaker,
            "session_id": session,
            "content": text,
            "timestamp": "1:00 pm on 1 January, 2023",
        });
        EntityEntry {
            tenant_id: Uuid::nil(),
            entity_id: Uuid::from_u128(id),
            session_id: Uuid::nil(),
            entity_name: message_id.to_string(),
            entity_type: "document".to_string(),
            source_fold_id: None,
            context_snippet: context.to_string(),
            entity_embedding: None,
            confidence: 1.0,
            state: crate::types::MemoryState::Active,
            created_at: Timestamp::from_second(id as i64).unwrap(),
            description: None,
            description_embedding: None,
            tags: Vec::new(),
            properties: serde_json::Value::Null,
            content_hash: None,
            updated_at: None,
            scope: crate::types::EntityScope::Session,
            ingested_by_session: None,
        }
    }

    #[test]
    fn detects_only_speakers_named_by_query() {
        let entries = vec![
            entry(1, "Kirsty", "session_1", "s1:1", "hello"),
            entry(2, "Dorothy", "session_1", "s1:2", "hi"),
        ];
        assert_eq!(
            detect_query_speakers("How old is Kirsty?", &entries),
            vec!["kirsty".to_string()]
        );
        // "May" is a month here, not a speaker, so it must not match.
        assert_eq!(
            detect_query_speakers("What happened in May?", &entries),
            Vec::<String>::new()
        );
        assert_eq!(
            detect_query_speakers("kirsty and dorothy", &entries),
            vec!["dorothy".to_string(), "kirsty".to_string()]
        );
    }

    #[test]
    fn selects_session_diverse_messages_for_named_speaker() {
        let entries = vec![
            entry(1, "Kirsty", "session_1", "s1:1", "studying engineering"),
            entry(2, "Kirsty", "session_1", "s1:2", "unrelated"),
            entry(3, "Kirsty", "session_2", "s2:1", "engineering student"),
            entry(4, "Dorothy", "session_2", "s2:2", "engineering"),
            entry(5, "Kirsty", "session_10", "s10:1", "another session"),
        ];
        let selected =
            select_entity_messages(&entries, &["kirsty".into()], "kirsty engineering", 3);
        let ids: Vec<String> = selected
            .iter()
            .filter_map(|entry| parse_message_context(entry)?.id)
            .collect();
        assert_eq!(ids, vec!["s1:1", "s2:1", "s10:1"]);
        assert!(selected.iter().all(|entry| entry.entity_type == "document"));
    }

    #[test]
    fn ontology_only_trades_redundant_turns_for_new_evidence() {
        let msg = |n: u128| entry(n, "Jo", "S", &format!("m{n}"), "text");
        let mut chunk = entry_to_result(&msg(10));
        chunk.content = r#"{"source_message_ids":["m1","m2"]}"#.into();
        let mut redundant = entry_to_result(&msg(1));
        redundant.result_type = "document_chunk".into();
        redundant.document_id = Some(redundant.id);
        let unique = entry_to_result(&msg(3));
        let cfg = EntityMultiHopConfig {
            baseline_keep: 1,
            entity_slots: 2,
            ..Default::default()
        };
        let out = merge_ontology(
            vec![chunk.clone(), redundant, unique.clone()],
            &[msg(2), msg(4), msg(5)],
            3,
            &cfg,
        );
        assert_eq!(
            out.iter().map(|r| r.id.as_u128()).collect::<Vec<_>>(),
            [10, 4, 3]
        );
        assert_eq!(out[1].source, "ontology_multihop");
        let full = merge_ontology(vec![chunk, unique.clone()], &[msg(4)], 2, &cfg);
        assert_eq!(full[1].id, unique.id);
        let short = merge_ontology(vec![unique], &[msg(4)], 2, &cfg);
        assert_eq!(short.len(), 2);
    }

    #[test]
    fn coverage_preserves_chunks_and_adds_only_novel_evidence() {
        let msg = |n: u128| entry(n, "Jo", "S", &format!("m{n}"), "text");
        let mut chunk = entry_to_result(&msg(10));
        chunk.content = r#"{"source_message_ids":["m1","m2"]}"#.into();
        let baseline = vec![
            entry_to_result(&msg(3)),
            entry_to_result(&msg(1)),
            chunk.clone(),
        ];
        let out = merge_with_anchor(baseline, &[msg(2), msg(4)], 1, 1, 3, None);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].id, Uuid::from_u128(3));
        assert!(out.iter().any(|r| r.id == chunk.id));
        assert!(out.iter().any(|r| r.id == Uuid::from_u128(4)));
        let full = merge_with_anchor(
            vec![entry_to_result(&msg(3)), chunk.clone()],
            &[msg(4)],
            1,
            1,
            2,
            None,
        );
        assert_eq!(full[1].id, chunk.id);
    }

    #[test]
    fn coverage_temporal_protects_same_month_and_undated_turns() {
        let msg = |n: u128| entry(n, "Jo", "S", &format!("m{n}"), "text");
        let mut old = entry_to_result(&msg(1));
        old.content = r#"{"id":"m1","timestamp":"1 February 2023"}"#.into();
        let mut undated = entry_to_result(&msg(3));
        undated.content = r#"{"id":"m3"}"#.into();
        let result = merge_with_anchor(
            vec![old, entry_to_result(&msg(2)), undated],
            &[msg(4), msg(5)],
            0,
            2,
            3,
            temporal_anchor("January 2023"),
        );
        assert_eq!(
            result.iter().map(|r| r.id.as_u128()).collect::<Vec<_>>(),
            [4, 2, 3]
        );
    }

    #[test]
    fn coverage_routes_count_and_comparison_questions() {
        for q in [
            "How many trips did Jo take?",
            "Which port did both crews visit?",
            "What are Jo's hobbies?",
        ] {
            assert_eq!(classify_query_shape(q), QueryShape::Aggregation);
        }
        assert_eq!(classify_query_shape("What is a booth?"), QueryShape::Direct);
    }

    #[test]
    fn merge_protects_baseline_and_fills_entity_slots() {
        let baseline = vec![
            SearchResult {
                fetch_id: None,
                id: Uuid::from_u128(100),
                source: "test".into(),
                memory_kind: "episodic".into(),
                content: serde_json::json!({"id": "s1:1", "content": "a"}).to_string(),
                score: 1.0,
                result_type: "entity".into(),
                document_id: None,
                prev_chunk_id: None,
                next_chunk_id: None,
                hint: None,
                expanded_context: Vec::new(),
            },
            SearchResult {
                fetch_id: None,
                id: Uuid::from_u128(101),
                source: "test".into(),
                memory_kind: "episodic".into(),
                content: serde_json::json!({"id": "s1:2", "content": "b"}).to_string(),
                score: 0.9,
                result_type: "entity".into(),
                document_id: None,
                prev_chunk_id: None,
                next_chunk_id: None,
                hint: None,
                expanded_context: Vec::new(),
            },
        ];
        let entries = vec![entry(1, "Kirsty", "session_1", "s2:1", "c")];
        let merged = merge_with_anchor(baseline, &entries, 1, 1, 3, None);
        let ids: Vec<String> = merged.iter().map(result_source_key).collect();
        assert_eq!(ids, vec!["message:s1:1", "message:s2:1", "message:s1:2"]);
    }

    #[test]
    fn merge_caps_derived_entries_to_configured_slots() {
        let baseline: Vec<SearchResult> = (0..6)
            .map(|index| SearchResult {
                fetch_id: None,
                id: Uuid::from_u128(index + 1),
                source: "test".into(),
                memory_kind: "episodic".into(),
                content: serde_json::json!({
                    "id": format!("s1:{index}"),
                    "content": "baseline"
                })
                .to_string(),
                score: 1.0 - index as f64 / 10.0,
                result_type: "entity".into(),
                document_id: None,
                prev_chunk_id: None,
                next_chunk_id: None,
                hint: None,
                expanded_context: Vec::new(),
            })
            .collect();
        let entries: Vec<EntityEntry> = (10..15)
            .map(|index| {
                entry(
                    index,
                    "Kirsty",
                    "session_1",
                    &format!("s2:{index}"),
                    "derived",
                )
            })
            .collect();

        let merged = merge_with_anchor(baseline, &entries, 2, 2, 8, None);
        let ids: Vec<String> = merged.iter().map(result_source_key).collect();

        assert_eq!(
            ids,
            vec![
                "message:s1:0",
                "message:s1:1",
                "message:s2:10",
                "message:s2:11",
                "message:s1:2",
                "message:s1:3",
                "message:s1:4",
                "message:s1:5",
            ]
        );
    }

    #[test]
    fn temporal_selection_prefers_matching_speaker_and_month() {
        let mut january = entry(1, "Kirsty", "session_1", "s1:1", "beekeeping project");
        january.context_snippet = serde_json::json!({
            "id": "s1:1", "speaker": "Kirsty", "session_id": "session_1",
            "content": "beekeeping project", "timestamp": "9:00 am on 5 January, 2023"
        })
        .to_string();
        let mut may = entry(2, "Kirsty", "session_5", "s5:1", "beekeeping update");
        may.context_snippet = serde_json::json!({
            "id": "s5:1", "speaker": "Kirsty", "session_id": "session_5",
            "content": "beekeeping update", "timestamp": "9:00 am on 24 May, 2023"
        })
        .to_string();
        let entries = vec![january, may];
        let selected = select_temporal_messages(
            &entries,
            &["kirsty".to_string()],
            "What was Kirsty doing in May 2023?",
            "may",
            "2023",
            20,
        );
        let ids: Vec<String> = selected
            .iter()
            .filter_map(|entry| parse_message_context(entry)?.id)
            .collect();
        assert_eq!(ids, vec!["s5:1"]);
    }

    #[test]
    fn raw_source_properties_supply_speaker_for_selection() {
        let mut raw = entry(1, "", "session_1", "s1:1", "studying engineering");
        raw.context_snippet = serde_json::json!({
            "id": "s1:1",
            "session_id": "session_1",
            "content": "studying engineering",
            "timestamp": "1:00 pm on 1 January, 2023",
        })
        .to_string();
        raw.properties = serde_json::json!({"speaker": "Kirsty"});
        let selected = select_entity_messages(&[raw], &["kirsty".into()], "kirsty", 5);
        assert_eq!(selected.len(), 1);
    }

    #[test]
    fn query_shapes_cover_temporal_inference_aggregation_and_direct() {
        assert_eq!(
            classify_query_shape("Which harbour was Emil painting in May 2023?"),
            QueryShape::Temporal
        );
        assert_eq!(
            classify_query_shape("Would Kirsty probably enjoy a beekeeping course?"),
            QueryShape::Inference
        );
        assert_eq!(
            classify_query_shape("What crafts has Matilda taught at the library?"),
            QueryShape::Aggregation
        );
        assert_eq!(
            classify_query_shape("Does Alice still like coffee?"),
            QueryShape::StateChange
        );
        assert_eq!(
            classify_query_shape("Where did Emil go?"),
            QueryShape::Spatial
        );
        assert_eq!(
            classify_query_shape("What did Adelaide engrave?"),
            QueryShape::Direct
        );
        assert!(!plan_for_query("What did Adelaide engrave?").use_multihop);
        assert!(plan_for_query("Would Kirsty probably enjoy a beekeeping course?").use_multihop);
    }

    /// The router is structural, not a phrase list. A set question about any plural noun is an
    /// aggregation, whatever the noun is; a topic word
    /// alone ("personality", "how old") makes nothing an inference.
    #[test]
    fn query_shapes_come_from_structure_not_from_topics() {
        for query in [
            "Which instruments does Matilda play?",
            "What kinds of games did Adelaide play?",
            "What sports has Emil tried?",
            "Which people came to the party?",
        ] {
            assert_eq!(
                classify_query_shape(query),
                QueryShape::Aggregation,
                "{query}"
            );
        }
        for query in [
            "How old is Kirsty?",
            "What is Adelaide's personality like?",
            "What is Ivor's sleeping pattern?",
            "What does Matilda do?",
            "What was the class about?",
        ] {
            assert_eq!(classify_query_shape(query), QueryShape::Direct, "{query}");
        }
    }

    #[test]
    fn query_plan_cache_reuses_shape() {
        let cache = QueryPlanCache::default();
        let first = cache.get("Would Kirsty probably enjoy a beekeeping course?");
        let second = cache.get("  would kirsty probably enjoy a beekeeping course?  ");
        assert_eq!(first, second);
        assert!(first.use_multihop);
        assert_eq!(first.shape, QueryShape::Inference);
    }

    /// The policy cache holds at most its capacity, however many sessions
    /// search (it grew without bound).
    #[test]
    fn the_policy_cache_is_bounded() {
        let cache = QueryPlanCache::default();
        let tenant = Uuid::new_v4();
        let sessions: Vec<Uuid> = (0..POLICY_CACHE_CAPACITY + 50)
            .map(|_| Uuid::new_v4())
            .collect();
        for session in &sessions {
            cache.cache_policy(tenant, *session, None);
        }
        assert!(cache.policy.load().len() <= POLICY_CACHE_CAPACITY);
        // The newest is kept; a cached "no policy" reads as Some(None).
        assert_eq!(
            cache.cached_policy(tenant, *sessions.last().unwrap()),
            Some(None)
        );
        assert_eq!(cache.cached_policy(tenant, Uuid::new_v4()), None);
    }

    #[test]
    fn config_defaults_off() {
        assert!(!EntityMultiHopConfig::default().enabled);
    }

    #[tokio::test]
    async fn semantic_pool_finds_indirect_answers_without_changing_direct_fallback() {
        let storage = crate::storage::MockStorage::default();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let mut rows = Vec::new();
        for (i, (speaker, text, vector)) in [
            ("Mira", "My sedan", vec![1., 0.]),
            ("Mira", "I bought a hatchback", vec![0.9, 0.1]),
            ("Mira", "I moved", vec![0.1, 0.9]),
            ("Mira", "Missing dimension", vec![1.]),
            ("Sam", "My coupe", vec![1., 0.]),
            ("Mira", "Degenerate", vec![0., 0.]),
        ]
        .into_iter()
        .enumerate()
        {
            let mut row = indexed_entry(
                ctx.tenant_id,
                sid,
                i as u128 + 1,
                speaker,
                &format!("m{i}"),
                "2024-04-03T12:00:00Z",
                text,
            );
            row.entity_embedding = Some(vector);
            storage.entity_put(&ctx, &row).await.unwrap();
            rows.push(row);
        }
        crate::dream_pipeline::index_stream::index_names(&storage, &ctx, sid)
            .await
            .unwrap();
        let config = EntityMultiHopConfig {
            enabled: true,
            ..Default::default()
        };
        let mut chunk = entry_to_result(&rows[5]);
        chunk.content = r#"{"source_message_ids":["m0"]}"#.into();
        let mut pool = vec![chunk.clone()];
        let (page, report) = expand(
            Lookup {
                storage: &storage,
                ctx: &ctx,
                session_id: sid,
                query: "What vehicle does Mira drive?",
            },
            Expansion {
                pool: Some(&mut pool),
                query_embedding: Some(&[1., 0.]),
                ..Expansion::new(vec![chunk], 1, &config)
            },
        )
        .await;
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, rows[5].entity_id);
        assert_eq!(report.selected, 1);
        assert_eq!(pool.len(), 2);
        assert_eq!(pool[1].id, rows[1].entity_id);
    }

    fn indexed_entry(
        tenant: Uuid,
        session: Uuid,
        id: u128,
        speaker: &str,
        message_id: &str,
        timestamp: &str,
        text: &str,
    ) -> EntityEntry {
        let mut entry = entry(id, speaker, "session_1", message_id, text);
        entry.tenant_id = tenant;
        entry.session_id = session;
        entry.context_snippet = serde_json::json!({
            "id": message_id,
            "speaker": speaker,
            "session_id": "session_1",
            "content": text,
            "timestamp": timestamp,
        })
        .to_string();
        entry
    }

    #[tokio::test]
    async fn expansion_second_hop_follows_a_topic_to_another_speaker() {
        let storage = crate::storage::MockStorage::default();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let rows = [
            ("Mira", "My telescope project is with Rowan."),
            ("Rowan", "I calibrate the telescope mirrors."),
            ("Rowan", "I enjoy swimming."),
            ("Ravi", "My telescope is red."),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (s, t))| {
            indexed_entry(
                ctx.tenant_id,
                sid,
                i as u128 + 1,
                s,
                &format!("m{i}"),
                "2024-04-03T12:00:00Z",
                t,
            )
        })
        .collect::<Vec<_>>();
        for e in &rows {
            storage.entity_put(&ctx, e).await.unwrap();
        }
        crate::dream_pipeline::index_stream::index_names(&storage, &ctx, sid)
            .await
            .unwrap();
        let mut config = EntityMultiHopConfig {
            enabled: true,
            ..Default::default()
        };
        let mut pool = vec![];
        let (page, _) = expand(
            Lookup {
                storage: &storage,
                ctx: &ctx,
                session_id: sid,
                query: "What is Mira's project?",
            },
            Expansion {
                pool: Some(&mut pool),
                query_embedding: None,
                ..Expansion::new(vec![], 5, &config)
            },
        )
        .await;
        assert!(page.is_empty());
        assert_eq!(
            pool.iter().map(|h| h.id).collect::<Vec<_>>(),
            [rows[0].entity_id]
        );
        for n in [1, 10] {
            config.max_scan = n;
            let (hits, report) = expand(
                Lookup {
                    storage: &storage,
                    ctx: &ctx,
                    session_id: sid,
                    query: "What would Mira need for the project?",
                },
                Expansion::new(vec![], 5, &config),
            )
            .await;
            assert!(report.index_used);
            assert_eq!(
                hits.iter().map(|h| h.id).collect::<Vec<_>>(),
                rows[..n.min(2)]
                    .iter()
                    .map(|e| e.entity_id)
                    .collect::<Vec<_>>()
            );
        }
    }

    #[tokio::test]
    async fn direct_plan_skips_scan_and_dream_indexes_answer_multihop() {
        use crate::storage::MockStorage;

        let storage = MockStorage::default();
        let tenant = Uuid::new_v4();
        let session = Uuid::new_v4();
        let ctx = TenantContext {
            tenant_id: tenant,
            session_origin: "test".into(),
        };
        let entries = vec![
            indexed_entry(
                tenant,
                session,
                1,
                "Kirsty",
                "s1:1",
                "8 May, 2023",
                "Kirsty is studying engineering",
            ),
            indexed_entry(
                tenant,
                session,
                2,
                "Kirsty",
                "s2:1",
                "24 May, 2023",
                "Kirsty enjoys hiking",
            ),
            indexed_entry(
                tenant,
                session,
                3,
                "Dorothy",
                "s2:2",
                "24 May, 2023",
                "Dorothy likes coffee",
            ),
        ];
        for entry in &entries {
            storage.entity_put(&ctx, entry).await.unwrap();
        }
        crate::dream_pipeline::index_stream::index_names(&storage, &ctx, session)
            .await
            .unwrap();
        let config = EntityMultiHopConfig {
            enabled: true,
            ..EntityMultiHopConfig::default()
        };

        let (results, report) = expand(
            Lookup {
                storage: &storage,
                ctx: &ctx,
                session_id: session,
                query: "What would Kirsty probably study?",
            },
            Expansion::new(Vec::new(), 5, &config),
        )
        .await;
        assert!(report.index_used, "speaker index should answer the hop");
        assert_eq!(report.names, vec!["kirsty"]);
        assert_eq!(report.scanned, 2);
        assert_eq!(results.len(), 2);
        assert!(
            results
                .iter()
                .all(|result| result.source == "entity_multihop")
        );

        let (results, report) = expand(
            Lookup {
                storage: &storage,
                ctx: &ctx,
                session_id: session,
                query: "What did Kirsty do in May 2023?",
            },
            Expansion::new(Vec::new(), 5, &config),
        )
        .await;
        assert!(report.index_used, "temporal index should answer the hop");
        assert_eq!(report.scanned, 2);
        assert_eq!(results.len(), 2);

        let (results, report) = expand(
            Lookup {
                storage: &storage,
                ctx: &ctx,
                session_id: session,
                query: "What is Kirsty's favorite color?",
            },
            Expansion::new(Vec::new(), 5, &config),
        )
        .await;
        assert!(results.is_empty());
        assert_eq!(
            report.scanned, 0,
            "direct queries must not scan the session"
        );
        assert!(!report.index_used);
    }
}
