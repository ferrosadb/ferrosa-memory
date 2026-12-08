//! `GET /metrics` and `GET /version` through the real HTTP server.
//!
//! Live on ferrosa-ent (2026-10-15) `/metrics` answered 200 with a 0-byte
//! body and `/version` was a 404, so the enterprise console's Memory page had
//! a status and nothing else. These tests boot `serve_http` wired the way the
//! `ferrosa-memory-mcp` binary wires it — ONE `MemoryMetrics`, handed both to
//! the server (which gathers it) and to the dispatch `SessionState` (which
//! records into it) — drive real tool calls over HTTP, then scrape.

use std::sync::Arc;
use std::time::Duration;

use ferrosa_memory_core::dispatch;
use ferrosa_memory_core::http::{HttpConfig, ShellRouteConfig, serve_http};
use ferrosa_memory_core::metrics::MemoryMetrics;
use ferrosa_memory_core::storage::mock::MockStorage;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const TENANT: uuid::Uuid = uuid::Uuid::from_u128(0x9a5f_8fbf_0000_4000_8000_0000_0000_0001);
const SESSION: &str = "5e550000-0000-4000-8000-000000000001";

async fn free_port() -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    drop(l);
    port
}

/// Boot the server exactly as `main.rs`'s `"http"` arm does: the session the
/// dispatcher records into carries the same `Arc<MemoryMetrics>` the server
/// gathers for `/metrics`.
async fn start_server() -> u16 {
    let port = free_port().await;
    let metrics = Arc::new(MemoryMetrics::new().unwrap());
    let session = dispatch::SessionState {
        // Deterministic local embeddings: no network in a unit of this size.
        embed_provider: "synthetic".into(),
        metrics: Some(Arc::clone(&metrics)),
        ..dispatch::SessionState::default()
    };
    let config = HttpConfig {
        bind_addr: "127.0.0.1".into(),
        port,
        request_budget: jiff::SignedDuration::from_secs(30),
        require_tls: false,
        cert_path: None,
        key_path: None,
        rate_limit_per_minute: None,
        rate_limit_overrides: std::collections::HashMap::new(),
        readiness_checker: Arc::new(|| Ok(())),
        shell_routes: ShellRouteConfig::default(),
        session: Arc::new(session),
    };
    let storage = Arc::new(MockStorage::new());
    let validator = Arc::new(|_: &str, _: &str| Some(TENANT));
    tokio::spawn(async move {
        if let Err(error) = serve_http(config, storage, metrics, validator).await {
            panic!("serve_http exited: {error}");
        }
    });
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return port;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("server did not start on port {port}");
}

/// One request, `Connection: close`; returns (status line, body).
async fn request(port: u16, method: &str, path: &str, body: Option<&str>) -> (String, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let body = body.unwrap_or("");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n\
         Authorization: Basic dXNlcjpwYXNz\r\nContent-Type: application/json\r\n\
         Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), s.read_to_end(&mut buf))
        .await
        .expect("server must answer")
        .unwrap();
    let text = String::from_utf8(buf).unwrap();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("no header terminator in {text:?}"));
    let status = head.lines().next().unwrap_or_default().to_string();
    (status, body.to_string())
}

async fn call_tool(port: u16, name: &str, arguments: serde_json::Value) -> serde_json::Value {
    let rpc = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": name, "arguments": arguments },
    });
    let (status, body) = request(port, "POST", "/mcp", Some(&rpc.to_string())).await;
    assert!(status.contains("200"), "{name}: {status} {body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(value.get("error").is_none(), "{name} failed: {value}");
    value
}

/// Sum every sample of `series` (all label sets) in a Prometheus text body.
/// `None` when no sample line for it exists at all.
fn sum_series(exposition: &str, series: &str) -> Option<f64> {
    let mut found = None;
    for line in exposition.lines().filter(|l| !l.starts_with('#')) {
        let name_end = line.find(['{', ' ']).unwrap_or(line.len());
        if &line[..name_end] != series {
            continue;
        }
        let value: f64 = line
            .rsplit(' ')
            .next()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("unparseable sample: {line}"));
        found = Some(found.unwrap_or(0.0) + value);
    }
    found
}

#[tokio::test]
async fn tool_calls_over_http_are_visible_in_metrics_scrape() {
    let port = start_server().await;

    call_tool(
        port,
        "upsert_entity",
        serde_json::json!({
            "session_id": SESSION,
            "entity_name": "Ferrosa console",
            "entity_type": "concept",
            "context_snippet": "the enterprise console reads /metrics",
        }),
    )
    .await;
    call_tool(
        port,
        "retrieve_entities",
        serde_json::json!({ "session_id": SESSION, "query": "Ferrosa console" }),
    )
    .await;
    call_tool(
        port,
        "check_memo_cache",
        serde_json::json!({
            "session_id": SESSION,
            "prompt": "p",
            "context_slice": "c",
            "model_version": "m-1",
        }),
    )
    .await;

    let (status, body) = request(port, "GET", "/metrics", None).await;
    assert!(status.contains("200"), "{status}");
    assert!(!body.is_empty(), "GET /metrics returned an empty body");

    for series in [
        "ferrosa_memory_entity_upserts_total",
        "ferrosa_memory_retrieval_latency_ms_count",
        "ferrosa_memory_memo_misses_total",
    ] {
        let total = sum_series(&body, series)
            .unwrap_or_else(|| panic!("{series} absent from /metrics:\n{body}"));
        assert!(total > 0.0, "{series} = {total}, want > 0:\n{body}");
    }
}

/// A freshly booted server has recorded nothing, but `/metrics` must still
/// say which build is answering: an empty body is indistinguishable from a
/// server whose registry was never wired.
#[tokio::test]
async fn fresh_metrics_scrape_carries_build_info() {
    let port = start_server().await;
    let (status, body) = request(port, "GET", "/metrics", None).await;
    assert!(status.contains("200"), "{status}");
    let line = body
        .lines()
        .find(|l| l.starts_with("ferrosa_memory_build_info{"))
        .unwrap_or_else(|| panic!("no build_info series in /metrics:\n{body}"));
    assert!(
        line.contains(&format!("version=\"{}\"", env!("CARGO_PKG_VERSION"))),
        "{line}"
    );
    assert!(line.ends_with(" 1"), "{line}");
}

#[tokio::test]
async fn version_endpoint_reports_build_values_unauthenticated() {
    let port = start_server().await;
    // No Authorization header: /version is in the same tier as /health.
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(b"GET /version HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8(buf).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: application/json"),
        "{head}"
    );
    let value: serde_json::Value = serde_json::from_str(body).unwrap();
    let object = value.as_object().expect("JSON object");
    assert_eq!(object.len(), 2, "exactly version + git_sha: {value}");
    assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
    let sha = &value["git_sha"];
    assert!(
        sha.is_null()
            || sha
                .as_str()
                .is_some_and(|s| !s.is_empty() && s != "unknown"),
        "git_sha must be a real sha or null, never a placeholder: {sha}"
    );

    // /health stays plain `ok` — deployment health checks depend on it.
    let (status, body) = request(port, "GET", "/health", None).await;
    assert!(status.contains("200"), "{status}");
    assert_eq!(body, "ok");
}
