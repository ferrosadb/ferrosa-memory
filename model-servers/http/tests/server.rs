//! The shell around a fake model, over real loopback connections.
mod support;

use model_http::{Config, Server};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use support::{Running, refused};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const TOKEN: &str = "0123456789abcdef";

fn token_file() -> tempfile::NamedTempFile {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), TOKEN).unwrap();
    let private = std::fs::Permissions::from_mode(0o600);
    std::fs::set_permissions(file.path(), private).unwrap();
    file
}

#[tokio::test]
async fn answers_and_reports_its_identity() {
    let server = Running::ready(4, None).await;
    let reply = server.ask("hello").await;
    assert_eq!(reply.status(), 200);
    assert_eq!(reply.headers()["content-type"], "application/json");
    let body: Value = reply.json().await.unwrap();
    assert_eq!(body, json!({"text": "hello", "calls": 1}));
    let health = server.client.get(server.path("/healthz")).send().await;
    let health: Value = health.unwrap().json().await.unwrap();
    let expected = json!({"status": "ready", "model": "fake", "backend": "cpu", "revision": "abc"});
    assert_eq!(health, expected);
    server.stop().await.unwrap();
}

#[tokio::test]
async fn other_addresses_need_a_token() {
    for listen in ["0.0.0.0:0", "[::]:0", "192.0.2.1:0"] {
        let config = Config {
            listen: listen.parse().unwrap(),
            token: None,
            queue: 1,
        };
        let error = Server::bind(config).await.err().expect("refused");
        assert!(error.to_string().contains("--token-file"), "{error}");
    }
}

#[tokio::test]
async fn a_token_is_needed_for_answers_and_not_for_health() {
    let file = token_file();
    let server = Running::ready(4, Some(file.path())).await;
    let body = json!({"text": "hello"});
    let none = server.post(body.clone()).send().await.unwrap();
    assert_eq!(none.headers()["www-authenticate"], "Bearer");
    refused(none, 401, "unauthorized").await;
    let wrong = server.post(body.clone()).bearer_auth("0123456789abcdeX");
    let message = refused(wrong.send().await.unwrap(), 401, "unauthorized").await;
    assert!(!message.contains(TOKEN));
    // A reverse proxy passes on the name it was asked for.
    let right = server
        .post(body)
        .bearer_auth(TOKEN)
        .header("host", "models.example");
    assert_eq!(right.send().await.unwrap().status(), 200);
    let health = server.client.get(server.path("/healthz"));
    let health = health.header("host", "models.example").send().await;
    assert_eq!(health.unwrap().status(), 200);
    server.stop().await.unwrap();
}

/// Send these bytes and no more, and return all of the reply.
async fn raw(server: &Running, bytes: &str) -> String {
    let address = server.url.strip_prefix("http://").unwrap();
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(bytes.as_bytes()).await.unwrap();
    stream.shutdown().await.unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await.unwrap();
    reply
}

#[tokio::test]
async fn callers_that_never_read_leave_room_for_others() {
    let file = token_file();
    let server = Running::ready(1, Some(file.path())).await;
    let address = server.url.strip_prefix("http://").unwrap();
    let questions = "GET /healthz HTTP/1.1\r\n\r\n".repeat(20);
    let mut deaf = Vec::new();
    // More than may be open at once.
    for _ in 0..70 {
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(questions.as_bytes()).await.unwrap();
        stream.readable().await.unwrap(); // It has an answer, and leaves it there.
        deaf.push(stream);
    }
    // Not the client of the server, which could have a connection already.
    let request = reqwest::Client::new().post(server.path("/v1/fake"));
    let request = request.bearer_auth(TOKEN).json(&json!({"text": "hello"}));
    assert_eq!(request.send().await.unwrap().status(), 200);
    server.stop().await.unwrap();
}

#[tokio::test]
async fn malformed_and_oversized_requests_never_reach_the_model() {
    let server = Running::ready(4, None).await;
    let long = refused(server.ask(&"x".repeat(101)).await, 413, "too_large").await;
    assert!(long.contains("100 bytes"), "{long}");
    let body = refused(server.ask(&"x".repeat(300)).await, 413, "too_large").await;
    assert!(body.contains("256 bytes"), "{body}");
    let other = server.post(json!({"model": "other", "text": "x"}));
    let other = refused(other.send().await.unwrap(), 404, "model_not_found").await;
    assert!(other.contains("fake"), "{other}");
    let missing = server.post(json!({"model": "fake"})).send().await.unwrap();
    let missing = refused(missing, 400, "invalid_request").await;
    assert!(missing.contains("text"), "{missing}");

    let url = server.path("/v1/fake");
    // A name that leads to this machine, as a web page could arrange it.
    let renamed = server
        .post(json!({"text": "x"}))
        .header("host", "a.example");
    refused(renamed.send().await.unwrap(), 403, "host_not_allowed").await;
    let health = server.client.get(server.path("/healthz"));
    let renamed = health.header("host", "a.example").send().await.unwrap();
    refused(renamed, 403, "host_not_allowed").await;
    let head = "POST /v1/fake HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\
        content-type: application/json\r\n";
    for (rest, status) in [
        ("transfer-encoding: chunked\r\n\r\nno length\r\n", "400"),
        ("transfer-encoding: chunked\r\n\r\nfff\r\n{", "400"),
        ("content-length: 9\r\n\r\n{", "400"),
    ] {
        let reply = raw(&server, &format!("{head}{rest}")).await;
        assert!(
            reply.starts_with(&format!("HTTP/1.1 {status}")),
            "{rest}: {reply}"
        );
    }
    let form = server.client.post(&url).body(r#"{"text":"x"}"#).send();
    refused(form.await.unwrap(), 415, "unsupported_media_type").await;
    let get = server.client.get(&url).send().await.unwrap();
    refused(get, 405, "method_not_allowed").await;
    let elsewhere = server.client.get(server.path("/v1/other")).send().await;
    refused(elsewhere.unwrap(), 404, "not_found").await;

    let first: Value = server.ask("hello").await.json().await.unwrap();
    assert_eq!(first["calls"], 1);
    server.stop().await.unwrap();
}

#[tokio::test]
async fn requests_are_refused_while_the_model_loads() {
    let server = Running::loading(4, None).await;
    refused(server.ask("hello").await, 503, "loading").await;
    let health = server.client.get(server.path("/healthz")).send().await;
    let health = health.unwrap();
    assert_eq!(health.status(), 503);
    let health: Value = health.json().await.unwrap();
    assert_eq!(health["status"], "loading");
    assert_eq!(health["revision"], Value::Null);
    server.finish_loading().await;
    assert_eq!(server.ask("hello").await.status(), 200);
    server.stop().await.unwrap();
}

#[tokio::test]
async fn a_load_failure_stops_the_server() {
    let server = Running::loading(4, None).await;
    let cause = anyhow::anyhow!("weights.bin is damaged");
    server.load.send(Err(cause)).unwrap();
    let error = server.server.await.unwrap().unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        "loading the model fake: weights.bin is damaged"
    );
}

/// Block the model, then fill its queue of one. Returns the running request
/// and the waiting one. Of two more requests one must be turned away, and that
/// refusal shows the other is in the queue.
async fn fill(server: &mut Running) -> [tokio::task::JoinHandle<reqwest::Response>; 2] {
    let running = server.spawn("wait");
    assert_eq!(server.started.recv().await, Some("wait"));
    let mut one = server.spawn("one");
    let mut two = server.spawn("two");
    let (full, waiting) = tokio::select! {
        full = &mut one => (full, two),
        full = &mut two => (full, one),
    };
    refused(full.unwrap(), 503, "queue_full").await;
    [running, waiting]
}

#[tokio::test]
async fn a_full_queue_is_refused_and_the_rest_is_answered() {
    let mut server = Running::ready(1, None).await;
    let requests = fill(&mut server).await;
    server.wait.send(()).unwrap();
    for request in requests {
        assert_eq!(request.await.unwrap().status(), 200);
    }
    server.stop().await.unwrap();
}

#[tokio::test]
async fn model_errors_are_errors_and_the_model_stays() {
    let server = Running::ready(4, None).await;
    let message = refused(server.ask("fail now").await, 500, "model_error").await;
    assert_eq!(message, "fake outage: fail now");
    refused(server.ask("invalid").await, 400, "invalid_request").await;
    let next: Value = server.ask("hello").await.json().await.unwrap();
    assert_eq!(next["calls"], 3, "the same model answered");
    server.stop().await.unwrap();
}

#[tokio::test]
async fn a_panic_is_an_error_and_the_model_is_loaded_again() {
    let mut server = Running::ready(4, None).await;
    assert_eq!(server.ask("hello").await.status(), 200);
    refused(server.ask("panic").await, 500, "panic").await;
    assert_eq!(server.started.recv().await, Some("load"));
    refused(server.ask("hello").await, 503, "loading").await;
    server.finish_loading().await;
    let next: Value = server.ask("hello").await.json().await.unwrap();
    assert_eq!(next["calls"], 1, "a fresh model answered");
    server.stop().await.unwrap();
}

#[tokio::test]
async fn stopping_finishes_the_running_request_and_refuses_the_waiting_one() {
    let mut server = Running::ready(1, None).await;
    let [running, waiting] = fill(&mut server).await;
    server.stop.take().unwrap().send(()).unwrap();
    server.until("stopping").await;
    server.wait.send(()).unwrap();
    assert_eq!(running.await.unwrap().status(), 200);
    refused(waiting.await.unwrap(), 503, "stopping").await;
    server.server.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_stop_does_not_wait_for_a_body() {
    let server = Running::ready(1, None).await;
    let address = server.url.strip_prefix("http://").unwrap();
    let mut half = TcpStream::connect(address).await.unwrap();
    // The server says "continue" when it waits for the body.
    let head = "POST /v1/fake HTTP/1.1\r\nhost: localhost\r\nexpect: 100-continue\r\n\
        content-type: application/json\r\ncontent-length: 9\r\n\r\n";
    half.write_all(head.as_bytes()).await.unwrap();
    let mut go_on = [0; 25];
    half.read_exact(&mut go_on).await.unwrap();
    assert_eq!(&go_on, b"HTTP/1.1 100 Continue\r\n\r\n");
    server.stop().await.unwrap();
    let mut reply = String::new();
    half.read_to_string(&mut reply).await.unwrap();
    assert!(reply.starts_with("HTTP/1.1 503"), "{reply}");
}
