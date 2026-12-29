//! Tests of multi-step answers: every step needs a source from the same session.

use super::*;
fn edge(a: &str, p: &str, b: &str) -> Claim {
    Claim {
        subject: a.into(),
        predicate: p.into(),
        object: b.into(),
        surprise: 0,
        witnesses: vec![(Uuid::new_v4(), "hash".into())],
        spellings: Default::default(),
        observation: None,
    }
}
#[tokio::test]
async fn five_hops_cross_pages_stop_at_cycle_and_require_every_witness() {
    let p = Plan::parse("What does Ada own?", Default::default());
    let mut chain = vec![
        edge("ada", "met", "bea"),
        edge("bea", "visits", "cora"),
        edge("cora", "knows", "dan"),
        edge("dan", "likes", "eve"),
        edge("eve", "own", "boat"),
    ];
    for n in [1, 2, 3, 4, 5, 9] {
        let graph = paths::Graph::new().await.unwrap();
        graph.add(&p, chain[3..].to_vec()).await.unwrap();
        graph.add(&p, chain[..3].to_vec()).await.unwrap();
        graph
            .add(
                &p,
                vec![
                    edge("cora", "knows", "bea"),
                    edge("unrelated", "own", "cat"),
                ],
            )
            .await
            .unwrap();
        let paths = graph.paths(n, 20).await.unwrap();
        assert_eq!(
            paths
                .iter()
                .filter(|path| path.last().unwrap().object == "boat")
                .count(),
            usize::from(n >= 5)
        );
        assert!(!paths.iter().flatten().any(|c| c.object == "cat"));
    }
    assert!(paths::proven(&p, &chain).unwrap());
    chain[2].witnesses.clear();
    assert!(!paths::proven(&p, &chain).unwrap());
}
#[test]
fn contrasts_cannot_be_support() {
    let mut p = Plan::parse("What does Ada admire?", Default::default());
    p.lexicon.synonyms.insert("respect".into());
    p.lexicon.antonyms.insert("despise".into());
    let claims = [
        edge("ada", "respect", "bea"),
        edge("ada", "despise", "cora"),
        edge("eva", "admire", "bea"),
    ];
    let f = p.prove(&claims).unwrap();
    assert_eq!(f.get("alias_hit").unwrap().len(), 1);
    assert_eq!(f.get("contrast").unwrap().len(), 1);
    assert!(f.get("direct_hit").is_none());
    assert_eq!(p.order(&claims, vec![]), vec![0, 1]);
}
#[tokio::test]
async fn dream_preserves_support_when_promoting_a_rare_relationship() {
    let mut b = Builder::default();
    for (i, p, o) in [
        (1, "likes", "pear"),
        (2, "likes", "orange"),
        (3, "builds", "ship"),
    ] {
        let e = b
            .support
            .entry(("ada".into(), p.into(), o.into()))
            .or_default();
        let id = Uuid::from_u128(i);
        e.statements.insert(format!("a{i}"), id);
        e.sources.insert(id, "hash".to_owned());
    }
    b.flush().await.unwrap();
    let mut out = pages::stream(b.db.take().unwrap());
    let claims = out.recv().await.unwrap().unwrap();
    assert_eq!(claims[0].object, "ship");
    assert!(claims[0].surprise > claims[1].surprise);
    assert_eq!(claims[0].confidence(), claims[1].confidence());
}

#[tokio::test]
async fn chronology_requires_temporal_support_in_the_same_session() {
    let storage = crate::storage::MockStorage::default();
    let ctx = TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "test".into(),
    };
    let session = Uuid::new_v4();
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    let p = Plan::parse("What prompted Jules to move?", Default::default());
    let items = [
        json!({"id":a,"timestamp":"2022-03-01T00:00:00Z","text":"The rent increased."}),
        json!({"id":b,"timestamp":"2022-05-01T00:00:00Z","text":"I have moved."}),
    ];
    for (scope, kind, expected) in [
        (session, "related_to", 0),
        (Uuid::new_v4(), "happened_before", 0),
        (session, "happened_before", 1),
    ] {
        storage
            .typed_edge_put(
                &ctx,
                &crate::types::TypedEdge {
                    tenant_id: ctx.tenant_id,
                    session_id: scope,
                    src_id: a,
                    dst_id: b,
                    edge_type: kind.into(),
                    weight: 0.92,
                    metadata: None,
                    created_at: jiff::Timestamp::now(),
                },
            )
            .await
            .unwrap();
        let links = chronology::select(&storage, &ctx, session, &p, &items)
            .await
            .unwrap();
        assert_eq!(links.len(), expected);
    }
}
