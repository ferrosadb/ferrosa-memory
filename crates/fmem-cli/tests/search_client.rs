//! `fmem search` end to end: where the endpoint and credentials come from, what goes
//! on the wire, and what the operator sees.
//!
//! ## Why the CLI reuses the hook's environment variables
//!
//! The agent hooks already read `FERROSA_MEMORY_MCP_URL`, `..._USER` and `..._PASSWORD`
//! from `~/.config/ferrosa-memory/hooks/env`. Inventing a second set of names would
//! mean an operator with a working hook points the CLI at the wrong server, or at
//! nothing, while everything else looks configured. One convention, one file.
//!
//! ## Why the fanout is printed and not just the results
//!
//! The reason to isolate a leg is to see what it contributes. A result list alone
//! cannot show that — the same three documents come back whether a leg was skipped or
//! merely outscored. The per-source candidate counts are the measurement; the results
//! are the outcome.
//!
//! Correctness: Correct when the CLI reaches the server the hooks use, sends the legs
//! the operator asked for and no others, and prints every source the server reported.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;

use fmem_cli::mcp::{McpClient, resolve_endpoint};
use fmem_cli::search::{SearchResponse, build_fusion_selection, render_text};

// ─── Credentials and endpoint resolution ───────────────────────────────────────

#[test]
fn an_export_env_file_is_read_into_pairs() {
    let parsed = fmem_cli::mcp::parse_env_file(
        "# a comment\nexport FERROSA_MEMORY_MCP_URL=http://127.0.0.1:43971/mcp\n\n\
         export FERROSA_MEMORY_MCP_USER=someone\n",
    );

    assert_eq!(
        parsed.get("FERROSA_MEMORY_MCP_URL").map(String::as_str),
        Some("http://127.0.0.1:43971/mcp")
    );
    assert_eq!(
        parsed.get("FERROSA_MEMORY_MCP_USER").map(String::as_str),
        Some("someone"),
        "the value must not keep a trailing newline or quotes"
    );
    assert!(
        !parsed.contains_key("a comment"),
        "a comment line is not a variable"
    );
}

#[test]
fn a_quoted_env_value_loses_its_quotes() {
    let parsed = fmem_cli::mcp::parse_env_file("export FERROSA_MEMORY_MCP_PASSWORD=\"hunter2\"\n");

    assert_eq!(
        parsed
            .get("FERROSA_MEMORY_MCP_PASSWORD")
            .map(String::as_str),
        Some("hunter2")
    );
}

#[test]
fn basic_auth_is_user_colon_password_base64() {
    let header = fmem_cli::mcp::basic_auth_header("user", "pass");

    assert_eq!(header, "Basic dXNlcjpwYXNz");
}

/// An explicitly provided header wins: an operator who set `..._AUTH_HEADER` (for a
/// token, or a proxy) meant it, and building a Basic header over the top would
/// silently ignore them.
#[test]
fn an_explicit_auth_header_wins_over_a_user_and_password() {
    let resolved = fmem_cli::mcp::resolve_auth(Some("Bearer xyz".into()), Some("u"), Some("p"));

    assert_eq!(resolved.as_deref(), Some("Bearer xyz"));
}

#[test]
fn no_credentials_at_all_is_no_header_not_a_crash() {
    assert_eq!(fmem_cli::mcp::resolve_auth(None, None, None), None);
    assert_eq!(
        fmem_cli::mcp::resolve_auth(None, Some("u"), None),
        None,
        "half a credential is not a credential"
    );
}

#[test]
fn the_endpoint_prefers_an_explicit_url_then_the_environment() {
    let explicit = resolve_endpoint(
        Some("http://elsewhere:1/mcp"),
        Some("http://env:2/mcp"),
        9999,
    );
    assert_eq!(explicit, "http://elsewhere:1/mcp");

    let from_env = resolve_endpoint(None, Some("http://env:2/mcp"), 9999);
    assert_eq!(from_env, "http://env:2/mcp");

    let fallback = resolve_endpoint(None, None, 43971);
    assert_eq!(
        fallback, "http://127.0.0.1:43971/mcp",
        "with nothing configured, the local system's own MCP port is the target"
    );
}

// ─── The round trip, against a stub server ─────────────────────────────────────

/// The canned MCP response, shaped like the live server's.
const STUB_RESPONSE: &str = r#"{
  "jsonrpc": "2.0", "id": 2,
  "result": {
    "content": [{
      "type": "text",
      "text": "{\"count\":1,\"candidate_fanout\":{\"sources\":[{\"source\":\"entity_content_fts\",\"candidates\":4,\"weight\":1.5},{\"source\":\"document_ann\",\"candidates\":8,\"weight\":1.5}],\"total_candidates\":12},\"results\":[{\"id\":\"6a0c5e6f-494d-4c0a-9cfb-59f798289b93\",\"result_type\":\"entity\",\"score\":0.87,\"content\":\"Backpressure is a scheduling property\"}]}"
    }]
  }
}"#;

/// Serve exactly one request, returning the path and body the client sent.
fn one_shot_server(response: &'static str) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let addr = listener.local_addr().expect("local addr");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept one connection");
        let mut buffer = [0u8; 8192];
        let read = stream.read(&mut buffer).unwrap_or(0);
        let request = String::from_utf8_lossy(&buffer[..read]).to_string();
        let _ = tx.send(request);
        let body = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{response}",
            response.len()
        );
        let _ = stream.write_all(body.as_bytes());
        let _ = stream.flush();
    });
    (format!("http://{addr}/mcp"), rx)
}

fn client_for(url: &str) -> McpClient {
    McpClient::new(url.to_owned(), Some("Basic dXNlcjpwYXNz".to_owned()))
}

#[tokio::test]
async fn search_sends_the_query_and_reads_the_results() {
    let (url, received) = one_shot_server(STUB_RESPONSE);
    let client = client_for(&url);
    let selection =
        build_fusion_selection(&["dl", "fts"], &[], None).expect("a frontier with a seed leg");

    let response = fmem_cli::search::run_search(&client, "backpressure", 5, &selection)
        .await
        .expect("the stub answered");

    let request = received.recv().expect("the server saw a request");
    assert!(
        request.contains(r#""name":"search""#) || request.contains(r#""name": "search""#),
        "the request must call the search tool: {request}"
    );
    assert!(
        request.contains("backpressure"),
        "the query must be in the request: {request}"
    );
    assert_eq!(response.count(), 1);
    assert_eq!(response.hits[0].score, 0.87);
    assert_eq!(
        response.hits[0].id, "6a0c5e6f-494d-4c0a-9cfb-59f798289b93",
        "the id is what `fmem get` takes, so it must survive parsing"
    );
}

/// The whole point of the flags: what the operator selected is what goes on the wire.
#[tokio::test]
async fn search_sends_the_selected_legs() {
    let (url, received) = one_shot_server(STUB_RESPONSE);
    let client = client_for(&url);
    let selection =
        build_fusion_selection(&["dl", "fts"], &[], None).expect("a frontier with a seed leg");

    fmem_cli::search::run_search(&client, "x", 5, &selection)
        .await
        .expect("answered");

    let request = received.recv().expect("a request");
    assert!(
        request.contains("\"datalog_frontier_weight\":1.0"),
        "the selected leg must be on: {request}"
    );
    assert!(
        request.contains("\"document_bm25_weight\":0.0"),
        "an unselected leg must be sent EXPLICITLY OFF, not omitted. Omitting it leaves \
         the server's default on, and the fanout then describes a blend: {request}"
    );
}

/// An empty selection must send no `fusion_weights` key at all, so the server's own
/// configuration applies.
#[tokio::test]
async fn search_omits_fusion_weights_when_no_leg_was_selected() {
    let (url, received) = one_shot_server(STUB_RESPONSE);
    let client = client_for(&url);
    let selection = build_fusion_selection(&[], &[], None).expect("empty selection");

    fmem_cli::search::run_search(&client, "x", 5, &selection)
        .await
        .expect("answered");

    let request = received.recv().expect("a request");
    assert!(
        !request.contains("fusion_weights"),
        "nothing selected means nothing sent: {request}"
    );
}

#[tokio::test]
async fn a_401_is_reported_as_an_auth_problem_naming_the_credentials() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buffer = [0u8; 4096];
        let _ = stream.read(&mut buffer);
        let _ = stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n");
    });
    let client = client_for(&format!("http://{addr}/mcp"));
    let selection = build_fusion_selection(&[], &[], None).expect("empty selection");

    let error = fmem_cli::search::run_search(&client, "x", 5, &selection)
        .await
        .expect_err("a 401 is an error");

    let message = format!("{error}");
    assert!(
        message.contains("FERROSA_MEMORY_MCP_USER"),
        "an auth failure must name the variable to fix: {message}"
    );
}

#[tokio::test]
async fn a_refused_connection_names_the_endpoint() {
    // Bind and immediately drop, so the port is almost certainly closed.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    drop(listener);
    let client = client_for(&format!("http://{addr}/mcp"));
    let selection = build_fusion_selection(&[], &[], None).expect("empty selection");

    let error = fmem_cli::search::run_search(&client, "x", 5, &selection)
        .await
        .expect_err("nothing is listening");

    assert!(
        format!("{error}").contains(&addr.to_string()),
        "the error must say which endpoint was tried: {error}"
    );
}

// ─── What the operator sees ────────────────────────────────────────────────────

fn response() -> SearchResponse {
    let (url, _rx) = one_shot_server("{}");
    let _ = url;
    SearchResponse::from_mcp_text(
        r#"{"count":2,"candidate_fanout":{"sources":[{"source":"entity_content_fts","candidates":4,"weight":1.5},{"source":"document_ann","candidates":8,"weight":1.5}],"total_candidates":12},"results":[{"id":"00c1aaf4-45e4-5f19-af5e-3a66000d4cf8","result_type":"entity","score":0.87,"content":"Backpressure is a scheduling property"},{"id":"883b3e0d-52d4-5cc2-bff5-5043572f7bc0","result_type":"document_chunk","score":0.42,"content":"Some other text"}]}"#,
    )
    .expect("a well formed payload parses")
}

#[test]
fn the_text_output_prints_each_results_id_for_fmem_get() {
    let rendered = render_text(&response());

    assert!(
        rendered.contains("00c1aaf4-45e4-5f19-af5e-3a66000d4cf8")
            && rendered.contains("883b3e0d-52d4-5cc2-bff5-5043572f7bc0"),
        "every result must show the id `fmem get` takes: {rendered}"
    );
    assert!(rendered.contains("fmem get <id>"), "{rendered}");
}

/// A board task's `id` is a hash `get` cannot reverse; the server sends the
/// board id as `fetch_id`, and that is what the CLI prints.
#[test]
fn a_task_hit_prints_its_board_id_not_its_fusion_id() {
    let response = SearchResponse::from_mcp_text(
        r#"{"count":1,"results":[{"id":"4dc32d9b-84e7-5845-bde8-30469e1dcd8f",
            "fetch_id":"t_582ec2f5","result_type":"task","score":0.49,
            "content":"t_582ec2f5 remove session_id from tool schemas [triage]"}]}"#,
    )
    .expect("a task hit parses");

    assert_eq!(response.hits[0].id, "t_582ec2f5");
    let rendered = render_text(&response);
    assert!(!rendered.contains("4dc32d9b"), "{rendered}");
}

/// A hit with no id cannot be fetched, so it is a protocol error rather than a
/// row printed with nothing to hand to `fmem get`.
#[test]
fn a_result_without_an_id_is_refused() {
    let error = SearchResponse::from_mcp_text(
        r#"{"count":1,"results":[{"result_type":"entity","score":0.5,"content":"x"}]}"#,
    )
    .expect_err("a hit without an id is not a hit this CLI can use");

    assert!(format!("{error}").contains("no `id`"), "{error}");
}

#[test]
fn the_text_output_shows_every_source_and_its_candidate_count() {
    let rendered = render_text(&response());

    assert!(
        rendered.contains("entity_content_fts") && rendered.contains('4'),
        "every source must be shown with its count, or the leg cannot be judged: {rendered}"
    );
    assert!(
        rendered.contains("document_ann") && rendered.contains('8'),
        "{rendered}"
    );
}

#[test]
fn the_text_output_shows_each_result_with_its_score_and_kind() {
    let rendered = render_text(&response());

    assert!(rendered.contains("0.87"), "{rendered}");
    assert!(rendered.contains("entity"), "{rendered}");
    assert!(rendered.contains("Backpressure"), "{rendered}");
}

#[test]
fn missing_fanout_is_stated_not_omitted() {
    let parsed = SearchResponse::from_mcp_text(r#"{"count":0,"results":[]}"#)
        .expect("a payload without fanout still parses");

    let rendered = render_text(&parsed);
    assert!(
        rendered.to_lowercase().contains("fanout")
            || rendered.to_lowercase().contains("not reported"),
        "a search that reported no leg detail must say so rather than look like a \
         search that used no legs: {rendered}"
    );
}
