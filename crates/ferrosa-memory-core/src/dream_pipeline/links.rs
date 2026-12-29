//! Snapshot only compact link inputs before graph writes. Links by shared name
//! and by similarity grow with the mentions and names. The vector join has
//! quadratic worst-case work, but no quadratic allocation or output.
use super::scratch::ScratchDb;
use super::*;
use rusqlite::params;
use tokio::sync::mpsc;

pub(super) struct Link {
    pub(super) src: Uuid,
    pub(super) dst: Uuid,
    pub(super) entity: Option<Uuid>,
    pub(super) weight: f64,
}

async fn publish<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    mut links: mpsc::Receiver<Result<Link>>,
) -> Result<usize> {
    // Bound outstanding requests independently of the session size. Two
    // shared entities can yield the same edge key. Serialize those updates
    // to keep the last witness deterministic.
    const IN_FLIGHT: usize = 8;
    let mut written = 0;
    let mut pending = Vec::with_capacity(IN_FLIGHT);
    let mut keys = Vec::with_capacity(IN_FLIGHT);
    while let Some(link) = links.recv().await {
        let Link {
            src,
            dst,
            entity,
            weight,
        } = link?;
        let (kind, metadata) = match entity {
            Some(id) => (
                "co_occurs",
                serde_json::json!({"confidence":weight,"support_count":1,"method":"shared_entity","entity_id":id}),
            ),
            None => (
                "related_to",
                serde_json::json!({"confidence":weight,"support_count":1,"method":"embedding_similarity"}),
            ),
        };
        if pending.len() == IN_FLIGHT || keys.contains(&(src, dst)) {
            futures_util::future::try_join_all(pending.drain(..)).await?;
            keys.clear();
            if written % 4096 == 0 {
                tracing::info!(%session,kind,written,"Dream link progress");
            }
        }
        keys.push((src, dst));
        pending.push(crate::graph_write::create_typed_edge(
            storage,
            ctx,
            session,
            src,
            kind,
            dst,
            weight,
            Some(metadata.to_string()),
        ));
        written += 1;
    }
    futures_util::future::try_join_all(pending).await?;
    Ok(written)
}

// Fingerprint each source's complete filtered mention set. A new mention
// invalidates all of that source's witnesses, preserving edge write order.
fn mark_mentions(
    c: &rusqlite::Connection,
    mut known: impl FnMut(Uuid, &[u8]) -> bool,
) -> Result<()> {
    c.execute_batch(
        "CREATE INDEX mentions_src ON mentions(src,entity);
        CREATE TABLE witnesses(id BLOB PRIMARY KEY,digest BLOB,dirty INTEGER) WITHOUT ROWID;
        CREATE TABLE ranked(entity BLOB,n INTEGER,src BLOB,PRIMARY KEY(entity,n)) WITHOUT ROWID;
        INSERT INTO ranked SELECT entity,row_number() OVER(PARTITION BY entity ORDER BY src),src
            FROM mentions;
        CREATE INDEX ranked_src ON ranked(src,entity,n);",
    )?;
    let mut q = c.prepare("SELECT src,entity FROM mentions ORDER BY src,entity")?;
    let mut rows = q.query([])?;
    let mut insert = c.prepare("INSERT INTO witnesses VALUES(?,?,?)")?;
    let mut store = |id, hash: sha2::Sha256| -> Result<()> {
        let digest = hash.finalize();
        insert.execute(params![id, &digest[..], !known(id, &digest)])?;
        Ok(())
    };
    let mut last = None;
    let mut hash = sha2::Sha256::new();
    while let Some(row) = rows.next()? {
        let src: Uuid = row.get(0)?;
        if let Some(prev) = last.replace(src)
            && prev != src
        {
            store(prev, std::mem::take(&mut hash))?;
        }
        hash.update(row.get_ref(1)?.as_blob()?);
    }
    if let Some(src) = last {
        store(src, hash)?;
    }
    Ok(())
}

// The dirty source may be either endpoint. Emit dirty/dirty pairs once,
// and keep the canonical edge direction for dirty/clean pairs.
// The graph key contains the pair, not the witness. Retain the greatest
// shared entity as a deterministic witness using the two covering indexes.
// This avoids overwriting the same edge, without collecting pairs in memory.
// ?1 is [`NEIGHBORS`].
const WITNESS_PAIRS: &str = "
    SELECT min(a.src,b.src),max(a.src,b.src),a.entity FROM ranked a
    CROSS JOIN ranked b
    WHERE a.src IN (SELECT id FROM witnesses WHERE dirty)
      AND b.entity=a.entity AND b.n BETWEEN a.n-?1 AND a.n+?1 AND b.n<>a.n
      AND (a.src<b.src OR b.src IN (SELECT id FROM witnesses WHERE NOT dirty))
      AND NOT EXISTS (
          SELECT 1 FROM ranked x CROSS JOIN ranked y
          WHERE x.src=a.src AND x.entity>a.entity
            AND y.src=b.src AND y.entity=x.entity AND y.n BETWEEN x.n-?1 AND x.n+?1
      )";

/// How many notes on each side of it, in id order, a note is linked to for one
/// name they share. Linking all of them costs a write for every pair: 400
/// notes about one person are 80,000. The name's own node joins the rest.
///
/// Also how many of the names most like it a name is linked to. All of them
/// are 79,800 for 400 names that are alike.
pub(super) const NEIGHBORS: i64 = 8;

pub(super) async fn from_mentions<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    db: ScratchDb,
) -> Result<usize> {
    let (tx, mut rx) = mpsc::channel(1);
    let producer = storage.typed_edge_stream_session(ctx.clone(), session, 128, tx);
    let consumer = async move {
        let tenant = ctx.tenant_id;
        while let Some(page) = rx.recv().await {
            let edges = page?;
            db.run(move |c| {
                let tr = c.transaction()?;
                {
                    let mut put = tr.prepare("INSERT OR IGNORE INTO mentions VALUES (?,?)")?;
                    for e in edges {
                        anyhow::ensure!(
                            e.tenant_id == tenant && e.session_id == session,
                            "out-of-scope Dream edge"
                        );
                        if e.edge_type == "mentions" {
                            put.execute(params![e.dst_id, e.src_id])?;
                        }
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
    let db = result?;
    let scope = inputs(ctx, session);
    let prior = scope
        .as_ref()
        .and_then(|r| r.prior.as_ref())
        .map(|v| format!("mentions/{v}"));
    let links = db.stream(move |c, tx| {
        c.execute("DELETE FROM mentions WHERE EXISTS(SELECT 1 FROM authors WHERE authors.src=mentions.src AND authors.person=mentions.entity)",[])?;
        mark_mentions(c, |id, hash| scope.as_ref().zip(prior.as_ref()).is_some_and(|(run, revision)| memo::known_digest(run, revision, id, hash)))?;
        let mut q = c.prepare(WITNESS_PAIRS)?;
        let mut rows = q.query([NEIGHBORS])?;
        while let Some(row) = rows.next()? {
            let link = Link {
                src: row.get(0)?,
                dst: row.get(1)?,
                entity: Some(row.get(2)?),
                weight: 0.7,
            };
            if tx.blocking_send(Ok(link)).is_err() {
                break;
            }
        }
        Ok(())
    });
    let count = measure::writes("links.co_occurs", publish(storage, ctx, session, links)).await?;
    if let Some(run) = inputs(ctx, session) {
        let _ = run.witnesses.set(db);
    }
    tracing::info!(count, "Dream shared mention links");
    Ok(count)
}

pub(super) fn eligible(e: &EntityEntry) -> bool {
    e.properties
        .get("extraction_derived")
        .and_then(|x| x.as_bool())
        == Some(true)
        && e.entity_type != "ontology_proposal"
        && e.properties.get(SUPERSEDED_BY).is_none()
}

/// Entities read from storage at a time.
const PAGE: usize = 32;

async fn candidates<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    embedder: &mut DreamEmbedder<'_>,
) -> Result<ScratchDb> {
    let db = ScratchDb::new(vector_index::SCHEMA).await?;
    let (tx, mut rx) = mpsc::channel(1);
    let producer = async move {
        if let Some(run) = inputs(ctx, session)
            && let Some(db) = run.lifecycle.get()
        {
            let mut pages = index_stream::Scratch(db.clone())
                .pages("SELECT body FROM candidates ORDER BY rowid");
            while let Some(page) = pages.recv().await {
                if tx.send(page).await.is_err() {
                    break;
                }
            }
        } else {
            storage
                .entity_stream_session(ctx.clone(), session, PAGE, tx)
                .await;
        }
    };
    let consumer = async move {
        while let Some(chunk) = rx.recv().await {
            let mut page = vec![];
            for mut e in chunk? {
                anyhow::ensure!(
                    e.session_id == session && e.tenant_id == ctx.tenant_id,
                    "out-of-scope Dream candidate"
                );
                if !eligible(&e) {
                    continue;
                }
                if e.entity_embedding.is_none() {
                    let text = format!("{} {}", e.entity_name, e.context_snippet);
                    if let Some(vector) = embedder.embed(&text).await {
                        e.entity_embedding = Some(vector);
                        storage.entity_put(ctx, &e).await?;
                        storage
                            .entity_update_state(ctx, session, e.entity_id, e.state.clone())
                            .await?;
                    }
                }
                if let Some(v) = e.entity_embedding {
                    page.push((e.entity_id, v));
                }
            }
            if !page.is_empty() {
                let scope = inputs(ctx, session);
                db.run(move |c| {
                    let tr = c.transaction()?;
                    for (id, v) in page {
                        vector_index::insert(&tr, id, v, LINK_SIMILARITY, scope.as_deref())?;
                    }
                    tr.commit()?;
                    Ok(())
                })
                .await?;
            }
        }
        anyhow::Ok(db)
    };
    let (_, result) = tokio::join!(producer, consumer);
    result
}

/// Relate each entity to the few (`NEIGHBORS`) most like it whose embeddings
/// are at least `LINK_SIMILARITY` alike.
pub async fn write_embedding_links<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    embedder: &mut DreamEmbedder<'_>,
) -> Result<usize> {
    if embedder.is_off() {
        return Ok(0);
    }
    let started = std::time::Instant::now();
    let db = candidates(storage, ctx, session, embedder).await?;
    measure::count("links.candidates", |m| m.observe(started, false));
    let written = measure::writes(
        "links.similarity",
        publish(
            storage,
            ctx,
            session,
            db.stream(move |c, tx| vector_index::compare(c, tx, LINK_SIMILARITY).map(|_| ())),
        ),
    )
    .await?;
    if let Some(run) = inputs(ctx, session) {
        let _ = run.linked.set(db);
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pairs of `mentions` that have a changed source, with the witness.
    fn pairs(
        mentions: impl Iterator<Item = (u128, u128)>,
        known: impl Fn(u128) -> bool,
    ) -> Result<Vec<[u128; 3]>> {
        let c = rusqlite::Connection::open_in_memory()?;
        c.execute_batch(
            "CREATE TABLE mentions(entity BLOB,src BLOB,PRIMARY KEY(entity,src)) WITHOUT ROWID;",
        )?;
        for (entity, src) in mentions {
            let row = [entity, src].map(Uuid::from_u128);
            c.execute("INSERT INTO mentions VALUES(?,?)", row)?;
        }
        mark_mentions(&c, |id, _| known(id.as_u128()))?;
        let mut q = c.prepare(WITNESS_PAIRS)?;
        let mut rows = q.query([NEIGHBORS])?;
        let mut found = Vec::new();
        while let Some(row) = rows.next()? {
            let column = |i| row.get::<_, Uuid>(i).map(|id| id.as_u128());
            found.push([column(0)?, column(1)?, column(2)?]);
        }
        found.sort_unstable();
        Ok(found)
    }

    #[test]
    fn only_changed_mentions_visit_the_hub() -> Result<()> {
        let found = pairs((1..=66).map(|i| (0, i)), |id| !matches!(id, 1 | 66))?;
        let first = (2..=9).map(|b| [1, b, 0]);
        let last = (58..=65).map(|a| [a, 66, 0]);
        assert_eq!(found, first.chain(last).collect::<Vec<_>>());
        Ok(())
    }

    /// One name in every note of a long session must not cost a link for
    /// each pair of notes.
    #[test]
    fn links_grow_with_the_mentions_not_their_pairs() -> Result<()> {
        let count = |notes: u128| pairs((1..=notes).map(|i| (0, i)), |_| false).map(|v| v.len());
        assert_eq!(count(9)?, 9 * 8 / 2, "a small group is linked completely");
        assert_eq!(count(100)?, 100 * 8 - 36);
        assert_eq!(count(2_000)?, 2_000 * 8 - 36);
        Ok(())
    }

    #[test]
    fn overlapping_mentions_publish_one_edge_with_stable_witness() -> Result<()> {
        let mentions = [(1, 3), (1, 4), (2, 3), (2, 4)];
        assert_eq!(pairs(mentions.into_iter(), |_| false)?, [[3, 4, 2]]);
        Ok(())
    }
}
