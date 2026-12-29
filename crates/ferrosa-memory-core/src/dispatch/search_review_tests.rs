//! Relevance, server persistence, and concurrent review contracts.
//! Correctness: skills survive corpus competition and feedback names its query.
//! Last revised: 2026-10-20
//! Last changed: Added relevance and persistent tuning regression tests.
use super::*;
use crate::{storage::mock::MockStorage, types::EntityEntry};
use serde_json::json;

fn context() -> crate::types::TenantContext {
    crate::types::TenantContext {
        tenant_id: uuid::Uuid::new_v4(),
        session_origin: "search-review-test".into(),
    }
}
fn session() -> SessionState {
    SessionState {
        ollama_base_url: String::new(),
        ..SessionState::default()
    }
}
async fn call(
    store: &MockStorage,
    ctx: &crate::types::TenantContext,
    session: &SessionState,
    name: &str,
    args: Value,
) -> Value {
    let result = dispatch(
        "tools/call",
        json!({"name":name,"arguments":args}),
        store,
        ctx,
        session,
    )
    .await
    .unwrap();
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}
async fn seed(store: &MockStorage, ctx: &crate::types::TenantContext) -> uuid::Uuid {
    let global = crate::scope::tenant_global_session_uuid(ctx.tenant_id);
    let mut entities = store.entities.lock().await;
    for (name, kind) in [
        ("Rust book", "concept"),
        ("cargo", "skill"),
        ("rust", "skill"),
        ("go", "skill"),
    ] {
        entities.push(EntityEntry {
            tenant_id: ctx.tenant_id,
            session_id: global,
            entity_id: uuid::Uuid::new_v4(),
            entity_name: name.into(),
            entity_type: kind.into(),
            description: Some(format!("Practical {name} methodology")),
            confidence: 0.9,
            ..Default::default()
        });
    }
    entities
        .iter()
        .find(|e| e.entity_name == "rust")
        .unwrap()
        .entity_id
}
#[tokio::test]
async fn review_skill_limits_thresholds_and_explicit_source_isolation() {
    let store = MockStorage::new();
    let ctx = context();
    let session = session();
    let rust = seed(&store, &ctx).await;
    let base = json!({"query":"rust cargo","limit":3,"rerank":false,"cwd":"/project"});
    let tuned = call(&store, &ctx, &session, "search", base.clone()).await;
    assert_eq!(tuned["top_skills"].as_array().unwrap().len(), 1);
    assert!(
        tuned["results"][0]["content"]
            .as_str()
            .unwrap()
            .starts_with("Skill: ")
    );
    let update = call(
        &store,
        &ctx,
        &session,
        "config",
        json!({"search":{"skill_limit":2},"persist":false}),
    )
    .await;
    assert_eq!(update["search"]["skill_limit"], 2);
    let two = call(&store, &ctx, &session, "search", base.clone()).await;
    assert_eq!(two["top_skills"].as_array().unwrap().len(), 2);
    let ids = two["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(ids.len(), two["count"].as_u64().unwrap() as usize);
    assert!(ids.len() <= 3);
    let exact = call(
        &store,
        &ctx,
        &session,
        "search",
        json!({"query":"rust","rerank":false,"cwd":"/project"}),
    )
    .await;
    assert_eq!(exact["results"][0]["id"], rust.to_string());
    assert!(
        exact["results"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Practical rust methodology")
    );
    for overrides in [
        json!({"skill_limit":0}),
        json!({"skill_min_relevance":1.0}),
        json!({"min_score":1.01}),
        json!({"scope":"session"}),
        json!({"fusion_profile":"bm25-only"}),
        json!({"memory_kinds":["semantic"]}),
    ] {
        let mut args = base.clone();
        args.as_object_mut()
            .unwrap()
            .extend(overrides.as_object().unwrap().clone());
        let result = call(&store, &ctx, &session, "search", args).await;
        assert!(
            result["top_skills"].as_array().unwrap().is_empty(),
            "{overrides}"
        );
    }
    let unrelated = call(
        &store,
        &ctx,
        &session,
        "search",
        json!({"query":"mango orchards","rerank":false}),
    )
    .await;
    assert!(unrelated["top_skills"].as_array().unwrap().is_empty());
}
#[test]
fn review_skill_relevance_has_word_boundaries_and_is_bounded() {
    use crate::skill::skill_relevance;
    assert_eq!(skill_relevance("rust", "Write Rust code", 0.32), 1.0);
    assert_eq!(skill_relevance("go", "cargo", 0.3), 0.3);
    assert_eq!(skill_relevance("rust", "trust", 0.3), 0.3);
    assert_eq!(
        skill_relevance("threat-model", "use a threat model", 0.3),
        1.0
    );
    assert_eq!(skill_relevance("", "rust", 0.0), 0.0);
    assert_eq!(skill_relevance("rust", "other", 4.0), 1.0);
    assert_eq!(skill_relevance("rust", "other", f64::NAN), 0.0);
}
#[tokio::test]
async fn review_tuning_survives_restart_and_failed_writes_preserve_live_settings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("memory.toml");
    std::fs::write(
        &path,
        "# preserved\n[ferrosa]\ncontact_points=[\"localhost:9042\"]\n",
    )
    .unwrap();
    let session = SessionState {
        config_path: Some(path.clone()),
        ..session()
    };
    crate::search_tuning::update(
        &session,
        &json!({"skill_min_relevance":0.75,"skill_limit":3,"fusion":{"document_bm25_weight":4.0}}),
        true,
    )
    .await
    .unwrap();
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.starts_with("# preserved"));
    let reloaded = crate::config::parse_config(&saved).unwrap();
    assert_eq!(reloaded.search, *session.search.lock().await);
    let before = session.search.lock().await.clone();
    assert!(
        crate::search_tuning::update(
            &session,
            &json!({"skill_limit":4,"skill_min_relevance":2}),
            true
        )
        .await
        .is_err()
    );
    assert_eq!(before, *session.search.lock().await);
    assert_eq!(saved, std::fs::read_to_string(&path).unwrap());
    std::fs::remove_file(&path).unwrap();
    assert!(
        crate::search_tuning::update(&session, &json!({"skill_limit":5}), true)
            .await
            .is_err()
    );
    assert_eq!(before, *session.search.lock().await);
}
/// What a server start does with the config file at `path`.
fn session_from_config(path: &std::path::Path) -> SessionState {
    let text = std::fs::read_to_string(path).unwrap();
    let config = crate::config::parse_config(&text).unwrap();
    SessionState {
        config_path: Some(path.to_path_buf()),
        judge_config: std::sync::Arc::new(tokio::sync::Mutex::new(config.judge)),
        search: std::sync::Arc::new(tokio::sync::Mutex::new(config.search)),
        forget: std::sync::Arc::new(tokio::sync::Mutex::new(config.forget)),
        retrieval_default_limit: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(
            config.retrieval.default_limit,
        )),
        ..session()
    }
}
/// The managed block says its tables can be edited in place and picked up by a
/// restart. Every one of them must then outlive the next save as well.
#[tokio::test]
async fn a_hand_edit_in_the_managed_block_survives_a_restart_and_a_later_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("memory.toml");
    std::fs::write(&path, "[ferrosa]\ncontact_points=[\"localhost:9042\"]\n").unwrap();
    let running = session_from_config(&path);
    crate::search_tuning::update(&running, &json!({"skill_limit":3}), true)
        .await
        .unwrap();

    let mut edited = std::fs::read_to_string(&path).unwrap();
    for (was, now) in [
        ("\nenabled = true", "\nenabled = false"),
        ("skill_limit = 3", "skill_limit = 5"),
        ("default_limit = 10", "default_limit = 4"),
        ("retract_purge_days = 7", "retract_purge_days = 90"),
    ] {
        assert_eq!(edited.matches(was).count(), 1, "{was} in {edited}");
        edited = edited.replace(was, now);
    }
    std::fs::write(&path, &edited).unwrap();

    let restarted = session_from_config(&path);
    crate::search_tuning::update(&restarted, &json!({"skill_min_relevance":0.75}), true)
        .await
        .unwrap();

    let saved = std::fs::read_to_string(&path).unwrap();
    let config = crate::config::parse_config(&saved).unwrap();
    assert!(!config.judge.enabled);
    assert_eq!(config.search.skill_limit, 5);
    assert_eq!(config.search.skill_min_relevance, 0.75);
    assert_eq!(config.retrieval.default_limit, 4);
    assert_eq!(config.forget.retract_purge_days, 90);
    assert!(!saved.contains("do not edit"), "{saved}");
}
#[tokio::test]
async fn review_feedback_names_the_original_query_even_after_a_concurrent_search() {
    let store = MockStorage::new();
    let ctx = context();
    let session = session();
    seed(&store, &ctx).await;
    let first = call(
        &store,
        &ctx,
        &session,
        "search",
        json!({"query":"rust","rerank":false}),
    )
    .await;
    session
        .set_runtime_session_id(uuid::Uuid::new_v4())
        .unwrap();
    call(
        &store,
        &ctx,
        &session,
        "search",
        json!({"query":"cargo","rerank":false}),
    )
    .await;
    let reviewed = call(
        &store,
        &ctx,
        &session,
        "feedback",
        json!({"query_id":first["query_id"],"scores":[1],"judge":"human"}),
    )
    .await;
    assert_eq!(reviewed["query"], "rust");
    assert_eq!(
        reviewed["updated"][0]["entity_id"],
        first["results"][0]["id"]
    );
    assert_eq!(reviewed["query_id"], first["query_id"]);
    let denied = dispatch(
        "tools/call",
        json!({"name":"feedback", "arguments":{"query_id":first["query_id"],"scores":[1]}}),
        &store,
        &context(),
        &session,
    )
    .await;
    assert!(denied.is_err());
}
