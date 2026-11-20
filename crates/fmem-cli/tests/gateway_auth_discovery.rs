//! `fmem remote add <gateway>` against a stub platform gateway.
//!
//! The credential is stored with `fmem auth login`, the remote is added, and the
//! command contacts `GET /v1/memory-servers` on the gateway — here a loopback
//! listener that answers one canned response. No test in this file reaches the
//! network: every request is served by the stub this file binds.
//!
//! What these pin, and why each is a refusal rather than a nicety:
//!
//! - A 401 must exit non-zero saying authentication failed. An empty list is what
//!   a refusal reads as otherwise, and it sends the operator to look at their
//!   account instead of their credential.
//! - A 403 must read differently from a 401. The credential is valid; the caller
//!   kind is not accepted here, and re-authenticating will not change that.
//! - A body that is not a catalog must be an error, not zero servers.
//! - The token travels in the `Authorization` header and nowhere else — not in
//!   the request line, not in the URL, not in any output.
//!
//! Correctness: Correct when each gateway refusal is reported as itself, exits
//! non-zero, and leaves the credential out of every byte the process prints or
//! puts on the wire outside the Authorization header.
//! Last revised: 2026-10-14
//! Last changed: Added the stub-gateway discovery flow.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::mpsc;

use tempfile::TempDir;

/// A token distinctive enough that any leak into output is unmissable.
const TOKEN: &str = "secret-token-must-not-leak";

/// A catalog body shaped field-for-field like the gateway's `MemoryServerView`.
const CATALOG: &str = r#"[{
  "account_id": "11111111-1111-4111-8111-111111111111",
  "device_id": "22222222-2222-4222-8222-222222222222",
  "fingerprint": "a8b5d7b0",
  "label": "studio",
  "last_seen_at": "2026-10-14T00:00:00Z",
  "control_authorization": "discovery_only"
}]"#;

/// Serve exactly one request with `status`, returning the origin and the raw
/// request the client sent.
fn stub_gateway(
    status: u16,
    reason: &'static str,
    body: &'static str,
) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let addr = listener.local_addr().expect("local addr");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut buffer = [0u8; 8192];
        let read = stream.read(&mut buffer).unwrap_or(0);
        let request = String::from_utf8_lossy(&buffer[..read]).to_string();
        let _ = tx.send(request);
        let response = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    });
    (format!("http://{addr}"), rx)
}

fn fmem(home: &TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fmem"))
        .env("FERROSA_HOME", home.path())
        .args(args)
        .output()
        .expect("run fmem CLI")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).to_string()
}

/// Store a credential for `origin`, asserting the login itself never echoes it.
fn login(home: &TempDir, origin: &str) {
    let output = fmem(home, &["auth", "login", "--host", origin, "--token", TOKEN]);
    assert!(
        output.status.success(),
        "auth login must succeed: {}",
        text(&output.stderr)
    );
    assert!(
        !text(&output.stdout).contains(TOKEN) && !text(&output.stderr).contains(TOKEN),
        "auth login must not print the token back"
    );
}

/// The request line and URL carry no credential; the header does.
fn assert_token_only_in_the_header(raw: &str) {
    let request_line = raw.lines().next().unwrap_or_default();
    assert!(
        !request_line.contains(TOKEN),
        "the credential must not be in the request line: {request_line}"
    );
    let lower = raw.to_lowercase();
    assert!(
        !lower.contains(&format!("/v1/memory-servers?{TOKEN}"))
            && !lower.contains(&format!("token={TOKEN}")),
        "the credential must not be in a query string: {request_line}"
    );
    assert!(
        lower.contains(&format!("authorization: bearer {}", TOKEN.to_lowercase())),
        "the credential must travel in the Authorization header: {request_line}"
    );
}

/// I1: a 401 is an authentication failure with a non-zero exit, never an empty
/// server list.
#[test]
fn a_401_is_an_authentication_failure_not_an_empty_list() {
    let home = TempDir::new().expect("temporary Ferrosa home");
    let (origin, request) = stub_gateway(401, "Unauthorized", r#"{"error":"unauthorized"}"#);
    login(&home, &origin);

    let added = fmem(&home, &["remote", "add", &origin]);
    let stdout = text(&added.stdout);
    let stderr = text(&added.stderr);

    assert!(
        !added.status.success(),
        "a 401 must exit non-zero; stdout={stdout} stderr={stderr}"
    );
    // "HTTP 401", not "401": the stub's random port is in the message too.
    assert!(
        stderr.contains("HTTP 401"),
        "the failure must name the status it got: {stderr}"
    );
    assert!(
        stderr.to_lowercase().contains("authentication failed"),
        "a 401 must be reported as an authentication failure: {stderr}"
    );
    assert!(
        !stdout.contains("No memory servers are available"),
        "a refusal must never render as an empty list: {stdout}"
    );

    // I3: the credential is in the header, and in nothing the process printed.
    let raw = request.recv().expect("the gateway saw a request");
    assert_token_only_in_the_header(&raw);
    assert!(
        !stdout.contains(TOKEN) && !stderr.contains(TOKEN),
        "the token must not appear in output; stdout={stdout} stderr={stderr}"
    );
}

/// I2: a 403 says the credential KIND is not permitted here, and reads
/// differently from a 401 so re-authenticating is not attempted against a wall.
#[test]
fn a_403_reads_differently_from_a_401() {
    let home = TempDir::new().expect("temporary Ferrosa home");
    let (origin, _request) = stub_gateway(403, "Forbidden", r#"{"error":"forbidden"}"#);
    login(&home, &origin);

    let added = fmem(&home, &["remote", "add", &origin]);
    let stdout = text(&added.stdout);
    let stderr = text(&added.stderr);

    assert!(
        !added.status.success(),
        "a 403 must exit non-zero; stdout={stdout} stderr={stderr}"
    );
    // "HTTP 40x", not the bare digits: the stub's random port is in the
    // message too, and port 60401 once read as a 401 here.
    assert!(
        stderr.contains("HTTP 403"),
        "the failure must name the status it got: {stderr}"
    );
    assert!(
        !stderr.contains("HTTP 401"),
        "a 403 must not be reported as the 401 it is not: {stderr}"
    );
    assert!(
        !stderr.to_lowercase().contains("authentication failed"),
        "a 403 is not a bad credential and must not say so: {stderr}"
    );
    assert!(
        !stdout.contains("No memory servers are available"),
        "a refusal must never render as an empty list: {stdout}"
    );
}

/// I5: a non-JSON body is an error, not zero servers.
#[test]
fn a_non_json_body_is_an_error_not_an_empty_list() {
    let home = TempDir::new().expect("temporary Ferrosa home");
    let (origin, _request) = stub_gateway(200, "OK", "<html>gateway maintenance</html>");
    login(&home, &origin);

    let added = fmem(&home, &["remote", "add", &origin]);
    let stdout = text(&added.stdout);
    let stderr = text(&added.stderr);

    assert!(
        !added.status.success(),
        "an unparseable body must exit non-zero; stdout={stdout} stderr={stderr}"
    );
    assert!(
        stderr.contains("catalog"),
        "the failure must say the body was not a catalog: {stderr}"
    );
    assert!(
        !stdout.contains("No memory servers are available"),
        "an unparseable body must never render as an empty list: {stdout}"
    );
}

/// The happy path, so the refusals above are refusals and not a command that
/// simply always fails: a valid catalog is printed by the gateway's field names.
#[test]
fn a_catalog_is_printed_by_the_gateways_field_names() {
    let home = TempDir::new().expect("temporary Ferrosa home");
    let (origin, request) = stub_gateway(200, "OK", CATALOG);
    login(&home, &origin);

    let added = fmem(&home, &["remote", "add", &origin]);
    let stdout = text(&added.stdout);
    let stderr = text(&added.stderr);

    assert!(
        added.status.success(),
        "a valid catalog is a success: stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("studio") && stdout.contains("a8b5d7b0"),
        "the label and fingerprint from the wire must be shown: {stdout}"
    );
    assert!(
        stdout.contains("discovery_only"),
        "the discovery-only authorization must be shown: {stdout}"
    );
    assert!(
        !stdout.contains(TOKEN) && !stderr.contains(TOKEN),
        "the token must not appear in output"
    );

    let raw = request.recv().expect("the gateway saw a request");
    assert_token_only_in_the_header(&raw);
    assert!(
        raw.contains("GET /v1/memory-servers"),
        "discovery is a GET of the published path: {raw}"
    );
}
