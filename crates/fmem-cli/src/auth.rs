//! The gateway credential `fmem auth login` stores, and where it is kept.
//!
//! It lives under the Ferrosa config directory (`~/.ferrosa/config/`), beside
//! `fmem.toml` and `remotes.toml`, in `credentials.toml` — one more config file
//! in the place this tool already reads its settings from, rather than a second
//! convention to learn.
//!
//! # Owner-only, set at creation
//!
//! The file holds a bearer token, so it is created mode 0600 and its directory
//! 0700, and the mode is set when the file is opened rather than after the bytes
//! are written: a window with the token on disk world-readable is a window an
//! attacker can read. The write goes to a temp file that is renamed into place,
//! so a crash mid-write cannot leave a truncated credential.
//!
//! # Keyed by origin
//!
//! The key is the URL origin (`https://gateway.example`), not the string the
//! operator typed, so `--host gateway.example` and `--host https://gateway.example/`
//! resolve to one credential rather than two that disagree.
//!
//! Correctness: Correct when a credential is filed under the origin it will be
//! sent to, is readable only by its owner, and a malformed store is an error
//! rather than a silently empty one.
//! Last revised: 2026-10-14
//! Last changed: Added the gateway credential store for `fmem auth login`.

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// One stored credential: the origin it authenticates to, and its token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct GatewayCredential {
    host: String,
    token: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct CredentialStore {
    gateway: Vec<GatewayCredential>,
}

/// Where the credential store lives, under a given root.
#[must_use]
pub fn credentials_path(root: &Path) -> PathBuf {
    root.join("config").join("credentials.toml")
}

/// The origin a credential is filed under.
///
/// A bare host is treated as HTTPS, matching how `fmem remote add` reads one, so
/// the two commands agree on the key without the operator thinking about it.
///
/// # Errors
///
/// An empty host, a non-http(s) scheme, a credential embedded in the URL, or a
/// URL with no host.
pub fn origin(host: &str) -> Result<String> {
    let host = host.trim();
    if host.is_empty() {
        bail!("gateway host cannot be empty");
    }
    let candidate = if host.contains("://") {
        host.to_owned()
    } else {
        format!("https://{host}")
    };
    let url = reqwest::Url::parse(&candidate)
        .context("gateway host must be a hostname or http(s) URL")?;
    if !matches!(url.scheme(), "https" | "http") || url.host_str().is_none() {
        bail!("gateway host must be an http(s) URL with a host");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("a credential must not be embedded in the gateway URL");
    }
    Ok(url.origin().ascii_serialization())
}

/// Store (or replace) the credential for `host`, readable only by its owner.
///
/// # Errors
///
/// [`origin`] refuses a malformed host; an empty token is refused rather than
/// stored, because storing one would make every later request a 401 that looks
/// like a server problem.
pub fn store(root: &Path, host: &str, token: &str) -> Result<()> {
    let key = origin(host)?;
    let token = token.trim();
    if token.is_empty() {
        bail!("the access token is empty; pass --token <t> or pipe one on stdin");
    }

    let mut store = load_store(root)?;
    match store.gateway.iter_mut().find(|entry| entry.host == key) {
        Some(existing) => existing.token = token.to_owned(),
        None => store.gateway.push(GatewayCredential {
            host: key,
            token: token.to_owned(),
        }),
    }
    save_store(root, &store)
}

/// The stored token for `host`, if one is present.
///
/// # Errors
///
/// A store that exists but cannot be read or parsed. That is an error rather
/// than `None`: `None` means "not signed in", and a corrupt store would then
/// read as "not signed in" while the operator believes they are.
pub fn token_for(root: &Path, host: &str) -> Result<Option<String>> {
    let key = origin(host)?;
    let store = load_store(root)?;
    Ok(store
        .gateway
        .iter()
        .find(|entry| entry.host == key)
        .map(|entry| entry.token.clone()))
}

fn load_store(root: &Path) -> Result<CredentialStore> {
    let path = credentials_path(root);
    match fs::read_to_string(&path) {
        Ok(contents) => toml::from_str(&contents)
            .with_context(|| format!("parse credential store {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(CredentialStore::default())
        }
        Err(error) => {
            Err(error).with_context(|| format!("read credential store {}", path.display()))
        }
    }
}

fn save_store(root: &Path, store: &CredentialStore) -> Result<()> {
    let path = credentials_path(root);
    let parent = path
        .parent()
        .context("credential store path has no parent")?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("secure {}", parent.display()))?;
    }

    let contents = toml::to_string_pretty(store).context("serialize credential store")?;
    let temp = path.with_extension(format!("toml.tmp.{}", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    // Mode at creation, not after: the bytes are never briefly world-readable.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp)
        .with_context(|| format!("create {}", temp.display()))?;
    let write_result = file
        .write_all(contents.as_bytes())
        .and_then(|()| file.sync_all());
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(error).with_context(|| format!("write {}", temp.display()));
    }
    drop(file);
    if let Err(error) = fs::rename(&temp, &path) {
        let _ = fs::remove_file(&temp);
        return Err(error).with_context(|| format!("replace {}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// I6: the credential is written owner-only.
    ///
    /// A world- or group-readable token on disk is the whole secret handed to
    /// every other user of the machine.
    #[test]
    #[cfg(unix)]
    fn the_credential_is_written_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().expect("tmp");
        store(temp.path(), "gateway.example", "secret-token").expect("stored");

        let file_mode = fs::metadata(credentials_path(temp.path()))
            .expect("stat")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600, "the credential file must be owner-only");

        let dir_mode = fs::metadata(temp.path().join("config"))
            .expect("stat dir")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "the config directory must be owner-only");
    }

    /// The key is the origin, so the two spellings of one gateway are one entry.
    #[test]
    fn one_gateway_has_one_key_however_it_is_spelled() {
        assert_eq!(
            origin("gateway.example").expect("bare host"),
            "https://gateway.example"
        );
        assert_eq!(
            origin("https://gateway.example/").expect("explicit url"),
            "https://gateway.example"
        );
    }

    /// Storing twice for one host replaces rather than appends.
    #[test]
    fn storing_twice_replaces_the_token() {
        let temp = tempfile::tempdir().expect("tmp");
        store(temp.path(), "gateway.example", "first").expect("stored");
        store(temp.path(), "https://gateway.example/", "second").expect("stored");

        assert_eq!(
            token_for(temp.path(), "gateway.example").expect("read"),
            Some("second".to_owned())
        );
        let store = load_store(temp.path()).expect("read");
        assert_eq!(store.gateway.len(), 1, "one origin is one credential");
    }

    /// Not signed in is `None`; a corrupt store is an error, never `None`.
    #[test]
    fn a_missing_store_is_absence_but_a_broken_one_is_an_error() {
        let temp = tempfile::tempdir().expect("tmp");
        assert_eq!(
            token_for(temp.path(), "gateway.example").expect("absent"),
            None
        );

        let path = credentials_path(temp.path());
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(&path, "not [ valid").expect("write");
        assert!(token_for(temp.path(), "gateway.example").is_err());
    }
}
