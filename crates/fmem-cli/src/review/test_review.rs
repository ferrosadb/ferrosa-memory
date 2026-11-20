//! Cover review through the real MCP client in CI's unit-test runner.
//! Correctness: feedback keeps its query, failed saves keep staged ratings, and
//! tuning inherits server defaults only for the settings being changed.
//! Last revised: 2026-10-20
//! Last changed: Cover behavior in CI's --lib --bins test selection.

use super::*;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Server {
    client: McpClient,
    calls: Arc<Mutex<Vec<Value>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn payload(call: &Value) -> Value {
    match call["params"]["name"].as_str().unwrap() {
        "search" => json!({
            "query_id":"11111111-1111-4111-8111-111111111111",
            "results":[
                {"id":"a","result_type":"entity","content":"Skill: rust","score":1.0},
                {"id":"b","result_type":"context_segment","content":"Rust article","score":0.5}
            ]
        }),
        "feedback" => json!({"recorded":true,"query_id":call["params"]["arguments"]["query_id"]}),
        "config" => json!({"persisted":true,"search":call["params"]["arguments"]["search"]}),
        other => panic!("unexpected tool {other}"),
    }
}

async fn server(reply: impl Fn(&Value, usize) -> Value + Send + 'static) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = McpClient::new(
        format!("http://{}/mcp", listener.local_addr().unwrap()),
        None,
    );
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let task = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = Vec::new();
            while !header.ends_with(b"\r\n\r\n") {
                assert!(header.len() < 16_384, "oversized fixture header");
                header.push(stream.read_u8().await.unwrap());
            }
            let header = String::from_utf8(header).unwrap();
            let length = header
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            assert!(length <= 65_536);
            let mut body = vec![0; length];
            stream.read_exact(&mut body).await.unwrap();
            let call: Value = serde_json::from_slice(&body).unwrap();
            let number = {
                let mut calls = seen.lock().unwrap();
                calls.push(call.clone());
                calls.len()
            };
            let result = reply(&call, number);
            let response = json!({"jsonrpc":"2.0","id":call["id"],"result":{
                "content":[{"type":"text","text":result.to_string()}]
            }})
            .to_string();
            stream.write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response.len(), response
            ).as_bytes()).await.unwrap();
        }
    });
    Server {
        client,
        calls,
        task,
    }
}

fn request() -> ReviewSearch {
    ReviewSearch {
        query: "rust".into(),
        limit: 10,
        selection: FusionSelection {
            weights: Vec::new(),
            profile: None,
        },
        skill_min_relevance: None,
        skill_limit: None,
        cwd: "/project".into(),
    }
}

#[tokio::test]
async fn review_applies_ratings_to_the_displayed_snapshot_and_reruns() {
    let server = server(|call, _| payload(call)).await;
    let mut output = Vec::new();
    run(
        &server.client,
        &request(),
        &mut std::io::Cursor::new("help\nshow 1\n+ 1\n- 2\napply\n0 1\nrerun\nq\n"),
        &mut output,
    )
    .await
    .unwrap();
    let calls = server.calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .map(|c| c["params"]["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["search", "feedback", "search", "search"]
    );
    let feedback = &calls[1]["params"]["arguments"];
    assert_eq!(feedback["query_id"], "11111111-1111-4111-8111-111111111111");
    assert_eq!(feedback["scores"], json!([1, -1]));
    assert_eq!(feedback["judge"], "human");
    assert_eq!(feedback["cwd"], "/project");
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("Feedback saved."));
    assert!(output.contains("Skill: rust"));
}

#[tokio::test]
async fn quitting_eof_and_rerun_do_not_save_pending_ratings() {
    for script in [
        "+ 1\nq\n",
        "+ 1\n",
        "+ 1\nrerun\napply\nq\n",
        "show 9\n+ 0\nwat\nq\n",
    ] {
        let server = server(|call, _| payload(call)).await;
        let mut output = Vec::new();
        run(
            &server.client,
            &request(),
            &mut std::io::Cursor::new(script),
            &mut output,
        )
        .await
        .unwrap();
        assert!(
            server
                .calls
                .lock()
                .unwrap()
                .iter()
                .all(|c| c["params"]["name"] == "search")
        );
        if script.contains("apply") {
            assert!(
                String::from_utf8(output)
                    .unwrap()
                    .contains("no ratings to apply")
            );
        }
    }
}

#[tokio::test]
async fn tuning_inherits_changed_server_defaults_and_preserves_other_overrides() {
    let server = server(|call, _| payload(call)).await;
    let mut request = request();
    request.skill_limit = Some(3);
    request.skill_min_relevance = Some(0.75);
    request.selection.profile = Some("auto".into());
    request.selection.weights = vec![("ann_weight".into(), 2.0)];
    run(
        &server.client,
        &request,
        &mut std::io::Cursor::new(
            "tune skill_limit=2\ntune skill_min_relevance=60% fusion.workspace_weight=4\nq\n",
        ),
        &mut Vec::new(),
    )
    .await
    .unwrap();
    let calls = server.calls.lock().unwrap();
    assert_eq!(calls.len(), 5);
    let initial = &calls[0]["params"]["arguments"];
    assert_eq!(initial["skill_limit"], 3);
    assert_eq!(initial["skill_min_relevance"], 0.75);
    assert_eq!(initial["fusion_profile"], "auto");
    assert_eq!(initial["fusion_weights"]["ann_weight"], 2.0);
    assert_eq!(calls[1]["params"]["arguments"]["persist"], true);
    let after_count = &calls[2]["params"]["arguments"];
    assert!(after_count.get("skill_limit").is_none());
    assert_eq!(after_count["skill_min_relevance"], 0.75);
    let after_threshold = &calls[4]["params"]["arguments"];
    assert!(after_threshold.get("skill_min_relevance").is_none());
    assert_eq!(
        calls[3]["params"]["arguments"]["search"]["fusion"]["workspace_weight"],
        4
    );
}

#[tokio::test]
async fn refused_feedback_keeps_staged_ratings_for_an_explicit_retry() {
    let server = server(|call, number| {
        if number == 2 {
            json!({"recorded":false})
        } else {
            payload(call)
        }
    })
    .await;
    let mut output = Vec::new();
    run(
        &server.client,
        &request(),
        &mut std::io::Cursor::new("+ 1\napply\napply\nq\n"),
        &mut output,
    )
    .await
    .unwrap();
    let calls = server.calls.lock().unwrap();
    assert_eq!(
        calls[1]["params"]["arguments"],
        calls[2]["params"]["arguments"]
    );
    assert_eq!(calls[2]["params"]["arguments"]["scores"], json!([1, null]));
    assert_eq!(calls[3]["params"]["name"], "search");
    assert!(
        String::from_utf8(output)
            .unwrap()
            .contains("server did not confirm feedback")
    );
}

#[tokio::test]
async fn legacy_servers_cannot_claim_to_persist_settings_or_save_an_unknown_query() {
    let server = server(|call, _| {
        let mut value = payload(call);
        value.as_object_mut().unwrap().remove("query_id");
        value.as_object_mut().unwrap().remove("persisted");
        value
    })
    .await;
    let mut output = Vec::new();
    run(
        &server.client,
        &request(),
        &mut std::io::Cursor::new("+ 1\napply\ntune skill_limit=2\nq\n"),
        &mut output,
    )
    .await
    .unwrap();
    let calls = server.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1]["params"]["name"], "config");
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("server supplied no query_id"));
    assert!(output.contains("server did not persist search tuning"));
}

#[tokio::test]
async fn oversized_commands_fail_without_submitting_feedback() {
    let server = server(|call, _| payload(call)).await;
    let error = run(
        &server.client,
        &request(),
        &mut std::io::Cursor::new("x".repeat(4097)),
        &mut Vec::new(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("exceeds 4096 bytes"));
    assert_eq!(server.calls.lock().unwrap().len(), 1);
}

#[test]
fn malformed_tuning_is_rejected_before_any_network_request() {
    for values in [
        vec![],
        vec!["missing-value"],
        vec!["=2"],
        vec!["fusion=2"],
        vec!["skill_limit=oops"],
    ] {
        assert!(tuning_patch(&values.into_iter().map(str::to_owned).collect::<Vec<_>>()).is_err());
    }
    assert_eq!(
        tuning_patch(&["fusion.workspace_weight=null".into()]).unwrap(),
        json!({"fusion":{"workspace_weight":null}})
    );
}
