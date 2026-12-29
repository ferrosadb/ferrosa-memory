//! Tests of ranking the turns of one session, its cached snapshot, and forgetting.

use super::*;
fn row(n: u128, text: &str, vector: [f32; 2]) -> EntityEntry {
    EntityEntry {
        entity_id: Uuid::from_u128(n),
        entity_embedding: Some(vector.to_vec()),
        context_snippet: json!({"speaker":"Sam","id":format!("d{n}"),"content":text}).to_string(),
        ..Default::default()
    }
}
fn at<'a>(
    storage: &'a crate::storage::MockStorage,
    ctx: &'a TenantContext,
    session_id: Uuid,
    query: &'a str,
) -> Lookup<'a, crate::storage::MockStorage> {
    Lookup {
        storage,
        ctx,
        session_id,
        query,
    }
}

#[test]
fn rank_after_expanding_chunks_with_all_signals() {
    let a = row(1, "weather", [0., 1.]);
    let b = row(2, "blue bicycle", [1., 0.]);
    let mut chunk = entry_to_result(&a);
    chunk.content = json!({"source_message_ids":["d1","d2","d2"]}).to_string();
    let mut ontology = entry_to_result(&b);
    ontology.source = "ontology_multihop".into();
    let (hits, report) = rank(
        vec![a, b.clone()],
        &[chunk, ontology, entry_to_result(&b)],
        "bicycle",
        &[1., 0.],
        1,
    )
    .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, b.entity_id);
    assert_eq!(report["candidates"], 2);
    for name in ["expanded", "semantic", "ontology", "multihop"] {
        assert!(
            report["sources"][name]
                .as_array()
                .unwrap()
                .contains(&json!(b.entity_id)),
            "{name}"
        );
    }
}
#[test]
fn missing_vectors_and_ambiguous_ids_keep_the_original_page() {
    let a = row(1, "bike", [1., 0.]);
    let mut b = a.clone();
    b.entity_id = Uuid::from_u128(2);
    let page = [entry_to_result(&a)];
    assert!(rank(vec![a.clone()], &page, "bike", &[f32::NAN, 0.], 1).is_none());
    assert!(rank(vec![a, b], &page, "bike", &[1., 0.], 1).is_none());
}

#[tokio::test]
async fn only_live_session_turns_and_no_partial_scans() {
    let storage = crate::storage::MockStorage::default();
    let ctx = TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "test".into(),
    };
    let sid = Uuid::new_v4();
    for n in 1..=4 {
        let mut r = row(n, "bike", [1., 0.]);
        r.tenant_id = ctx.tenant_id;
        r.session_id = if n == 3 { Uuid::new_v4() } else { sid };
        if n == 4 {
            r.state = crate::types::MemoryState::Unavailable;
        }
        storage.entity_put(&ctx, &r).await.unwrap();
    }
    let cache = Cache::default();
    let (turns, _) = cache.prepare(&storage, &ctx, sid, 10, None).await.unwrap();
    let (hits, _) = turns
        .ranked(at(&storage, &ctx, sid, "bike"), &[1., 0.], &[], 10)
        .await
        .unwrap();
    assert_eq!(
        hits.iter().map(|h| h.id.as_u128()).collect::<Vec<_>>(),
        [1, 2]
    );
    let partial = cache.prepare(&storage, &ctx, sid, 1, None).await;
    assert!(partial.is_none());
}

#[test]
fn graph_evidence_breaks_semantic_ties() {
    let a = row(1, "weather", [1., 0.]);
    let b = row(2, "bicycle", [1., 0.]);
    let c = row(3, "bicycle", [1., 0.]);
    let mut evidence = entry_to_result(&c);
    evidence.source = "ontology_multihop".into();
    let (hits, _) = rank(vec![a, b, c], &[evidence], "bicycle", &[1., 0.], 3).unwrap();
    assert_eq!(
        hits.iter().map(|h| h.id.as_u128()).collect::<Vec<_>>(),
        [3, 1, 2]
    );
}

#[test]
fn speaker_priority_does_not_discard_other_speakers() {
    let mut other = row(2, "hello", [1., 0.]);
    other.context_snippet = other.context_snippet.replace("Sam", "Rae");
    let mut data = Snapshot::parse(vec![row(1, "hello", [0., 1.]), other]);
    data.features[0].vector = Some(vec![0.1, 0.9]);
    data.features[1].vector = Some(vec![1., 0.]);
    // Both turns must be nominated even for a zero stored cosine and
    // a query with no distinguishing lexical terms.
    let pool = data.rows.iter().map(entry_to_result).collect::<Vec<_>>();
    for (query, first) in [("Who did Sam greet?", 1), ("hello", 2), ("Sam and Rae", 2)] {
        let (hits, _) = rank_snapshot(&data, &pool, query, &[1., 0.], 2).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].id.as_u128(), first);
        assert!(hits[0].score >= hits[1].score);
    }
}

fn client(model: &str) -> crate::embedding::EmbeddingClient {
    crate::embedding::EmbeddingClient::new(&crate::config::EmbeddingConfig {
        provider: "synthetic".into(),
        base_url: "http://127.0.0.1:11434".into(),
        model: model.into(),
        dimensions: 2,
        ..Default::default()
    })
}

/// Turns of `sid` whose stored passage vector may vote.
async fn voting(
    cache: &Cache,
    store: &crate::storage::MockStorage,
    ctx: &TenantContext,
    sid: Uuid,
    model: &crate::embedding::EmbeddingClient,
) -> usize {
    let (snapshot, _) = cache
        .prepare(store, ctx, sid, 10, Some((model, 2)))
        .await
        .unwrap();
    snapshot
        .features
        .iter()
        .filter(|f| f.vector.is_some())
        .count()
}

#[tokio::test]
async fn concurrent_queries_share_one_scan_and_revalidate_witnesses() {
    let cache = Cache::default();
    let store = crate::storage::MockStorage::default();
    let ctx = TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "test".into(),
    };
    let mut r = row(1, "bike", [1., 0.]);
    r.tenant_id = ctx.tenant_id;
    let sid = Uuid::new_v4();
    r.session_id = sid;
    store.entity_put(&ctx, &r).await.unwrap();
    let model = client("nomic-test");
    assert_eq!(voting(&cache, &store, &ctx, sid, &model).await, 0);
    assert_eq!(
        passages::publish(&store, &ctx, sid, &model, std::slice::from_ref(&r))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        passages::publish(&store, &ctx, sid, &model, std::slice::from_ref(&r))
            .await
            .unwrap(),
        0
    );
    let load = || cache.prepare(&store, &ctx, sid, 10, Some((&model, 2)));
    let (a, b) = tokio::join!(load(), load());
    let (snapshot, cold) = a.unwrap();
    let (other, second) = b.unwrap();
    assert_ne!(cold, second);
    assert!(Arc::ptr_eq(&snapshot, &other));
    assert!(snapshot.features[0].vector.is_some());
    let other = client("nomic-other");
    assert_eq!(voting(&cache, &store, &ctx, sid, &other).await, 0);
    assert!(
        cache
            .prepare(&store, &ctx, Uuid::new_v4(), 10, Some((&model, 2)))
            .await
            .is_none()
    );
    let rank = || snapshot.ranked(at(&store, &ctx, sid, "bike"), &[1., 0.], &[], 1);
    assert!(rank().await.is_some());
    let original = r.clone();
    r.context_snippet = r.context_snippet.replace("bike", "horse");
    store.entity_put(&ctx, &r).await.unwrap();
    assert!(rank().await.is_none());
    assert_eq!(
        voting(&Cache::default(), &store, &ctx, sid, &model).await,
        0
    );
    assert_eq!(
        passages::publish(&store, &ctx, sid, &model, std::slice::from_ref(&r))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        passages::publish(
            &store,
            &ctx,
            sid,
            &client("nomic-other"),
            std::slice::from_ref(&r)
        )
        .await
        .unwrap(),
        1
    );
    store.entity_put(&ctx, &original).await.unwrap();
    store
        .entity_update_state(
            &ctx,
            sid,
            r.entity_id,
            crate::types::MemoryState::Unavailable,
        )
        .await
        .unwrap();
    assert!(rank().await.is_none());
}

#[tokio::test]
async fn warm_snapshot_serves_multihop_without_relisting() {
    use std::sync::atomic::Ordering;
    let cache = Cache::default();
    let store = crate::storage::MockStorage::default();
    let ctx = TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "test".into(),
    };
    let mut r = row(1, "bike", [1., 0.]);
    let sid = Uuid::new_v4();
    r.tenant_id = ctx.tenant_id;
    r.session_id = sid;
    store.entity_put(&ctx, &r).await.unwrap();
    let model = client("nomic-test");
    assert_eq!(voting(&cache, &store, &ctx, sid, &model).await, 0);
    assert_eq!(
        passages::publish(&store, &ctx, sid, &model, std::slice::from_ref(&r))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        passages::publish(&store, &ctx, sid, &model, std::slice::from_ref(&r))
            .await
            .unwrap(),
        0
    );
    let (active, cold) = cache
        .prepare(&store, &ctx, sid, 10, Some((&model, 2)))
        .await
        .unwrap();
    assert!(cold);
    store.failing_session_lists.store(1, Ordering::Relaxed);
    let (snapshot, cold) = cache
        .prepare(&store, &ctx, sid, 10, Some((&model, 2)))
        .await
        .unwrap();
    assert!(!cold && Arc::ptr_eq(&active, &snapshot));
    let cfg = EntityMultiHopConfig {
        enabled: true,
        ..Default::default()
    };
    let mut pool = vec![];
    let (_, report) = crate::entity_multihop::expand(
        at(&store, &ctx, sid, "What would Sam likely enjoy?"),
        Expansion {
            pool: Some(&mut pool),
            snapshot: Some(&snapshot),
            ..Expansion::new(vec![], 5, &cfg)
        },
    )
    .await;
    assert_eq!(report.scanned, 1);
    assert_eq!(store.failing_session_lists.load(Ordering::Relaxed), 1);
    assert_eq!(store.session_list_calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn forgetting_a_source_deletes_its_internal_passage() {
    let storage = crate::storage::MockStorage::default();
    let ctx = TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "test".into(),
    };
    let mut r = row(31, "a blue bike", [0., 1.]);
    r.tenant_id = ctx.tenant_id;
    let session = Uuid::new_v4();
    r.session_id = session;
    storage.entity_put(&ctx, &r).await.unwrap();
    passages::publish(
        &storage,
        &ctx,
        session,
        &client("nomic-test"),
        std::slice::from_ref(&r),
    )
    .await
    .unwrap();
    let id = passages::id(session, r.entity_id);
    let copy = storage
        .entity_get_by_id(&ctx, session, id)
        .await
        .unwrap()
        .unwrap();
    assert!(!copy.state.is_retrievable());
    assert!(!copy.properties.to_string().contains("blue bike"));
    storage
        .entity_update_state(
            &ctx,
            session,
            r.entity_id,
            crate::types::MemoryState::Unavailable,
        )
        .await
        .unwrap();
    crate::derived_copies::clear_copies_of(&storage, &ctx, &r)
        .await
        .unwrap();
    assert!(
        storage
            .entity_get_by_id(&ctx, session, id)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn speaker_rrf_reuses_snapshot_without_passages_and_fuses_votes() {
    let store = crate::storage::MockStorage::default();
    let ctx = TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "test".into(),
    };
    let sid = Uuid::new_v4();
    let mut rows = vec![
        row(1, "exact", [1., 0.]),
        row(2, "second", [0.8, 0.6]),
        row(3, "exact", [0., 1.]),
    ];
    for r in &mut rows {
        r.tenant_id = ctx.tenant_id;
        r.session_id = sid;
        store.entity_put(&ctx, r).await.unwrap();
    }
    let cache = Cache::default();
    let load = || cache.prepare(&store, &ctx, sid, 10, None);
    let (snapshot, cold) = load().await.unwrap();
    assert!(cold && !load().await.unwrap().1);
    let mut graph = entry_to_result(&rows[2]);
    graph.source = "ontology_multihop".into();
    let pool = [graph, entry_to_result(&rows[1])];
    let (hits, report) = snapshot
        .ranked(at(&store, &ctx, sid, "exact"), &[1., 0.], &pool, 3)
        .await
        .unwrap();
    assert_eq!(
        hits.iter().map(|h| h.id.as_u128()).collect::<Vec<_>>(),
        [2, 1, 3]
    );
    assert!(hits[0].score > hits[1].score);
    assert!(report["sources"].get("lexical").is_none());
    assert_eq!(report["sources"]["ontology"], json!([rows[2].entity_id]));
}

#[test]
fn turn_keeps_original_text_and_exposes_the_date_anchor() {
    let mut turn = row(1, "bike", [1., 0.]);
    turn.context_snippet=json!({"speaker":"Sam","id":"d1","timestamp":"9:20 am on 27 January, 2023","content":"I bought the bike a year ago."}).to_string();
    let (hits, _) = rank(
        vec![turn.clone()],
        &[],
        "When did Sam buy the bike?",
        &[1., 0.],
        1,
    )
    .unwrap();
    assert_eq!(hits[0].content, turn.context_snippet);
    let hint = hits[0].hint.as_deref().unwrap_or_default();
    assert!(hint.contains("a year ago") && hint.contains("2023-01-27") && hint.contains("2022-01"));
}

#[test]
fn the_row_timestamp_anchors_a_turn_without_its_own() {
    let mut turn = row(1, "Yesterday", [1., 0.]);
    turn.properties = json!({"timestamp":"2024-03-01T00:30:00+08:00"});
    assert!(calendar(&turn).unwrap().contains("2024-02-29"));
}

#[test]
fn rrf_votes_do_not_depend_on_the_storage_namespace() {
    let rank_order = |swap: bool| {
        let mut a = row(1, "one", [1., 0.]);
        let mut b = row(2, "two", [1., 0.]);
        if swap {
            std::mem::swap(&mut a.entity_id, &mut b.entity_id);
        }
        let mut chunk = entry_to_result(&a);
        chunk.content = json!({"source_message_ids":["d2","d1"]}).to_string();
        let snap = Snapshot::parse(vec![b, a]);
        let (hits, report) = rank_snapshot(&snap, &[chunk], "query", &[1., 0.], 2).unwrap();
        assert_eq!(
            report["sources"]["expanded"][0],
            json!(snap.rows[1].entity_id)
        );
        hits.into_iter().map(|h| h.content).collect::<Vec<_>>()
    };
    assert_eq!(rank_order(false), rank_order(true));
}

#[test]
fn rrf_passage_and_graph_can_nominate_verified_sources() {
    let a = row(1, "one", [1., 0.]);
    let b = row(2, "two", [0., 1.]);
    let mut graph = entry_to_result(&b);
    graph.source = "ontology_multihop".into();
    let mut snap = Snapshot::parse(vec![a, b.clone()]);
    snap.features[1].vector = Some(vec![1., 0.]);
    let (hits, report) = rank_snapshot(&snap, &[graph.clone()], "query", &[1., 0.], 2).unwrap();
    assert_eq!(hits[0].id, b.entity_id);
    assert_eq!(report["sources"]["passage"], json!([b.entity_id]));
    graph.content = graph.content.replace("two", "stale");
    let (_, report) = rank_snapshot(&snap, &[graph], "query", &[1., 0.], 2).unwrap();
    assert!(report["sources"].get("ontology").is_none());
}

#[test]
fn weighted_attribution_can_be_outvoted() {
    let s = Snapshot::parse(vec![row(1, "violin", [1., 0.]), row(2, "music", [1., 0.])]);
    let mut turns = index(&s, "Sam", &[1., 0.]).unwrap();
    let a = turns.get_mut("d1").unwrap();
    a.priority = true;
    a.speaker_bonus = 0.5;
    a.fused = 1. / 61.;
    let b = turns.get_mut("d2").unwrap();
    b.priority = false;
    b.fused = 3. / 61.;
    assert!(turns["d1"].score() > turns["d2"].score());
    turns.get_mut("d1").unwrap().speaker_bonus = 1. / 61.;
    assert!(turns["d1"].score() < turns["d2"].score());
}

/// Speaker match first, or one vote among others, and grouped by event or not.
#[test]
fn turn_features_change_only_what_they_name() {
    use crate::settings::{SearchOptions, TurnFeature, with_search};
    let mut other = row(2, "the violin concert", [1., 0.]);
    other.context_snippet = other.context_snippet.replace("Sam", "Rae");
    let data = Snapshot::parse(vec![row(1, "hello", [0.1, 1.]), other]);
    let mut graph = entry_to_result(&data.rows[1]);
    graph.source = "ontology_multihop".into();
    let pool = [entry_to_result(&data.rows[1]), graph];
    let run = |turn_features: Vec<TurnFeature>| {
        let options = SearchOptions {
            turn_features,
            ..SearchOptions::default()
        };
        with_search(options, || {
            let query = "Which violin concert did Sam mention?";
            let (hits, report) = rank_snapshot(&data, &pool, query, &[1., 0.], 2).unwrap();
            (hits[0].id.as_u128(), report.get("event_groups").is_some())
        })
    };
    assert_eq!(run(vec![]), (1, false));
    assert_eq!(run(vec![TurnFeature::WeightedSpeaker]), (2, false));
    let events = vec![TurnFeature::Events, TurnFeature::WeightedSpeaker];
    assert_eq!(run(events), (2, true));
}

#[test]
fn rrf_can_rank_monitored_events_from_dream_passages_alone() {
    let mut event = row(1, "new bicycle", [1., 0.]);
    event.entity_type = "agent_event".into();
    event.entity_embedding = None;
    let id = event.entity_id;
    let mut snapshot = Snapshot::parse(vec![event]);
    let votes =
        |s: &Snapshot| initial_votes(s, &[], "bike", &[1., 0.], 1).map(|v| v["d1"].row.entity_id);
    assert_eq!(votes(&snapshot), None);
    snapshot.features[0].vector = Some(vec![1., 0.]);
    assert_eq!(votes(&snapshot), Some(id));
}

#[tokio::test]
async fn last_reader_releases_conversations_even_with_long_lived_clients() {
    use std::sync::atomic::Ordering;
    let store = crate::storage::MockStorage::default();
    let ctx = TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "retention".into(),
    };
    let turns = Cache::default();
    let scans = EntityScanCache::default();
    let sid = Uuid::new_v4();
    for n in 1..=260 {
        let mut r = row(n, &"dialogue ".repeat(128), [1., 0.]);
        r.tenant_id = ctx.tenant_id;
        r.session_id = sid;
        store.entity_put(&ctx, &r).await.unwrap();
    }
    for _ in 0..4 {
        let (snap, cold) = turns.prepare(&store, &ctx, sid, 300, None).await.unwrap();
        assert!(cold);
        assert_eq!(snap.rows.len(), 260);
        let weak = Arc::downgrade(&snap);
        let rows = Arc::downgrade(&snap.rows);
        drop(snap);
        assert!(weak.upgrade().is_none() && rows.upgrade().is_none());
        let scan = || scan_for_expansion(&store, &ctx, sid, 65, Some(&scans));
        let (a, b) = tokio::join!(scan(), scan());
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(a.len(), 65);
        let weak = Arc::downgrade(&a);
        drop((a, b));
        assert!(weak.upgrade().is_none());
    }
    assert_eq!(store.session_list_calls.load(Ordering::Relaxed), 0);
    assert_eq!(store.session_streams.load(Ordering::Relaxed), 8);
}

#[tokio::test(start_paused = true)]
async fn retained_snapshot_requires_same_revision_and_expires_while_idle() {
    let keep = crate::settings::Settings {
        search: crate::settings::SearchOptions {
            keep_snapshot: true,
            ..Default::default()
        },
    };
    crate::settings::scoped(keep, retain_one_snapshot()).await;
}

async fn retain_one_snapshot() {
    use std::sync::atomic::Ordering;
    let store = crate::storage::MockStorage::default();
    let ctx = TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "revision".into(),
    };
    let turns = Cache::default();
    let sid = Uuid::new_v4();
    let mut r = row(1, "first", [1., 0.]);
    r.tenant_id = ctx.tenant_id;
    r.session_id = sid;
    store.entity_put(&ctx, &r).await.unwrap();
    let load = || turns.prepare(&store, &ctx, sid, 300, None);
    store.mock_revision.store(1, Ordering::Relaxed);
    assert!(load().await.unwrap().1);
    assert!(!load().await.unwrap().1);
    store.mock_revision.store(2, Ordering::Relaxed);
    let (snap, cold) = load().await.unwrap();
    assert!(cold);
    let weak = Arc::downgrade(&snap);
    drop(snap);
    tokio::task::yield_now().await;
    assert!(weak.upgrade().is_some());
    tokio::time::advance(std::time::Duration::from_secs(62)).await;
    tokio::task::yield_now().await;
    assert!(weak.upgrade().is_none());
    store.mock_revision.store(0, Ordering::Relaxed);
    assert!(load().await.unwrap().1);
    assert!(load().await.unwrap().1);
}
