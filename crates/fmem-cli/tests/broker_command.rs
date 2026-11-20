//! `fmem broker` as an operator runs it: the real binary against a throwaway
//! FERROSA_HOME, then the broker deciding with what it wrote.

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ed25519_dalek::SigningKey;
use ferrosa_memory_broker::wire::{ToolDescriptor, b64_encode};
use ferrosa_memory_broker::{Broker, BrokerConfig, BrokerError, Caller, ProviderSpec, serve};
use serde_json::json;

/// A Ferrosa home short enough for a socket path (sun_path is 104 bytes).
fn home() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("fb")
        .tempdir_in("/tmp")
        .expect("tempdir")
}

fn fmem(home: &Path, args: &[&str], stdin: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_fmem"))
        .args(["broker"])
        .args(args)
        .env("FERROSA_HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("fmem runs");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(stdin)
        .expect("stdin written");
    child.wait_with_output().expect("fmem finished")
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn public_text(key: &SigningKey) -> String {
    b64_encode(key.verifying_key().as_bytes())
}

#[test]
fn allow_grant_list_and_revoke_edit_a_private_policy_file() {
    let home = home();
    let key = SigningKey::from_bytes(&[21; 32]);
    let allowed = fmem(
        home.path(),
        &["allow", "listener", "--key", "-"],
        public_text(&key).as_bytes(),
    );
    assert!(allowed.status.success(), "{}", text(&allowed));
    assert!(
        text(&allowed).contains("fmem broker grant observe"),
        "{}",
        text(&allowed)
    );
    let again = fmem(
        home.path(),
        &["allow", "listener", "--key", "-"],
        public_text(&key).as_bytes(),
    );
    assert!(again.status.success(), "idempotent: {}", text(&again));
    assert!(text(&again).contains("unchanged"), "{}", text(&again));

    let other = SigningKey::from_bytes(&[22; 32]);
    let conflict = fmem(
        home.path(),
        &["allow", "listener", "--key", "-"],
        public_text(&other).as_bytes(),
    );
    assert!(
        !conflict.status.success(),
        "a second key for one id is refused"
    );
    assert!(text(&conflict).contains("revoke"), "{}", text(&conflict));

    let granted = fmem(home.path(), &["grant", "observe"], b"");
    assert!(granted.status.success(), "{}", text(&granted));
    let unknown = fmem(home.path(), &["grant", "root"], b"");
    assert!(!unknown.status.success(), "an unknown grant is refused");

    let policy = home.path().join("config").join("broker.toml");
    let mode = std::fs::metadata(&policy)
        .expect("written")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let listed = fmem(home.path(), &["list"], b"");
    assert!(text(&listed).contains("listener"), "{}", text(&listed));
    assert!(
        text(&listed).contains("every local harness: observe"),
        "{}",
        text(&listed)
    );

    let revoked = fmem(home.path(), &["revoke", "listener"], b"");
    assert!(revoked.status.success(), "{}", text(&revoked));
    let again = fmem(home.path(), &["revoke", "listener"], b"");
    assert!(
        !again.status.success(),
        "revoking what is not enrolled is refused"
    );
}

/// The likeliest mistake: handing over the PRIVATE key file. Refused, and
/// neither the bytes nor their base64 appear in the output.
#[test]
fn a_private_key_file_is_refused_and_never_echoed() {
    let home = home();
    // Not valid UTF-8, as a random private key almost never is. (0x5A, the
    // first choice, is ASCII `Z`, so it never reached the not-text refusal.)
    let secret = [0xA7u8; 32];
    let key_file = home.path().join("listener.key");
    std::fs::write(&key_file, secret).expect("key file");
    let refused = fmem(
        home.path(),
        &[
            "allow",
            "listener",
            "--key",
            key_file.to_str().expect("utf8"),
        ],
        b"",
    );
    assert!(!refused.status.success());
    let said = text(&refused);
    assert!(said.contains("PUBLIC"), "{said}");
    assert!(!said.contains(&b64_encode(&secret)), "{said}");
    assert!(
        !home.path().join("config").join("broker.toml").exists(),
        "nothing written"
    );
}

/// Enrol with fmem, then the broker admits and serves the provider; revoke
/// with fmem, then the broker refuses its very next call.
#[tokio::test]
async fn enrolling_and_revoking_with_fmem_decides_the_broker() {
    let home = home();
    let key = SigningKey::from_bytes(&[23; 32]);
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let _serving = serve(
        &ferrosa_memory_broker::socket::providers_dir(home.path()),
        ProviderSpec {
            id: "listener".into(),
            key: key.clone(),
            tools: vec![ToolDescriptor {
                name: "status".into(),
                description: "d".into(),
                input_schema: json!({"type": "object"}),
                grant: "observe".into(),
                timeout_ms: None,
            }],
            handler: Arc::new(move |_, _, _| {
                counted.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(json!({"ok": true})) })
            }),
        },
    )
    .await
    .expect("serving");
    let broker = Broker::new(BrokerConfig::for_prefix(home.path()));
    let caller = Caller::Local { harness_id: None };
    assert!(broker.tools(&caller).await.is_empty(), "not enrolled yet");

    let path = home.path().to_owned();
    let public = public_text(&key);
    let enrolled = tokio::task::spawn_blocking(move || {
        let allowed = fmem(
            &path,
            &["allow", "listener", "--key", "-"],
            public.as_bytes(),
        );
        let granted = fmem(&path, &["grant", "observe"], b"");
        (allowed, granted)
    })
    .await
    .expect("fmem ran");
    assert!(enrolled.0.status.success() && enrolled.1.status.success());
    let tools = broker.tools(&caller).await;
    assert_eq!(tools.len(), 1, "{tools:?}");
    assert_eq!(tools[0].name, "listener_status");
    let served = broker.call(&caller, "listener_status", json!({})).await;
    assert_eq!(served, Some(Ok(json!({"ok": true}))));

    let path = home.path().to_owned();
    let revoked = tokio::task::spawn_blocking(move || fmem(&path, &["revoke", "listener"], b""))
        .await
        .expect("fmem ran");
    assert!(revoked.status.success(), "{}", text(&revoked));
    let refused = broker.call(&caller, "listener_status", json!({})).await;
    assert!(
        matches!(refused, Some(Err(BrokerError::Refused(_)))),
        "{refused:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "nothing reached it after revocation"
    );
}
