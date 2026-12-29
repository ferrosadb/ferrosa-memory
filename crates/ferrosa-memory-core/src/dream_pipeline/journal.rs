//! The first partition pass plus successful extraction writes are the input
//! to Resolve. Scratch is disposable: after a crash the next claim reconstructs
//! it from committed rows, including any partially completed extraction.
use super::*;
use knowledge_lifecycle::{
    AssertionRelation, FACT_ASSERTION_ENTITY_TYPE, KnowledgeLifecycle, LifecycleReport,
};
use rusqlite::{Connection, OptionalExtension, params};

pub(super) fn stage(c: &Connection, e: &EntityEntry) -> Result<()> {
    if e.entity_type == crate::entity_extraction::EXTRACTION_STATE_ENTITY_TYPE {
        c.prepare_cached("INSERT OR REPLACE INTO states VALUES(?,?)")?
            .execute(params![e.entity_id, serde_json::to_vec(&e.properties)?])?;
    } else if e.entity_type == FACT_ASSERTION_ENTITY_TYPE && e.state.is_retrievable() {
        let fact = FactAssertion::from_entity_entry(e)?.context("missing assertion")?;
        c.prepare_cached("INSERT OR REPLACE INTO facts VALUES(?,?,?,?,?)")?
            .execute(params![
                e.entity_id,
                serde_json::to_vec(&fact.topic_key())?,
                (fact.valid_at.as_nanosecond() ^ i128::MIN).to_be_bytes(),
                (fact.created_at.as_nanosecond() ^ i128::MIN).to_be_bytes(),
                serde_json::to_vec(&fact)?
            ])?;
    } else if links::eligible(e) && !(is_legacy_proposal(e) && e.state == MemoryState::Unavailable)
    {
        c.prepare_cached("INSERT OR REPLACE INTO proposals VALUES(?,?)")?
            .execute(params![e.entity_id, serde_json::to_vec(e)?])?;
    }
    Ok(())
}
pub(crate) async fn recorded(ctx: &TenantContext, e: &EntityEntry) -> Result<()> {
    if let Some(run) = inputs(ctx, e.session_id) {
        anyhow::ensure!(e.tenant_id == run.tenant, "out-of-scope extraction");
        let entry = e.clone();
        run.sources.0.run(move |c| stage(c, &entry)).await?;
    }
    Ok(())
}

pub(crate) async fn previous(
    ctx: &TenantContext,
    session: Uuid,
    id: Uuid,
) -> Result<Option<serde_json::Value>> {
    let Some(run) = inputs(ctx, session) else {
        return Ok(None);
    };
    run.sources
        .0
        .run(move |c| {
            let blob: Option<Vec<u8>> = c
                .query_row("SELECT properties FROM states WHERE id=?", [id], |row| {
                    row.get(0)
                })
                .optional()?;
            Ok(Some(match blob {
                Some(b) => serde_json::from_slice(&b)?,
                None => serde_json::Value::Null,
            }))
        })
        .await
}

fn finish(
    c: &Connection,
    scope: &TenantContext,
    session: Uuid,
    lifecycle: KnowledgeLifecycle,
    report: &mut LifecycleReport,
) -> Result<()> {
    report.uncertainty_sets += lifecycle.uncertainty_sets().len();
    let mut insert = c.prepare_cached("INSERT INTO resolved VALUES(?,?)")?;
    for a in lifecycle.assertions() {
        let e = a.to_entity_entry(scope.tenant_id, session);
        insert.execute(params![e.entity_id, serde_json::to_vec(&e)?])?;
        report.written += 1;
    }
    Ok(())
}
// All comparisons in KnowledgeLifecycle are within a normalized topic.
// Keep only one topic's active scopes in Rust; sort and spill in SQLite.
fn reduce(c: &mut Connection, scope: &TenantContext, session: Uuid) -> Result<LifecycleReport> {
    let tr = c.transaction()?;
    tr.execute("DELETE FROM resolved", [])?;
    let mut report = LifecycleReport::default();
    let now = Timestamp::now();
    let mut lifecycle = KnowledgeLifecycle::new();
    let mut topic = None;
    {
        let mut q =
            tr.prepare("SELECT id,topic,body FROM facts ORDER BY topic,valid,created,id")?;
        let mut rows = q.query([])?;
        while let Some(row) = rows.next()? {
            let key: Vec<u8> = row.get(1)?;
            if topic.as_ref().is_some_and(|t| t != &key) {
                finish(
                    &tr,
                    scope,
                    session,
                    std::mem::take(&mut lifecycle),
                    &mut report,
                )?;
            }
            topic = Some(key);
            let id: Uuid = row.get(0)?;
            let fact = serde_json::from_slice(row.get_ref(2)?.as_blob()?)?;
            let outcome = lifecycle.upsert(fact, now)?;
            report.assertions_seen += 1;
            match outcome.relation {
                AssertionRelation::Duplicate => {
                    report.deduplicated += 1;
                    if id != outcome.assertion_id {
                        tr.execute("INSERT INTO duplicates VALUES(?)", [id])?;
                    }
                }
                AssertionRelation::TemporalSupersession => report.superseded += 1,
                AssertionRelation::UnresolvedConflict => report.conflicts += 1,
                _ => {}
            }
        }
    }
    finish(&tr, scope, session, lifecycle, &mut report)?;
    tr.commit()?;
    Ok(report)
}
pub(super) async fn resolve<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
) -> Result<LifecycleReport> {
    let Some(run) = inputs(ctx, session) else {
        return knowledge_lifecycle::reconcile_entities(storage, ctx, session).await;
    };
    let scope = ctx.clone();
    let report = run
        .sources
        .0
        .run(move |c| reduce(c, &scope, session))
        .await?;
    let mut pages = run.sources.pages("SELECT body FROM resolved");
    while let Some(page) = pages.recv().await {
        for entry in page? {
            storage.entity_put(ctx, &entry).await?;
        }
    }
    let mut ids = run.sources.0.stream(|c, tx| {
        let mut q = c.prepare("SELECT id FROM duplicates")?;
        for id in q.query_map([], |r| r.get::<_, Uuid>(0))? {
            if tx.blocking_send(Ok(id?)).is_err() {
                break;
            }
        }
        Ok(())
    });
    while let Some(id) = ids.recv().await {
        storage.entity_delete(ctx, session, id?).await?;
    }
    // These facts were read before the first one was written here. A forget in
    // between has found the old rows and not these.
    run.sources.cleanup(storage, ctx, session).await?;
    Ok(report)
}
