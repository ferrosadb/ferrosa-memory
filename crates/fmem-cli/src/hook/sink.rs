//! The MCP-backed [`Sink`]: what a hook writes when a server is reachable.
//!
//! The store owns the transaction, so this side sends one request per commit and reads
//! the count back. Two rules shape it:
//!
//! - **A refusal is not a result.** `call_tool` already turns a tool's `isError` into an
//!   `Err`, so a refused ingest degrades to "commit failed" rather than to a silent
//!   zero-rows success.
//! - **A failed commit must not look like an empty one.** The runner distinguishes them
//!   (`wrote` vs a warning), and that distinction is what decides whether the cursor
//!   advances. Returning `Ok(0)` on a transport error would advance the cursor over a
//!   chunk that was never stored.
//!
//! The wire shape here is deliberately minimal: a turn and its artifacts as one
//! `ingest` call with a `turns` payload. When the server grows a dedicated artifact
//! tool, only [`McpSink::commit`] changes.

use super::entity::Commit;
use super::recall::{RecallRequest, RecallSettings, Recalled};
use super::run::Sink;
use crate::mcp::McpClient;

/// A sink that posts to a memory server over MCP.
pub struct McpSink {
    client: McpClient,
    /// The tenant, when one is configured (`FERROSA_MEMORY_TENANT_ID`).
    tenant: Option<String>,
    /// What `prompt-submit` recalls, and its deadline.
    recall: RecallSettings,
}

impl McpSink {
    /// A sink for `client`, naming `tenant` (`FERROSA_MEMORY_TENANT_ID`) on every
    /// request and recording it with every turn.
    ///
    /// # Errors
    ///
    /// `tenant` is not a UUID, or the client already names a different tenant
    /// (the default server's enrollment). Either way nothing would reach the
    /// tenant that was configured, so nothing is sent at all.
    pub fn new(client: McpClient, tenant: Option<String>) -> Result<Self, String> {
        let client = match &tenant {
            Some(raw) => {
                let id = uuid::Uuid::parse_str(raw)
                    .map_err(|_| format!("the configured tenant {raw:?} is not a UUID"))?;
                client.with_tenant(id)?
            }
            None => client,
        };
        Ok(Self {
            client,
            tenant,
            recall: RecallSettings::default(),
        })
    }

    /// The same, recalling with `settings`.
    #[must_use]
    pub fn with_recall(mut self, settings: RecallSettings) -> Self {
        self.recall = settings;
        self
    }

    /// The session-start handshake: register the session and its workspace, so the
    /// artifact rows that follow have a session to belong to (§5.1's `configure`).
    pub async fn configure(
        &self,
        session_id: uuid::Uuid,
        harness: &str,
        cwd: &str,
        native_session_id: &str,
    ) -> Result<(), String> {
        let arguments = super::recall::session_start_arguments(
            session_id,
            harness,
            cwd,
            native_session_id,
            self.tenant.as_deref(),
        );
        self.client
            .call_tool("configure", arguments)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

/// A runtime for one blocking call: a hook runs on its own thread with no reactor.
fn block_on<F: std::future::Future>(future: F) -> Result<F::Output, String> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("no runtime: {error}"))?
        .block_on(future))
}

impl Sink for McpSink {
    fn context(&mut self, request: &RecallRequest) -> Result<Recalled, String> {
        let tenant = self.tenant.as_deref();
        block_on(super::recall::recall(
            &self.client,
            request,
            &self.recall,
            tenant,
        ))?
    }

    fn session_start(&mut self, request: &RecallRequest) -> Result<(), String> {
        // The same deadline as recall: a session start must not stall the harness
        // waiting on a slow memory either.
        let deadline = self.recall.deadline;
        let registration = self.configure(
            request.session_id,
            &request.harness,
            &request.cwd,
            &request.native_session_id,
        );
        block_on(async {
            tokio::time::timeout(deadline, registration)
                .await
                .map_err(|_| format!("configure took longer than {} ms", deadline.as_millis()))?
        })?
    }

    fn commit(&mut self, commit: &Commit) -> Result<usize, String> {
        let mut body = serde_json::json!({ "turn": commit.turn, "artifacts": commit.artifacts });
        if let (Some(tenant), Some(object)) = (&self.tenant, body.as_object_mut()) {
            // Routed by the `Fmem-Tenant` header the client sends; recorded here so
            // the stored turn says which tenant it was written for.
            object.insert("tenant_id".into(), serde_json::json!(tenant));
        }
        // The call is synchronous from the sink's point of view because a hook runs on
        // its own thread with no reactor of its own; `block_on` is what turns the MCP
        // client's async surface into the one call this budget allows.
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("no runtime: {error}"))?
            .block_on(self.client.call_tool(
                "ingest",
                serde_json::json!({
                    "content": body.to_string(),
                    "entity_type": "conversation",
                    "entity_name": format!("turn:{}", commit.turn.turn_id),
                    "properties": { "fmem_hook": body },
                }),
            ))
            .map_err(|error| error.to_string())?;

        // The count the store actually kept. A server that reports none is treated as
        // having taken everything it was sent: the artifacts it dropped are the ones a
        // re-read will offer again, and the derived id makes that a no-op.
        Ok(result
            .get("artifacts_stored")
            .and_then(serde_json::Value::as_u64)
            .map_or(commit.artifacts.len(), |n| n as usize))
    }

    fn notify(&mut self, commit: &Commit) -> Result<(), String> {
        let summary = super::entity::preview(commit);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("no runtime: {error}"))?
            .block_on(self.client.call_tool(
                "ingest",
                serde_json::json!({
                    "content": format!(
                        "{} (turn {}, {})",
                        summary.text,
                        commit.turn.turn_id,
                        summary.lead.id()
                    ),
                    "entity_type": "event",
                    "entity_name": format!("notify:{}", commit.turn.turn_id),
                }),
            ))
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hook::entity::{Artifact, Provenance, Turn};
    use crate::hook::vocab::{ArtifactState, Confidence, Harness, Kind, Outcome, Source};

    fn commit() -> Commit {
        Commit {
            turn: Turn::ended(
                "18e6:3",
                uuid::Uuid::nil(),
                Harness::AlterZero,
                Outcome::Completed,
                "2026-11-09T18:04:11Z",
                false,
            ),
            artifacts: vec![Artifact {
                artifact_id: uuid::Uuid::nil(),
                kind: Kind::DecisionNeeded,
                title: "ship it".into(),
                body: String::new(),
                uri: None,
                session_id: uuid::Uuid::nil(),
                turn_id: "18e6:3".into(),
                harness: Harness::AlterZero,
                source: Source::Deterministic,
                confidence: Confidence::Stated,
                state: ArtifactState::Open,
                provenance: Provenance {
                    cwd: "/w".into(),
                    git_branch: None,
                    git_sha: None,
                    transcript: None,
                    evidence: "transcript".into(),
                },
                backfilled: false,
                created_at: "2026-11-09T18:04:11Z".into(),
                model: None,
                caps_hit: vec![],
                source_anchor: "18e6:3#0".into(),
            }],
            caps: vec![],
        }
    }

    const TENANT: &str = "9a5f8fbf-d842-4d30-8ea5-1aa931e618a8";

    /// A one-request MCP server: answers `tools/call` with `answer` as its text
    /// content, and returns the raw request it received.
    fn one_request_server(answer: &str) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let url = format!("http://{}/mcp", listener.local_addr().expect("addr"));
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {"content": [{"type": "text", "text": answer}]},
        })
        .to_string();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .expect("timeout");
            let mut request = Vec::new();
            let mut chunk = [0_u8; 4096];
            // Headers, then exactly Content-Length bytes of body.
            loop {
                let n = stream.read(&mut chunk).expect("read");
                assert!(n > 0, "the client closed before sending a request");
                request.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&request);
                if let Some(end) = text.find("\r\n\r\n") {
                    let length = text[..end]
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).expect("reply");
            String::from_utf8_lossy(&request).into_owned()
        });
        (url, handle)
    }

    #[test]
    fn a_turn_commit_carries_the_configured_tenant() {
        let (url, server) = one_request_server(r#"{"artifacts_stored": 1}"#);
        let mut sink = McpSink::new(
            crate::mcp::McpClient::new(url, None),
            Some(TENANT.to_owned()),
        )
        .expect("sink");
        assert_eq!(sink.commit(&commit()), Ok(1));
        let request = server.join().expect("server");
        let lower = request.to_ascii_lowercase();
        assert!(
            lower.contains(&format!("fmem-tenant: {TENANT}")),
            "the tenant routes the request: {request}"
        );
        let body: serde_json::Value =
            serde_json::from_str(request.split("\r\n\r\n").nth(1).expect("body")).expect("json");
        assert_eq!(
            body["params"]["arguments"]["properties"]["fmem_hook"]["tenant_id"], TENANT,
            "the tenant is recorded with the turn"
        );
    }

    #[test]
    fn with_no_tenant_configured_a_commit_names_none() {
        let (url, server) = one_request_server(r#"{"artifacts_stored": 1}"#);
        let mut sink = McpSink::new(crate::mcp::McpClient::new(url, None), None).expect("sink");
        assert_eq!(sink.commit(&commit()), Ok(1));
        let request = server.join().expect("server").to_ascii_lowercase();
        assert!(!request.contains("fmem-tenant"), "{request}");
        assert!(!request.contains("tenant_id"), "{request}");
    }

    #[test]
    fn a_configured_tenant_the_server_choice_contradicts_is_refused() {
        // The default server already names tenant A; the hook is configured for B.
        let other = "00000000-0000-4000-8000-000000000001";
        let client = crate::mcp::McpClient::new("http://127.0.0.1:1/mcp".into(), None)
            .with_tenant(other.parse().expect("uuid"))
            .expect("first tenant");
        let refused = crate::hook::sink_for(
            false,
            Ok(client),
            Some(TENANT.to_owned()),
            RecallSettings::default(),
        );
        let error = refused.err().expect("two tenants must not become a sink");
        assert!(error.contains(TENANT) && error.contains(other), "{error}");
    }

    /// A transport that never answers: the commit must be an `Err`, not a zero-count
    /// success, or the runner would advance the cursor over an unstored chunk.
    #[test]
    fn an_unreachable_server_is_an_error_and_never_a_zero_count() {
        // `127.0.0.1:1` refuses the connection immediately, so this is a few
        // milliseconds rather than a timeout.
        let mut sink = McpSink::new(
            crate::mcp::McpClient::new("http://127.0.0.1:1/mcp".into(), None),
            None,
        )
        .expect("sink");
        let result = sink.commit(&commit());
        assert!(result.is_err(), "a dead transport must not report success");
    }

    fn request() -> RecallRequest {
        RecallRequest {
            prompt: "what did we decide about the pump?".into(),
            cwd: "/w".into(),
            session_id: uuid::Uuid::nil(),
            native_session_id: "s".into(),
            harness: "claude-code".into(),
        }
    }

    /// A server that accepts the connection and never answers: the prompt must cost
    /// the deadline, not the client's 60 s request timeout.
    #[test]
    fn a_memory_that_never_answers_costs_the_deadline_and_injects_nothing() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let port = listener.local_addr().expect("addr").port();
        let settings = RecallSettings {
            deadline: std::time::Duration::from_millis(300),
            ..RecallSettings::default()
        };
        let mut sink = McpSink::new(
            crate::mcp::McpClient::new(format!("http://127.0.0.1:{port}/mcp"), None),
            None,
        )
        .expect("sink")
        .with_recall(settings);
        let started = std::time::Instant::now();
        let error = sink.context(&request()).expect_err("past the deadline");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert!(error.contains("300 ms"), "{error}");
        let error = sink
            .session_start(&request())
            .expect_err("configure past the deadline");
        assert!(error.contains("300 ms"), "{error}");
        drop(listener);
    }

    #[test]
    fn an_unreachable_memory_is_reported_per_call_and_injects_nothing() {
        let mut sink = McpSink::new(
            crate::mcp::McpClient::new("http://127.0.0.1:1/mcp".into(), None),
            None,
        )
        .expect("sink");
        let recalled = sink
            .context(&request())
            .expect("refused fast, inside the deadline");
        assert!(recalled.context.is_empty());
        assert!(
            recalled
                .failures
                .iter()
                .any(|f| f.starts_with("check_intentions failed")),
            "{:?}",
            recalled.failures
        );
    }

    #[test]
    fn a_notify_on_an_unreachable_server_is_an_error_too() {
        let mut sink = McpSink::new(
            crate::mcp::McpClient::new("http://127.0.0.1:1/mcp".into(), None),
            None,
        )
        .expect("sink");
        assert!(sink.notify(&commit()).is_err());
    }
}
