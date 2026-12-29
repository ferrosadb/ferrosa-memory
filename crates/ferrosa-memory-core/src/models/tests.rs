//! Tests of the model server clients: settings, requests, limits and refused replies.

use super::*;
use serde_json::{Value, json};
use std::time::Duration;

fn at(base_url: &str) -> EndpointConfig {
    EndpointConfig {
        base_url: base_url.into(),
        model: "m".into(),
        ..Default::default()
    }
}

fn extractor(url: &str) -> ExtractorClient {
    ExtractorClient::from_config(&at(url)).unwrap().unwrap()
}
fn decision(url: &str) -> DecisionClient {
    DecisionClient::from_config(&at(url)).unwrap().unwrap()
}
fn reranker(url: &str) -> RerankerClient {
    RerankerClient::from_config(&at(url)).unwrap().unwrap()
}
fn reader(url: &str, effort: Option<&str>) -> ReaderClient {
    let config = ModelsConfig {
        reader: at(url),
        reader_reasoning: effort.map(str::to_owned),
        ..Default::default()
    };
    ReaderClient::from_config(&config).unwrap().unwrap()
}
fn owns() -> Vec<RelationSchema> {
    vec![RelationSchema {
        name: "owns".into(),
        roles: vec!["head".into(), "tail".into()],
    }]
}

#[test]
fn every_role_is_off_without_a_server() {
    let models = Models::from_config(&ModelsConfig::default()).unwrap();
    assert!(models.extractor.is_none() && models.decision.is_none());
    assert!(models.reranker.is_none() && models.reader.is_none());
    let text = models.extractor().unwrap_err().to_string();
    assert!(text.contains("[models.extractor] base_url"), "{text}");
    assert_eq!(models.dream_identity(), "");
}

#[test]
fn half_configured_roles_are_refused_by_name() {
    let refused = |config: EndpointConfig| {
        DecisionClient::from_config(&config)
            .expect_err("must be refused")
            .to_string()
    };
    let no_url = EndpointConfig {
        model: "m".into(),
        ..Default::default()
    };
    assert!(refused(no_url).contains("no base_url"));
    let no_model = EndpointConfig {
        model: String::new(),
        ..at("http://127.0.0.1:1")
    };
    assert!(refused(no_model).contains("no model"));
    let no_deadline = EndpointConfig {
        timeout_ms: Some(0),
        ..at("http://127.0.0.1:1")
    };
    assert!(refused(no_deadline).contains("timeout_ms"));
}

#[test]
fn urls_need_tls_outside_localhost_and_carry_no_credential() {
    for url in [
        "http://models.example",
        "http://10.0.0.4:8000",
        "ftp://localhost",
    ] {
        assert!(DecisionClient::from_config(&at(url)).is_err(), "{url}");
    }
    let error = DecisionClient::from_config(&at("https://u:secret@models.example"))
        .unwrap_err()
        .to_string();
    assert!(!error.contains("secret"), "{error}");
    for url in [
        "http://localhost:1",
        "http://[::1]:1/v1",
        "https://models.example/v1/",
    ] {
        assert!(DecisionClient::from_config(&at(url)).is_ok(), "{url}");
    }
}

#[test]
fn reader_settings_need_a_reader() {
    for (setting, config) in [
        (
            "reader_reasoning",
            ModelsConfig {
                reader_reasoning: Some("none".into()),
                ..Default::default()
            },
        ),
        (
            "reader_system_file",
            ModelsConfig {
                reader_system_file: Some("/p".into()),
                ..Default::default()
            },
        ),
        (
            "reader_user_file",
            ModelsConfig {
                reader_user_file: Some("/p".into()),
                ..Default::default()
            },
        ),
    ] {
        let error = Models::from_config(&config).unwrap_err().to_string();
        assert!(error.contains(setting), "{error}");
    }
}

#[test]
fn reader_prompt_files_are_read_and_checked_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("prompt");
    let with = |system: Option<&PathBuf>, user: Option<&PathBuf>| {
        Models::from_config(&ModelsConfig {
            reader: at("http://127.0.0.1:1"),
            reader_system_file: system.cloned(),
            reader_user_file: user.cloned(),
            ..Default::default()
        })
    };
    assert!(with(Some(&path), None).is_err(), "missing file");
    assert!(with(Some(&dir.path().to_path_buf()), None).is_err());
    for bad in [String::new(), "a <|end|>".into(), "x".repeat(16385)] {
        std::fs::write(&path, &bad).unwrap();
        assert!(with(Some(&path), None).is_err(), "{} bytes", bad.len());
    }
    std::fs::write(&path, "Q {{ question }}").unwrap();
    let error = with(None, Some(&path)).unwrap_err().to_string();
    assert!(error.contains("{{ context }}"), "{error}");
    std::fs::write(&path, "{{ context }} Q {{ question }}").unwrap();
    let models = with(Some(&path), Some(&path)).unwrap();
    std::fs::remove_file(&path).unwrap();
    let reader = models.reader().unwrap();
    assert_eq!(reader.user(), Some("{{ context }} Q {{ question }}"));
    assert_eq!(reader.system(), reader.user());
}

#[test]
fn a_new_model_or_revision_changes_the_dream_identity() {
    let identity = |model: &str, revision: &str| {
        let extractor = EndpointConfig {
            model: model.into(),
            revision: revision.into(),
            ..at("http://127.0.0.1:1")
        };
        Models::from_config(&ModelsConfig {
            extractor,
            ..Default::default()
        })
        .unwrap()
        .dream_identity()
    };
    assert_ne!(identity("a", "1"), identity("a", "2"));
    assert_ne!(identity("a", "1"), identity("b", "1"));
}

#[tokio::test]
async fn a_base_url_works_with_and_without_the_version_segment() {
    let stub = Stub::json(json!({"answers":{"q":{"noul":0.5}}})).await;
    for base in [
        stub.url.clone(),
        format!("{}/v1", stub.url),
        format!("{}/v1/", stub.url),
    ] {
        decision(&base)
            .ask(&json!("s"), &[("q", "?")])
            .await
            .unwrap();
    }
    assert!(stub.seen().iter().all(|r| r.path == "/v1/systemone"));
}

#[tokio::test]
async fn the_key_file_becomes_a_bearer_and_must_be_private() {
    use std::os::unix::fs::PermissionsExt;
    let stub = Stub::json(json!({"answers":{"q":{"noul":0.5}}})).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("key");
    std::fs::write(&path, "stub-token\n").unwrap();
    let config = EndpointConfig {
        api_key_file: Some(path.clone()),
        ..at(&stub.url)
    };
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(DecisionClient::from_config(&config).is_err());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let client = DecisionClient::from_config(&config).unwrap().unwrap();
    client.ask(&json!("s"), &[("q", "?")]).await.unwrap();
    assert_eq!(
        stub.seen()[0].authorization.as_deref(),
        Some("Bearer stub-token")
    );
    assert!(!format!("{client:?}").contains("stub-token"));
}

#[tokio::test]
async fn extraction_keeps_task_slot_role_and_byte_offsets() {
    let stub = Stub::json(json!({
        "entities":[{"label":"person","text":"Zoë","score":0.9,"start":0,"end":4}],
        "relations":[
            {"name":"owns","slot":2,"role":"head","text":"Zoë","score":0.8,"start":0,"end":4},
            {"name":"owns","slot":2,"role":"tail","text":"bike","score":0.7,"start":12,"end":16}]
    }))
    .await;
    let rows = extractor(&stub.url)
        .extract("Zoë owns a bike", &["person"], &owns())
        .await
        .unwrap();
    assert_eq!(rows[0], json!(["entities", 0, "person", "Zoë", 0.9, 0, 4]));
    assert_eq!(rows[2], json!(["owns", 2, "tail", "bike", 0.7, 12, 16]));
    let request = &stub.seen()[0];
    assert_eq!(request.path, "/v1/ner");
    assert_eq!(request.body["model"], "m");
    assert_eq!(
        request.body["relations"],
        json!([{"name":"owns","roles":["head","tail"]}])
    );
}

#[tokio::test]
async fn an_entities_only_server_is_an_error_not_an_empty_graph() {
    let stub = Stub::json(json!({"entities":[]})).await;
    let client = extractor(&stub.url);
    let error = client
        .extract("Zoë owns a bike", &["person"], &owns())
        .await
        .unwrap_err();
    assert!(matches!(error, ModelError::Malformed { .. }), "{error}");
    // Without relations the same reply is a real "nothing found".
    assert!(
        client
            .extract("x", &["person"], &[])
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn spans_that_do_not_match_the_text_are_refused() {
    let entity = |label: &str, start: u64, end: u64, score: Value| json!({"entities":[{"label":label,"text":"bike","score":score,"start":start,"end":end}]});
    // 11..15 is right in characters and wrong in UTF-8 bytes.
    for reply in [
        entity("object", 11, 15, json!(0.9)),
        entity("object", 12, 99, json!(0.9)),
        entity("object", 12, 16, json!(1.5)),
        entity("object", 12, 16, Value::Null),
        entity("animal", 12, 16, json!(0.9)),
    ] {
        let stub = Stub::json(reply.clone()).await;
        let result = extractor(&stub.url)
            .extract("Zoë owns a bike", &["object"], &[])
            .await;
        assert!(
            matches!(result, Err(ModelError::Malformed { .. })),
            "{reply}"
        );
    }
}

#[tokio::test]
async fn decisions_send_rendered_state_in_prompt_order() {
    let stub = Stub::json(json!({"answers":{"b":{"noul":0.25},"a":{"noul":0.75}}})).await;
    let state = json!({"claim":{"object":"bike","predicate":"owns","subject":"Zoë"},
        "evidence":["one","two"],"passage":"Zoë owns a bike"});
    let scores = decision(&stub.url)
        .ask(&state, &[("a", "yes?"), ("b", "no?")])
        .await
        .unwrap();
    assert_eq!(scores, [0.75, 0.25]);
    let request = &stub.seen()[0];
    assert_eq!(
        request.body["state"],
        "passage: Zoë owns a bike\nclaim:\n  subject: Zoë\n  predicate: owns\n  object: bike\nevidence:\n  - one\n  - two"
    );
    assert_eq!(
        request.body["questions"]["a"],
        json!({"type":"noul","instructions":"yes?"})
    );
}

#[tokio::test]
async fn partial_truncated_or_invalid_decisions_are_errors() {
    for reply in [
        json!({"answers":{"a":{"noul":0.7}}}),
        json!({"answers":{"a":{"noul":0.7},"b":{"noul":1.2}}}),
        json!({"truncated":true,"answers":{"a":{"noul":0.7},"b":{"noul":0.2}}}),
        json!([]),
    ] {
        let stub = Stub::json(reply.clone()).await;
        let result = decision(&stub.url)
            .ask(&json!("s"), &[("a", "?"), ("b", "?")])
            .await;
        assert!(
            matches!(result, Err(ModelError::Malformed { .. })),
            "{reply}"
        );
    }
}

#[tokio::test]
async fn too_many_questions_never_reach_the_server() {
    let stub = Stub::json(json!({})).await;
    let client = decision(&stub.url);
    let many = vec![("q", "?"); 9];
    assert!(client.ask(&json!("s"), &many).await.is_err());
    assert!(client.ask(&json!("s"), &[]).await.is_err());
    assert!(stub.seen().is_empty());
}

#[tokio::test]
async fn rerank_scores_come_back_in_document_order() {
    let stub = Stub::json(json!({"results":[
        {"index":1,"relevance_score":0.9},{"index":0,"relevance_score":-3.5}]}))
    .await;
    let scores = reranker(&stub.url)
        .scores("q", &["a".into(), "b".into()])
        .await
        .unwrap();
    assert_eq!(scores, [-3.5, 0.9]);
    assert_eq!(stub.seen()[0].path, "/v1/rerank");
    assert_eq!(stub.seen()[0].body["documents"], json!(["a", "b"]));
}

#[tokio::test]
async fn incomplete_or_ambiguous_rankings_are_errors() {
    for reply in [
        json!({"results":[{"index":0,"relevance_score":1.0}]}),
        json!({"results":[{"index":0,"relevance_score":1.0},{"index":0,"relevance_score":0.5}]}),
        json!({"results":[{"index":0,"relevance_score":1.0},{"index":2,"relevance_score":0.5}]}),
        json!({"results":[{"index":0,"relevance_score":1.0},{"index":1}]}),
        json!([{"index":0,"score":1.0},{"index":1,"score":0.5}]),
    ] {
        let stub = Stub::json(reply.clone()).await;
        let result = reranker(&stub.url)
            .scores("q", &["a".into(), "b".into()])
            .await;
        assert!(
            matches!(result, Err(ModelError::Malformed { .. })),
            "{reply}"
        );
    }
}

#[tokio::test]
async fn the_reader_refuses_a_cut_off_or_empty_answer() {
    let stub = Stub::start(|request| {
        let asked = &request.body["messages"][1]["content"];
        let cut = asked == "long";
        let text = if asked == "blank" { " " } else { " done " };
        Answer::Json(json!({"choices":[{
            "finish_reason": if cut { "length" } else { "stop" },
            "message":{"content":text}}]}))
    })
    .await;
    let client = reader(&stub.url, Some("none"));
    assert_eq!(client.generate("rules", "short").await.unwrap(), "done");
    let error = client.generate("rules", "long").await.unwrap_err();
    assert!(error.to_string().contains("token limit"), "{error}");
    let body = &stub.seen()[0].body;
    assert_eq!(body["reasoning_effort"], "none");
    assert_eq!(body["temperature"], 0);
    let plain = reader(&stub.url, None);
    plain.generate("rules", "short").await.unwrap();
    assert!(stub.seen()[2].body.get("reasoning_effort").is_none());
    let error = plain.generate("rules", "blank").await.unwrap_err();
    assert!(error.to_string().contains("no message content"), "{error}");
}

/// Every role, one call each, against `url`.
async fn call_every_role(url: &str, timeout_ms: Option<u64>) -> Vec<ModelError> {
    let config = EndpointConfig {
        timeout_ms,
        ..at(url)
    };
    let extractor = ExtractorClient::from_config(&config).unwrap().unwrap();
    let decision = DecisionClient::from_config(&config).unwrap().unwrap();
    let reranker = RerankerClient::from_config(&config).unwrap().unwrap();
    let reader = ReaderClient::from_config(&ModelsConfig {
        reader: config.clone(),
        ..Default::default()
    })
    .unwrap()
    .unwrap();
    let state = json!("private text");
    let documents = ["private text".to_owned()];
    vec![
        extractor
            .extract("private text", &["x"], &[])
            .await
            .unwrap_err(),
        decision.ask(&state, &[("q", "?")]).await.unwrap_err(),
        reranker
            .scores("private text", &documents)
            .await
            .unwrap_err(),
        reader.generate("rules", "private text").await.unwrap_err(),
    ]
}

#[tokio::test]
async fn a_server_that_is_down_is_unreachable_for_every_role() {
    let url = Stub::closed_port().await;
    for error in call_every_role(&url, None).await {
        assert!(matches!(error, ModelError::Unreachable { .. }), "{error}");
        assert!(error.to_string().contains(&url), "{error}");
        assert!(!error.to_string().contains("private text"), "{error}");
    }
}

#[tokio::test]
async fn a_silent_server_times_out_for_every_role() {
    let stub = Stub::start(|_| Answer::Hang).await;
    for error in call_every_role(&stub.url, Some(200)).await {
        assert!(matches!(error, ModelError::Timeout { .. }), "{error}");
        assert!(error.to_string().contains("200 ms"), "{error}");
    }
}

#[tokio::test]
async fn a_malformed_reply_is_an_error_that_does_not_quote_it() {
    for body in ["not json: private text", "{\"private text\"", ""] {
        let stub = Stub::start(move |_| Answer::Raw(200, body.into())).await;
        for error in call_every_role(&stub.url, None).await {
            assert!(matches!(error, ModelError::Malformed { .. }), "{error}");
            assert!(!error.to_string().contains("private text"), "{error}");
        }
    }
}

#[tokio::test]
async fn a_failing_or_redirecting_server_is_a_status_error() {
    for status in [302, 401, 500, 503] {
        let stub = Stub::start(move |_| Answer::Raw(status, "private text".into())).await;
        for error in call_every_role(&stub.url, None).await {
            assert!(error.to_string().contains(&status.to_string()), "{error}");
            assert!(!error.to_string().contains("private text"), "{error}");
        }
    }
}

#[tokio::test]
async fn an_oversized_reply_is_cut_off() {
    let stub = Stub::start(|_| Answer::Raw(200, " ".repeat(300 << 10))).await;
    let error = decision(&stub.url)
        .ask(&json!("s"), &[("q", "?")])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("larger than"), "{error}");
}

#[tokio::test]
async fn installed_clients_can_be_replaced_for_one_test() {
    assert!(current().decision.is_none());
    let models = Arc::new(Models {
        decision: Some(decision("http://127.0.0.1:1")),
        ..Default::default()
    });
    scoped(models, async {
        assert!(current().decision.is_some());
        let limit = current().decision().unwrap().endpoint().timeout();
        assert_eq!(limit, Duration::from_secs(30));
    })
    .await;
    assert!(current().decision.is_none());
}
