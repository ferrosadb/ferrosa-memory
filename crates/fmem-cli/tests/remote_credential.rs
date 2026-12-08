//! `fmem remote credential` as a command: the password arrives on stdin, is
//! checked once against the remote, lands only in a 0600 file, and is never
//! printed. Driven against a local HTTP stand-in; nothing real is contacted.

#![cfg(unix)]

use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const SECRET: &str = "vm-password-never-printed";

/// A one-request HTTP stand-in answering `status`.
fn stand_in(status: u16) -> (String, std::thread::JoinHandle<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}/mcp", listener.local_addr().expect("addr"));
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(30)))
            .expect("timeout");
        let mut seen = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let n = stream.read(&mut chunk).expect("read");
            if n == 0 {
                break;
            }
            seen.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&seen);
            if let Some(end) = text.find("\r\n\r\n") {
                let length = text[..end]
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                if seen.len() >= end + 4 + length {
                    break;
                }
            }
        }
        let body = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
        let reply = format!(
            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(reply.as_bytes()).expect("reply");
        String::from_utf8_lossy(&seen).into_owned()
    });
    (url, handle)
}

fn fmem(root: &Path, args: &[&str], stdin: Option<&str>) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_fmem"))
        .args(args)
        .env("FERROSA_HOME", root)
        .env("HOME", root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run fmem");
    if let Some(text) = stdin {
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(text.as_bytes())
            .expect("write stdin");
    } else {
        drop(child.stdin.take());
    }
    child.wait_with_output().expect("wait for fmem")
}

fn printed(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn credential_files(root: &Path) -> Vec<std::path::PathBuf> {
    match std::fs::read_dir(root.join("config").join("remote-credentials")) {
        Ok(entries) => entries.map(|e| e.expect("entry").path()).collect(),
        Err(_) => Vec::new(),
    }
}

#[test]
fn a_verified_credential_is_stored_0600_and_never_printed() {
    let root = tempfile::tempdir().expect("root");
    let (url, server) = stand_in(200);
    let added = fmem(root.path(), &["remote", "add", &url, "--name", "vm"], None);
    assert!(added.status.success(), "{}", printed(&added));

    let stored = fmem(
        root.path(),
        &["remote", "credential", "vm"],
        Some(&format!("eval\n{SECRET}\n")),
    );
    let said = printed(&stored);
    assert!(stored.status.success(), "{said}");
    assert!(!said.contains(SECRET), "the password was printed: {said}");
    assert!(said.contains("the remote accepted it"), "{said}");
    let request = server.join().expect("server").to_ascii_lowercase();
    assert!(request.contains("authorization: basic "), "{request}");

    let files = credential_files(root.path());
    assert_eq!(files.len(), 1, "{files:?}");
    let mode = std::fs::metadata(&files[0])
        .expect("meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    // Not yet the default: the mux would send memory calls elsewhere.
    let check = fmem(
        root.path(),
        &["remote", "credential", "vm", "--check-upstream"],
        None,
    );
    assert!(!check.status.success());
    assert!(
        printed(&check).contains("fmem set default"),
        "{}",
        printed(&check)
    );
    let set = fmem(root.path(), &["set", "default", "vm"], None);
    assert!(set.status.success(), "{}", printed(&set));
    let check = fmem(
        root.path(),
        &["remote", "credential", "vm", "--check-upstream"],
        None,
    );
    let said = printed(&check);
    assert!(check.status.success(), "{said}");
    assert!(
        said.contains("user `eval`") && !said.contains(SECRET),
        "{said}"
    );
}

#[test]
fn a_refused_or_unreachable_remote_writes_nothing() {
    let root = tempfile::tempdir().expect("root");
    let (url, server) = stand_in(401);
    let added = fmem(root.path(), &["remote", "add", &url, "--name", "vm"], None);
    assert!(added.status.success(), "{}", printed(&added));
    let refused = fmem(
        root.path(),
        &["remote", "credential", "vm"],
        Some(&format!("eval\n{SECRET}\n")),
    );
    server.join().expect("server");
    let said = printed(&refused);
    assert!(!refused.status.success(), "{said}");
    assert!(
        said.contains("refused the credential") && !said.contains(SECRET),
        "{said}"
    );
    assert!(
        credential_files(root.path()).is_empty(),
        "a refused credential was stored"
    );

    let gone = fmem(
        root.path(),
        &["remote", "add", "http://127.0.0.1:1/mcp", "--name", "down"],
        None,
    );
    assert!(gone.status.success(), "{}", printed(&gone));
    let unreachable = fmem(
        root.path(),
        &["remote", "credential", "down"],
        Some(&format!("eval\n{SECRET}\n")),
    );
    assert!(!unreachable.status.success());
    assert!(
        printed(&unreachable).contains("unreachable"),
        "{}",
        printed(&unreachable)
    );
    assert!(credential_files(root.path()).is_empty());

    // --no-verify stores it anyway, and says it was not checked.
    let stored = fmem(
        root.path(),
        &["remote", "credential", "down", "--no-verify"],
        Some(&format!("eval\n{SECRET}\n")),
    );
    let said = printed(&stored);
    assert!(stored.status.success(), "{said}");
    assert!(
        said.contains("not verified") && !said.contains(SECRET),
        "{said}"
    );
    assert_eq!(credential_files(root.path()).len(), 1);
}

#[test]
fn plain_http_to_another_machine_is_warned_about() {
    let root = tempfile::tempdir().expect("root");
    let added = fmem(
        root.path(),
        &[
            "remote",
            "add",
            "http://192.0.2.10:18765/mcp",
            "--name",
            "lan",
        ],
        None,
    );
    assert!(added.status.success(), "{}", printed(&added));
    // --no-verify: 192.0.2.0/24 is TEST-NET-1 and must not be contacted.
    let stored = fmem(
        root.path(),
        &["remote", "credential", "lan", "--no-verify"],
        Some(&format!("eval\n{SECRET}\n")),
    );
    let said = printed(&stored);
    assert!(stored.status.success(), "{said}");
    assert!(said.contains("cleartext"), "{said}");
}

#[test]
fn a_malformed_stdin_is_refused_without_quoting_it() {
    let root = tempfile::tempdir().expect("root");
    let added = fmem(
        root.path(),
        &["remote", "add", "http://127.0.0.1:1/mcp", "--name", "vm"],
        None,
    );
    assert!(added.status.success(), "{}", printed(&added));
    let refused = fmem(root.path(), &["remote", "credential", "vm"], Some(SECRET));
    let said = printed(&refused);
    assert!(!refused.status.success());
    assert!(
        said.contains("password on the second") && !said.contains(SECRET),
        "{said}"
    );
}
