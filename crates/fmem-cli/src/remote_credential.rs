//! The HTTP Basic credential for a registered remote memory server.
//!
//! The stdio mux uses a remote registered with `fmem remote add` as its upstream
//! (`ferrosa-remote://<id>`, broker option C) and reads the credential for it from
//! `<FERROSA_HOME>/config/remote-credentials/<id>.toml` on every call. This module
//! owns that file: where it lives, how it is read (the mux's rules), and how
//! `fmem remote credential` writes it.
//!
//! The password is never on a command line, in the environment, in a log line, in
//! an error or on stdout. It arrives on stdin and leaves only in the file, which is
//! this user's and mode 0600 inside a 0700 directory, written atomically.
//!
//! Correctness: Correct when a credential written here is exactly what the mux
//! reads, a file the mux would refuse is refused here too, and no output path
//! carries the password.

/// This process's effective uid, and the private-directory check the credential
/// store needs. Inlined from the broker's socket module (private) so the public
/// CLI does not depend on it for two small filesystem facts.
mod owner {
    use std::io;
    use std::path::Path;

    /// SAFETY: geteuid has no preconditions and cannot fail.
    #[must_use]
    pub fn effective_uid() -> u32 {
        unsafe { libc::geteuid() }
    }

    /// Refuse `dir` unless it is a real directory, owned by `uid`, mode 0700 or tighter.
    #[cfg(unix)]
    pub fn check_private_dir(dir: &Path, uid: u32) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(dir)?;
        if !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a directory", dir.display()),
            ));
        }
        if meta.uid() != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} is owned by uid {}, not {uid}",
                    dir.display(),
                    meta.uid()
                ),
            ));
        }
        if meta.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} has mode {:o}; it must be 0700",
                    dir.display(),
                    meta.mode() & 0o777
                ),
            ));
        }
        Ok(())
    }
}

use std::io::Write as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The most stdin may carry: a username and a password, with room to spare.
pub const MAX_STDIN_BYTES: u64 = 64 * 1024;

/// How long the one verification request may take.
pub const VERIFY_TIMEOUT: jiff::SignedDuration = Duration::from_secs(10);

/// A remote's credential: `username` and `password`.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteCredential {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for RemoteCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteCredential")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// Where the credential for registered remote `remote_id` lives:
/// `<root>/config/remote-credentials/<id with every byte but [A-Za-z0-9.-] as _>.toml`.
#[must_use]
pub fn path(root: &Path, remote_id: &str) -> PathBuf {
    let name: String = remote_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    root.join("config")
        .join("remote-credentials")
        .join(format!("{name}.toml"))
}

/// Read a remote's credential, refusing a file that is missing, another user's,
/// readable by others, or malformed. A malformed file is refused WITHOUT the
/// parser's message, which quotes the offending line.
///
/// # Errors
///
/// Any of those, as one sentence naming the file and never its contents.
pub fn read(root: &Path, remote_id: &str) -> Result<(RemoteCredential, PathBuf), String> {
    let path = path(root, remote_id);
    let shown = path.display();
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "no credential for remote memory `{remote_id}`: write one with \
                 `fmem remote credential {remote_id} < <file holding the username and password>` \
                 ({shown})"
            ));
        }
        Err(error) => return Err(format!("reading {shown}: {error}")),
    };
    let uid = owner::effective_uid();
    if !meta.is_file() || meta.uid() != uid {
        return Err(format!("{shown} is not a regular file owned by uid {uid}"));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(format!(
            "{shown} has mode {:o}; a credential file must be 0600",
            meta.mode() & 0o777
        ));
    }
    let text =
        std::fs::read_to_string(&path).map_err(|error| format!("reading {shown}: {error}"))?;
    let credential: RemoteCredential = toml::from_str(&text).map_err(|_| {
        format!(
            "{shown} does not parse as `username = \"...\"` and `password = \"...\"` \
             (details withheld: they would quote the file)"
        )
    })?;
    if credential.username.is_empty() || credential.password.is_empty() {
        return Err(format!("{shown} has an empty username or password"));
    }
    Ok((credential, path))
}

/// The credential on stdin: the username on the first line, the password on the
/// second, nothing after. A trailing `\r` is dropped from each.
///
/// # Errors
///
/// Fewer than two lines, an empty username or password, or more than two
/// non-empty lines. No message quotes the input.
pub fn parse_stdin(text: &str) -> Result<RemoteCredential, String> {
    let mut lines = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line));
    let username = lines.next().unwrap_or_default();
    let password = lines.next().unwrap_or_default();
    if username.is_empty() || password.is_empty() {
        return Err(
            "expected the username on the first line of stdin and the password on the second"
                .to_owned(),
        );
    }
    if lines.any(|line| !line.is_empty()) {
        return Err("stdin has more than two lines; expected a username and a password".to_owned());
    }
    if username.contains(':') {
        return Err("a Basic username cannot contain ':'".to_owned());
    }
    Ok(RemoteCredential {
        username: username.to_owned(),
        password: password.to_owned(),
    })
}

/// Write `credential` for `remote_id`, atomically, 0600 in a 0700 directory.
///
/// The temporary file is created 0600 with `O_EXCL`, written, synced and renamed
/// over the old one, then the directory is synced: a reader sees the old
/// credential or the new one, never half of either, and never a moment of 0644.
///
/// # Errors
///
/// The directory exists but is not this user's 0700 directory, or any write
/// fails. A failed write leaves the old credential in place.
pub fn write(
    root: &Path,
    remote_id: &str,
    credential: &RemoteCredential,
) -> Result<PathBuf, String> {
    let path = path(root, remote_id);
    let dir = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    if !dir.exists() {
        std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("setting {} to 0700: {e}", dir.display()))?;
    }
    owner::check_private_dir(dir, owner::effective_uid()).map_err(|e| {
        format!(
            "{} must be this user's directory, mode 0700: {e}",
            dir.display()
        )
    })?;

    let body =
        toml::to_string(credential).map_err(|_| "encoding the credential failed".to_owned())?;
    let staged = dir.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("credential"),
        std::process::id()
    ));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staged)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&staged, &path)?;
        std::fs::File::open(dir)?.sync_all()
    })();
    if let Err(error) = result {
        // Best-effort removal of our own temporary file; the error that matters
        // is the one returned, and it names the file that was not written.
        if let Err(cleanup) = std::fs::remove_file(&staged)
            && cleanup.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!(
                "writing {}: {error} (and {} was left behind: {cleanup})",
                path.display(),
                staged.display()
            ));
        }
        return Err(format!("writing {}: {error}", path.display()));
    }
    Ok(path)
}

/// A warning when `url` sends Basic auth in cleartext to another machine.
#[must_use]
pub fn cleartext_warning(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    if parsed.scheme() != "http" {
        return None;
    }
    let host = parsed
        .host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']');
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    (!loopback).then(|| {
        format!(
            "{url} is plain http to another machine: the username and password cross the \
             network in cleartext (HTTP Basic). Use https, or an SSH tunnel to a loopback port."
        )
    })
}

/// Ask the remote once whether it accepts `credential`: one MCP `initialize`.
///
/// # Errors
///
/// Unreachable, refused (401/403), or any other non-success answer, each as one
/// sentence naming the URL and the username, never the password.
pub async fn verify(url: &str, credential: &RemoteCredential) -> Result<(), String> {
    let client = crate::http_client()
        .timeout(VERIFY_TIMEOUT)
        .build()
        .map_err(|error| format!("no HTTP client: {error}"))?;
    let response = client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::ACCEPT, "application/json, text/event-stream")
        .basic_auth(&credential.username, Some(&credential.password))
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "fmem-remote-credential", "version": env!("CARGO_PKG_VERSION")},
            },
        }))
        .send()
        .await
        .map_err(|error| {
            // reqwest's error names the URL, never the credential.
            format!("{url} is unreachable: {error}")
        })?;
    let status = response.status();
    if matches!(status.as_u16(), 401 | 403) {
        return Err(format!(
            "{url} refused the credential for user `{}` (HTTP {status})",
            credential.username
        ));
    }
    if !status.is_success() {
        return Err(format!("{url} answered HTTP {status} to initialize"));
    }
    Ok(())
}

/// Everything the mux needs to use `remote_id` as its upstream, checked without
/// a request: registered, the registry default, and a credential the mux will
/// read. Returns a one-line description.
///
/// # Errors
///
/// The first of those that does not hold, saying how to fix it.
pub fn check_upstream(root: &Path, remote_id: &str) -> Result<String, String> {
    let registry = crate::servers::load(root).map_err(|e| format!("{e:#}"))?;
    let Some(remote) = registry.remotes.iter().find(|r| r.id == remote_id) else {
        return Err(format!(
            "remote memory `{remote_id}` is not registered under {}; register it with \
             `fmem remote add <url>`",
            root.display()
        ));
    };
    let default = registry.default.as_ref().map(|d| d.server.as_str());
    if default != Some(remote_id) {
        return Err(format!(
            "remote memory `{remote_id}` is registered but the default memory server is {}; \
             the mux sends memory calls to the default, so run `fmem set default {remote_id}`",
            default.unwrap_or("not set")
        ));
    }
    let (credential, path) = read(root, remote_id)?;
    Ok(format!(
        "{remote_id} ({}) is the default, credential for user `{}` in {}",
        remote.url,
        credential.username,
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "s3cret-not-for-logs";

    fn credential() -> RemoteCredential {
        RemoteCredential {
            username: "eval".into(),
            password: SECRET.into(),
        }
    }

    #[test]
    fn the_path_is_the_one_the_mux_reads() {
        let root = Path::new("/h");
        assert_eq!(
            path(root, "remote:127.0.0.1:18765/mcp"),
            Path::new("/h/config/remote-credentials/remote_127.0.0.1_18765_mcp.toml")
        );
    }

    #[test]
    fn stdin_is_a_username_line_and_a_password_line() {
        let parsed = parse_stdin("eval\r\nhunter 2 with spaces\n").expect("two lines");
        assert_eq!(parsed.username, "eval");
        assert_eq!(parsed.password, "hunter 2 with spaces");
        for bad in [
            "",
            "eval",
            "eval\n",
            "\npass",
            "eval\npass\nextra\n",
            "a:b\npass",
        ] {
            let error = parse_stdin(bad).expect_err(bad);
            assert!(
                !error.contains("pass") || error.contains("password"),
                "{error}"
            );
        }
    }

    #[test]
    fn a_written_credential_is_0600_in_a_0700_dir_and_reads_back() {
        let root = tempfile::tempdir().expect("root");
        let written = write(root.path(), "remote:vm:18765/mcp", &credential()).expect("write");
        let mode = std::fs::metadata(&written).expect("meta").mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = std::fs::metadata(written.parent().expect("dir"))
            .expect("meta")
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let (read_back, at) = read(root.path(), "remote:vm:18765/mcp").expect("read");
        assert_eq!(at, written);
        assert_eq!(read_back.username, "eval");
        assert_eq!(read_back.password, SECRET);

        // Overwritten in place, and no temporary file is left beside it.
        let next = RemoteCredential {
            username: "other".into(),
            password: "second".into(),
        };
        write(root.path(), "remote:vm:18765/mcp", &next).expect("rewrite");
        let left: Vec<_> = std::fs::read_dir(written.parent().expect("dir"))
            .expect("dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(
            read(root.path(), "remote:vm:18765/mcp")
                .expect("read")
                .0
                .username,
            "other"
        );
    }

    #[test]
    fn a_shared_dir_is_refused_rather_than_written_into() {
        let root = tempfile::tempdir().expect("root");
        let dir = root.path().join("config").join("remote-credentials");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let error = write(root.path(), "remote:vm", &credential()).expect_err("0755 dir");
        assert!(error.contains("0700"), "{error}");
        assert!(!error.contains(SECRET));
    }

    #[test]
    fn an_unsafe_or_malformed_file_is_refused_without_quoting_it() {
        let root = tempfile::tempdir().expect("root");
        let at = write(root.path(), "remote:vm", &credential()).expect("write");
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        let error = read(root.path(), "remote:vm").expect_err("0644");
        assert!(error.contains("0600"), "{error}");

        std::fs::write(&at, format!("username = \"eval\"\npassword = {SECRET}\n")).expect("bad");
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        let error = read(root.path(), "remote:vm").expect_err("malformed");
        assert!(!error.contains(SECRET), "{error}");

        let missing = read(root.path(), "remote:other").expect_err("missing");
        assert!(missing.contains("fmem remote credential"), "{missing}");
    }

    #[test]
    fn plain_http_to_another_machine_is_warned_about() {
        assert!(cleartext_warning("http://192.168.5.15:18765/mcp").is_some());
        assert!(cleartext_warning("http://memory.example/mcp").is_some());
        for fine in [
            "http://127.0.0.1:18765/mcp",
            "http://localhost:18765/mcp",
            "http://[::1]:18765/mcp",
            "https://memory.example/mcp",
        ] {
            assert!(cleartext_warning(fine).is_none(), "{fine}");
        }
    }

    /// A one-request HTTP stand-in answering with `status`; returns its URL and
    /// the request it saw.
    fn stand_in(status: u16) -> (String, std::thread::JoinHandle<String>) {
        use std::io::Read as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/mcp", listener.local_addr().expect("addr"));
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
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

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(future)
    }

    #[test]
    fn verification_sends_basic_auth_once_and_accepts_success() {
        let (url, server) = stand_in(200);
        block_on(verify(&url, &credential())).expect("accepted");
        let request = server.join().expect("server").to_ascii_lowercase();
        assert!(request.contains("authorization: basic "), "{request}");
        assert!(request.contains("\"initialize\""), "{request}");
    }

    #[test]
    fn a_refused_or_unreachable_remote_is_a_named_error_without_the_password() {
        let (url, server) = stand_in(401);
        let refused = block_on(verify(&url, &credential())).expect_err("401");
        server.join().expect("server");
        assert!(
            refused.contains("refused the credential for user `eval`"),
            "{refused}"
        );
        assert!(!refused.contains(SECRET));

        let unreachable =
            block_on(verify("http://127.0.0.1:1/mcp", &credential())).expect_err("closed");
        assert!(unreachable.contains("unreachable"), "{unreachable}");
        assert!(!unreachable.contains(SECRET));
    }

    #[test]
    fn the_upstream_must_be_registered_the_default_and_credentialed() {
        let root = tempfile::tempdir().expect("root");
        let url =
            crate::remote::add(root.path(), "http://127.0.0.1:18765/mcp", Some("vm")).expect("add");
        let id = crate::servers::remote_id(&reqwest::Url::parse(&url).expect("url"));

        let unregistered = check_upstream(root.path(), "remote:nowhere").expect_err("unknown");
        assert!(unregistered.contains("fmem remote add"), "{unregistered}");

        let not_default = check_upstream(root.path(), &id).expect_err("not default");
        assert!(not_default.contains("fmem set default"), "{not_default}");

        crate::remote::set_default(root.path(), &id).expect("default");
        let no_credential = check_upstream(root.path(), &id).expect_err("no credential");
        assert!(
            no_credential.contains("fmem remote credential"),
            "{no_credential}"
        );

        write(root.path(), &id, &credential()).expect("write");
        let ok = check_upstream(root.path(), &id).expect("ready");
        assert!(ok.contains("user `eval`") && !ok.contains(SECRET), "{ok}");
    }
}
