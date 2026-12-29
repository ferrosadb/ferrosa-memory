//! Event grouping. Reuse the verified turn pool and its session boundaries.
use super::*;
use crate::temporal::evidence::{Row, plan};

pub(super) fn select(
    snapshot: &Snapshot,
    candidates: Vec<Turn<'_>>,
    query: &str,
    limit: usize,
    report: &mut Value,
) -> Vec<SearchResult> {
    let rows: Vec<_> = snapshot
        .features
        .iter()
        .map(|f| Row {
            id: &f.id,
            session: &f.dialogue.session,
            text: &f.dialogue.text,
            stamp: &f.dialogue.stamp,
            sequence: f.dialogue.sequence,
        })
        .collect();
    let index = rows
        .iter()
        .enumerate()
        .map(|(i, r)| (r.id, i))
        .collect::<HashMap<_, _>>();
    let ranked = candidates.iter().map(|t| index[t.id]).collect::<Vec<_>>();
    let mut p = plan(&rows, &ranked, query, limit);
    if on(TurnFeature::References) {
        let before = p.selected.len();
        references::extend(snapshot, &rows, query, &mut p.selected, limit);
        report["reference_added"] = json!(p.selected.len() - before);
    }
    evidence::extend(
        snapshot,
        &rows,
        &ranked,
        query,
        &mut p.selected,
        limit,
        report,
    );
    if on(TurnFeature::Bridge) {
        let before = p.selected.len();
        bridge::extend(snapshot, query, &ranked, &mut p.selected, limit);
        report["bridge_added"] = json!(p.selected.len() - before);
    }
    let mut turns = ranked
        .iter()
        .copied()
        .zip(candidates)
        .collect::<HashMap<_, _>>();
    report["event_groups"] = json!(
        p.groups
            .iter()
            .map(|g| g
                .iter()
                .map(|&i| snapshot.rows[snapshot.features[i].position].entity_id)
                .collect::<Vec<_>>())
            .collect::<Vec<_>>()
    );
    report["event_expanded"] = json!(p.selected.len().saturating_sub(ranked.len().min(60)));
    report["event_hints"] = json!(p.hints.len());
    let mut last = f64::INFINITY;
    p.selected
        .into_iter()
        .map(|i| {
            let mut hit = entry_to_result(&snapshot.rows[snapshot.features[i].position]);
            last = last.min(turns.remove(&i).map_or(0., |t| t.score()));
            hit.score = last;
            hit.source = "turn_rerank".into();
            hit.hint = p.hints.remove(&i);
            hit
        })
        .collect()
}

/// Apply verified constraints only to the selected witnesses. A failed
/// stream never publishes a partially propagated calendar.
pub(super) async fn enrich<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    query: &str,
    hits: &mut [SearchResult],
) {
    if !on(TurnFeature::Events) || !crate::temporal::evidence::time_query(query) {
        return;
    }
    let keys = hits.iter().map(|hit| hit.id).collect();
    let loaded = crate::datalog::temporal::stream::load(storage, ctx, session, keys).await;
    let mut hints = match loaded {
        Ok(hints) => hints,
        Err(error) => {
            tracing::warn!(%error, "stored date evidence unavailable; using each turn's own dates");
            return;
        }
    };
    for hit in hits {
        if let Some(cue) = hints.remove(&hit.id) {
            hit.hint = Some(cue);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::mock::MockStorage;
    use crate::types::{FactSet, Term, TypedEdge};
    #[tokio::test]
    async fn independent_evidence_reaches_ranked_reader_and_retraction_restores_prior() {
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let session = Uuid::new_v4();
        let store = MockStorage::default();
        let mut rows = vec![];
        for (i, text) in ["I will visit on Friday.", "The visit is March 10."]
            .iter()
            .enumerate()
        {
            let r=EntityEntry{tenant_id:ctx.tenant_id,session_id:session,entity_id:Uuid::new_v4(),entity_type:"message".into(),context_snippet:json!({"speaker":"A","session_id":"s","id":format!("s:{i}"),"timestamp":"2023-03-13T00:00:00Z","content":text}).to_string(),entity_embedding:Some(vec![1.,0.]),..Default::default()};
            store.entity_put(&ctx, &r).await.unwrap();
            rows.push(r);
        }
        let mut facts = FactSet::new();
        let mut ms = vec![];
        crate::datalog::temporal::extract(&rows[0], "2023-03-13".parse().unwrap(), &mut ms);
        crate::datalog::temporal::project(&mut facts, &ms, &[]);
        let Term::Const(id) = facts
            .get("event_date_window")
            .unwrap()
            .iter()
            .next()
            .unwrap()[1]
        else {
            panic!()
        };
        let edge = TypedEdge {
            tenant_id: ctx.tenant_id,
            session_id: session,
            src_id: rows[1].entity_id,
            dst_id: rows[0].entity_id,
            edge_type: "confirms_event_date".into(),
            weight: 1.,
            created_at: jiff::Timestamp::now(),
            metadata: Some(json!({"mention_id":id,"date":"2023-03-10"}).to_string()),
        };
        store.typed_edge_put(&ctx, &edge).await.unwrap();
        let data = Snapshot::parse(rows);
        let query = "When is the visit?";
        let page = || {
            let mut turns = index(&data, query, &[1., 0.]).unwrap();
            let top = turns.remove("s:0").unwrap();
            select(&data, vec![top], query, 2, &mut json!({}))
        };
        let mut hits = page();
        assert_eq!(hits.len(), 2);
        enrich(&store, &ctx, session, query, &mut hits).await;
        assert!(hits[0].hint.as_ref().unwrap().contains("2023-03-10"));
        store.typed_edges.lock().await.clear();
        let mut hits = page();
        enrich(&store, &ctx, session, query, &mut hits).await;
        assert!(hits[0].hint.as_ref().unwrap().contains("2023-03-17"));
    }
}
