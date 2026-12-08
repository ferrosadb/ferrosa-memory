//! Exercise the actual optional-provider HTTP adapter using owned loopback sockets.
//!
//! RED result saved 2026-11-11: the command below compiled successfully and
//! exited 101: 3 passed, 3 failed, 0 ignored (2367 filtered out; tests took 0.01s).
//! CARGO_TARGET_DIR=/home/bkearns/.local/share/cargo-target CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=4 cargo test -p ferrosa-memory-core --lib judge_http_pool_affinity -- --nocapture
//! All three Ollama contracts passed, including the virtual-time deadline.
//! Configured-conversation routing failed with header None versus Some(UUID);
//! cross-session affinity failed with None versus None. Explicit-scope search
//! also failed with header None versus Some(request UUID), after both scoped
//! searches consumed valid OpenAI choices and returned their own candidates.
//! Model, content, bearer, and prompt-isolation assertions passed before RED.
//! Producer/consumer gap: search resolves a per-request session UUID, but its
//! reranker call passes only shared SessionState; generate_judge_text receives
//! JudgeConfig and prompts and emits no x-ferrosa-session-id. No implementation
//! was changed; these behavioral failures are the intentional stopping point.

use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

enum ProviderReply {
    Healthy,
    OpenAiHealthy,
    Unavailable,
    Stalled,
}

#[derive(Debug)]
struct ProviderRequest {
    method: String,
    path: String,
    headers: std::collections::BTreeMap<String, String>,
    json: Value,
}

struct ProviderFixture {
    base_url: String,
    received: tokio::sync::mpsc::Receiver<ProviderRequest>,
    task: tokio::task::JoinHandle<()>,
}

impl ProviderFixture {
    async fn start(reply: ProviderReply) -> Self {
        Self::start_requests(reply, 1).await
    }

    async fn start_requests(reply: ProviderReply, requests: usize) -> Self {
        assert!(
            (1..=4).contains(&requests),
            "fixture request count exceeded bound"
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (sent, received) = tokio::sync::mpsc::channel(requests);
        let task = tokio::spawn(async move {
            for _ in 0..requests {
                let (mut stream, _) = listener.accept().await.unwrap();
                // Bound each request's headers and body as well as the request count.
                let mut header = Vec::new();
                loop {
                    assert!(header.len() < 8192, "fixture HTTP headers exceeded bound");
                    header.push(stream.read_u8().await.unwrap());
                    if header.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                let header = std::str::from_utf8(&header).unwrap();
                let mut lines = header.lines();
                let request_line = lines.next().unwrap().split_whitespace().collect::<Vec<_>>();
                assert_eq!(request_line.len(), 3);
                assert_eq!(request_line[2], "HTTP/1.1");
                let headers = lines
                    .filter(|line| !line.is_empty())
                    .map(|line| {
                        let (name, value) = line.split_once(':').unwrap();
                        (name.to_ascii_lowercase(), value.trim().to_owned())
                    })
                    .collect::<std::collections::BTreeMap<_, _>>();
                let length: usize = headers
                    .get("content-length")
                    .expect("fixture expects the real adapter's JSON content length")
                    .parse()
                    .unwrap();
                assert!(length <= 65536, "fixture HTTP body exceeded bound");
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                sent.send(ProviderRequest {
                    method: request_line[0].to_owned(),
                    path: request_line[1].to_owned(),
                    headers,
                    json: serde_json::from_slice(&body).unwrap(),
                })
                .await
                .unwrap();
                let (status, body) = match reply {
                    ProviderReply::Healthy => (
                        "200 OK",
                        serde_json::json!({"response": r#"{"order":[2,1],"scores":[1,1]}"#}),
                    ),
                    ProviderReply::OpenAiHealthy => (
                        "200 OK",
                        serde_json::json!({"choices": [{"message": {
                            "role": "assistant",
                            "content": r#"{"order":[2,1],"scores":[1,1]}"#
                        }}]}),
                    ),
                    ProviderReply::Unavailable => (
                        "503 Service Unavailable",
                        serde_json::json!({"error": "fixture provider unavailable"}),
                    ),
                    ProviderReply::Stalled => std::future::pending().await,
                };
                let body = serde_json::to_vec(&body).unwrap();
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).await.unwrap();
                stream.write_all(&body).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });
        Self {
            base_url,
            received,
            task,
        }
    }

    async fn request(&mut self) -> ProviderRequest {
        tokio::time::timeout(std::time::Duration::from_secs(5), self.received.recv())
            .await
            .expect("real judge adapter did not reach the owned fixture")
            .expect("fixture exited before capturing the request")
    }
}

impl Drop for ProviderFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn candidates() -> Vec<crate::hybrid_search::SearchResult> {
    ["first candidate", "second candidate"]
        .into_iter()
        .map(|content| {
            serde_json::from_value(serde_json::json!({
                "id": Uuid::new_v4(), "source": "entity_ann", "memory_kind": "semantic",
                "content": content, "score": 1.0, "result_type": "entity"
            }))
            .unwrap()
        })
        .collect()
}

async fn session_for(fixture: &ProviderFixture) -> Arc<SessionState> {
    let session = Arc::new(SessionState::default());
    {
        let mut config = session.judge_config.lock().await;
        config.enabled = false;
        config.provider = "ollama".into();
        config.model = "owned-fixture-model".into();
        config.base_url.clone_from(&fixture.base_url);
        // Preserve the normal configured budget; the stalled test uses virtual time.
        assert_eq!(config.timeout_seconds, 30);
    }
    session
}

mod needs_loopback_net {
    use super::*;

    // RED test list:
    // - Keep Ollama's healthy, unavailable, and virtual-time deadline contracts.
    // - Route native OpenAI-compatible judge requests by configured conversation UUID.
    // - Keep affinity stable within a session and distinct across sessions, without
    //   changing the model, bearer token, or prompt content.
    // - Carry explicit search request scope through the real dispatcher to HTTP.

    fn assert_ollama_route(request: &ProviderRequest) {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/api/generate");
    }

    #[tokio::test]
    async fn judge_http_pool_affinity_ollama_healthy_applies_request_override_without_changing_default()
     {
        let mut fixture = ProviderFixture::start(ProviderReply::Healthy).await;
        let session = session_for(&fixture).await;
        let candidates = candidates();
        let expected_order = vec![candidates[1].id, candidates[0].id];
        let (results, report) =
            maybe_llm_rerank_results("query", candidates, &session, Some(true), None, None).await;
        let request = fixture.request().await;
        assert_ollama_route(&request);
        let request = request.json;
        assert_eq!(request["model"], "owned-fixture-model");
        assert_eq!(request["stream"], false);
        assert_eq!(request["format"], "json");
        assert!(request["prompt"].as_str().unwrap().contains("query"));
        assert_eq!(
            results.iter().map(|result| result.id).collect::<Vec<_>>(),
            expected_order
        );
        assert!(report.enabled);
        assert!(report.applied);
        assert_eq!(report.provider, "ollama");
        assert_eq!(report.model, "owned-fixture-model");
        assert_eq!(report.returned_ids, expected_order);
        assert!(report.error.is_none());
        assert!(!session.judge_config.lock().await.enabled);
    }

    #[tokio::test]
    async fn judge_http_pool_affinity_ollama_503_preserves_candidates_and_reports_unapplied_override()
     {
        let mut fixture = ProviderFixture::start(ProviderReply::Unavailable).await;
        let session = session_for(&fixture).await;
        let candidates = candidates();
        let expected = serde_json::to_value(&candidates).unwrap();
        let (results, report) =
            maybe_llm_rerank_results("query", candidates, &session, Some(true), None, None).await;
        assert_ollama_route(&fixture.request().await);
        assert_eq!(serde_json::to_value(results).unwrap(), expected);
        assert!(report.enabled);
        assert!(!report.applied);
        assert!(report.error.as_deref().unwrap().contains("503"));
        assert!(!session.judge_config.lock().await.enabled);
    }

    #[tokio::test]
    async fn judge_http_pool_affinity_ollama_stalled_response_respects_configured_deadline_and_preserves_candidates()
     {
        let mut fixture = ProviderFixture::start(ProviderReply::Stalled).await;
        let session = session_for(&fixture).await;
        let candidates = candidates();
        let expected = serde_json::to_value(&candidates).unwrap();
        let request_session = session.clone();
        let request = tokio::spawn(async move {
            maybe_llm_rerank_results(
                "query",
                candidates,
                &request_session,
                Some(true),
                None,
                None,
            )
            .await
        });
        // Establish real TCP and observe the actual request before pausing time.
        assert_ollama_route(&fixture.request().await);
        assert!(!request.is_finished());
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(29)).await;
        assert!(
            !request.is_finished(),
            "configured generation budget was shortened"
        );
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        let (results, report) = tokio::time::timeout(std::time::Duration::from_secs(1), request)
            .await
            .expect("optional judge must finish within its configured request timeout")
            .unwrap();
        assert_eq!(serde_json::to_value(results).unwrap(), expected);
        assert!(report.enabled);
        assert!(!report.applied);
        assert!(report.error.is_some());
        assert!(!session.judge_config.lock().await.enabled);
    }

    async fn pool_session(
        fixture: &ProviderFixture,
        session_id: Option<Uuid>,
    ) -> Arc<SessionState> {
        let session = Arc::new(SessionState {
            default_session_id: session_id,
            ollama_base_url: String::new(),
            ..SessionState::default()
        });
        {
            let mut config = session.judge_config.lock().await;
            config.enabled = false;
            config.provider = "openai_compatible".into();
            config.model = "pool-affinity-fixture-model".into();
            config.token = Some("fixture-only-token".into());
            config.base_url.clone_from(&fixture.base_url);
        }
        session
    }

    fn assert_openai_request(request: &ProviderRequest, routing_ids: &[Uuid]) {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/chat/completions");
        assert_eq!(
            request.headers.get("content-type").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("Bearer fixture-only-token")
        );
        assert_eq!(request.json["model"], "pool-affinity-fixture-model");
        assert_eq!(request.json["temperature"], 0.0);
        assert_eq!(request.json["max_tokens"], 304);
        let messages = request.json["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(
            messages[0]["content"],
            "You are a retrieval reranker. Return compact JSON only."
        );
        assert_eq!(messages[1]["role"], "user");
        let prompt = messages[1]["content"].as_str().unwrap();
        assert!(prompt.contains("Query:\nquery\n\nCandidates JSON:\n"));
        assert!(prompt.contains("first candidate"));
        assert!(prompt.contains("second candidate"));
        // Routing is transport metadata, never model input or an extra JSON field.
        let body = request.json.to_string();
        for id in routing_ids {
            assert!(
                !body.contains(&id.to_string()),
                "routing UUID leaked into model input"
            );
        }
        assert!(!body.contains("x-ferrosa-session-id"));
        assert!(!body.contains("fixture-only-token"));
        let mut keys = request
            .json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        keys.sort_unstable();
        assert_eq!(keys, ["max_tokens", "messages", "model", "temperature"]);
    }

    #[tokio::test]
    async fn judge_http_pool_affinity_openai_routes_by_configured_conversation_uuid() {
        let mut fixture = ProviderFixture::start(ProviderReply::OpenAiHealthy).await;
        let session_id = Uuid::new_v4();
        let session = pool_session(&fixture, Some(session_id)).await;
        let candidates = candidates();
        let expected_order = vec![candidates[1].id, candidates[0].id];
        let (results, report) =
            maybe_llm_rerank_results("query", candidates, &session, Some(true), None, None).await;
        let request = fixture.request().await;
        assert_openai_request(&request, &[session_id]);
        assert!(report.enabled);
        assert!(
            report.applied,
            "valid OpenAI choices must be consumed: {report:?}"
        );
        assert!(report.error.is_none());
        assert_eq!(report.provider, "openai_compatible");
        assert_eq!(report.model, "pool-affinity-fixture-model");
        assert_eq!(report.returned_ids, expected_order);
        assert_eq!(
            results.iter().map(|result| result.id).collect::<Vec<_>>(),
            expected_order
        );
        assert!(!session.judge_config.lock().await.enabled);
        assert_eq!(
            request
                .headers
                .get("x-ferrosa-session-id")
                .map(String::as_str),
            Some(session_id.to_string().as_str()),
            "native judge chat requests must carry inference-pool session affinity",
        );
    }

    #[tokio::test]
    async fn judge_http_pool_affinity_is_stable_within_and_distinct_across_configured_sessions() {
        let mut fixture = ProviderFixture::start_requests(ProviderReply::OpenAiHealthy, 4).await;
        let first_id = Uuid::new_v4();
        let second_id = Uuid::new_v4();
        let first = pool_session(&fixture, Some(first_id)).await;
        let second = pool_session(&fixture, Some(second_id)).await;
        // Identical candidates/query and one pool endpoint isolate session identity
        // from prompt-derived hashes, endpoint identity, and per-call randomness.
        let candidates = candidates();
        let mut requests = Vec::new();
        for session in [&first, &first, &second, &second] {
            let (_, report) = maybe_llm_rerank_results(
                "query",
                candidates.clone(),
                session,
                Some(true),
                None,
                None,
            )
            .await;
            assert!(report.applied, "{report:?}");
            let request = fixture.request().await;
            assert_openai_request(&request, &[first_id, second_id]);
            requests.push(request);
        }
        for request in &requests[1..] {
            assert_eq!(
                request.json, requests[0].json,
                "routing must leave model input unchanged"
            );
        }
        let affinity = requests
            .iter()
            .map(|request| request.headers.get("x-ferrosa-session-id"))
            .collect::<Vec<_>>();
        assert_eq!(
            affinity[0], affinity[1],
            "same configured session must retain affinity"
        );
        assert_eq!(
            affinity[2], affinity[3],
            "same configured session must retain affinity"
        );
        assert_ne!(
            affinity[0], affinity[2],
            "distinct configured sessions must have distinct affinity"
        );
        assert_eq!(
            affinity,
            vec![
                Some(&first_id.to_string()),
                Some(&first_id.to_string()),
                Some(&second_id.to_string()),
                Some(&second_id.to_string())
            ]
        );
    }

    #[tokio::test]
    async fn judge_http_pool_affinity_search_carries_explicit_request_scope_to_native_judge() {
        use crate::{
            storage::mock::MockStorage,
            types::{EntityEntry, TenantContext},
        };

        let mut fixture = ProviderFixture::start_requests(ProviderReply::OpenAiHealthy, 2).await;
        // No configured default: exercise the dispatcher's existing explicit scope
        // contract without conflicting with its server-owned default precedence.
        let session = pool_session(&fixture, None).await;
        let store = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "judge-pool-affinity-fixture".into(),
        };
        let scopes = [Uuid::new_v4(), Uuid::new_v4()];
        let mut requests = Vec::new();
        for session_id in scopes {
            let mut expected_ids = Vec::new();
            for content in ["query first candidate", "query second candidate"] {
                let entity_id = Uuid::new_v4();
                expected_ids.push(entity_id.to_string());
                store.entities.lock().await.push(EntityEntry {
                    tenant_id: ctx.tenant_id,
                    session_id,
                    entity_id,
                    entity_name: content.into(),
                    entity_type: "concept".into(),
                    context_snippet: content.into(),
                    confidence: 0.9,
                    ..Default::default()
                });
            }
            let response = dispatch(
                "tools/call",
                serde_json::json!({
                    "name": "search",
                    "arguments": {
                        "session_id": session_id,
                        "scope": "session",
                        "query": "query",
                        "fusion_profile": "bm25-only",
                        "rerank": true,
                        "limit": 2,
                        "datalog_frontier": false
                    }
                }),
                &store,
                &ctx,
                &session,
            )
            .await
            .unwrap();
            let response: Value =
                serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(response["count"], 2, "{response}");
            assert_eq!(response["reranker"]["applied"], true, "{response}");
            assert_eq!(response["reranker"]["provider"], "openai_compatible");
            let mut actual_ids = response["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|result| result["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>();
            actual_ids.sort();
            expected_ids.sort();
            assert_eq!(
                actual_ids, expected_ids,
                "search must consume candidates from its explicit scope"
            );
            let request = fixture.request().await;
            assert_openai_request(&request, &scopes);
            requests.push(request);
        }
        assert_eq!(
            session.default_session_id, None,
            "per-request scope must not mutate shared state"
        );
        for (request, session_id) in requests.iter().zip(scopes) {
            assert_eq!(
                request
                    .headers
                    .get("x-ferrosa-session-id")
                    .map(String::as_str),
                Some(session_id.to_string().as_str()),
                "search's resolved request scope must reach the native judge HTTP consumer",
            );
        }
    }
}
