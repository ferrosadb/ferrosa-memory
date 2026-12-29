//! One session scan per checkpoint. SQLite orders compact pointers and
//! joins observations to assertions even when they arrive in reverse order.
//! Only the current output index record and the current input page live in RAM.
use super::scratch::ScratchDb;
use super::*;
use rusqlite::{Connection, params};
use tokio::sync::mpsc;

const SCHEMA:&str="
CREATE TABLE candidates(body BLOB);
CREATE TABLE spatial(k TEXT, body BLOB);
CREATE INDEX spatial_key ON spatial(k);
CREATE TABLE parts(k TEXT, body BLOB);
CREATE INDEX by_key ON parts(k);
CREATE TABLE times(id BLOB PRIMARY KEY,t BLOB) WITHOUT ROWID;
CREATE TABLE refs(subject TEXT,id BLOB,weight REAL,PRIMARY KEY(subject,id)) WITHOUT ROWID;
CREATE TABLE facts(k TEXT,subject TEXT,t BLOB,id BLOB,ids BLOB,PRIMARY KEY(k,subject,t,id)) WITHOUT ROWID;
CREATE TABLE authors(src BLOB PRIMARY KEY, person BLOB) WITHOUT ROWID;
CREATE TABLE mentions(entity BLOB,src BLOB,PRIMARY KEY(entity,src)) WITHOUT ROWID;
CREATE TABLE places(body BLOB);";

fn stamp(t: Timestamp) -> [u8; 16] {
    (t.as_nanosecond() ^ i128::MIN).to_be_bytes()
}

fn temporal(c: &Connection, e: &EntityEntry) -> Result<()> {
    if let Some(t) = recorded_at(e) {
        c.execute(
            "INSERT OR REPLACE INTO times VALUES(?,?)",
            params![e.entity_id, stamp(t)],
        )?;
    }
    if is_source_entry(e) {
        for (key, index) in build_temporal_index(std::slice::from_ref(e)) {
            c.execute(
                "INSERT INTO parts VALUES(?,?)",
                params![key, serde_json::to_vec(&index)?],
            )?;
        }
    }
    if e.entity_type == crate::knowledge_lifecycle::FACT_ASSERTION_ENTITY_TYPE
        && let Some(a) = decode_assertion(e)
    {
        for id in a.source_ids.iter().filter_map(|s| Uuid::parse_str(s).ok()) {
            c.execute("INSERT INTO refs VALUES(?,?,?) ON CONFLICT(subject,id) DO UPDATE SET weight=max(weight,excluded.weight)",params![a.subject,id,a.confidence])?;
        }
    }
    Ok(())
}
fn store(c: &Connection, phase: DreamPhase, e: &mut EntityEntry) -> Result<()> {
    if phase == DreamPhase::Temporal {
        return temporal(c, e);
    }
    // Extraction seeds a person mention from the speaker field even if the
    // message never names that person. Preserve the original edge and speaker
    // index, but only project explicit mentions into shared-topic links.
    if phase == DreamPhase::Relate
        && is_source_entry(e)
        && let Some(name) = source_speaker(e)
        && !name.trim().is_empty()
    {
        let body = message_context(e);
        let content = body
            .as_ref()
            .and_then(|v| v.get("content"))
            .and_then(|v| v.as_str())
            .unwrap_or(&e.context_snippet);
        if !content.to_ascii_lowercase().contains(name.trim()) {
            let person =
                crate::entity_extraction::canonical_proposal_id(e.tenant_id, &name, "person");
            c.execute(
                "INSERT OR REPLACE INTO authors VALUES(?,?)",
                params![e.entity_id, person],
            )?;
        }
        return Ok(());
    }
    if e.entity_type != crate::knowledge_lifecycle::FACT_ASSERTION_ENTITY_TYPE {
        return Ok(());
    }
    match phase {
        DreamPhase::Spatial => {
            for (key, index) in build_spatial_index(std::slice::from_ref(e)) {
                c.execute(
                    "INSERT INTO spatial VALUES(?,?)",
                    params![key, serde_json::to_vec(&index)?],
                )?;
                e.entity_embedding = None;
                e.description_embedding = None;
                c.execute("INSERT INTO places VALUES(?)", [serde_json::to_vec(e)?])?;
            }
        }
        DreamPhase::Relate => {
            if let Some(a) = decode_assertion(e) {
                let key = a.subject.trim().to_ascii_lowercase();
                if !key.is_empty() {
                    c.execute(
                        "INSERT OR REPLACE INTO facts VALUES(?,?,?,?,?)",
                        params![
                            key,
                            a.subject,
                            stamp(a.valid_at),
                            a.assertion_id,
                            serde_json::to_vec(&a.source_ids)?
                        ],
                    )?;
                }
            }
        }
        _ => anyhow::bail!("invalid lifecycle phase"),
    }
    Ok(())
}
// Equal validity dates do not order each other. Keep the endpoints of the
// adjacent, strictly ordered pairs of one subject, not every pair.
const RELATIONS: &str = "
WITH pairs AS (SELECT k,ids,t,lag(t) OVER w AS prev,lead(t) OVER w AS next
 FROM facts WINDOW w AS (PARTITION BY k,subject ORDER BY t,id))
 SELECT k,ids FROM pairs WHERE t>prev OR t<next ORDER BY k";

fn unique<T: Ord>(ids: &mut Vec<T>) {
    ids.sort_unstable();
    ids.dedup()
}
fn indexes(
    c: &Connection,
    tx: &mpsc::Sender<Result<EntityEntry>>,
    ctx: &TenantContext,
    session: Uuid,
    phase: DreamPhase,
) -> Result<()> {
    let (kind, ty, sql) = match phase {
        DreamPhase::Temporal => (
            "temporal",
            TEMPORAL_INDEX_TYPE,
            "SELECT k,body FROM parts ORDER BY k",
        ),
        DreamPhase::Spatial => (
            "spatial",
            SPATIAL_INDEX_TYPE,
            "SELECT k,body FROM spatial ORDER BY k",
        ),
        DreamPhase::Relate => ("relation", RELATION_INDEX_TYPE, RELATIONS),
        _ => anyhow::bail!("invalid phase"),
    };
    let mut q = c.prepare(sql)?;
    let mut rows = q.query([])?;
    let mut row = rows.next()?;
    while let Some(first) = row {
        let key: String = first.get(0)?;
        let mut temporal = TemporalIndex {
            speaker: key.clone(),
            ..Default::default()
        };
        let mut sources = Vec::<String>::new();
        let mut entities = Vec::<Uuid>::new();
        while let Some(r) = row {
            if r.get_ref(0)?.as_str()? != key {
                break;
            }
            let bytes = r.get_ref(1)?.as_blob()?;
            match phase {
                DreamPhase::Temporal => {
                    let part: TemporalIndex = serde_json::from_slice(bytes)?;
                    for (k, v) in part.buckets {
                        temporal.buckets.entry(k).or_default().extend(v);
                    }
                    for (k, v) in part.entity_buckets {
                        temporal.entity_buckets.entry(k).or_default().extend(v);
                    }
                }
                DreamPhase::Spatial => {
                    let part: SpatialIndex = serde_json::from_slice(bytes)?;
                    sources.extend(part.source_ids);
                    entities.extend(part.entity_ids);
                }
                _ => sources.extend(serde_json::from_slice::<Vec<String>>(bytes)?),
            }
            row = rows.next()?;
        }
        unique(&mut sources);
        unique(&mut entities);
        let body = match phase {
            DreamPhase::Temporal => {
                temporal.buckets.values_mut().for_each(unique);
                temporal.entity_buckets.values_mut().for_each(unique);
                serde_json::to_value(temporal)?
            }
            DreamPhase::Spatial => serde_json::to_value(SpatialIndex {
                place: key.clone(),
                source_ids: sources,
                entity_ids: entities,
            })?,
            _ => {
                let mut ids: Vec<_> = sources
                    .iter()
                    .filter_map(|s| Uuid::parse_str(s).ok())
                    .collect();
                unique(&mut ids);
                serde_json::to_value(RelationIndex {
                    subject: key.clone(),
                    subject_name: key.clone(),
                    predicate: "related_to".into(),
                    source_ids: sources,
                    entity_ids: ids,
                    ..Default::default()
                })?
            }
        };
        let entry = index_entity(
            ctx,
            session,
            index_id(kind, session, &key),
            ty,
            format!("{kind} index: {key}"),
            body,
        );
        if tx.blocking_send(Ok(entry)).is_err() {
            break;
        }
    }
    Ok(())
}

// Number tied observations within a subject. Zip adjacent groups cyclically
// to cover both sides without implying an order within a tie or expanding a
// Cartesian product. An indexed lookup finds each corresponding partner.
const TIMELINE:&str="
CREATE TABLE seq AS SELECT subject,t,id,weight,
 dense_rank() OVER(PARTITION BY subject ORDER BY t) AS g,
 row_number() OVER(PARTITION BY subject,t ORDER BY id)-1 AS n,
 count(*) OVER(PARTITION BY subject,t) AS size FROM refs JOIN times USING(id);
CREATE UNIQUE INDEX seq_idx ON seq(subject,g,n);
CREATE TABLE edges(src BLOB,dst BLOB,w REAL,PRIMARY KEY(src,dst)) WITHOUT ROWID;
INSERT OR IGNORE INTO edges
 SELECT a.id,b.id,min(a.weight,b.weight) FROM seq a JOIN seq z ON z.subject=a.subject AND z.g=a.g+1 AND z.n=0
 JOIN seq b ON b.subject=a.subject AND b.g=z.g AND b.n=a.n%z.size
 WHERE a.size>=z.size ORDER BY a.subject;
INSERT OR IGNORE INTO edges
 SELECT a.id,b.id,min(a.weight,b.weight) FROM seq b JOIN seq z ON z.subject=b.subject AND z.g=b.g-1 AND z.n=0
 JOIN seq a ON a.subject=b.subject AND a.g=z.g AND a.n=b.n%z.size
 WHERE b.size>z.size ORDER BY b.subject;";
pub(super) async fn links<S: Storage + ?Sized>(
    db: &ScratchDb,
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
) -> Result<usize> {
    let mut edges = db.stream(|c, tx| {
        c.execute_batch(TIMELINE)?;
        let mut q = c.prepare("SELECT src,dst,w FROM edges")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let edge: (Uuid, Uuid, f64) = (r.get(0)?, r.get(1)?, r.get(2)?);
            if tx.blocking_send(Ok(edge)).is_err() {
                break;
            }
        }
        Ok(())
    });
    let mut count = 0;
    while let Some(edge) = edges.recv().await {
        let (src, dst, confidence) = edge?;
        let meta = serde_json::json!({"confidence":confidence,"support_count":1,"method":"temporal_assertion"});
        crate::graph_write::create_typed_edge(
            storage,
            ctx,
            session,
            src,
            "happened_before",
            dst,
            confidence,
            Some(meta.to_string()),
        )
        .await?;
        count += 1;
    }
    Ok(count)
}
pub(super) async fn scan<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    phase: DreamPhase,
) -> Result<ScratchDb> {
    let run = inputs(ctx, session);
    if let Some(db) = run.as_ref().and_then(|r| r.lifecycle.get()) {
        return Ok(db.clone());
    }
    let combined = run.is_some();
    let db = ScratchDb::new(SCHEMA).await?;
    let (tx, mut rx) = mpsc::channel(1);
    let cached = run.clone();
    let producer = async move {
        if let Some(prepared) = cached {
            let mut pages=prepared.sources.pages("SELECT body FROM source UNION ALL SELECT body FROM resolved UNION ALL SELECT body FROM proposals");
            while let Some(page) = pages.recv().await {
                if tx.send(page).await.is_err() {
                    break;
                }
            }
        } else {
            storage
                .entity_stream_session(ctx.clone(), session, 32, tx)
                .await;
        }
    };
    let tenant = ctx.tenant_id;
    let consumer = async move {
        while let Some(page) = rx.recv().await {
            let rows = page?;
            db.run(move |c| {
                let tr = c.transaction()?;
                for mut e in rows {
                    anyhow::ensure!(
                        e.tenant_id == tenant && e.session_id == session,
                        "out-of-scope lifecycle row"
                    );
                    // Link candidates include quarantined proposals. Capture them before
                    // spatial processing strips embeddings from its assertion payload.
                    if combined && super::links::eligible(&e) {
                        tr.execute(
                            "INSERT INTO candidates VALUES(?)",
                            [serde_json::to_vec(&e)?],
                        )?;
                    }
                    if !e.state.is_retrievable() {
                        continue;
                    }
                    if combined {
                        temporal(&tr, &e)?;
                        store(&tr, DreamPhase::Relate, &mut e)?;
                        store(&tr, DreamPhase::Spatial, &mut e)?;
                    } else {
                        store(&tr, phase, &mut e)?
                    }
                }
                tr.commit()?;
                Ok(())
            })
            .await?;
        }
        anyhow::Ok(db)
    };
    let (_, result) = tokio::join!(producer, consumer);
    let db = result.with_context(|| format!("dream {phase:?} could not load session {session}"))?;
    if let Some(run) = run {
        let _ = run.lifecycle.set(db.clone());
    }
    Ok(db)
}
pub(super) async fn run<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    phase: DreamPhase,
) -> Result<(usize, usize)> {
    let db = scan(storage, ctx, session, phase).await?;
    let scope = ctx.clone();
    let mut rows = db.stream(move |c, tx| indexes(c, tx, &scope, session, phase));
    let mut count = 0;
    while let Some(entry) = rows.recv().await {
        write_index_entity(storage, ctx, &entry?).await?;
        count += 1;
    }
    let kind = match phase {
        DreamPhase::Temporal => TEMPORAL_INDEX_TYPE,
        DreamPhase::Spatial => SPATIAL_INDEX_TYPE,
        _ => RELATION_INDEX_TYPE,
    };
    index_stream::sweep(storage, ctx, session, kind).await?;
    let mut written = 0;
    if phase == DreamPhase::Temporal {
        written = links(&db, storage, ctx, session).await?
    }
    if phase == DreamPhase::Spatial {
        let mut rows = db.stream(|c, tx| {
            let mut q = c.prepare("SELECT body FROM places")?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let entry: EntityEntry = serde_json::from_slice(r.get_ref(0)?.as_blob()?)?;
                if tx.blocking_send(Ok(entry)).is_err() {
                    break;
                }
            }
            Ok(())
        });
        while let Some(row) = rows.recv().await {
            written += write_spatial_links(storage, ctx, session, &[row?]).await?;
        }
    }
    if phase == DreamPhase::Relate {
        written = super::links::from_mentions(storage, ctx, session, db).await?;
    }
    Ok((count, written))
}
