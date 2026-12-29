//! Keep small folds inline. Spill larger conversation bodies in scan order.
//! Only the legacy single-column fold write requires a contiguous string.
use super::*;
use crate::{dream_pipeline::scratch::ScratchDb, types::EntityEntry};
use anyhow::Result;
use tokio::sync::mpsc;

pub(super) struct Members {
    pub rows: Vec<EntityEntry>,
    pub disk: Option<ScratchDb>,
}

impl Members {
    pub async fn read(
        storage: &(impl Storage + ?Sized),
        ctx: &TenantContext,
        session: Uuid,
    ) -> Result<Self> {
        let (tx, mut rx) = mpsc::channel(1);
        let read = storage.entity_stream_session(ctx.clone(), session, 32, tx);
        let consume = async move {
            let mut rows = Vec::new();
            let mut disk = None;
            let mut bytes = 0usize;
            while let Some(page) = rx.recv().await {
                let start = rows.len();
                for e in page? {
                    if e.tenant_id != ctx.tenant_id
                        || e.session_id != session
                        || !e.state.is_retrievable()
                    {
                        continue;
                    }
                    bytes = bytes.saturating_add(e.context_snippet.len());
                    rows.push(EntityEntry {
                        tenant_id: e.tenant_id,
                        session_id: e.session_id,
                        entity_id: e.entity_id,
                        entity_name: e.entity_name,
                        entity_type: e.entity_type,
                        source_fold_id: e.source_fold_id,
                        created_at: e.created_at,
                        context_snippet: e.context_snippet,
                        entity_embedding: e.entity_embedding,
                        state: e.state,
                        ..Default::default()
                    });
                }
                let start = if disk.is_none() && bytes > 1 << 20 {
                    disk = Some(
                        ScratchDb::new("CREATE TABLE bodies(id BLOB UNIQUE,body TEXT)").await?,
                    );
                    0
                } else {
                    start
                };
                if let Some(db) = &disk {
                    let bodies: Vec<_> = rows[start..]
                        .iter_mut()
                        .map(|e| (e.entity_id, std::mem::take(&mut e.context_snippet)))
                        .collect();
                    db.run(move |c| {
                        let tr = c.transaction()?;
                        {
                            let mut put = tr.prepare("INSERT INTO bodies VALUES(?,?)")?;
                            for pair in bodies {
                                put.execute(pair)?;
                            }
                        }
                        tr.commit()?;
                        Ok(())
                    })
                    .await?;
                }
            }
            anyhow::Ok(Self { rows, disk })
        };
        tokio::join!(read, consume).1
    }
    pub async fn clear_missing(
        &mut self,
        storage: &(impl Storage + ?Sized),
        ctx: &TenantContext,
        session: Uuid,
    ) -> Result<()> {
        let mut present = std::collections::HashSet::new();
        crate::dream_pipeline::visit_session_pages(storage, ctx, session, 32, |e| {
            if e.tenant_id == ctx.tenant_id && e.session_id == session && e.state.is_retrievable() {
                present.insert(e.entity_id);
            }
        })
        .await?;
        let Some(db) = &self.disk else {
            return crate::derived_copies::clear_gone_since(storage, ctx, &self.rows, &present)
                .await;
        };
        for e in self
            .rows
            .iter_mut()
            .filter(|r| !present.contains(&r.entity_id))
        {
            e.context_snippet = body(db, e.entity_id).await?;
            crate::derived_copies::clear_copies_of(storage, ctx, e).await?;
            e.context_snippet = String::new();
        }
        Ok(())
    }
}
async fn body(db: &ScratchDb, id: Uuid) -> Result<String> {
    db.run(move |c| Ok(c.query_row("SELECT body FROM bodies WHERE id=?", [id], |r| r.get(0))?))
        .await
}

pub(super) async fn trajectory(
    disk: Option<&ScratchDb>,
    members: &[&EntityEntry],
) -> Result<String> {
    if let Some(db) = disk {
        return db
            .run(|c| {
                let len: i64 = c.query_row(
                    "SELECT sum(length(CAST(body AS BLOB)))+count(*)-1 FROM bodies",
                    [],
                    |r| r.get(0),
                )?;
                let len = usize::try_from(len)?;
                let mut text = String::new();
                text.try_reserve_exact(len)?;
                let mut q = c.prepare("SELECT body FROM bodies ORDER BY rowid")?;
                let mut rows = q.query([])?;
                let mut first = true;
                while let Some(row) = rows.next()? {
                    if !first {
                        text.push('\n');
                    }
                    first = false;
                    text.push_str(row.get_ref(0)?.as_str()?);
                }
                Ok(text)
            })
            .await;
    }
    Ok(members
        .iter()
        .map(|e| e.context_snippet.as_str())
        .collect::<Vec<_>>()
        .join("\n"))
}

// Compare on the blocking worker. Only one pair of texts and a bounded
// batch of matching IDs cross the inner loop, regardless of group size.
pub(super) async fn compare(
    db: &ScratchDb,
    groups: Vec<Vec<Uuid>>,
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session: Uuid,
    count: &mut usize,
    edges: &mut Vec<(Uuid, Uuid)>,
) -> Result<()> {
    let mut batches = db.stream(move |c, tx| {
        let mut get = c.prepare("SELECT body FROM bodies WHERE id=?")?;
        let mut batch = Vec::new();
        for group in groups {
            for (i, &a) in group.iter().enumerate() {
                if tx.is_closed() {
                    return Ok(());
                }
                let left: String = get.query_row([a], |r| r.get(0))?;
                for &b in &group[i + 1..] {
                    let sim = get.query_row([b], |r| {
                        Ok(crate::smart_ingest::compute_text_similarity(
                            &left,
                            r.get_ref(0)?.as_str()?,
                        ))
                    })?;
                    if sim >= CO_OCCURS_THRESHOLD {
                        batch.push((a, b, sim as f32));
                        if batch.len() == 64
                            && tx.blocking_send(Ok(std::mem::take(&mut batch))).is_err()
                        {
                            return Ok(());
                        }
                    }
                }
            }
        }
        if !batch.is_empty() {
            let _ = tx.blocking_send(Ok(batch));
        }
        Ok(())
    });
    while let Some(batch) = batches.recv().await {
        write_pairs(batch?.into_iter(), storage, ctx, session, count, edges).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn spill_keeps_order_and_equivalent_pairs_without_resident_text() -> Result<()> {
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "spool".into(),
        };
        let session = Uuid::new_v4();
        let store = crate::storage::MockStorage::default();
        for n in 1..=36 {
            let row = EntityEntry {
                tenant_id: ctx.tenant_id,
                session_id: session,
                entity_id: Uuid::from_u128(n),
                context_snippet: format!("{n} {}", "same body here ".repeat(2100)),
                state: crate::types::MemoryState::Active,
                ..Default::default()
            };
            store.entity_put(&ctx, &row).await?;
        }
        let members = Members::read(&store, &ctx, session).await?;
        assert_eq!(members.rows.len(), 36);
        assert!(
            members
                .rows
                .iter()
                .all(|e| e.context_snippet.capacity() == 0)
        );
        let db = members.disk.as_ref().unwrap();
        let raw = trajectory(Some(db), &[]).await?;
        assert_eq!(raw.lines().count(), 36);
        assert!(
            raw.lines()
                .enumerate()
                .all(|(n, line)| line.starts_with(&format!("{} ", n + 1)))
        );
        let mut count = 0;
        let mut edges = vec![];
        let ids: Vec<_> = members.rows.iter().take(3).map(|e| e.entity_id).collect();
        compare(
            db,
            vec![ids.clone()],
            &store,
            &ctx,
            session,
            &mut count,
            &mut edges,
        )
        .await?;
        assert_eq!(
            edges,
            vec![(ids[0], ids[1]), (ids[0], ids[2]), (ids[1], ids[2])]
        );
        Ok(())
    }
}
