//! The broker against a conformance fixture registrant (harness-plugins D2).
//!
//! The fixture is test-only and never shipped. It is a well-behaved provider
//! built on the public registrant API, plus "rogue" providers that speak the
//! raw wire to do what a well-behaved one never would: register under another
//! name, answer a call twice, die mid-call, send an oversized frame, or never
//! register at all. Each case names the row of
//! `specs/harness-plugins/broker/fmea.md` it holds down.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ed25519_dalek::{Signer, SigningKey};
use ferrosa_memory_broker::wire::{
    self, CallerInfo, MAX_ARGUMENT_BYTES, MAX_FRAME_BYTES, Message, Outcome, PROTOCOL_VERSION,
    Registration, ToolDescriptor,
};
use ferrosa_memory_broker::{
    Broker, BrokerConfig, BrokerError, Caller, Handler, ProviderSpec, Serving, serve, socket,
};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;

struct Fixture {
    prefix: tempfile::TempDir,
    key: SigningKey,
    calls: Arc<AtomicUsize>,
    callers: Arc<std::sync::Mutex<Vec<CallerInfo>>>,
}

impl Fixture {
    fn new() -> Self {
        // sun_path is 104 bytes on macOS; the default temp dir can be long.
        let prefix = tempfile::Builder::new()
            .prefix("bk")
            .tempdir_in("/tmp")
            .expect("tempdir");
        Self {
            prefix,
            key: SigningKey::from_bytes(&[42; 32]),
            calls: Arc::default(),
            callers: Arc::default(),
        }
    }

    fn dir(&self) -> PathBuf {
        socket::providers_dir(self.prefix.path())
    }

    fn config(&self) -> BrokerConfig {
        BrokerConfig {
            handshake_timeout: Duration::from_millis(300),
            reconnect_interval: Duration::ZERO,
            ..BrokerConfig::for_prefix(self.prefix.path())
        }
    }

    fn broker(&self) -> Arc<Broker> {
        Broker::new(self.config())
    }

    /// Enrol `key` as `listener` offering `may_offer`; local callers hold
    /// `local`; harness `codex` additionally holds `operate`.
    fn policy(&self, key: &SigningKey, may_offer: &str, local: &str) {
        let text = format!(
            "[[provider]]\nid = \"listener\"\npublic_key = \"{}\"\nmay_offer = [{may_offer}]\n\n\
             [callers]\nlocal = [{local}]\n\n[callers.harness.codex]\ngrants = [\"operate\"]\n",
            wire::b64_encode(key.verifying_key().as_bytes())
        );
        self.write_policy(&text);
    }

    fn write_policy(&self, text: &str) {
        let path = socket::policy_path(self.prefix.path());
        std::fs::create_dir_all(path.parent().expect("config")).expect("config dir");
        std::fs::write(&path, text).expect("policy");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    }

    fn handler(&self) -> Handler {
        let calls = Arc::clone(&self.calls);
        let callers = Arc::clone(&self.callers);
        Arc::new(move |tool, arguments, caller| {
            calls.fetch_add(1, Ordering::SeqCst);
            callers.lock().expect("callers").push(caller);
            Box::pin(async move {
                match tool.as_str() {
                    "status" => Ok(json!({"ok": true, "echo": arguments})),
                    "hang" => {
                        tokio::time::sleep(Duration::from_secs(3600)).await;
                        Ok(Value::Null)
                    }
                    _ => Err(format!("no tool {tool}")),
                }
            })
        })
    }

    async fn serve(&self, tools: Vec<ToolDescriptor>) -> Serving {
        serve(
            &self.dir(),
            ProviderSpec {
                id: "listener".into(),
                key: self.key.clone(),
                tools,
                handler: self.handler(),
            },
        )
        .await
        .expect("serving")
    }
}

fn tool(name: &str, grant: &str, timeout_ms: Option<u64>) -> ToolDescriptor {
    ToolDescriptor {
        name: name.into(),
        description: format!("the {name} tool"),
        input_schema: json!({"type": "object"}),
        grant: grant.into(),
        timeout_ms,
    }
}

fn local() -> Caller {
    Caller::Local {
        harness_id: Some("claude-code".into()),
    }
}

fn names(tools: &[ferrosa_memory_broker::BrokeredTool]) -> Vec<String> {
    tools.iter().map(|tool| tool.name.clone()).collect()
}

/// Wait for a provider's most recent refusal, bounded.
async fn refusal_of(serving: &Serving) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(reason) = serving.refusal() {
            return reason;
        }
        assert!(
            Instant::now() < deadline,
            "the provider was never told it was refused"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A rogue provider: bind `listener.sock`, accept ONE broker, and hand the
/// stream to `behave`.
async fn rogue<F, Fut>(fixture: &Fixture, behave: F) -> tokio::task::JoinHandle<()>
where
    F: FnOnce(UnixStream, SigningKey) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    let (listener, _) = socket::bind_provider(&fixture.dir(), "listener")
        .await
        .expect("rogue bound");
    let key = fixture.key.clone();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accepted");
        behave(stream, key).await;
    })
}

/// The handshake a well-behaved provider does, by hand, registering as
/// `claimed` with `tools`. Returns whether the broker accepted.
async fn register_raw(
    stream: &mut UnixStream,
    key: &SigningKey,
    claimed: &str,
    tools: Vec<ToolDescriptor>,
) -> bool {
    let Message::Hello { challenge, .. } = wire::read_message(stream).await.expect("hello") else {
        panic!("expected hello");
    };
    let challenge = wire::b64_decode(&challenge).expect("challenge");
    let registration = serde_json::to_string(&Registration {
        provider: claimed.into(),
        tools,
    })
    .expect("registration");
    let signature = key.sign(&wire::signed_bytes(&challenge, &registration));
    let message = Message::Register {
        protocol: PROTOCOL_VERSION,
        provider: claimed.into(),
        registration,
        signature: wire::b64_encode(&signature.to_bytes()),
    };
    wire::write_message(stream, &message)
        .await
        .expect("register");
    matches!(
        wire::read_message(stream).await.expect("answer"),
        Message::Accepted { .. }
    )
}

async fn next_call(stream: &mut UnixStream) -> u64 {
    match wire::read_message(stream).await.expect("call") {
        Message::Call { id, .. } => id,
        other => panic!("expected a call, got {other:?}"),
    }
}

fn answer(id: u64) -> Message {
    Message::Result {
        id,
        outcome: Outcome::Ok {
            value: json!({"id": id}),
        },
    }
}

// ---- registration -------------------------------------------------------

/// F9 (positive half): admitted, listed, called, and the provider is told who
/// asked.
#[tokio::test]
async fn an_enrolled_provider_is_listed_and_its_calls_are_forwarded() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\"", "\"observe\"");
    let _serving = fixture.serve(vec![tool("status", "observe", None)]).await;
    let broker = fixture.broker();

    let tools = broker.tools(&local()).await;
    assert_eq!(names(&tools), ["listener_status"]);
    assert_eq!(tools[0].to_mcp()["inputSchema"], json!({"type": "object"}));

    let value = broker
        .call(&local(), "listener_status", json!({"q": 1}))
        .await
        .expect("brokered")
        .expect("answered");
    assert_eq!(value, json!({"ok": true, "echo": {"q": 1}}));
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    let seen = fixture.callers.lock().expect("callers").clone();
    assert_eq!(
        seen,
        [CallerInfo {
            kind: "local".into(),
            harness_id: Some("claude-code".into()),
        }]
    );
}

/// F6: the peer check. CI cannot start another user's process, so the
/// broker is told to expect another uid; the real peer then fails the check.
#[tokio::test]
async fn a_provider_of_another_uid_is_refused() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\"", "\"observe\"");
    let serving = fixture.serve(vec![tool("status", "observe", None)]).await;
    let broker = Broker::new(BrokerConfig {
        peer_uid: socket::effective_uid().wrapping_add(1),
        ..fixture.config()
    });
    assert!(broker.tools(&local()).await.is_empty());
    let reason = refusal_of(&serving).await;
    assert!(reason.contains("runs as uid"), "{reason}");
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 0);
}

/// F7: a provider whose signature does not verify against the enrolled key.
#[tokio::test]
async fn a_provider_with_the_wrong_key_is_refused() {
    let fixture = Fixture::new();
    fixture.policy(
        &SigningKey::from_bytes(&[7; 32]),
        "\"observe\"",
        "\"observe\"",
    );
    let serving = fixture.serve(vec![tool("status", "observe", None)]).await;
    assert!(fixture.broker().tools(&local()).await.is_empty());
    let reason = refusal_of(&serving).await;
    assert!(reason.contains("does not verify"), "{reason}");
}

/// F7: a provider the policy does not name, and a missing policy file.
#[tokio::test]
async fn an_unlisted_provider_is_refused() {
    let fixture = Fixture::new();
    let serving = fixture.serve(vec![tool("status", "observe", None)]).await;
    assert!(
        fixture.broker().tools(&local()).await.is_empty(),
        "no policy file"
    );
    assert!(refusal_of(&serving).await.contains("not enrolled"));

    fixture.write_policy("[callers]\nlocal = [\"observe\"]\n");
    assert!(
        fixture.broker().tools(&local()).await.is_empty(),
        "not listed"
    );
    assert!(refusal_of(&serving).await.contains("not enrolled"));
}

/// F7: a provider on `listener.sock` that registers as another id. `pool` is
/// ENROLLED, with the same key, so the only check that can refuse is the
/// one under test: the id must equal the socket's name. (With `pool`
/// unenrolled this case passed with that check deleted.)
#[tokio::test]
async fn a_provider_registering_another_id_is_refused() {
    let fixture = Fixture::new();
    let key = wire::b64_encode(fixture.key.verifying_key().as_bytes());
    fixture.write_policy(&format!(
        "[[provider]]\nid = \"listener\"\npublic_key = \"{key}\"\nmay_offer = [\"observe\"]\n\n\
         [[provider]]\nid = \"pool\"\npublic_key = \"{key}\"\nmay_offer = [\"observe\"]\n\n\
         [callers]\nlocal = [\"observe\"]\n"
    ));
    let (tx, rx) = tokio::sync::oneshot::channel();
    let _rogue = rogue(&fixture, |mut stream, key| async move {
        let accepted = register_raw(
            &mut stream,
            &key,
            "pool",
            vec![tool("status", "observe", None)],
        )
        .await;
        tx.send(accepted).expect("report");
    })
    .await;
    assert!(fixture.broker().tools(&local()).await.is_empty());
    assert!(
        !rx.await.expect("rogue ran"),
        "the broker accepted a misnamed provider"
    );
}

/// F8: an `operate` capability from a provider enrolled to offer `observe`
/// refuses the WHOLE registration, including its `observe` tools.
#[tokio::test]
async fn a_capability_the_provider_may_not_offer_refuses_the_registration() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\"", "\"observe\", \"operate\"");
    let serving = fixture
        .serve(vec![
            tool("status", "observe", None),
            tool("restart", "operate", None),
        ])
        .await;
    assert!(fixture.broker().tools(&local()).await.is_empty());
    let reason = refusal_of(&serving).await;
    assert!(reason.contains("may not offer"), "{reason}");
}

/// F3: a provider that accepts the connection and never registers costs the
/// broker its handshake bound, then is skipped.
#[tokio::test]
async fn a_provider_that_never_registers_is_skipped() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\"", "\"observe\"");
    let _rogue = rogue(&fixture, |stream, _| async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop(stream);
    })
    .await;
    let started = Instant::now();
    assert!(fixture.broker().tools(&local()).await.is_empty());
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
}

/// F12: a providers directory another user can reach brokers nothing, and a
/// call says why.
#[tokio::test]
async fn a_providers_directory_others_can_reach_brokers_nothing() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\"", "\"observe\"");
    let _serving = fixture.serve(vec![tool("status", "observe", None)]).await;
    std::fs::set_permissions(fixture.dir(), std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let broker = fixture.broker();
    assert!(broker.tools(&local()).await.is_empty());
    let error = broker
        .call(&local(), "listener_status", json!({}))
        .await
        .expect("brokered name")
        .expect_err("refused");
    assert!(error.to_string().contains("must be 0700"), "{error}");
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 0);
}

// ---- calls ---------------------------------------------------------------

/// F9: a caller without the grant is not shown the tool, and a call to it is
/// refused before any byte reaches the provider. A harness that holds the
/// grant is served.
#[tokio::test]
async fn a_call_without_the_grant_never_reaches_the_provider() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\", \"operate\"", "\"observe\"");
    let _serving = fixture
        .serve(vec![
            tool("status", "observe", None),
            tool("restart", "operate", None),
        ])
        .await;
    let broker = fixture.broker();
    assert_eq!(names(&broker.tools(&local()).await), ["listener_status"]);

    let error = broker
        .call(&local(), "listener_restart", json!({}))
        .await
        .expect("brokered")
        .expect_err("refused");
    assert!(matches!(error, BrokerError::Refused(_)), "{error:?}");
    assert!(error.to_string().contains("`operate`"), "{error}");
    assert_eq!(
        fixture.calls.load(Ordering::SeqCst),
        0,
        "nothing reached the provider"
    );

    let codex = Caller::Local {
        harness_id: Some("codex".into()),
    };
    assert_eq!(
        names(&broker.tools(&codex).await),
        ["listener_restart", "listener_status"]
    );
    let answered = broker.call(&codex, "listener_restart", json!({})).await;
    // `restart` is not a tool the fixture handler knows, so it reports
    // failure: the point is that the call REACHED it.
    assert!(
        matches!(answered, Some(Err(BrokerError::ToolFailed(_)))),
        "{answered:?}"
    );
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
}

/// Names that are not brokered fall through to memory's own tools.
#[tokio::test]
async fn a_name_no_provider_owns_is_not_brokered() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\"", "\"observe\"");
    let _serving = fixture.serve(vec![tool("status", "observe", None)]).await;
    let broker = fixture.broker();
    for name in ["hybrid_search", "search", "Listener_status"] {
        assert!(
            broker.call(&local(), name, json!({})).await.is_none(),
            "{name}"
        );
    }
    let unknown = broker.call(&local(), "listener_bogus", json!({})).await;
    assert!(
        matches!(unknown, Some(Err(BrokerError::Unavailable(_)))),
        "{unknown:?}"
    );
}

/// F16: revoking a provider that is ALREADY connected cuts it off at the
/// next call and the next listing, without waiting for it to reconnect.
#[tokio::test]
async fn revoking_a_connected_provider_refuses_its_next_call() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\"", "\"observe\"");
    let _serving = fixture.serve(vec![tool("status", "observe", None)]).await;
    let broker = fixture.broker();
    assert_eq!(names(&broker.tools(&local()).await), ["listener_status"]);
    broker
        .call(&local(), "listener_status", json!({}))
        .await
        .expect("brokered")
        .expect("permitted");

    fixture.write_policy("[callers]\nlocal = [\"observe\"]\n");
    let refused = broker.call(&local(), "listener_status", json!({})).await;
    assert!(
        matches!(&refused, Some(Err(BrokerError::Refused(m))) if m.contains("no longer enrolled")),
        "{refused:?}"
    );
    assert_eq!(
        fixture.calls.load(Ordering::SeqCst),
        1,
        "nothing reached it after revocation"
    );
    assert!(broker.tools(&local()).await.is_empty());
}

/// F16: re-enrolling the id under ANOTHER key does not keep the old
/// connection, and narrowing what it may offer withdraws those tools.
#[tokio::test]
async fn a_changed_key_or_a_narrowed_offer_reaches_a_live_connection() {
    let fixture = Fixture::new();
    fixture.policy(
        &fixture.key,
        "\"observe\", \"operate\"",
        "\"observe\", \"operate\"",
    );
    let _serving = fixture
        .serve(vec![
            tool("status", "observe", None),
            tool("restart", "operate", None),
        ])
        .await;
    let broker = fixture.broker();
    assert_eq!(broker.tools(&local()).await.len(), 2);

    fixture.policy(&fixture.key, "\"observe\"", "\"observe\", \"operate\"");
    let narrowed = broker.call(&local(), "listener_restart", json!({})).await;
    assert!(
        matches!(&narrowed, Some(Err(BrokerError::Refused(m))) if m.contains("may no longer offer")),
        "{narrowed:?}"
    );
    assert_eq!(names(&broker.tools(&local()).await), ["listener_status"]);

    fixture.policy(
        &SigningKey::from_bytes(&[99; 32]),
        "\"observe\"",
        "\"observe\"",
    );
    let rekeyed = broker.call(&local(), "listener_status", json!({})).await;
    assert!(
        matches!(rekeyed, Some(Err(BrokerError::Refused(_)))),
        "{rekeyed:?}"
    );
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 0);
}

/// F16: a grant removed from the policy is refused at the very next call.
#[tokio::test]
async fn a_revoked_grant_is_refused_at_the_next_call() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\"", "\"observe\"");
    let _serving = fixture.serve(vec![tool("status", "observe", None)]).await;
    let broker = fixture.broker();
    assert_eq!(names(&broker.tools(&local()).await), ["listener_status"]);
    broker
        .call(&local(), "listener_status", json!({}))
        .await
        .expect("brokered")
        .expect("permitted");

    fixture.policy(&fixture.key, "\"observe\"", "");
    let refused = broker.call(&local(), "listener_status", json!({})).await;
    assert!(
        matches!(refused, Some(Err(BrokerError::Refused(_)))),
        "{refused:?}"
    );
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
}

/// F5: arguments past the bound are refused before anything is sent.
#[tokio::test]
async fn oversized_arguments_are_refused_before_sending() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\"", "\"observe\"");
    let _serving = fixture.serve(vec![tool("status", "observe", None)]).await;
    let broker = fixture.broker();
    let huge = json!({"blob": "x".repeat(MAX_ARGUMENT_BYTES)});
    let refused = broker.call(&local(), "listener_status", huge).await;
    assert!(
        matches!(refused, Some(Err(BrokerError::InvalidArguments(_)))),
        "{refused:?}"
    );
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 0);
}

/// F2: a provider that never answers costs the caller the descriptor's
/// deadline, not forever.
#[tokio::test]
async fn a_silent_provider_times_out() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\"", "\"observe\"");
    let _serving = fixture
        .serve(vec![tool("hang", "observe", Some(200))])
        .await;
    let broker = fixture.broker();
    let started = Instant::now();
    let error = broker
        .call(&local(), "listener_hang", json!({}))
        .await
        .expect("brokered")
        .expect_err("timed out");
    assert!(error.to_string().contains("did not answer"), "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

/// F14: past the in-flight bound a call is refused at once, never queued.
#[tokio::test]
async fn calls_beyond_the_in_flight_bound_are_refused() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\"", "\"observe\"");
    let _serving = fixture
        .serve(vec![tool("hang", "observe", Some(60_000))])
        .await;
    let broker = fixture.broker();
    assert_eq!(broker.tools(&local()).await.len(), 1);
    let bound = ferrosa_memory_broker::broker::MAX_IN_FLIGHT;
    let mut hung = Vec::new();
    for _ in 0..bound {
        let broker = Arc::clone(&broker);
        hung.push(tokio::spawn(async move {
            broker.call(&local(), "listener_hang", json!({})).await
        }));
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while fixture.calls.load(Ordering::SeqCst) < bound {
        assert!(
            Instant::now() < deadline,
            "the provider never received {bound} calls"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let started = Instant::now();
    let refused = broker.call(&local(), "listener_hang", json!({})).await;
    assert!(
        matches!(&refused, Some(Err(BrokerError::Unavailable(m))) if m.contains("not keeping up")),
        "{refused:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    for call in hung {
        call.abort();
    }
}

// ---- provider death and misbehaviour --------------------------------------

/// F1: the provider dies with a call in flight. The caller learns at once,
/// is told the outcome is unknown, and the tool leaves the list.
#[tokio::test]
async fn a_provider_that_dies_mid_call_fails_the_call_at_once() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\"", "\"observe\"");
    let _rogue = rogue(&fixture, |mut stream, key| async move {
        assert!(
            register_raw(
                &mut stream,
                &key,
                "listener",
                vec![tool("status", "observe", None)]
            )
            .await
        );
        next_call(&mut stream).await;
        drop(stream);
    })
    .await;
    let broker = fixture.broker();
    assert_eq!(broker.tools(&local()).await.len(), 1);
    let started = Instant::now();
    let error = broker
        .call(&local(), "listener_status", json!({}))
        .await
        .expect("brokered")
        .expect_err("died");
    assert!(
        error.to_string().contains("disconnected during the call"),
        "{error}"
    );
    assert!(error.to_string().contains("unknown"), "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(
        broker.tools(&local()).await.is_empty(),
        "a dead provider is not listed"
    );
}

/// F11: a provider that stops and starts again is reached again, through a
/// fresh handshake, without restarting the broker.
#[tokio::test]
async fn a_provider_that_restarts_is_reached_again() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\"", "\"observe\"");
    let broker = fixture.broker();
    let serving = fixture.serve(vec![tool("status", "observe", None)]).await;
    assert_eq!(broker.tools(&local()).await.len(), 1);
    drop(serving);
    let deadline = Instant::now() + Duration::from_secs(5);
    // A live connection outlives the listener; the call that finds it gone
    // retires it. Bounded: the provider is stopped, so this ends.
    while broker
        .call(&local(), "listener_status", json!({}))
        .await
        .is_some_and(|r| r.is_ok())
    {
        assert!(
            Instant::now() < deadline,
            "a stopped provider kept answering"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _serving = fixture.serve(vec![tool("status", "observe", None)]).await;
    let value = broker
        .call(&local(), "listener_status", json!({}))
        .await
        .expect("brokered")
        .expect("reached again");
    assert_eq!(value["ok"], json!(true));
}

/// F4: a result for an id that was never issued is a protocol violation.
#[tokio::test]
async fn a_result_for_an_id_never_issued_retires_the_connection() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\"", "\"observe\"");
    let _rogue = rogue(&fixture, |mut stream, key| async move {
        assert!(
            register_raw(
                &mut stream,
                &key,
                "listener",
                vec![tool("status", "observe", None)]
            )
            .await
        );
        let id = next_call(&mut stream).await;
        wire::write_message(&mut stream, &answer(id + 100))
            .await
            .expect("write");
        tokio::time::sleep(Duration::from_secs(5)).await;
    })
    .await;
    let broker = fixture.broker();
    assert_eq!(broker.tools(&local()).await.len(), 1);
    let error = broker
        .call(&local(), "listener_status", json!({}))
        .await
        .expect("brokered")
        .expect_err("violation");
    assert!(error.to_string().contains("never issued"), "{error}");
}

/// F4: answering one call twice. The first answer is delivered; the second
/// retires the connection, and the provider sees the broker close it.
#[tokio::test]
async fn a_duplicated_result_id_retires_the_connection() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\"", "\"observe\"");
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    let _rogue = rogue(&fixture, |mut stream, key| async move {
        assert!(
            register_raw(
                &mut stream,
                &key,
                "listener",
                vec![tool("status", "observe", None)]
            )
            .await
        );
        let id = next_call(&mut stream).await;
        wire::write_message(&mut stream, &answer(id))
            .await
            .expect("first");
        wire::write_message(&mut stream, &answer(id))
            .await
            .expect("duplicate");
        let after = wire::read_message(&mut stream).await;
        closed_tx.send(after.is_err()).expect("report");
    })
    .await;
    let broker = fixture.broker();
    assert_eq!(broker.tools(&local()).await.len(), 1);
    let first = broker.call(&local(), "listener_status", json!({})).await;
    assert_eq!(first, Some(Ok(json!({"id": 1}))));
    let closed = tokio::time::timeout(Duration::from_secs(5), closed_rx)
        .await
        .expect("the broker never closed the connection")
        .expect("rogue reported");
    assert!(closed, "the broker kept talking after a duplicated result");
    assert!(
        broker.tools(&local()).await.is_empty(),
        "the violating link is gone"
    );
}

/// F5: a frame whose length exceeds the bound ends the connection before
/// the claimed bytes are read or reserved.
#[tokio::test]
async fn an_oversized_frame_retires_the_connection() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\"", "\"observe\"");
    let _rogue = rogue(&fixture, |mut stream, key| async move {
        assert!(
            register_raw(
                &mut stream,
                &key,
                "listener",
                vec![tool("status", "observe", None)]
            )
            .await
        );
        next_call(&mut stream).await;
        let length = u32::try_from(MAX_FRAME_BYTES + 1).expect("u32");
        stream
            .write_all(&length.to_be_bytes())
            .await
            .expect("write");
        tokio::time::sleep(Duration::from_secs(5)).await;
    })
    .await;
    let broker = fixture.broker();
    assert_eq!(broker.tools(&local()).await.len(), 1);
    let error = broker
        .call(&local(), "listener_status", json!({}))
        .await
        .expect("brokered")
        .expect_err("violation");
    assert!(error.to_string().contains("exceeds"), "{error}");
}

/// F5: an oversized registration is refused like any other bad frame.
#[tokio::test]
async fn an_oversized_registration_is_refused() {
    let fixture = Fixture::new();
    fixture.policy(&fixture.key, "\"observe\"", "\"observe\"");
    let _rogue = rogue(&fixture, |mut stream, _| async move {
        wire::read_message(&mut stream).await.expect("hello");
        let length = u32::try_from(MAX_FRAME_BYTES + 1).expect("u32");
        stream
            .write_all(&length.to_be_bytes())
            .await
            .expect("write");
        tokio::time::sleep(Duration::from_secs(5)).await;
    })
    .await;
    assert!(fixture.broker().tools(&local()).await.is_empty());
}

// ---- the registrant's own checks ------------------------------------------

/// T5: the provider refuses a call whose id does not exceed the last one,
/// so a replayed call is never run twice.
#[tokio::test]
async fn the_provider_refuses_a_replayed_call_id() {
    let fixture = Fixture::new();
    let serving = fixture.serve(vec![tool("status", "observe", None)]).await;
    let mut stream = UnixStream::connect(serving.path()).await.expect("connect");
    let challenge = wire::b64_encode(&[5; wire::CHALLENGE_BYTES]);
    let hello = Message::Hello {
        protocol: PROTOCOL_VERSION,
        challenge,
    };
    wire::write_message(&mut stream, &hello)
        .await
        .expect("hello");
    assert!(matches!(
        wire::read_message(&mut stream).await.expect("register"),
        Message::Register { .. }
    ));
    let accepted = Message::Accepted { tools: vec![] };
    wire::write_message(&mut stream, &accepted)
        .await
        .expect("accepted");
    let call = |id| Message::Call {
        id,
        tool: "status".into(),
        arguments: json!({}),
        caller: local().info(),
    };
    wire::write_message(&mut stream, &call(1))
        .await
        .expect("call 1");
    assert!(matches!(
        wire::read_message(&mut stream).await.expect("result"),
        Message::Result { id: 1, .. }
    ));
    wire::write_message(&mut stream, &call(1))
        .await
        .expect("replay");
    let after = tokio::time::timeout(Duration::from_secs(5), wire::read_message(&mut stream))
        .await
        .expect("the provider neither answered nor closed");
    assert!(after.is_err(), "the replayed call was answered: {after:?}");
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1, "run once");
}

/// A provider cannot start with a spec no broker would admit.
#[tokio::test]
async fn a_provider_with_an_invalid_spec_fails_at_startup() {
    let fixture = Fixture::new();
    let spec = |id: &str, name: &str| ProviderSpec {
        id: id.into(),
        key: fixture.key.clone(),
        tools: vec![tool(name, "observe", None)],
        handler: fixture.handler(),
    };
    for (id, name) in [("bad_id", "status"), ("listener", "Bad")] {
        let error = serve(&fixture.dir(), spec(id, name))
            .await
            .err()
            .expect("refused");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{error}");
    }
    assert!(!Path::new(&socket::provider_socket(&fixture.dir(), "listener")).exists());
}
