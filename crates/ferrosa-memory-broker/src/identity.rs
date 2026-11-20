//! A provider's signing key on disk: 32 raw Ed25519 secret bytes, mode 0600.
//!
//! Created on first use so a provider can print the public key an operator
//! enrols. A key file another user can read, or one of the wrong length, is
//! refused rather than replaced: replacing it would silently change the
//! provider's identity and every broker would start refusing it.

use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use ed25519_dalek::SigningKey;
use rand::RngCore;

use crate::wire::b64_encode;

/// Load the key at `path`, creating it (and its directory, 0700) if missing.
pub fn load_or_create_key(path: &Path) -> io::Result<SigningKey> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => read_key(path, &meta),
        Err(error) if error.kind() == io::ErrorKind::NotFound => create_key(path),
        Err(error) => Err(error),
    }
}

fn read_key(path: &Path, meta: &std::fs::Metadata) -> io::Result<SigningKey> {
    let refuse = |why: String| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{}: {why}", path.display()),
        )
    };
    if !meta.is_file() {
        return Err(refuse("is not a regular file".to_owned()));
    }
    if meta.uid() != crate::socket::effective_uid() {
        return Err(refuse(format!("is owned by uid {}", meta.uid())));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(refuse(format!(
            "has mode {:o}; a signing key must be 0600",
            meta.mode() & 0o777
        )));
    }
    let bytes = std::fs::read(path)?;
    let secret: [u8; 32] = bytes.as_slice().try_into().map_err(|_| {
        refuse(format!(
            "holds {} bytes, not a 32-byte Ed25519 secret",
            bytes.len()
        ))
    })?;
    Ok(SigningKey::from_bytes(&secret))
}

fn create_key(path: &Path) -> io::Result<SigningKey> {
    if let Some(dir) = path.parent() {
        crate::socket::ensure_private_dir(dir, crate::socket::effective_uid())?;
    }
    let mut secret = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut secret);
    // create_new: two providers starting at once cannot both write a key.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(&secret)?;
    file.sync_all()?;
    tracing::info!(key = %path.display(), "created a capability provider signing key");
    Ok(SigningKey::from_bytes(&secret))
}

/// The public key as `broker.toml` names it.
#[must_use]
pub fn public_key_text(key: &SigningKey) -> String {
    b64_encode(key.verifying_key().as_bytes())
}

/// The `[[provider]]` stanza an operator adds to enrol this provider.
#[must_use]
pub fn enrolment_stanza(provider: &str, key: &SigningKey, may_offer: &[&str]) -> String {
    let grants = may_offer
        .iter()
        .map(|grant| format!("\"{grant}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "[[provider]]\nid = \"{provider}\"\npublic_key = \"{}\"\nmay_offer = [{grants}]\n",
        public_key_text(key)
    )
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn a_key_is_created_once_and_then_reloaded_unchanged() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("keys").join("listener.key");
        let created = load_or_create_key(&path).expect("created");
        let mode = std::fs::metadata(&path).expect("key").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let loaded = load_or_create_key(&path).expect("loaded");
        assert_eq!(created.to_bytes(), loaded.to_bytes());
        let stanza = enrolment_stanza("listener", &loaded, &["observe"]);
        let policy = crate::policy::Policy::parse(&stanza).expect("the stanza is a valid policy");
        assert!(format!("{policy:?}").contains("listener"));
    }

    #[test]
    fn a_shared_or_truncated_key_is_refused_not_replaced() {
        let dir = tempfile::tempdir().expect("dir");
        // In a subdirectory: the key's directory must itself be private, and
        // the tempdir is 0755.
        let path = dir.path().join("keys").join("listener.key");
        load_or_create_key(&path).expect("created");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        let error = load_or_create_key(&path).expect_err("refused");
        assert!(error.to_string().contains("must be 0600"), "{error}");
        std::fs::write(&path, b"short").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        let error = load_or_create_key(&path).expect_err("refused");
        assert!(error.to_string().contains("not a 32-byte"), "{error}");
        assert_eq!(
            std::fs::read(&path).expect("kept"),
            b"short",
            "never replaced"
        );
    }
}
