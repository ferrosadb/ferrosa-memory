//! Page-spanning support and denial reconciliation. A late denial suppresses
//! every matching forward/inverse observation before the first page is visible.
use super::*;
use crate::dream_pipeline::{index_entity, index_id, scratch::ScratchDb, write_index_entity};
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};

pub(super) const SCHEMA: &str = "
CREATE TABLE dialogue(session TEXT,seq INTEGER,speaker TEXT,id BLOB,rev TEXT,cue INTEGER,question INTEGER);
CREATE INDEX ordering_dialogue ON dialogue(session,seq);
CREATE TABLE evidence(body BLOB);
CREATE TABLE denied(k BLOB PRIMARY KEY) WITHOUT ROWID;
CREATE TABLE proofs(k BLOB PRIMARY KEY, evidence BLOB) WITHOUT ROWID;
CREATE TABLE output(priority INTEGER, k BLOB, veto BLOB, body BLOB, actor TEXT, relation TEXT, item TEXT);
CREATE INDEX ordering ON output(priority DESC,k);";

fn key(c: &Claim) -> RelationKey {
    (c.subject.clone(), c.predicate.clone(), c.object.clone())
}
pub(super) fn link(db: &rusqlite::Connection, claim: &Claim) -> Result<()> {
    db.execute(
        "INSERT INTO evidence VALUES(?)",
        [serde_json::to_vec(claim)?],
    )?;
    Ok(())
}
fn record(c: &rusqlite::Connection, claim: Claim, priority: usize) -> Result<()> {
    let k = key(&claim);
    c.execute(
        "INSERT INTO output VALUES(?,?,?,?,?,?,?)",
        params![
            i64::try_from(priority)?,
            serde_json::to_vec(&k)?,
            serde_json::to_vec(&registry::identity(&k))?,
            serde_json::to_vec(&claim)?,
            k.0,
            k.1,
            k.2
        ],
    )?;
    Ok(())
}

impl Builder {
    pub(super) async fn flush(&mut self) -> Result<()> {
        if self.db.is_none() {
            self.db = Some(ScratchDb::new(SCHEMA).await?);
        }
        let db = self.db.as_ref().unwrap();
        let conflicts = std::mem::take(&mut self.conflicts);
        let support = std::mem::take(&mut self.support);
        let observations = std::mem::take(&mut self.observations_with_roles);
        db.run(move |c| {
            let tr = c.transaction()?;
            for k in conflicts {
                tr.execute(
                    "INSERT OR IGNORE INTO denied VALUES (?)",
                    [serde_json::to_vec(&k)?],
                )?;
            }
            for (key, proof) in support {
                let k = serde_json::to_vec(&key)?;
                let previous: Option<Vec<u8>> = tr
                    .query_row("SELECT evidence FROM proofs WHERE k=?", [&k], |r| r.get(0))
                    .optional()?;
                let mut group: Evidence = previous
                    .map(|v| serde_json::from_slice(&v))
                    .transpose()?
                    .unwrap_or_default();
                for (statement, id) in proof.statements {
                    if group.sources.len() < 8
                        && !group.statements.contains_key(&statement)
                        && !group.sources.contains_key(&id)
                    {
                        group.statements.insert(statement, id);
                        group.sources.insert(id, proof.sources[&id].clone());
                        if let Some(label) = proof.spellings.get(&id) {
                            group.spellings.insert(id, label.clone());
                        }
                    }
                }
                tr.execute(
                    "INSERT OR REPLACE INTO proofs VALUES(?,?)",
                    params![k, serde_json::to_vec(&group)?],
                )?;
            }
            for claim in observations {
                record(&tr, claim, 1)?;
            }
            tr.commit()?;
            Ok(())
        })
        .await
    }
}

pub(super) fn stream(db: ScratchDb) -> tokio::sync::mpsc::Receiver<Result<Vec<Claim>>> {
    db.stream(|c, tx| {
        {
            let mut q = c.prepare("SELECT k,evidence FROM proofs")?;
            let mut rows = q.query([])?;
            while let Some(row) = rows.next()? {
                if tx.is_closed() {
                    return Ok(());
                }
                let (subject, predicate, object): RelationKey =
                    serde_json::from_slice(row.get_ref(0)?.as_blob()?)?;
                let e: Evidence = serde_json::from_slice(row.get_ref(1)?.as_blob()?)?;
                let n = e.sources.len();
                record(
                    c,
                    Claim {
                        surprise: 0,
                        subject,
                        predicate,
                        object,
                        observation: None,
                        witnesses: e.sources.into_iter().collect(),
                        spellings: e.spellings,
                    },
                    n,
                )?;
            }
        }
        evidence_graph::continuations(c,|claim|link(c,&claim))?;
        // Collapse duplicate statements before counting. Count alternatives
        // per actor and distinct actors sharing a relation/object on disk.
        c.execute_batch(
            "
            CREATE TABLE novel AS SELECT DISTINCT actor,relation,item FROM output
              WHERE NOT EXISTS(SELECT 1 FROM denied WHERE denied.k=output.veto);
            CREATE UNIQUE INDEX actor_items ON novel(actor,relation,item);
            CREATE INDEX shared_items ON novel(relation,item);
            CREATE TABLE rarity AS SELECT actor,relation,item,
              CASE WHEN count(*) OVER (PARTITION BY actor) > 1 THEN
              1000 / (count(*) OVER (PARTITION BY actor,relation)
                       + count(*) OVER (PARTITION BY relation,item) - 1)
              ELSE 0 END AS score FROM novel;
            CREATE UNIQUE INDEX rarity_key ON rarity(actor,relation,item);",
        )?;
        let mut q = c.prepare(
            "SELECT body,score FROM (SELECT body,score FROM output JOIN rarity USING(actor,relation,item)
             ORDER BY priority DESC,score DESC,k) UNION ALL SELECT body,0 FROM evidence",
        )?;
        let mut rows = q.query([])?;
        let mut page = vec![];
        while let Some(row) = rows.next()? {
            let mut claim: Claim = serde_json::from_slice(row.get_ref(0)?.as_blob()?)?;
            claim.surprise = row.get(1)?;
            page.push(claim);
            if page.len() == PAGE && tx.blocking_send(Ok(std::mem::take(&mut page))).is_err() {
                return Ok(());
            }
        }
        if !page.is_empty() {
            let _ = tx.blocking_send(Ok(page));
        }
        Ok(())
    })
}

#[derive(Serialize, Deserialize, Clone, Copy)]
struct Manifest {
    generation: Uuid,
    pages: usize,
}
impl Manifest {
    fn id(self, session: Uuid, page: usize) -> Uuid {
        index_id(INDEX, session, &format!("{}:{page}", self.generation))
    }
}
fn root(session: Uuid) -> Uuid {
    index_id(INDEX, session, "claims")
}

async fn read<S: Storage + ?Sized>(
    s: &S,
    ctx: &TenantContext,
    session: Uuid,
    id: Uuid,
) -> Result<Option<Value>> {
    let Some(e) = s.entity_get_by_id(ctx, session, id).await? else {
        return Ok(None);
    };
    ensure!(
        e.tenant_id == ctx.tenant_id
            && e.session_id == session
            && e.entity_id == id
            && e.entity_type == INDEX
            && !e.state.is_retrievable(),
        "invalid ontology index"
    );
    Ok(Some(e.properties))
}
async fn write<S: Storage + ?Sized>(
    s: &S,
    ctx: &TenantContext,
    session: Uuid,
    id: Uuid,
    value: Value,
) -> Result<()> {
    let entry = index_entity(ctx, session, id, INDEX, "ontology evidence".into(), value);
    write_index_entity(s, ctx, &entry).await
}

pub(super) struct Reader {
    single: Option<Value>,
    manifest: Option<Manifest>,
    next: usize,
}
impl Reader {
    pub(super) async fn open<S: Storage + ?Sized>(
        s: &S,
        ctx: &TenantContext,
        session: Uuid,
    ) -> Result<Self> {
        let mut single = read(s, ctx, session, root(session)).await?;
        let manifest = if single.as_ref().is_some_and(Value::is_object) {
            Some(serde_json::from_value(single.take().unwrap())?)
        } else {
            None
        };
        Ok(Self {
            single,
            manifest,
            next: 0,
        })
    }
    pub(super) async fn next<S: Storage + ?Sized>(
        &mut self,
        s: &S,
        ctx: &TenantContext,
        session: Uuid,
    ) -> Result<Option<(Uuid, Vec<Claim>)>> {
        let (id, value) = if let Some(v) = self.single.take() {
            (root(session), v)
        } else if let Some(m) = self.manifest
            && self.next < m.pages
        {
            let id = m.id(session, self.next);
            self.next += 1;
            (
                id,
                read(s, ctx, session, id)
                    .await?
                    .context("incomplete ontology generation")?,
            )
        } else {
            return Ok(None);
        };
        ensure!(
            value.as_array().is_some_and(|v| v.len() <= PAGE),
            "invalid ontology page"
        );
        Ok(Some((id, serde_json::from_value(value)?)))
    }
}

async fn discard<S: Storage + ?Sized>(
    s: &S,
    ctx: &TenantContext,
    session: Uuid,
    m: Manifest,
) -> Result<()> {
    for i in 0..m.pages {
        s.entity_delete(ctx, session, m.id(session, i)).await?;
    }
    Ok(())
}

// Keep the legacy array for small indexes. Publish large immutable generations
// by switching the root only after every shard was written successfully.
pub(super) async fn publish<S: Storage + ?Sized>(
    s: &S,
    ctx: &TenantContext,
    session: Uuid,
    b: Option<Builder>,
) -> Result<usize> {
    let old = Reader::open(s, ctx, session).await?;
    if b.is_none() && old.single.is_none() && old.manifest.is_none() {
        return Ok(0);
    }
    let mut generation = Manifest {
        generation: Uuid::new_v4(),
        pages: 0,
    };
    let result = async {
        let mut count = 0;
        let mut first = None;
        if let Some(db) = b.and_then(|b| b.db) {
            let mut rx = stream(db);
            while let Some(batch) = rx.recv().await {
                let batch = batch?;
                count += batch.len();
                if first.is_none() && generation.pages == 0 {
                    first = Some(batch);
                    continue;
                }
                for page in first.take().into_iter().chain(std::iter::once(batch)) {
                    let id = generation.id(session, generation.pages);
                    generation.pages += 1;
                    write(s, ctx, session, id, serde_json::to_value(page)?).await?;
                }
            }
        }
        let root_value = if generation.pages == 0 {
            serde_json::to_value(first.unwrap_or_default())?
        } else {
            serde_json::to_value(generation)?
        };
        write(s, ctx, session, root(session), root_value).await?;
        anyhow::Ok(count)
    }
    .await;
    if result.is_err() {
        // A failed acknowledgement may have committed. Never delete shards
        // unless the readable root confirms this generation is not active.
        match Reader::open(s, ctx, session).await {
            Ok(current)
                if current.manifest.as_ref().map(|m| m.generation)
                    != Some(generation.generation) =>
            {
                // Return why the write failed, not why the cleanup did.
                if let Err(error) = discard(s, ctx, session, generation).await {
                    tracing::warn!(%session, %error, "pages of a failed index write are left behind");
                }
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%session, %error, "pages of a failed index write are kept: the index cannot be read");
            }
        }
    } else if let Some(previous) = old.manifest {
        discard(s, ctx, session, previous).await?;
    }
    result
}

pub(super) async fn remove<S: Storage + ?Sized>(
    s: &S,
    ctx: &TenantContext,
    session: Uuid,
    source: Uuid,
) -> Result<bool> {
    let mut reader = Reader::open(s, ctx, session).await?;
    let mut changed = false;
    while let Some((id, mut page)) = reader.next(s, ctx, session).await? {
        let mut found = false;
        page.retain_mut(|claim| {
            let n = claim.witnesses.len();
            claim.witnesses.retain(|(k, _)| *k != source);
            claim.spellings.remove(&source);
            found |= n != claim.witnesses.len();
            !claim.witnesses.is_empty()
                && (claim.predicate != "ev:continuation_of" || claim.witnesses.len() == 2)
        });
        if found {
            write(s, ctx, session, id, serde_json::to_value(page)?).await?;
            changed = true;
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::MockStorage;
    #[tokio::test]
    async fn late_denial_and_late_witness_survive_spill_and_rebuild() {
        let store = MockStorage::default();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let session = Uuid::new_v4();
        let mut b = Builder::default();
        let target = Uuid::new_v4();
        let source = EntityEntry {
            entity_id: target,
            tenant_id: ctx.tenant_id,
            session_id: session,
            context_snippet: "Zinnia routes Birch.".into(),
            ..Default::default()
        };
        store.entity_put(&ctx, &source).await.unwrap();
        for i in 0..=8192 {
            let k = (format!("a{i:05}"), "routes".to_owned(), "elm".to_owned());
            let id = Uuid::from_u128(i + 1);
            let group = b.support.entry(k).or_default();
            group.statements.insert(i.to_string(), id);
            group.sources.insert(id, "test".into());
            if i % 32 == 31 {
                b.flush().await.unwrap();
            }
        }
        let key = ("zinnia".to_owned(), "routes".to_owned(), "birch".to_owned());
        let group = b.support.entry(key).or_default();
        group.statements.insert("unique".to_owned(), target);
        group
            .sources
            .insert(target, content_hash(&source.context_snippet));
        b.conflicts.insert(registry::identity(&(
            "a00000".into(),
            "routes".into(),
            "elm".into(),
        )));
        b.flush().await.unwrap();
        assert_eq!(publish(&store, &ctx, session, Some(b)).await.unwrap(), 8193);
        let mut reader = Reader::open(&store, &ctx, session).await.unwrap();
        let generation = reader.manifest.unwrap();
        assert_eq!(generation.pages, 17);
        let mut total = 0;
        while let Some((_, page)) = reader.next(&store, &ctx, session).await.unwrap() {
            assert!(page.iter().all(|c| c.subject != "a00000"));
            total += page.len();
        }
        assert_eq!(total, 8193);
        let got = retrieve(&store, &ctx, session, "Where does Zinnia route Birch?")
            .await
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].entity_id, target);
        assert!(remove(&store, &ctx, session, target).await.unwrap());
        assert!(
            retrieve(&store, &ctx, session, "Where does Zinnia route Birch?")
                .await
                .unwrap()
                .is_empty()
        );
        publish(&store, &ctx, session, None).await.unwrap();
        assert!(
            read(&store, &ctx, session, generation.id(session, 0))
                .await
                .unwrap()
                .is_none()
        );
    }
}
