//! Editing `broker.toml`: enrol and revoke providers, grant and ungrant
//! callers.
//!
//! Every edit is read, change, VALIDATE, write: the new document is judged by
//! [`Policy::from_document`], the same function the broker loads with, before
//! anything touches the disk, so an edit can never leave a file the broker
//! would refuse. The write is atomic (a 0600 temporary in the same directory,
//! fsync, rename, fsync the directory) and runs under an exclusive lock on
//! `broker.toml.lock`, so two concurrent edits cannot lose one another.
//!
//! Errors never echo key material: a public key that does not parse is
//! reported by its length and position, never its text, because the most
//! likely mistake is passing the PRIVATE key file.
//!
//! A hand-edited file's comments are not preserved; [`Edit::dropped_comments`]
//! says when that happened so the caller can tell the operator.

use std::io::Write as _;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use ed25519_dalek::VerifyingKey;
use rand::RngCore;

use crate::policy::{Grant, Policy, PolicyDocument, PolicyError, ProviderEntry};
use crate::wire::{b64_decode, b64_encode, valid_provider_id};

/// Why an edit was refused. Nothing was written.
#[derive(Debug, thiserror::Error)]
pub enum EditError {
    /// The file is open to other users, another user's, or unreadable.
    #[error("{0}")]
    Unsafe(String),
    /// The requested change is not allowed or not meaningful.
    #[error("{0}")]
    Refused(String),
    /// The result would not be a policy the broker accepts.
    #[error("the edited policy would be invalid: {0}")]
    Invalid(String),
    /// Reading, locking or writing failed.
    #[error("{context}: {error}")]
    Io {
        /// What was being done.
        context: String,
        /// The failure.
        error: std::io::Error,
    },
}

fn io(context: impl Into<String>) -> impl FnOnce(std::io::Error) -> EditError {
    let context = context.into();
    move |error| EditError::Io { context, error }
}

/// Whether an edit changed the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Written.
    Changed,
    /// Already so; nothing written.
    Unchanged,
}

/// What [`edit`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Edit {
    /// Whether the file changed.
    pub change: Change,
    /// The previous file had `#` comments, which a rewrite does not keep.
    pub dropped_comments: bool,
}

/// A public key as the policy names it, from operator input: base64url of
/// 32 bytes that form a valid Ed25519 point. Surrounding whitespace is
/// ignored. Never echoes the input.
pub fn parse_public_key(text: &[u8]) -> Result<String, EditError> {
    let refuse = |why: &str| {
        EditError::Refused(format!(
            "the key is not an Ed25519 public key in base64url ({why}). Pass the PUBLIC \
             key the provider prints for enrolment, never its key file"
        ))
    };
    let text = std::str::from_utf8(text).map_err(|_| refuse("it is not text"))?;
    let trimmed = text.trim();
    if trimmed.lines().count() != 1 {
        return Err(refuse("it is not exactly one line"));
    }
    let raw = b64_decode(trimmed).map_err(|_| refuse("it does not decode"))?;
    let bytes: [u8; 32] = raw
        .as_slice()
        .try_into()
        .map_err(|_| refuse(&format!("it decodes to {} bytes, not 32", raw.len())))?;
    let key = VerifyingKey::from_bytes(&bytes).map_err(|_| refuse("it is not a curve point"))?;
    Ok(b64_encode(key.as_bytes()))
}

/// Enrol `provider` under `public_key` (from [`parse_public_key`]) offering
/// `offers`. The same enrolment again is unchanged; a different key or offer
/// for an enrolled id is refused (revoke first), as is a key already
/// enrolled under another id.
pub fn allow(
    doc: &mut PolicyDocument,
    provider: &str,
    public_key: &str,
    offers: &[Grant],
) -> Result<Change, EditError> {
    if !valid_provider_id(provider) {
        return Err(EditError::Refused(format!(
            "provider id {provider:?} is not [a-z][a-z0-9]{{0,23}}"
        )));
    }
    if offers.is_empty() {
        return Err(EditError::Refused(
            "name at least one grant the provider may offer (observe, operate)".to_owned(),
        ));
    }
    let mut may_offer: Vec<String> = offers.iter().map(|g| g.as_str().to_owned()).collect();
    may_offer.sort();
    may_offer.dedup();
    if let Some(other) = doc
        .provider
        .iter()
        .find(|entry| entry.public_key == public_key && entry.id != provider)
    {
        return Err(EditError::Refused(format!(
            "that key is already enrolled as provider {}; one key, one provider",
            other.id
        )));
    }
    match doc.provider.iter().find(|entry| entry.id == provider) {
        Some(existing)
            if existing.public_key == public_key && sorted(&existing.may_offer) == may_offer =>
        {
            Ok(Change::Unchanged)
        }
        Some(_) => Err(EditError::Refused(format!(
            "provider {provider} is already enrolled with another key or other grants; \
             `fmem broker revoke {provider}` first"
        ))),
        None => {
            doc.provider.push(ProviderEntry {
                id: provider.to_owned(),
                public_key: public_key.to_owned(),
                may_offer,
            });
            Ok(Change::Changed)
        }
    }
}

fn sorted(words: &[String]) -> Vec<String> {
    let mut words = words.to_vec();
    words.sort();
    words
}

/// Remove `provider`'s enrolment. An id that is not enrolled is refused, so
/// a typo is not mistaken for a revocation.
pub fn revoke(doc: &mut PolicyDocument, provider: &str) -> Result<Change, EditError> {
    let before = doc.provider.len();
    doc.provider.retain(|entry| entry.id != provider);
    if doc.provider.len() == before {
        return Err(EditError::Refused(format!(
            "provider {provider} is not enrolled; `fmem broker list` shows who is"
        )));
    }
    Ok(Change::Changed)
}

fn grant_list<'a>(doc: &'a mut PolicyDocument, harness: Option<&str>) -> &'a mut Vec<String> {
    match harness {
        None => &mut doc.callers.local,
        Some(id) => &mut doc.callers.harness.entry(id.to_owned()).or_default().grants,
    }
}

/// Grant `grant` to every local harness, or to one.
pub fn grant(doc: &mut PolicyDocument, grant: Grant, harness: Option<&str>) -> Change {
    let list = grant_list(doc, harness);
    if list.iter().any(|word| word == grant.as_str()) {
        return Change::Unchanged;
    }
    list.push(grant.as_str().to_owned());
    list.sort();
    Change::Changed
}

/// Withdraw `grant` from every local harness, or from one.
pub fn ungrant(doc: &mut PolicyDocument, grant: Grant, harness: Option<&str>) -> Change {
    let list = grant_list(doc, harness);
    let before = list.len();
    list.retain(|word| word != grant.as_str());
    let change = if list.len() == before {
        Change::Unchanged
    } else {
        Change::Changed
    };
    doc.callers
        .harness
        .retain(|_, entry| !entry.grants.is_empty());
    change
}

/// Read the policy document, or an empty one when the file does not exist.
/// Refuses a file another user owns or can write, as the broker does.
pub fn read(path: &Path, uid: u32) -> Result<(PolicyDocument, bool), EditError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((PolicyDocument::default(), false));
        }
        Err(error) => return Err(io(format!("reading {}", path.display()))(error)),
    };
    let meta = std::fs::metadata(path).map_err(io(format!("reading {}", path.display())))?;
    if meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return Err(EditError::Unsafe(format!(
            "{} is owned by uid {} with mode {:o}; it must be this user's and writable by no one \
             else before it is edited",
            path.display(),
            meta.uid(),
            meta.mode() & 0o777
        )));
    }
    let doc: PolicyDocument = toml::from_str(&text).map_err(|error| {
        EditError::Invalid(format!("{} does not parse: {error}", path.display()))
    })?;
    let had_comments = text.lines().any(|line| line.trim_start().starts_with('#'));
    Ok((doc, had_comments))
}

/// Lock, read, apply `change`, validate, and write atomically.
pub fn edit<F>(path: &Path, uid: u32, change: F) -> Result<Edit, EditError>
where
    F: FnOnce(&mut PolicyDocument) -> Result<Change, EditError>,
{
    let dir = path
        .parent()
        .ok_or_else(|| EditError::Refused(format!("{} has no directory", path.display())))?;
    ensure_config_dir(dir, uid)?;
    let _lock = Lock::acquire(&lock_path(path))?;
    let (mut doc, had_comments) = read(path, uid)?;
    let outcome = change(&mut doc)?;
    if outcome == Change::Unchanged {
        return Ok(Edit {
            change: outcome,
            dropped_comments: false,
        });
    }
    Policy::from_document(&doc)
        .map_err(|error: PolicyError| EditError::Invalid(error.to_string()))?;
    let text = toml::to_string(&doc).map_err(|error| EditError::Invalid(error.to_string()))?;
    write_atomically(path, text.as_bytes())?;
    Ok(Edit {
        change: outcome,
        dropped_comments: had_comments,
    })
}

/// Create the config directory 0700 if missing. An existing one must be this
/// user's and writable by no one else, or another user could swap the file.
fn ensure_config_dir(dir: &Path, uid: u32) -> Result<(), EditError> {
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
    {
        Ok(()) => {}
        Err(error) => return Err(io(format!("creating {}", dir.display()))(error)),
    }
    let meta = std::fs::metadata(dir).map_err(io(format!("reading {}", dir.display())))?;
    if meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return Err(EditError::Unsafe(format!(
            "{} is owned by uid {} with mode {:o}; it must be this user's and writable by no one else",
            dir.display(),
            meta.uid(),
            meta.mode() & 0o777
        )));
    }
    Ok(())
}

fn lock_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".lock");
    path.with_file_name(name)
}

/// An exclusive advisory lock, held until dropped (the kernel releases it on
/// close, so a crashed editor cannot leave it held).
struct Lock {
    // Held, never read: closing it is what releases the lock.
    _held: std::fs::File,
}

impl Lock {
    fn acquire(path: &Path) -> Result<Self, EditError> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(path)
            .map_err(io(format!("opening {}", path.display())))?;
        // SAFETY: a valid open fd; flock has no other preconditions.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(io(format!("locking {}", path.display()))(
                std::io::Error::last_os_error(),
            ));
        }
        Ok(Self { _held: file })
    }
}

fn write_atomically(path: &Path, bytes: &[u8]) -> Result<(), EditError> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut suffix = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut suffix);
    let temp = dir.join(format!(".broker.toml.{}.tmp", b64_encode(&suffix)));
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temp, path)?;
        std::fs::File::open(dir)?.sync_all()
    })();
    if let Err(error) = written {
        if let Err(cleanup) = std::fs::remove_file(&temp)
            && cleanup.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(temp = %temp.display(), %cleanup, "could not remove a temporary policy file");
        }
        return Err(io(format!("writing {}", path.display()))(error));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use ed25519_dalek::SigningKey;

    use super::*;

    fn key_text(seed: u8) -> String {
        b64_encode(
            SigningKey::from_bytes(&[seed; 32])
                .verifying_key()
                .as_bytes(),
        )
    }

    fn uid() -> u32 {
        crate::socket::effective_uid()
    }

    #[test]
    fn allow_is_idempotent_and_refuses_a_conflicting_enrolment() {
        let mut doc = PolicyDocument::default();
        let key = key_text(1);
        assert_eq!(
            allow(&mut doc, "listener", &key, &[Grant::Observe]).unwrap(),
            Change::Changed
        );
        assert_eq!(
            allow(
                &mut doc,
                "listener",
                &key,
                &[Grant::Observe, Grant::Observe]
            )
            .unwrap(),
            Change::Unchanged
        );
        let other_key = allow(&mut doc, "listener", &key_text(2), &[Grant::Observe]);
        assert!(other_key.unwrap_err().to_string().contains("revoke"));
        let more = allow(
            &mut doc,
            "listener",
            &key,
            &[Grant::Observe, Grant::Operate],
        );
        assert!(more.is_err(), "widening an enrolment needs a revoke first");
        let same_key = allow(&mut doc, "pool", &key, &[Grant::Observe]);
        assert!(
            same_key
                .unwrap_err()
                .to_string()
                .contains("one key, one provider")
        );
        assert!(allow(&mut doc, "bad_id", &key_text(3), &[Grant::Observe]).is_err());
        assert!(allow(&mut doc, "pool", &key_text(3), &[]).is_err());
        assert_eq!(doc.provider.len(), 1);
    }

    #[test]
    fn revoke_refuses_an_id_that_is_not_enrolled() {
        let mut doc = PolicyDocument::default();
        allow(&mut doc, "listener", &key_text(1), &[Grant::Observe]).unwrap();
        assert!(
            revoke(&mut doc, "listenr")
                .unwrap_err()
                .to_string()
                .contains("not enrolled")
        );
        assert_eq!(revoke(&mut doc, "listener").unwrap(), Change::Changed);
        assert!(doc.provider.is_empty());
    }

    #[test]
    fn grants_are_set_and_withdrawn_per_caller() {
        let mut doc = PolicyDocument::default();
        assert_eq!(grant(&mut doc, Grant::Observe, None), Change::Changed);
        assert_eq!(grant(&mut doc, Grant::Observe, None), Change::Unchanged);
        assert_eq!(
            grant(&mut doc, Grant::Operate, Some("codex")),
            Change::Changed
        );
        assert_eq!(doc.callers.local, ["observe"]);
        assert_eq!(doc.callers.harness["codex"].grants, ["operate"]);
        assert_eq!(
            ungrant(&mut doc, Grant::Operate, Some("codex")),
            Change::Changed
        );
        assert!(
            doc.callers.harness.is_empty(),
            "an emptied harness entry is dropped"
        );
        assert_eq!(ungrant(&mut doc, Grant::Operate, None), Change::Unchanged);
    }

    /// The most likely mistake is the PRIVATE key file. It is refused, and
    /// the refusal does not echo it in any encoding.
    #[test]
    fn a_private_key_file_is_refused_without_being_echoed() {
        let secret = [0xA7u8; 32];
        let error = parse_public_key(&secret).unwrap_err().to_string();
        assert!(error.contains("PUBLIC"), "{error}");
        assert!(!error.contains(&b64_encode(&secret)), "{error}");
        for bad in [
            &b"not base64 !!"[..],
            b"",
            b"AAAA\nAAAA",
            &b64_encode(&[1u8; 31]).into_bytes(),
        ] {
            let error = parse_public_key(bad).unwrap_err().to_string();
            assert!(
                !error.contains(std::str::from_utf8(bad).unwrap_or("\u{0}")) || bad.is_empty(),
                "{error}"
            );
        }
        let key = key_text(4);
        assert_eq!(
            parse_public_key(format!("  {key}\n").as_bytes()).unwrap(),
            key
        );
    }

    fn config_dir() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config").join("broker.toml");
        (root, path)
    }

    #[test]
    fn an_edit_writes_a_0600_file_the_broker_loads() {
        let (_root, path) = config_dir();
        let key = key_text(5);
        let done = edit(&path, uid(), |doc| {
            allow(doc, "listener", &key, &[Grant::Observe])
        })
        .unwrap();
        assert_eq!(done.change, Change::Changed);
        edit(&path, uid(), |doc| Ok(grant(doc, Grant::Observe, None))).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700);
        let policy = Policy::load(&path, uid()).expect("the broker accepts what was written");
        let key = VerifyingKey::from_bytes(&b64_decode(&key).unwrap().try_into().unwrap()).unwrap();
        assert!(policy.is_enrolled("listener", &key));
        let unchanged = edit(&path, uid(), |doc| Ok(grant(doc, Grant::Observe, None))).unwrap();
        assert_eq!(unchanged.change, Change::Unchanged);
    }

    #[test]
    fn an_edit_that_fails_or_would_be_invalid_writes_nothing() {
        let (_root, path) = config_dir();
        edit(&path, uid(), |doc| Ok(grant(doc, Grant::Observe, None))).unwrap();
        let before = std::fs::read(&path).unwrap();
        let refused = edit(&path, uid(), |doc| revoke(doc, "ghost"));
        assert!(refused.is_err());
        let invalid = edit(&path, uid(), |doc| {
            doc.callers.local.push("root".into());
            Ok(Change::Changed)
        });
        assert!(matches!(invalid, Err(EditError::Invalid(_))), "{invalid:?}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn a_policy_file_others_can_write_is_not_edited() {
        let (_root, path) = config_dir();
        edit(&path, uid(), |doc| Ok(grant(doc, Grant::Observe, None))).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        let refused = edit(&path, uid(), |doc| Ok(grant(doc, Grant::Operate, None)));
        assert!(matches!(refused, Err(EditError::Unsafe(_))), "{refused:?}");
    }

    #[test]
    fn a_hand_edited_files_comments_are_reported_when_dropped() {
        let (_root, path) = config_dir();
        edit(&path, uid(), |doc| Ok(grant(doc, Grant::Observe, None))).unwrap();
        std::fs::write(&path, "# mine\n[callers]\nlocal = [\"observe\"]\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let done = edit(&path, uid(), |doc| Ok(grant(doc, Grant::Operate, None))).unwrap();
        assert!(done.dropped_comments);
    }

    /// Concurrent edits serialise on the lock: none is lost.
    #[test]
    fn concurrent_edits_are_not_lost() {
        let (_root, path) = config_dir();
        let path = std::sync::Arc::new(path);
        let editors: Vec<_> = (0..8)
            .map(|n| {
                let path = std::sync::Arc::clone(&path);
                std::thread::spawn(move || {
                    let harness = format!("h{n}");
                    edit(&path, uid(), |doc| {
                        Ok(grant(doc, Grant::Observe, Some(&harness)))
                    })
                    .unwrap();
                })
            })
            .collect();
        for editor in editors {
            editor.join().unwrap();
        }
        let (doc, _) = read(&path, uid()).unwrap();
        assert_eq!(doc.callers.harness.len(), 8, "{doc:?}");
    }
}
