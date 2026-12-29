//! Session-local entity profiles. Keep witnesses separate, including homonyms.
//! Never publish a speculative sameAs assertion or use an alias as a join key
//! for another alias. The profile index is rebuilt from current sources.
use super::*;
use crate::{
    entity_extraction::content_hash, entity_multihop::turns::Snapshot, hybrid_search::SearchResult,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::BTreeSet;
pub(super) const KIND: &str = "dream_entity_profile_v1";
type Mention = (String, String);
#[derive(Debug, Serialize, Deserialize, Clone)]
struct Observation {
    id: Uuid,
    revision: String,
    at: Timestamp,
    subjects: BTreeSet<Mention>,
    // Caller-assigned, namespace-qualified identifier on a structured record.
    // Neither model proposals nor identifiers found in prose qualify.
    stable: Option<(String, String, String)>,
}
#[derive(Debug, Serialize, Deserialize)]
struct Link {
    target: Uuid,
    revision: String,
    at: Timestamp,
    kind: String,
    from: String,
    to: String,
    basis: String,
    score: f64,
}
fn clean(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}
fn stable(row: &EntityEntry) -> Option<(String, String, String)> {
    let namespace = row.properties["identity_namespace"].as_str()?.trim();
    let id = row.properties["identity_id"].as_str()?.trim();
    if namespace.is_empty()
        || id.is_empty()
        || row.entity_type.is_empty()
        || row.entity_name.trim().is_empty()
    {
        return None;
    }
    Some((clean(&row.entity_type), namespace.into(), id.into()))
}
fn hash(row: &EntityEntry) -> String {
    content_hash(
        &json!([
            content_hash(&row.context_snippet),
            stable(row),
            row.entity_name,
            row.entity_type
        ])
        .to_string(),
    )
}
fn observation(row: &EntityEntry, mentions: BTreeSet<Mention>) -> Observation {
    let mut subjects = mentions;
    let stable = stable(row);
    if stable.is_some() {
        subjects.clear();
        subjects.insert((clean(&row.entity_type), clean(&row.entity_name)));
    }
    Observation {
        id: row.entity_id,
        revision: hash(row),
        at: recorded_at(row).unwrap_or(row.created_at),
        subjects,
        stable,
    }
}
fn acronym(name: &str) -> String {
    name.split_whitespace()
        .filter_map(|w| w.chars().next())
        .collect()
}
fn related(a: &str, b: &str) -> bool {
    a == b
        || (a.len() >= 3
            && b.len() >= 3
            && (acronym(a) == b
                || acronym(b) == a
                || a.split_whitespace().any(|s| s == b)
                || b.split_whitespace().any(|s| s == a)))
}
// Keys generate candidates, never equivalence. Separate IDs override lexical evidence.
fn keys(o: &Observation) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if let Some(id) = &o.stable {
        out.insert(json!(["id", id]).to_string());
    }
    for (kind, name) in &o.subjects {
        for token in name
            .split_whitespace()
            .map(str::to_owned)
            .chain([acronym(name)])
            .filter(|t| t.len() >= 3)
        {
            // Require an independent shared context for even a candidate.
            for peer in o.subjects.iter().take(4) {
                if peer.1 != *name {
                    out.insert(json!([kind, token, peer]).to_string());
                }
            }
        }
    }
    out
}
fn link(a: &Observation, b: &Observation) -> Option<Link> {
    if a.id == b.id {
        return None;
    }
    if let (Some(x), Some(y)) = (&a.stable, &b.stable)
        && x != y
    {
        return None;
    }
    for (kind, name) in &a.subjects {
        for (other, alias) in &b.subjects {
            if kind != other {
                continue;
            }
            let confirmed = a
                .stable
                .as_ref()
                .is_some_and(|id| &id.0 == kind && Some(id) == b.stable.as_ref());
            if !confirmed && !related(name, alias) {
                continue;
            }
            let peers = a
                .subjects
                .intersection(&b.subjects)
                .filter(|(_, n)| n != name && n != alias)
                .count();
            if !confirmed && peers < 2 {
                continue;
            }
            return Some(Link {
                target: b.id,
                revision: b.revision.clone(),
                at: b.at,
                kind: kind.clone(),
                from: name.clone(),
                to: alias.clone(),
                basis: if confirmed {
                    "stable_id"
                } else {
                    "shared_context"
                }
                .into(),
                score: if confirmed {
                    1.0
                } else {
                    0.5 + 0.25 * (1. - 1. / peers as f64)
                },
            });
        }
    }
    None
}
fn subjects_for(
    states: &mut rusqlite::Statement<'_>,
    row: &EntityEntry,
) -> Result<BTreeSet<Mention>> {
    let text = clean(&row.context_snippet);
    let revision = content_hash(&row.context_snippet);
    let mut props = states.query([row.entity_id.to_string()])?;
    let mut subjects = BTreeSet::new();
    while let Some(p) = props.next()? {
        let v: Value = serde_json::from_slice(p.get_ref(0)?.as_blob()?)?;
        if v["status"] != "ok" || v["content_hash"] != revision {
            continue;
        }
        if let Some(items) = v["mentions"].as_array() {
            for item in items {
                let (kind, name): Mention = serde_json::from_value(item.clone())?;
                let (kind, name) = (clean(&kind), clean(&name));
                if !kind.is_empty() && !name.is_empty() && text.contains(&name) {
                    subjects.insert((kind, name));
                }
            }
        }
    }

    Ok(subjects)
}
fn stage(c: &mut Connection) -> Result<()> {
    c.execute_batch(
        "DROP TABLE IF EXISTS obs; DROP TABLE IF EXISTS blocks; DROP TABLE IF EXISTS neighbors;
        CREATE TABLE obs(id BLOB PRIMARY KEY,body BLOB) WITHOUT ROWID;
        CREATE TABLE blocks(k TEXT PRIMARY KEY,id BLOB) WITHOUT ROWID;
        CREATE TABLE neighbors(id BLOB,dst BLOB,body BLOB,PRIMARY KEY(id,dst)) WITHOUT ROWID;",
    )?;
    let tx = c.transaction()?;
    {
        let mut q = tx.prepare("SELECT s.body FROM source s ORDER BY stamp,turn,id")?;
        tx.execute_batch("CREATE INDEX IF NOT EXISTS states_source ON states(json_extract(CAST(properties AS TEXT),'$.source_entity_id'))")?;
        let mut states=tx.prepare("SELECT properties FROM states WHERE json_extract(CAST(properties AS TEXT),'$.source_entity_id')=?")?;
        let mut prev =
            tx.prepare("SELECT o.body FROM blocks b JOIN obs o ON o.id=b.id WHERE b.k=?")?;
        let mut sources = q.query([])?;
        while let Some(r) = sources.next()? {
            let row: EntityEntry = serde_json::from_slice(r.get_ref(0)?.as_blob()?)?;
            let subjects = subjects_for(&mut states, &row)?;
            let o = observation(&row, subjects);
            if o.subjects.is_empty() {
                continue;
            }
            tx.execute(
                "INSERT INTO obs VALUES(?,?)",
                params![o.id, serde_json::to_vec(&o)?],
            )?;
            let mut seen = BTreeSet::new();
            for key in keys(&o) {
                let previous: Option<Vec<u8>> = prev.query_row([&key], |r| r.get(0)).optional()?;
                tx.execute(
                    "INSERT OR REPLACE INTO blocks VALUES(?,?)",
                    params![key, o.id],
                )?;
                if let Some(bytes) = previous {
                    let b: Observation = serde_json::from_slice(&bytes)?;
                    if !seen.insert(b.id) {
                        continue;
                    }
                    for (x, y) in [(&o, &b), (&b, &o)] {
                        if let Some(l) = link(x, y) {
                            tx.execute(
                                "INSERT OR REPLACE INTO neighbors VALUES(?,?,?)",
                                params![x.id, y.id, serde_json::to_vec(&l)?],
                            )?;
                        }
                    }
                }
            }
        }
    }
    tx.commit()?;
    Ok(())
}
pub(super) async fn build<S: Storage + ?Sized>(
    db: &S,
    ctx: &TenantContext,
    sid: Uuid,
    s: &index_stream::Scratch,
) -> Result<()> {
    let start = std::time::Instant::now();
    s.0.run(stage).await?;
    let mut rows = s.0.stream(|c, tx| {
        let mut obs = c.prepare("SELECT body FROM obs ORDER BY id")?;
        let mut edges = c.prepare("SELECT body FROM neighbors WHERE id=? ORDER BY dst")?;
        let mut cursor = obs.query([])?;
        while let Some(r) = cursor.next()? {
            let o: Observation = serde_json::from_slice(r.get_ref(0)?.as_blob()?)?;
            let mut links = Vec::new();
            let mut e = edges.query([o.id])?;
            while let Some(r) = e.next()? {
                links.push(serde_json::from_slice::<Link>(r.get_ref(0)?.as_blob()?)?);
            }
            if tx.blocking_send(Ok((o, links))).is_err() {
                break;
            }
        }
        Ok(())
    });
    let mut count = 0;
    while let Some(row) = rows.recv().await {
        let (o, links) = row?;
        let id = index_id(KIND, sid, &o.id.to_string());
        let entry = index_entity(
            ctx,
            sid,
            id,
            KIND,
            KIND.into(),
            json!({"observation":o,"links":links}),
        );
        write_index_entity(db, ctx, &entry).await?;
        count += 1;
    }
    measure::count("index.profiles", |m| {
        m.observe(start, false);
        m.kept += count;
    });
    Ok(())
}
pub(crate) async fn expand<S: Storage + ?Sized>(
    db: &S,
    ctx: &TenantContext,
    sid: Uuid,
    snapshot: &Snapshot,
    pool: &mut Vec<SearchResult>,
) -> Result<Vec<Value>> {
    let mut paths = Vec::new();
    let anchors = pool
        .iter()
        .take(8)
        .map(|h| (index_id(KIND, sid, &h.id.to_string()), h.id))
        .collect::<BTreeMap<_, _>>();
    let keys = anchors.keys().copied().collect::<Vec<_>>();
    for p in db.entity_get_batch(ctx, sid, &keys).await? {
        let Some(&id) = anchors.get(&p.entity_id) else {
            continue;
        };
        let Some(source) = snapshot.lookup(&[id]).pop() else {
            continue;
        };
        if p.tenant_id != ctx.tenant_id
            || p.session_id != sid
            || p.entity_type != KIND
            || p.properties["observation"]["revision"] != hash(&source)
        {
            continue;
        }
        for value in p.properties["links"].as_array().into_iter().flatten() {
            let link: Link = serde_json::from_value(value.clone())?;
            let Some(row) = snapshot.lookup(&[link.target]).pop() else {
                continue;
            };
            if !row.state.is_retrievable() || hash(&row) != link.revision {
                continue;
            }
            paths.push(json!({"source":id,"target":link.target,"kind":link.kind,"basis":link.basis,"score":link.score}));
            let mut hit = crate::entity_multihop::entry_to_result(&row);
            hit.source = if link.basis == "stable_id" {
                "dream_profile"
            } else {
                "possible_profile"
            }
            .into();
            pool.push(hit);
        }
    }
    paths.sort_by_key(|p| p["basis"] != "stable_id");
    Ok(paths)
}

// Graph inspection reads the source again even when the sidecar is cached.
// Deleted rows, cross-session edges and superseded revisions cannot provide evidence.
pub(crate) async fn inspect<S: Storage + ?Sized>(
    db: &S,
    ctx: &TenantContext,
    sid: Uuid,
    id: Uuid,
    limit: usize,
) -> Result<Value> {
    let missing = json!({"source":id,"subjects":[],"links":[]});
    let Some(p) = db
        .entity_get_by_id(ctx, sid, index_id(KIND, sid, &id.to_string()))
        .await?
    else {
        return Ok(missing);
    };
    if p.tenant_id != ctx.tenant_id || p.session_id != sid || p.entity_type != KIND {
        return Ok(missing);
    }
    let obs: Observation = serde_json::from_value(p.properties["observation"].clone())?;
    let links: Vec<Link> = serde_json::from_value(p.properties["links"].clone())?;
    let ids = std::iter::once(id)
        .chain(links.iter().map(|l| l.target))
        .collect::<Vec<_>>();
    let live = crate::ontology_reasoning::planner::live(db, ctx, sid, &ids).await?;
    if obs.id != id || live.get(&id).is_none_or(|r| hash(r) != obs.revision) {
        return Ok(missing);
    }
    let verified=links.into_iter().filter(|l|live.get(&l.target).is_some_and(|r|hash(r)==l.revision)).take(limit)
        .map(|l|json!({"target":l.target,"at":l.at,"kind":l.kind,"name":l.from,"alias":l.to,"basis":l.basis,"score":l.score,"relation":if l.basis=="stable_id"{"same_identity"}else{"possible_identity"}})).collect::<Vec<_>>();
    Ok(json!({"source":id,"at":obs.at,"subjects":obs.subjects,"links":verified}))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn raw(id: &str, name: &str) -> EntityEntry {
        EntityEntry {
            entity_id: Uuid::new_v4(),
            entity_type: "project".into(),
            entity_name: name.into(),
            properties: json!({"identity_id":id,"identity_namespace":"notes"}),
            ..Default::default()
        }
    }
    #[test]
    fn nap_alias_requires_distinct_shared_context() {
        let mention = |name: &str, kind: &str, place: &str| {
            observation(
                &EntityEntry {
                    entity_id: Uuid::new_v4(),
                    ..Default::default()
                },
                BTreeSet::from([
                    (kind.to_string(), name.to_string()),
                    ("organization".into(), "orbit".into()),
                    ("place".into(), place.to_string()),
                ]),
            )
        };
        let a = mention("green valley bridge", "project", "linz");
        let b = mention("gvb", "project", "linz");
        assert!(!keys(&a).is_disjoint(&keys(&b)));
        let l = link(&a, &b).unwrap();
        assert_eq!(l.kind, "project");
        assert_eq!(l.to, "gvb");
        assert!(link(&a, &mention("gvb", "device", "linz")).is_none());
        assert!(link(&a, &mention("gvb", "project", "vienna")).is_none());
    }
    #[test]
    fn nap_identity_requires_evidence_and_respects_conflicts() {
        let a = observation(&raw("17", "Atlas"), Default::default());
        let b = observation(&raw("18", "Atlas"), Default::default());
        let c = observation(&raw("17", "Renamed"), Default::default());
        assert!(link(&a, &b).is_none());
        assert_eq!(link(&a, &c).unwrap().basis, "stable_id");
        let mut x = a;
        let mut y = b;
        x.stable = None;
        y.stable = None;
        assert!(link(&x, &y).is_none());
        for name in ["Marin", "Reykjavik"] {
            x.subjects.insert(("place".into(), name.into()));
            y.subjects.insert(("place".into(), name.into()));
        }
        let possible = link(&x, &y).unwrap();
        assert!(possible.score < 1.);
        assert_eq!(possible.basis, "shared_context");
    }
    #[test]
    fn nap_profile_join_is_bidirectional_and_revision_sensitive() -> Result<()> {
        let mut c = Connection::open_in_memory()?;
        c.execute_batch("CREATE TABLE states(properties BLOB); CREATE TABLE source(stamp INTEGER,turn TEXT,id BLOB,body BLOB);")?;
        let a = raw("A", "North");
        let b = raw("A", "South");
        let other = raw("B", "South");
        for r in [&a, &b, &other] {
            c.execute(
                "INSERT INTO source VALUES(0,'',?,?)",
                params![r.entity_id, serde_json::to_vec(r)?],
            )?;
        }
        stage(&mut c)?;
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM neighbors", [], |r| r.get::<_, i64>(0))?,
            2
        );
        let mut edit = a.clone();
        edit.properties["identity_id"] = json!("B");
        assert_ne!(hash(&a), hash(&edit));
        Ok(())
    }

    #[tokio::test]
    async fn nap_live_profile_respects_revision_and_session() -> Result<()> {
        let db = crate::storage::mock::MockStorage::default();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let make = |name: &str| EntityEntry {
            tenant_id: ctx.tenant_id,
            session_id: sid,
            entity_id: Uuid::new_v4(),
            entity_name: name.into(),
            entity_type: "device".into(),
            properties: json!({"identity_namespace":"inventory","identity_id":"01"}),
            ..Default::default()
        };
        let a = make("Router");
        let mut b = make("Gateway");
        db.entity_put(&ctx, &a).await?;
        db.entity_put(&ctx, &b).await?;
        let scratch = index_stream::Scratch::scan(&db, &ctx, sid).await?;
        build(&db, &ctx, sid, &scratch).await?;
        let read = || inspect(&db, &ctx, sid, a.entity_id, 10);
        assert_eq!(read().await?["links"][0]["target"], json!(b.entity_id));
        assert_eq!(
            inspect(&db, &ctx, Uuid::new_v4(), a.entity_id, 10).await?["links"],
            json!([])
        );
        b.context_snippet = "revised".into();
        db.entity_put(&ctx, &b).await?;
        assert_eq!(read().await?["links"], json!([]));
        Ok(())
    }
}
