//! Session-local descriptive inference. Predicates are data, never rule text.
//! Promotion permits retrieval of live evidence only, never authorization.
mod denial;
pub(crate) mod evidence_graph;
mod frames;
pub(crate) mod registry;
mod stated;
mod structure;
use crate::{
    datalog,
    entity_extraction::content_hash,
    ontology_discovery::Profile,
    storage::Storage,
    types::{EntityEntry, FactSet, TenantContext, Term},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

mod pages;
pub mod planner;
const PAGE: usize = 512;
const MAX_JOIN: usize = 64;
const INDEX: &str = "dream_ontology_v1";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Alias {
    pub id: String,
    pub domain: Option<String>,
    pub range: Option<String>,
}

fn norm(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn canonical(p: &Profile, row: &Value) -> Option<String> {
    let label = row["predicate"].as_str()?;
    let Some(choices) = p.predicate_aliases.get(label) else {
        return Some(label.to_owned());
    };
    let mut matches = choices.iter().filter(|a| {
        a.domain
            .as_deref()
            .is_none_or(|d| row["observed_domain"] == d)
            && a.range
                .as_deref()
                .is_none_or(|r| row["observed_range"] == r)
    });
    let id = &matches.next()?.id;
    (matches.next().is_none() && !id.trim().is_empty()).then(|| id.clone())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Claim {
    // Snapshot rarity in thousandths. Never a truth score.
    #[serde(default)]
    surprise: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observation: Option<structure::Observation>,
    subject: String,
    predicate: String,
    object: String,
    // Preserve searchable spellings of normalized objects with their sources.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    spellings: BTreeMap<Uuid, String>,
    // One witness per distinct statement and source. Keep the source revision for live checks.
    witnesses: Vec<(Uuid, String)>,
}

impl Claim {
    // Monotone support score with one unit of uncertainty, not a calibrated probability.
    fn confidence(&self) -> f64 {
        let n = self.witnesses.len() as f64;
        n / (n + 1.)
    }
    fn tuple(&self) -> Vec<Term> {
        terms(&[&self.subject, &self.predicate, &self.object])
    }
}

/// What `entry` says, from the sentence rules and from `stated`.
fn observations(p: &Profile, entry: &EntityEntry, stated: Vec<Value>) -> (String, Vec<Value>) {
    let raw = &entry.context_snippet;
    let envelope = serde_json::from_str::<Value>(raw).unwrap_or_default();
    let text = envelope
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or(raw);
    let mut rows = p.discover(raw);
    stated::merge(&mut rows, stated);
    if envelope.get("@id").is_some() {
        return (content_hash(&envelope.to_string()), rows);
    }
    // A repeated conversational fragment may contain a verb without
    // identifying an entity. Only promote resolvable dialogue subjects.
    if let Some(speaker) = envelope["speaker"].as_str() {
        rows.retain(|row| {
            row["subject"].as_str().is_some_and(|subject| {
                subject.eq_ignore_ascii_case(speaker)
                    || (subject.starts_with(char::is_uppercase)
                        && p.named_entities.contains_key(&norm(subject)))
            })
        });
    }
    for clause in text.split_inclusive(['.', '!', '?', '\n']) {
        if let Some(speaker) = envelope["speaker"].as_str()
            && let Some((left, right)) = clause.trim().split_once(" is not ")
            && let Some(mut denied) = registry::role(&format!("{left} is {right}"), speaker)
        {
            denied["denied"] = Value::Bool(true);
            rows.push(denied);
        }
    }
    rows.extend(denial::read(
        p,
        text,
        envelope["speaker"].as_str().unwrap_or(""),
    ));
    (content_hash(norm(text).trim_end_matches(['.', '!'])), rows)
}

// Apply English normalization only to text. A structured identifier or
// capitalized name may contain an article as part of its identity.
fn object_label(row: &Value, object: &str) -> String {
    let normalized = norm(object);
    if row["method"] == "record" || object.starts_with(char::is_uppercase) {
        return normalized;
    }
    let noun = normalized
        .split_once(' ')
        .filter(|(a, _)| matches!(*a, "a" | "an" | "the"))
        .map_or(normalized.as_str(), |(_, n)| n);
    noun.to_owned()
}

#[derive(Default, Serialize, Deserialize)]
struct Evidence {
    statements: BTreeMap<String, Uuid>,
    sources: BTreeMap<Uuid, String>,
    spellings: BTreeMap<Uuid, String>,
}

#[cfg(test)]
fn build(p: &Profile, entries: &[EntityEntry]) -> Vec<Claim> {
    let mut builder = Builder::default();
    builder.push(p, entries, BTreeMap::new()).unwrap();
    builder.finish()
}

/// Whether `e` is a row of this session that no other session can see.
fn in_scope(e: &EntityEntry, ctx: &TenantContext, session: Uuid) -> bool {
    e.tenant_id == ctx.tenant_id
        && e.session_id == session
        && matches!(e.scope, crate::types::EntityScope::Session)
}

type RelationKey = (String, String, String);
#[derive(Default)]
pub(crate) struct Builder {
    db: Option<crate::dream_pipeline::scratch::ScratchDb>,
    support: BTreeMap<RelationKey, Evidence>,
    conflicts: BTreeSet<RelationKey>,
    observations_with_roles: Vec<Claim>,
}
impl Builder {
    pub(crate) async fn batch(
        &mut self,
        p: &Profile,
        ctx: &TenantContext,
        session: Uuid,
        entries: &[EntityEntry],
    ) -> anyhow::Result<()> {
        let mut stated = BTreeMap::new();
        if evidence_graph::enabled() {
            for e in entries.iter().filter(|e| in_scope(e, ctx, session)) {
                stated.insert(e.entity_id, stated::read(p, e).await?);
            }
        }
        self.push(p, entries, stated)?;
        self.flush().await?;
        if evidence_graph::enabled() {
            let mut links = Vec::new();
            let mut messages = Vec::new();
            for e in entries.iter().filter(|e| in_scope(e, ctx, session)) {
                let n = links.len();
                evidence_graph::collect(p, e, &mut links).await?;
                if links.len() > n {
                    messages.push(EntityEntry {
                        context_snippet: e.context_snippet.clone(),
                        entity_id: e.entity_id,
                        ..Default::default()
                    });
                }
            }
            self.db
                .as_ref()
                .expect("flush opens scratch")
                .run(move |db| {
                    let tx = db.transaction()?;
                    for m in messages {
                        evidence_graph::remember(&tx, &m)?;
                    }
                    for c in links {
                        pages::link(&tx, &c)?;
                    }
                    tx.commit()?;
                    Ok(())
                })
                .await?;
        }
        Ok(())
    }
    fn push(
        &mut self,
        p: &Profile,
        entries: &[EntityEntry],
        mut stated: BTreeMap<Uuid, Vec<Value>>,
    ) -> anyhow::Result<()> {
        let Self {
            db: _,
            support,
            conflicts,
            observations_with_roles,
        } = self;
        for entry in entries.iter().filter(|e| e.state.is_retrievable()) {
            structure::extract(entry, observations_with_roles);
            let stated = stated.remove(&entry.entity_id).unwrap_or_default();
            let (body, rows) = observations(p, entry, stated);
            for row in rows {
                let (Some(subject), Some(predicate), Some(object)) = (
                    row["subject"].as_str(),
                    canonical(p, &row),
                    row["object"].as_str(),
                ) else {
                    continue;
                };
                if [subject, &predicate, object]
                    .iter()
                    .any(|s| s.trim().is_empty() || s.len() > 256)
                {
                    continue;
                }
                let alternate = object_label(&row, object);
                let label = if row["method"] == "record" || object.starts_with(char::is_uppercase) {
                    &alternate
                } else {
                    p.noun_aliases.get(&alternate).unwrap_or(&alternate)
                };
                let key = (norm(subject), predicate, label.clone());
                if key.2.is_empty() || key.2.len() > 256 {
                    continue;
                }

                if row["denied"] == true {
                    if row["method"] == "explicit_role" {
                        conflicts.insert(registry::identity(&key));
                    } else {
                        conflicts.extend(denial::covered(&key, row["past"] == true));
                    }
                    continue;
                }
                let changed = alternate != key.2;
                let group = support.entry(key).or_default();
                let statement = row["evidence"].as_str().map_or_else(
                    || body.clone(),
                    |text| content_hash(norm(text).trim_end_matches(['.', '!'])),
                );
                if group.sources.len() < 8
                    && !group.sources.contains_key(&entry.entity_id)
                    && !group.statements.contains_key(&statement)
                {
                    group.statements.insert(statement, entry.entity_id);
                    group
                        .sources
                        .entry(entry.entity_id)
                        .or_insert_with(|| content_hash(&entry.context_snippet));
                    if changed {
                        group.spellings.insert(entry.entity_id, alternate);
                    }
                }
            }
        }

        Ok(())
    }
    #[cfg(test)]
    fn finish(self) -> Vec<Claim> {
        let Self {
            db: _,
            support,
            conflicts,
            observations_with_roles,
        } = self;
        let mut claims = observations_with_roles;
        claims.retain(|c| {
            !conflicts.contains(&registry::identity(&(
                c.subject.clone(),
                c.predicate.clone(),
                c.object.clone(),
            )))
        });
        for (key, proof) in support {
            if conflicts.contains(&registry::identity(&key)) {
                continue;
            }
            let (subject, predicate, object) = key;
            claims.push(Claim {
                surprise: 0,
                observation: None,
                subject,
                predicate,
                object,
                witnesses: proof.sources.into_iter().collect(),
                spellings: proof.spellings,
            });
        }
        claims.sort_by_key(|c| std::cmp::Reverse(c.witnesses.len()));
        claims
    }
}
fn terms(values: &[&str]) -> Vec<Term> {
    values.iter().map(|s| Term::ConstStr((*s).into())).collect()
}

fn project(claims: &[Claim], facts: &mut FactSet) {
    let mut counts = structure::Counts::default();
    structure::project(claims, facts, &mut counts);
    structure::finish(counts, facts);
    project_edges(claims, facts);
}
fn project_edges(claims: &[Claim], facts: &mut FactSet) {
    for c in claims {
        if evidence_graph::hint(c) {
            let mut tuple = c.tuple();
            for (id, _) in &c.witnesses {
                tuple.push(Term::Const(*id));
                facts.insert("ontology_evidence", tuple.clone());
                tuple.pop();
            }
            continue;
        }
        // A count describes a set, never emit a fictional individual.
        if c.observation
            .as_ref()
            .is_some_and(|o| o.participant().is_none())
        {
            continue;
        }
        facts.insert("ontology_relation", c.tuple());
        if c.surprise > 0 {
            let mut rare = c.tuple();
            rare.push(Term::ConstStr(c.surprise.to_string()));
            facts.insert("ontology_surprise", rare);
        }
        registry::views(c, facts);
        let mut score = c.tuple();
        score.push(Term::ConstFloat(ordered_float::OrderedFloat(
            c.confidence(),
        )));
        facts.insert("ontology_confidence", score);
        for (id, _) in &c.witnesses {
            let mut tuple = c.tuple();
            tuple.push(Term::Const(*id));
            facts.insert("ontology_support", tuple);
            let mut supported = vec![Term::Const(*id)];
            supported.extend(c.tuple());
            facts.insert("supports", supported);
        }
    }
}

fn infer(claims: &[Claim]) -> anyhow::Result<FactSet> {
    let mut facts = FactSet::new();
    project(claims, &mut facts);
    let rules = [
        "ontology_shared(A,B,P,X) :- ontology_relation(A,P,X), ontology_relation(B,P,X), A != B.",
        "ontology_path(A,P,X,Q,B) :- ontology_relation(A,P,X), ontology_relation(X,Q,B), A != B.",
    ]
    .into_iter()
    .map(datalog::parse_rule)
    .collect::<anyhow::Result<Vec<_>>>()?;
    let (result, _, status) =
        datalog::evaluate_checked(&rules, &facts, 8, 16000, jiff::Timestamp::now())?;
    anyhow::ensure!(status.is_settled(), "incomplete ontology join");
    Ok(result)
}

fn mentions(query: &str, term: &str) -> bool {
    query.match_indices(term).any(|(i, _)| {
        !query[..i].ends_with(char::is_alphanumeric)
            && !query[i + term.len()..].starts_with(char::is_alphanumeric)
    })
}

fn join_score(facts: &FactSet, query: &str, a: &Claim, b: &Claim) -> Option<u8> {
    let shared = a.object == b.object
        && a.predicate == b.predicate
        && facts.contains(
            "ontology_shared",
            &terms(&[&a.subject, &b.subject, &a.predicate, &a.object]),
        );
    let path = a.object == b.subject
        && facts.contains(
            "ontology_path",
            &terms(&[&a.subject, &a.predicate, &a.object, &b.predicate, &b.object]),
        );
    // Two sources sharing a subject can answer an inverse query, e.g.
    // "who else has this parent?". Keep both original witnesses.
    let inverse_path = mentions(query, &a.object)
        && a.subject == b.subject
        && a.object != b.object
        && registry::resolve(&a.predicate)
            .and_then(|k| registry::definitions()[k].inverse.as_deref())
            .is_some_and(|inv| {
                facts.contains("ontology_view", &terms(&[&a.object, inv, &a.subject]))
            });
    if !shared && !path && !inverse_path {
        return None;
    }
    let end = if shared { &b.subject } else { &b.object };
    let start = if inverse_path { &a.object } else { &a.subject };
    let score = 2 + u8::from(mentions(query, start)) + u8::from(mentions(query, end));
    Some(score)
}

// Match a complete predicate, including multi-word relations. A predicate
// alone never seeds a search: there must still be a grounded endpoint.
fn predicate_match(words: &BTreeSet<&str>, predicate: &str) -> bool {
    let lower = predicate.to_lowercase();
    let mut parts = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|p| !p.is_empty())
        .peekable();
    parts.peek().is_some()
        && parts.all(|p| {
            if words.contains(p) {
                return true;
            }
            if p.len() < 3 {
                return false;
            }
            let stem = p.strip_suffix('e').unwrap_or(p);
            [
                format!("{p}s"),
                format!("{p}es"),
                format!("{stem}ed"),
                format!("{stem}ing"),
            ]
            .iter()
            .any(|form| words.contains(form.as_str()))
        })
}

// Order both ends of a matching proof before unrelated direct matches.
fn rank(claims: &[Claim], query: &str) -> Vec<usize> {
    let query = norm(query);
    let mut seeds = Vec::new();
    let mut nodes = BTreeSet::new();
    for (i, c) in claims.iter().enumerate() {
        if c.observation
            .as_ref()
            .and_then(|o| o.participant())
            .is_some_and(|s| mentions(&query, &norm(s)))
            || mentions(&query, &c.subject)
            || mentions(&query, &c.object)
            || c.spellings.values().any(|label| mentions(&query, label))
        {
            seeds.push(i);
            nodes.extend([&c.subject, &c.object]);
        }
    }
    if seeds.is_empty() {
        return vec![];
    }
    let words = query
        .split(|c: char| !c.is_alphanumeric())
        .collect::<BTreeSet<_>>();
    let matches: Vec<_> = claims
        .iter()
        .map(|c| {
            predicate_match(&words, &c.predicate) || registry::query_match(&words, &c.predicate)
        })
        .collect();
    seeds.sort_by_key(|&i| !matches[i]);
    let mut order = seeds.clone();
    for (i, c) in claims.iter().enumerate() {
        if !seeds.contains(&i) && (nodes.contains(&c.subject) || nodes.contains(&c.object)) {
            order.push(i)
        }
    }
    // Preserve direct seeds before neighbors, even with a matching predicate.
    order[seeds.len()..].sort_by_key(|&i| !matches[i]);
    order.truncate(MAX_JOIN);
    let selected: Vec<_> = order.iter().map(|i| claims[*i].clone()).collect();
    let facts = match infer(&selected) {
        Ok(facts) => facts,
        Err(error) => {
            tracing::warn!(%error, claims = selected.len(), "relationship join failed; keeping direct matches");
            return seeds;
        }
    };
    let mut scores = BTreeMap::new();
    for i in &seeds {
        scores.insert(
            *i,
            ordered_float::OrderedFloat(
                claims[*i].confidence() * if matches[*i] { 2. } else { 1. },
            ),
        );
    }
    for &i in &order {
        let a = &claims[i];
        for &j in &order {
            let b = &claims[j];
            if !seeds.contains(&i) && !seeds.contains(&j) {
                continue;
            }
            let Some(score) = join_score(&facts, &query, a, b) else {
                continue;
            };
            // Rank by query fit discounted by the support of both links.
            // This is a ranking weight, not a joint truth probability.
            let score = ordered_float::OrderedFloat(
                f64::from(score)
                    * a.confidence()
                    * b.confidence()
                    * if matches[i] || matches[j] { 2. } else { 1. },
            );
            for k in [i, j] {
                let current = scores.entry(k).or_default();
                *current = score.max(*current);
            }
        }
    }
    order.retain(|i| scores.contains_key(i));
    order.sort_by_key(|i| std::cmp::Reverse((scores[i], claims[*i].witnesses.len())));
    order
}

#[cfg(test)]
pub(crate) async fn publish<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    profile: Option<&Profile>,
    entries: &[EntityEntry],
) -> anyhow::Result<usize> {
    let mut builder = Builder::default();
    if let Some(p) = profile {
        builder.batch(p, ctx, session, entries).await?;
    }
    publish_builder(storage, ctx, session, profile.map(|_| builder)).await
}

pub(crate) async fn publish_builder<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    builder: Option<Builder>,
) -> anyhow::Result<usize> {
    pages::publish(storage, ctx, session, builder).await
}

/// Take a forgotten source out of the stored claims. Returns whether any
/// claim had it. A claim with no other witness goes with it.
pub(crate) async fn remove_source<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    source: Uuid,
) -> anyhow::Result<bool> {
    pages::remove(storage, ctx, session, source).await
}

async fn verify<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    claims: &mut Vec<Claim>,
) -> anyhow::Result<BTreeMap<Uuid, EntityEntry>> {
    let ids: Vec<_> = claims
        .iter()
        .flat_map(|c| c.witnesses.iter().map(|(id, _)| *id))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut rows = BTreeMap::new();
    for batch in ids.chunks(64) {
        for e in storage.entity_get_batch(ctx, session, batch).await? {
            if e.state.is_retrievable() && e.tenant_id == ctx.tenant_id && e.session_id == session {
                rows.insert(e.entity_id, e);
            }
        }
    }
    claims.retain_mut(|c| {
        let mut seen = BTreeSet::new();
        c.witnesses.retain(|(id, hash)| {
            seen.insert(*id)
                && rows
                    .get(id)
                    .is_some_and(|e| content_hash(&e.context_snippet) == *hash)
        });
        c.spellings
            .retain(|id, _| c.witnesses.iter().any(|(live, _)| live == id));
        !c.witnesses.is_empty() && (c.predicate != "ev:continuation_of" || c.witnesses.len() == 2)
    });
    Ok(rows)
}

pub(crate) async fn caller_facts<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    facts: &mut FactSet,
) -> anyhow::Result<()> {
    let mut reader = pages::Reader::open(storage, ctx, session).await?;
    let mut counts = structure::Counts::default();
    while let Some((_, mut claims)) = reader.next(storage, ctx, session).await? {
        verify(storage, ctx, session, &mut claims).await?;
        structure::project(&claims, facts, &mut counts);
        project_edges(&claims, facts);
    }
    structure::finish(counts, facts);
    Ok(())
}

pub(crate) async fn retrieve<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    query: &str,
) -> anyhow::Result<Vec<EntityEntry>> {
    retrieve_pool(storage, ctx, session, query, 16).await
}

/// Widen the pre-verification window for joint ranking while retaining the
/// same live-witness checks and the existing bound on graph expansion.
pub(crate) async fn retrieve_pool<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    query: &str,
    depth: usize,
) -> anyhow::Result<Vec<EntityEntry>> {
    retrieve_evidence(
        storage,
        ctx,
        session,
        query,
        depth,
        &mut BTreeMap::new(),
        None,
    )
    .await
}

pub(crate) async fn retrieve_evidence<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    query: &str,
    depth: usize,
    evidence: &mut BTreeMap<Uuid, Vec<[String; 3]>>,
    mut plan: Option<&mut planner::Plan>,
) -> anyhow::Result<Vec<EntityEntry>> {
    let graph = if plan.is_some() {
        Some(planner::paths::Graph::new().await?)
    } else {
        None
    };
    let mut reader = pages::Reader::open(storage, ctx, session).await?;
    let mut selected = vec![];
    // Carry the best query-specific candidates across every page. The join
    // window bounds Datalog work, never the number of pages examined.
    while let Some((_, mut claims)) = reader.next(storage, ctx, session).await? {
        if let (Some(graph), Some(p)) = (&graph, plan.as_deref()) {
            graph.add(p, claims).await?;
            continue;
        }
        claims.retain(|c| !evidence_graph::hint(c));
        selected.extend(claims);
        selected = rank(&selected, query)
            .into_iter()
            .take(depth.min(MAX_JOIN))
            .map(|i| selected[i].clone())
            .collect();
    }
    if let (Some(graph), Some(p)) = (graph, plan.as_deref_mut()) {
        selected = planner::paths::select(graph, p, storage, ctx, session, depth).await?;
    }
    let mut rows = verify(storage, ctx, session, &mut selected).await?;
    // Recompute after checking revisions so a stale bridge cannot expose its far end.
    let order = if let Some(p) = plan.as_deref() {
        p.order(&selected, (0..selected.len()).collect())
    } else {
        rank(&selected, query)
    };
    if plan.is_some() {
        for &i in &order {
            let c = &selected[i];
            for (id, _) in &c.witnesses {
                evidence.entry(*id).or_default().push([
                    c.subject.clone(),
                    c.predicate.clone(),
                    c.object.clone(),
                ]);
            }
        }
    }
    let mut result = Vec::new();
    for n in 0..8 {
        for &i in &order {
            if let Some((id, _)) = selected[i].witnesses.get(n)
                && let Some(row) = rows.remove(id)
            {
                result.push(row);
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn source(id: u128, text: &str) -> EntityEntry {
        EntityEntry {
            entity_id: Uuid::from_u128(id),
            context_snippet: text.into(),
            ..Default::default()
        }
    }
    fn profile() -> Profile {
        serde_json::from_value(json!({"forms":{"routes":["route"],"relays":["relay"],"feeds":["feed"]},
         "predicate_aliases":{"relay":[{"id":"route"}],"charge":[{"id":"bill","range":"account"},{"id":"energize","range":"battery"}]}})).unwrap()
    }

    #[test]
    fn expansion_predicate_survives_join_budget() {
        let mut rows: Vec<_> = (0..MAX_JOIN)
            .map(|n| source(n as u128, &format!("Aster feeds Grove{n}.")))
            .collect();
        rows.push(source(999, "Aster routes Cedar."));
        let claims = build(&profile(), &rows);
        assert!(claims.len() > MAX_JOIN);
        for question in [
            "What does Aster route?",
            "What has Aster routed?",
            "What is Aster routing?",
        ] {
            let order = rank(&claims, question);
            assert_eq!(claims[order[0]].predicate, "route");
        }
        assert!(rank(&claims, "What does Birch route?").is_empty());
    }

    #[test]
    fn ambiguity_needs_context_and_imported_links_do_not_prove_a_fact() {
        let p = profile();
        assert_eq!(
            canonical(
                &p,
                &json!({"predicate":"charge","observed_range":"battery"})
            )
            .as_deref(),
            Some("energize")
        );
        assert_eq!(canonical(&p, &json!({"predicate":"charge"})), None);
        assert_eq!(
            canonical(&p, &json!({"predicate":"relay"})).as_deref(),
            Some("route")
        );
        assert_eq!(
            build(&p, &[source(1, "Aster routes Cedar.")])[0].confidence(),
            0.5
        );
    }

    #[test]
    fn dialogue_support_requires_a_grounded_subject() {
        let mut profile = profile();
        profile
            .named_entities
            .insert("atlas".into(), "group".into());
        let mut entries = Vec::new();
        for subject in ["It", "I", "Atlas", "Birch"] {
            for verb in ["routes", "relays"] {
                let text = json!({"speaker":"Birch","content":format!("{subject} {verb} Cedar.")});
                entries.push(source(entries.len() as u128 + 1, &text.to_string()));
            }
        }
        let claims = build(&profile, &entries);
        let subjects: BTreeSet<_> = claims.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(subjects, BTreeSet::from(["atlas", "birch"]));
    }

    #[test]
    fn paraphrases_merge_but_copies_and_distinct_modifiers_do_not_vote_twice() {
        let mut p = profile();
        p.noun_aliases
            .insert("freighter".into(), "cargo ship".into());
        let mut entries = vec![
            source(1, "Aster routes a freighter."),
            source(2, "Aster routes a freighter! More text."),
            source(3, "Aster relays the cargo ship."),
            source(4, "Aster routes a red freighter."),
        ];
        let claims = build(&p, &entries);
        assert_eq!(claims.len(), 2);
        assert_eq!(claims[0].object, "cargo ship");
        assert_eq!(claims[0].confidence(), 2. / 3.);
        assert_eq!(claims[1].confidence(), 0.5);
        assert_eq!(rank(&claims, "freighter"), vec![0]);
        assert_eq!(rank(&claims, "Aster"), vec![0, 1]);
        entries.push(source(5, "Aster does not relay a freighter."));
        let remaining = build(&p, &entries);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].object, "red freighter");
    }

    #[test]
    fn promotion_counts_distinct_evidence_and_vetoes_conflicts() {
        let p = profile();
        let mut rows = vec![
            source(1, "Aster routes Cedar."),
            source(2, "Aster routes Cedar."),
        ];
        assert_eq!(build(&p, &rows)[0].confidence(), 0.5);
        rows.push(source(3, "Aster relays Cedar."));
        let claims = build(&p, &rows);
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].confidence(), 2.0 / 3.0);
        rows.push(source(4, "Aster does not route Cedar."));
        assert!(build(&p, &rows).is_empty());
    }

    #[test]
    fn datalog_finds_shared_objects_and_directed_bridges_without_transitive_claims() {
        let p = profile();
        let rows = [
            "Aster routes Cedar.",
            "Aster relays Cedar.",
            "Birch routes Cedar.",
            "Birch relays Cedar.",
            "Cedar feeds Delta.",
            "Cedar feeds Delta every day.",
        ];
        let mut entries: Vec<_> = rows
            .iter()
            .enumerate()
            .map(|(i, s)| source(i as u128, s))
            .collect();
        entries[5] = source(5, r#"{"@id":"Cedar","feed":"Delta"}"#);
        let claims = build(&p, &entries);
        let results = infer(&claims).unwrap();
        assert!(results.contains(
            "ontology_shared",
            &terms(&["aster", "birch", "route", "cedar"])
        ));
        assert!(results.contains(
            "ontology_path",
            &terms(&["aster", "route", "cedar", "feed", "delta"])
        ));
        assert!(!results.contains("ontology_relation", &terms(&["aster", "route", "delta"])));
        assert!(rank(&claims, "What connects Aster to Delta?").contains(&2));
    }

    #[tokio::test]
    async fn promoted_bridge_is_live_scoped_and_retractable() {
        use crate::storage::MockStorage;
        let store = MockStorage::default();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let session = Uuid::new_v4();
        let mut entries = Vec::new();
        for (i, text) in [
            "Aster routes Cedar.",
            "Aster relays Cedar.",
            "Cedar feeds Delta.",
            r#"{"@id":"Cedar","feed":"Delta"}"#,
        ]
        .iter()
        .enumerate()
        {
            let mut e = source(i as u128 + 1, text);
            e.tenant_id = ctx.tenant_id;
            e.session_id = session;
            store.entity_put(&ctx, &e).await.unwrap();
            entries.push(e);
        }
        assert_eq!(
            publish(&store, &ctx, session, Some(&profile()), &entries)
                .await
                .unwrap(),
            2
        );
        let hits = retrieve(&store, &ctx, session, "Where does Aster lead?")
            .await
            .unwrap();
        assert!(hits.iter().any(|e| e.context_snippet.contains("Delta")));
        assert!(
            retrieve(&store, &ctx, Uuid::new_v4(), "Aster")
                .await
                .unwrap()
                .is_empty()
        );
        let public = datalog::evaluate_caller_rules(
            &store,
            &ctx,
            session,
            &["bridge(A,B) :- ontology_relation(A,P,X), ontology_relation(X,Q,B).".to_string()],
            &["bridge".to_string()],
            &crate::config::DatalogConfig::default(),
            jiff::Timestamp::now(),
        )
        .await
        .unwrap();
        assert!(
            public.results["bridge"]
                .tuples
                .contains(&terms(&["aster", "delta"]))
        );
        let mut facts = FactSet::new();
        caller_facts(&store, &ctx, session, &mut facts)
            .await
            .unwrap();
        assert!(facts.contains("ontology_relation", &terms(&["cedar", "feed", "delta"])));
        store
            .entity_update_state(
                &ctx,
                session,
                entries[0].entity_id,
                crate::types::MemoryState::Unavailable,
            )
            .await
            .unwrap();
        let mut updated = FactSet::new();
        caller_facts(&store, &ctx, session, &mut updated)
            .await
            .unwrap();
        let mut score = terms(&["aster", "route", "cedar"]);
        score.push(Term::ConstFloat(ordered_float::OrderedFloat(0.5)));
        assert!(updated.contains("ontology_confidence", &score));
        assert!(
            !retrieve(&store, &ctx, session, "Aster")
                .await
                .unwrap()
                .is_empty()
        );
        store
            .entity_update_state(
                &ctx,
                session,
                entries[1].entity_id,
                crate::types::MemoryState::Unavailable,
            )
            .await
            .unwrap();
        assert!(
            retrieve(&store, &ctx, session, "Aster")
                .await
                .unwrap()
                .is_empty()
        );
    }
}

#[cfg(test)]
mod relationship_tests;

#[cfg(test)]
mod frame_tests;
