//! Real MCP HTTP requests driven by review input.
//! Correctness: feedback names its snapshot and quitting never submits ratings.
//! Last revised: 2026-10-20
//! Last changed: Added CLI review and persistent tuning contracts.
mod support;
use serde_json::{Value, json};
use std::{
    io::Write,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};
use support::*;

fn server() -> (String, Arc<Mutex<Vec<Value>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let (origin, _) = stub_requests(move |req| {
        let call: Value = serde_json::from_slice(&req.body).unwrap();
        seen.lock().unwrap().push(call.clone());
        let args = &call["params"]["arguments"];
        let payload = match call["params"]["name"].as_str().unwrap() {
            "search" => {
                json!({"query_id":"11111111-1111-4111-8111-111111111111","count":2,"results":[{"id":"a","result_type":"entity","content":"Skill: rust\nRust ownership and cargo","score":1.0},{"id":"b","result_type":"context_segment","content":"Rust article","score":0.5}]})
            }
            "feedback" => json!({"recorded":true,"query_id":args["query_id"]}),
            "config" => {
                json!({"persisted":true,"search":{"skill_limit":2,"skill_min_relevance":0.6}})
            }
            other => panic!("unexpected {other}"),
        };
        (
            200,
            rpc_result(
                &req.body,
                json!({"content":[{"type":"text","text":payload.to_string()}]}),
            ),
        )
    });
    (format!("{origin}/mcp"), calls)
}
fn review(url: &str, input: &str) -> std::process::Output {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_fmem"))
        .env("FERROSA_HOME", home.path())
        .env_remove("FERROSA_MEMORY_MCP_AUTH_HEADER")
        .env_remove("FERROSA_MEMORY_MCP_URL")
        .args(["search", "rust", "--review", "--endpoint", url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}
#[test]
fn review_saves_ratings_for_the_explicit_query_and_reruns() {
    let (url, calls) = server();
    let output = review(&url, "show 1\n+ 1\n- 2\napply\nq\n");
    ok(&output);
    assert!(stdout(&output).contains("Feedback saved."));
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[1]["params"]["name"], "feedback");
    assert_eq!(
        calls[1]["params"]["arguments"]["query_id"],
        "11111111-1111-4111-8111-111111111111"
    );
    assert_eq!(calls[1]["params"]["arguments"]["scores"], json!([1, -1]));
    assert_eq!(calls[1]["params"]["arguments"]["judge"], "human");
    assert_eq!(calls[2]["params"]["name"], "search");
}
#[test]
fn review_does_not_save_on_quit_eof_or_invalid_rank() {
    for input in ["+ 1\nq\n", "+ 1\n", "+ 99\napply\nq\n"] {
        let (url, calls) = server();
        ok(&review(&url, input));
        assert_eq!(calls.lock().unwrap().len(), 1);
    }
}
#[test]
fn review_tunes_the_server_then_reruns_without_freezing_its_defaults() {
    let (url, calls) = server();
    ok(&review(
        &url,
        "tune skill_min_relevance=60% skill_limit=2\nq\n",
    ));
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    let args = &calls[1]["params"]["arguments"];
    assert_eq!(args["persist"], true);
    assert_eq!(args["search"]["skill_limit"], 2);
    assert_eq!(args["search"]["skill_min_relevance"], 0.6);
    assert!(calls[2]["params"]["arguments"].get("skill_limit").is_none());
}
#[test]
fn tune_set_and_search_overrides_reach_the_same_server() {
    let home = tempfile::tempdir().unwrap();
    let (url, calls) = server();
    ok(&fmem(
        &home,
        &[
            "tune",
            "set",
            "skill_limit=2",
            "skill_min_relevance=60%",
            "--endpoint",
            &url,
        ],
    ));
    ok(&fmem(
        &home,
        &[
            "search",
            "rust",
            "--skill-limit",
            "3",
            "--skill-min-relevance",
            "75%",
            "--endpoint",
            &url,
        ],
    ));
    let calls = calls.lock().unwrap();
    assert_eq!(calls[0]["params"]["arguments"]["persist"], true);
    assert_eq!(calls[1]["params"]["arguments"]["skill_limit"], 3);
    assert_eq!(calls[1]["params"]["arguments"]["skill_min_relevance"], 0.75);
}
#[test]
fn review_refuses_json_and_out_of_range_options_before_network_calls() {
    let home = tempfile::tempdir().unwrap();
    for flags in [
        vec!["--review", "--json"],
        vec!["--skill-limit", "21"],
        vec!["--skill-min-relevance", "60"],
    ] {
        let mut args = vec!["search", "rust"];
        args.extend(flags);
        assert!(!fmem(&home, &args).status.success());
    }
}

#[test]
fn review_supports_help_neutral_rerun_and_recoverable_input_errors() {
    let (url, calls) = server();
    let output = review(&url, "help\nnonsense\nshow 0\n+\n0 1\nrerun\napply\nq\n");
    ok(&output);
    assert!(stdout(&output).contains("no ratings to apply"));
    assert_eq!(calls.lock().unwrap().len(), 2);
}

#[test]
fn older_servers_cannot_silently_accept_reviews_or_persistent_tuning() {
    let (origin, _) = stub_requests(|req| {
        let call: Value = serde_json::from_slice(&req.body).unwrap();
        // "Older" means no `query_id`. Every server has sent each result's `id`
        // since SearchResult was first defined, so the legacy shape keeps it.
        let payload = if call["params"]["name"] == "search" {
            json!({"results":[{"id":"6a0c5e6f-494d-4c0a-9cfb-59f798289b93","result_type":"entity","score":0.2,"content":"legacy result"}]})
        } else {
            json!({"updated":false})
        };
        (
            200,
            rpc_result(
                &req.body,
                json!({"content":[{"type":"text","text":payload.to_string()}]}),
            ),
        )
    });
    let output = review(
        &format!("{origin}/mcp"),
        "+ 1\napply\ntune skill_limit=2\nq\n",
    );
    ok(&output);
    assert!(stdout(&output).contains("no query_id"));
    assert!(stdout(&output).contains("did not persist search tuning"));
}
