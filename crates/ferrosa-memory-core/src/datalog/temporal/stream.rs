//! Spill constraint pages, then iterate to a fixed point. Each page invokes
//! the same Datalog arc rules as the in-memory solver. Every changed pass
//! strictly removes possible days, so finite domains guarantee termination.
use super::*;
use crate::{dream_pipeline::scratch::ScratchDb, storage::Storage, types::TenantContext};
use anyhow::Result;
use rusqlite::{Connection, params};
use tokio::sync::mpsc;

fn relevant(e: &TypedEdge, tenant: Uuid, session: Uuid) -> bool {
    e.session_id == session
        && e.tenant_id == tenant
        && e.weight == 1.
        && matches!(
            e.edge_type.as_str(),
            "confirms_event_date"
                | "event_date_before"
                | "event_date_after"
                | "event_before"
                | "event_after"
                | "event_same_day"
        )
}

pub(crate) async fn load<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    selected: Vec<Uuid>,
) -> Result<HashMap<Uuid, String>> {
    let (tx, mut rx) = mpsc::channel(1);
    let producer = storage.typed_edge_stream_session(ctx.clone(), session, 64, tx);
    let consumer = async move {
        let mut scratch = None;
        while let Some(page) = rx.recv().await {
            let edges: Vec<_> = page?
                .into_iter()
                .filter(|e| relevant(e, ctx.tenant_id, session))
                .collect();
            if edges.is_empty() {
                continue;
            }
            if scratch.is_none() {
                scratch = Some(
                    ScratchDb::new(
                        "CREATE TABLE pages(data BLOB);
                 CREATE TABLE sources(id BLOB PRIMARY KEY,mentions BLOB) WITHOUT ROWID;
                 CREATE TABLE domains(id BLOB PRIMARY KEY,days BLOB) WITHOUT ROWID;",
                    )
                    .await?,
                );
            }
            let db = scratch.as_ref().unwrap();
            let ids = edges
                .iter()
                .flat_map(|e| [e.src_id, e.dst_id])
                .collect::<HashSet<_>>();
            let missing = db
                .run(move |c| {
                    let mut q = c.prepare("SELECT 1 FROM sources WHERE id=?")?;
                    let mut missing = Vec::new();
                    for id in ids {
                        if !q.exists([id])? {
                            missing.push(id);
                        }
                    }
                    Ok(missing)
                })
                .await?;
            let mut rows = vec![];
            for keys in missing.chunks(64) {
                for row in storage.entity_get_batch(ctx, session, keys).await? {
                    if keys.contains(&row.entity_id)
                        && row.tenant_id == ctx.tenant_id
                        && row.session_id == session
                        && row.state.is_retrievable()
                        && matches!(row.scope, crate::types::EntityScope::Session)
                    {
                        rows.push(row);
                    }
                }
            }
            db.run(move |c| stage(c, edges, rows)).await?;
        }
        anyhow::Ok(scratch)
    };
    let (_, db) = tokio::join!(producer, consumer);
    match db? {
        Some(db) => db.run(move |c| solve(c, &selected)).await,
        None => Ok(HashMap::new()),
    }
}

fn stage(c: &mut Connection, edges: Vec<TypedEdge>, rows: Vec<EntityEntry>) -> Result<()> {
    let t = c.transaction()?;
    t.execute(
        "INSERT INTO pages VALUES (?)",
        [serde_json::to_vec(&edges)?],
    )?;
    for row in rows {
        let mut ms = vec![];
        if let Some(anchor) =
            crate::dream_pipeline::source_timestamp(&row).and_then(|t| relative::source_day(&t))
        {
            extract(&row, anchor, &mut ms);
        }
        t.execute(
            "INSERT INTO sources VALUES (?,?)",
            params![row.entity_id, serde_json::to_vec(&ms)?],
        )?;
        for m in ms {
            t.execute(
                "INSERT INTO domains VALUES (?,?)",
                params![m.id, serde_json::to_vec(&m.days)?],
            )?;
        }
    }
    t.commit()?;
    Ok(())
}

type PageState = (FactSet, Vec<Mention>, HashMap<Uuid, Vec<Date>>);

fn read(c: &Connection, keys: impl IntoIterator<Item = Uuid>) -> Result<PageState> {
    use rusqlite::OptionalExtension;
    let mut source = c.prepare_cached("SELECT mentions FROM sources WHERE id=?")?;
    let mut date = c.prepare_cached("SELECT days FROM domains WHERE id=?")?;
    let mut facts = FactSet::new();
    let mut ms = vec![];
    for id in keys {
        let bytes: Option<Vec<u8>> = source.query_row([id], |row| row.get(0)).optional()?;
        if let Some(bytes) = bytes {
            facts.insert("node", vec![Term::Const(id)]);
            ms.extend(serde_json::from_slice::<Vec<Mention>>(&bytes)?);
        }
    }
    let mut domains = HashMap::new();
    for m in &ms {
        let bytes: Vec<u8> = date.query_row([m.id], |row| row.get(0))?;
        domains.insert(m.id, serde_json::from_slice(&bytes)?);
    }
    Ok((facts, ms, domains))
}

fn solve(c: &mut Connection, selected: &[Uuid]) -> Result<HashMap<Uuid, String>> {
    let mut q = c.prepare("SELECT data FROM pages ORDER BY rowid")?;
    let mut put = c.prepare("UPDATE domains SET days=? WHERE id=?")?;
    loop {
        let mut changed = false;
        let mut pages = q.query([])?;
        while let Some(row) = pages.next()? {
            let edges: Vec<TypedEdge> = serde_json::from_slice(row.get_ref(0)?.as_blob()?)?;
            let ids = edges
                .iter()
                .flat_map(|e| [e.src_id, e.dst_id])
                .collect::<HashSet<_>>();
            let (mut facts, ms, mut days) = read(c, ids)?;
            let previous: Vec<_> = ms.iter().map(|m| days[&m.id].len()).collect();
            constraints::narrow(&mut facts, &ms, &edges, &mut days);
            for (m, n) in ms.iter().zip(previous) {
                if n != days[&m.id].len() {
                    changed = true;
                    put.execute(params![serde_json::to_vec(&days[&m.id])?, m.id])?;
                }
            }
        }
        if !changed {
            break;
        }
    }
    let (_, ms, days) = read(c, selected.iter().copied())?;
    Ok(render_hints(ms, &days))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{storage::MockStorage, types::MemoryState};
    #[tokio::test]
    async fn confirmation_beyond_old_edge_budget_propagates_back_across_pages() {
        let store = MockStorage::default();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let mut mentions = vec![];
        for i in 1..=3 {
            let row = EntityEntry {
                tenant_id: ctx.tenant_id,
                session_id: sid,
                entity_id: Uuid::from_u128(i),
                context_snippet:
                    serde_json::json!({"timestamp":"2023-03-13","content":"We met last week."})
                        .to_string(),
                state: MemoryState::Active,
                ..Default::default()
            };
            extract(&row, "2023-03-13".parse().unwrap(), &mut mentions);
            store.entity_put(&ctx, &row).await.unwrap();
        }
        let first=TypedEdge{tenant_id:ctx.tenant_id,session_id:sid,src_id:mentions[0].source,dst_id:mentions[1].source,edge_type:"event_same_day".into(),weight:1.,created_at:jiff::Timestamp::now(),metadata:Some(serde_json::json!({"src_mention_id":mentions[0].id,"dst_mention_id":mentions[1].id}).to_string())};
        let last = TypedEdge {
            src_id: mentions[2].source,
            edge_type: "confirms_event_date".into(),
            metadata: Some(
                serde_json::json!({"mention_id":mentions[1].id,"date":"2023-03-10"}).to_string(),
            ),
            ..first.clone()
        };
        let filler = TypedEdge {
            edge_type: "related_to".into(),
            metadata: None,
            ..first.clone()
        };
        {
            let mut edges = store.typed_edges.lock().await;
            edges.push(first);
            edges.extend(std::iter::repeat_n(filler, 8192));
            edges.push(last);
        }
        let result = load(&store, &ctx, sid, vec![mentions[0].source])
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        assert!(result[&mentions[0].source].contains("2023-03-10"));
    }
}
