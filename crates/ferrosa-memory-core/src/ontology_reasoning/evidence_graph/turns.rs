//! Dream-owned, revision-bound mentions and relationship proposals for each source.
//! Correctness: only exact local spans and explicit artifact references are displayed.
use super::*;
use crate::dream_pipeline::measure;
use crate::dream_pipeline::{index_entity, index_id, write_index_entity};
use serde_json::json;
use std::sync::LazyLock;

pub(crate) const TYPE: &str = "dream_turn_evidence";
const RECENT: &str = "dream_recent_relationship";
const SLOTS: usize = 16; // Dashboard preview only. The source index retains every turn.

/// Lowest extraction score of a relationship shown with its source.
const FLOOR: f64 = 0.85;

pub(crate) fn version() -> String {
    format!("turn-v2{}", crate::models::current().dream_identity())
}
fn key(session: Uuid, id: Uuid) -> Uuid {
    index_id(TYPE, session, &id.to_string())
}
fn scope(e: &EntityEntry) -> &str {
    e.properties["workspace_hash"].as_str().unwrap_or("")
}
fn revision(e: &EntityEntry) -> String {
    content_hash(
        &json!([
            version(),
            e.entity_id,
            e.entity_type,
            e.context_snippet,
            e.properties
        ])
        .to_string(),
    )
}

fn links(text: &str) -> BTreeSet<String> {
    static REF: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"fmem://(?:[0-9a-fA-F-]{36}/)?artifact/[0-9a-fA-F-]{36}/[0-9a-fA-F]{64}\b",
        )
        .unwrap()
    });
    REF.find_iter(text)
        .map(|m| m.as_str())
        .filter(|s| {
            let Some((host, path)) = s[7..].split_once("artifact/") else {
                return false;
            };
            (host.is_empty() || Uuid::parse_str(host.trim_end_matches('/')).is_ok())
                && Uuid::parse_str(&path[..36]).is_ok()
        })
        .map(str::to_owned)
        .collect()
}
#[derive(Default, Serialize, serde::Deserialize)]
struct Hints {
    candidates: Vec<([String; 3], f64)>,
    mentions: BTreeMap<String, BTreeSet<String>>,
    proposals: BTreeSet<[String; 3]>,
    artifacts: BTreeSet<String>,
}
impl Hints {
    /// Add what `reply` found in `source`, which `speaker` said.
    fn collect(
        &mut self,
        source: &str,
        speaker: Option<&str>,
        reply: &Value,
        predicates: &[String],
    ) {
        let started = std::time::Instant::now();
        let mut scores = BTreeMap::new();
        let mut pairs = BTreeMap::<(&str, u64), [BTreeSet<&str>; 2]>::new();
        let mut grounded = 0;
        for span in reply["spans"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| checked(a, source))
        {
            grounded += 1;
            if span.task == "entities" {
                self.mentions
                    .entry(span.role.to_owned())
                    .or_default()
                    .insert(span.text.to_owned());
            } else if predicates.iter().any(|label| label == span.task) {
                let i = match span.role {
                    "head" => 0,
                    "tail" => 1,
                    _ => continue,
                };
                let low = scores.entry((span.task, span.slot)).or_insert(1.0_f64);
                *low = low.min(span.score);
                let named = speaker.filter(|_| super::oneself(span.text));
                pairs.entry((span.task, span.slot)).or_default()[i]
                    .insert(named.unwrap_or(span.text));
            }
        }
        measure::count("evidence.spans", |m| {
            let n = reply["spans"].as_array().map_or(0, Vec::len) as u64;
            m.observe(started, false);
            m.inputs += n;
            m.kept += grounded;
            m.reject("invalid_or_below_floor", n - grounded);
        });
        let started = std::time::Instant::now();
        for ((label, slot), [heads, tails]) in pairs {
            measure::count("evidence.pairs", |m| m.inputs += 1);
            if heads.len() != 1 || tails.len() != 1 || heads == tails {
                measure::count("evidence.pairs", |m| {
                    m.reject("missing_ambiguous_or_self", 1)
                });
                continue;
            }
            measure::count("evidence.pairs", |m| m.kept += 1);
            self.candidates.push((
                [
                    heads.first().unwrap().to_string(),
                    label.into(),
                    tails.first().unwrap().to_string(),
                ],
                scores[&(label, slot)],
            ));
        }
        measure::count("evidence.pairs", |m| m.observe(started, false));
    }
}

async fn extract(row: &EntityEntry) -> Result<Hints> {
    // Text that is not a message record is read as it stands.
    let parsed = match serde_json::from_str::<Value>(&row.context_snippet) {
        Ok(parsed) => parsed,
        Err(error) => {
            if row.context_snippet.trim_start().starts_with('{') {
                tracing::warn!(entity_id = %row.entity_id, %error, "a message record is damaged; reading it as plain text");
            }
            Value::Null
        }
    };
    let text = parsed["content"].as_str().unwrap_or(&row.context_snippet);
    let mut hints = Hints {
        artifacts: links(text),
        ..Default::default()
    };
    if let Some(uri) = row.properties["artifact_link"].as_str() {
        hints.artifacts.extend(links(uri));
    }
    let mut rest = text;
    while !rest.is_empty() {
        let end = rest.floor_char_boundary(rest.len().min(1024));
        let end = if end < rest.len() {
            rest[..end]
                .rfind(char::is_whitespace)
                .filter(|i| *i > 0)
                .unwrap_or(end)
        } else {
            end
        };
        let (part, next) = rest.split_at(end);
        rest = next.trim_start();
        if part.trim().is_empty() {
            continue;
        }
        let predicates = labels(part);
        let reply = planner::extraction::evidence(part, &predicates).await?;
        hints.collect(part, parsed["speaker"].as_str(), &reply, &predicates);
    }
    Ok(hints)
}

fn valid(index: &EntityEntry, row: &EntityEntry) -> bool {
    index.entity_type == TYPE
        && index.tenant_id == row.tenant_id
        && index.session_id == row.session_id
        && index.entity_id == key(row.session_id, row.entity_id)
        && row.state.is_retrievable()
        && index.properties["revision"] == revision(row)
}
/// Propose the relationships whose weakest span scored high enough.
fn select(h: &mut Hints) {
    let started = std::time::Instant::now();
    for (triple, score) in &h.candidates {
        let added = *score >= FLOOR && h.proposals.insert(triple.clone());
        measure::count("evidence.proposals", |m| {
            m.inputs += 1;
            if *score < FLOOR {
                m.reject("below_threshold", 1)
            } else if !added {
                m.reject("duplicate", 1)
            } else {
                m.kept += 1
            }
        });
    }
    measure::count("evidence.proposals", |m| m.observe(started, false));
}
pub(crate) async fn record<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    row: &EntityEntry,
) -> Result<()> {
    let start = std::time::Instant::now();
    let result = async {
        let idx = storage
            .entity_get_by_id(ctx, row.session_id, key(row.session_id, row.entity_id))
            .await?;
        if idx.is_some_and(|idx| valid(&idx, row)) {
            measure::count("evidence.rows", |m| m.cached += 1);
            return Ok(());
        }
        let mut hints = extract(row).await?;
        select(&mut hints);
        persist(storage, ctx, row, hints).await?;
        // The model took a while: the turn may have been forgotten meanwhile.
        crate::derived_copies::clear_if_forgotten(storage, ctx, row).await
    }
    .await;
    measure::count("evidence.rows", |m| {
        m.observe(start, result.is_err());
        m.inputs += 1;
        m.kept += u64::from(result.is_ok());
    });
    result
}
/// Where the dashboard preview of a source is kept.
fn preview_slot(ctx: &TenantContext, row: &EntityEntry) -> (Uuid, usize) {
    let slot = usize::from(row.entity_id.as_bytes()[0]) % SLOTS;
    (index_id(RECENT, ctx.tenant_id, scope(row)), slot)
}

/// Empty the dashboard slot of `gone`, if another source has not taken it.
pub(crate) async fn clear_preview<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    gone: &EntityEntry,
) -> Result<()> {
    let (bucket, slot) = preview_slot(ctx, gone);
    let id = index_id(RECENT, bucket, &slot.to_string());
    let pointer = storage.entity_get_by_id(ctx, bucket, id).await?;
    if pointer.is_some_and(|p| p.properties["source"] == json!(gone.entity_id)) {
        storage.entity_delete(ctx, bucket, id).await?;
    }
    Ok(())
}

async fn persist<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    row: &EntityEntry,
    hints: Hints,
) -> Result<()> {
    let session = row.session_id;
    let mut props = serde_json::to_value(&hints)?;
    props["revision"] = json!(revision(row));
    props["source"] = json!(row.entity_id);
    props["extractor"] = json!(version());
    let index = index_entity(
        ctx,
        session,
        key(session, row.entity_id),
        TYPE,
        format!("turn evidence {}", row.entity_id),
        props,
    );
    write_index_entity(storage, ctx, &index).await?;
    if hints.proposals.is_empty() && hints.artifacts.is_empty() && hints.mentions.is_empty() {
        return Ok(());
    }
    let (bucket, slot) = preview_slot(ctx, row);
    let pointer = index_entity(
        ctx,
        bucket,
        index_id(RECENT, bucket, &slot.to_string()),
        RECENT,
        format!("recent relationship {slot}"),
        json!({"session":session,"source":row.entity_id}),
    );
    write_index_entity(storage, ctx, &pointer).await
}

// Fetch only final packet members. Never let annotations consume the reader budget.
pub(crate) async fn attach<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    sources: &mut [Value],
    revs: &BTreeMap<Uuid, String>,
) -> Result<()> {
    let ids: Vec<_> = sources
        .iter()
        .filter_map(|v| v["id"].as_str()?.parse::<Uuid>().ok())
        .collect();
    let keys = ids.iter().map(|id| key(session, *id)).collect::<Vec<_>>();
    let indexes = storage.entity_get_batch(ctx, session, &keys).await?;
    let mut hints = BTreeMap::new();
    for e in indexes {
        let Some(source) = e.properties["source"]
            .as_str()
            .and_then(|s| s.parse::<Uuid>().ok())
        else {
            continue;
        };
        if e.session_id == session
            && e.tenant_id == ctx.tenant_id
            && e.entity_type == TYPE
            && e.entity_id == key(session, source)
            && revs
                .get(&source)
                .is_some_and(|r| e.properties["revision"] == *r)
        {
            let mut h = e.properties;
            if let Some(o) = h.as_object_mut() {
                o.remove("candidates");
            }
            hints.insert(source, h);
        }
    }
    for row in sources {
        if let Some(id) = row["id"].as_str().and_then(|s| s.parse::<Uuid>().ok())
            && let Some(h) = hints.remove(&id)
        {
            row["dream_evidence"] = h;
        }
    }
    Ok(())
}
pub(crate) fn row_revision(row: &EntityEntry) -> String {
    revision(row)
}

pub(crate) async fn recent<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    workspace: &str,
) -> Result<Value> {
    let bucket = index_id(RECENT, ctx.tenant_id, workspace);
    let keys = (0..SLOTS)
        .map(|i| index_id(RECENT, bucket, &i.to_string()))
        .collect::<Vec<_>>();
    let mut pointers = storage.entity_get_batch(ctx, bucket, &keys).await?;
    pointers.sort_by_key(|p| std::cmp::Reverse(p.created_at));
    let mut rows = Vec::new();
    for p in pointers {
        if p.tenant_id != ctx.tenant_id || p.session_id != bucket || p.entity_type != RECENT {
            continue;
        }
        let s: Uuid = serde_json::from_value(p.properties["session"].clone())?;
        let id: Uuid = serde_json::from_value(p.properties["source"].clone())?;
        let pair = storage.entity_get_batch(ctx, s, &[id, key(s, id)]).await?;
        let Some(row) = pair.iter().find(|e| {
            e.entity_id == id
                && e.tenant_id == ctx.tenant_id
                && e.session_id == s
                && scope(e) == workspace
        }) else {
            continue;
        };
        let Some(idx) = pair.iter().find(|e| valid(e, row)) else {
            continue;
        };
        let mut item = idx.properties.clone();
        item["session"] = json!(s);
        item["file"] = row.properties["file"].clone();
        item["monitor_id"] = row.properties["monitor_id"].clone();
        item["speaker"] =
            serde_json::from_str::<Value>(&row.context_snippet).unwrap_or_default()["speaker"]
                .clone();
        rows.push(item);
    }
    Ok(json!({"relationships":rows}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::MockStorage;

    /// "I" names nobody outside its message.
    #[test]
    fn a_relationship_of_the_speaker_names_the_speaker() {
        let reply = json!({"spans": [
            ["owns", 0, "head", "I", 0.92, 0, 1], ["owns", 0, "tail", "bike", 0.95, 8, 12]
        ]});
        let subject = |speaker| {
            let mut hints = Hints::default();
            hints.collect("I own a bike", speaker, &reply, &["owns".into()]);
            hints.candidates.remove(0).0[0].clone()
        };
        assert_eq!(subject(Some("Ana")), "Ana");
        assert_eq!(subject(None), "I");
    }

    #[tokio::test]
    async fn scoped_relationships_follow_live_source_revisions() -> Result<()> {
        let c = crate::auth::authenticate_stdio(Uuid::new_v4());
        let db = MockStorage::default();
        let mut row = EntityEntry {
            tenant_id: c.tenant_id,
            session_id: Uuid::new_v4(),
            entity_id: Uuid::new_v4(),
            entity_type: "agent_event".into(),
            context_snippet: "Ana owns bike".into(),
            properties: json!({"workspace_hash":"alpha"}),
            state: crate::types::MemoryState::Active,
            ..Default::default()
        };
        db.entity_put(&c, &row).await?;
        let uri = format!(
            "fmem://{}/artifact/{}/{}",
            Uuid::new_v4(),
            Uuid::new_v4(),
            "a".repeat(64)
        );
        let mut h = Hints {
            artifacts: links(&format!("({uri}) {uri} fmem://artifact/no")),
            ..Default::default()
        };
        h.collect(&row.context_snippet,None,&json!({"spans":[["entities",0,"person","Ana",0.98,0,3],["owns",0,"head","Ana",0.92,0,3],["owns",0,"tail","bike",0.95,9,13],["owns",0,"tail","boat",0.98,9,13]]}),&["owns".into()]);
        select(&mut h);
        persist(&db, &c, &row, h).await?;
        let read = recent(&db, &c, "alpha").await?;
        assert_eq!(
            read["relationships"][0]["proposals"],
            json!([["Ana", "owns", "bike"]])
        );
        assert_eq!(read["relationships"][0]["artifacts"], json!([uri]));
        assert_eq!(recent(&db, &c, "other").await?["relationships"], json!([]));
        let mut packet = [json!({"id":row.entity_id})];
        attach(
            &db,
            &c,
            row.session_id,
            &mut packet,
            &BTreeMap::from([(row.entity_id, revision(&row))]),
        )
        .await?;
        assert_eq!(
            packet[0]["dream_evidence"]["mentions"]["person"],
            json!(["Ana"])
        );
        row.context_snippet = "Ana sold bike".into();
        db.entity_put(&c, &row).await?;
        assert_eq!(recent(&db, &c, "alpha").await?["relationships"], json!([]));
        let mut stale = [json!({"id":row.entity_id})];
        attach(
            &db,
            &c,
            row.session_id,
            &mut stale,
            &BTreeMap::from([(row.entity_id, revision(&row))]),
        )
        .await?;
        assert!(stale[0].get("dream_evidence").is_none());
        Ok(())
    }
}
