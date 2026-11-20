//! CLI support for the P2P peer session (MAAS-T-36): device key files and the
//! reader for the legacy directory of applied packs.
//!
//! # Device key file
//!
//! `p2p-keygen` writes a JSON file holding the device's instance id and the
//! 32-byte Ed25519 secret (hex), mode 0600. The printed **public key hex** is
//! what gets registered at the gateway (`POST /v1/devices`); the printed
//! fingerprint must then appear in the registry. The secret never leaves the
//! file.
//!
//! # Legacy pack directory
//!
//! Received packs used to be applied as files in a landing directory,
//! `applied-<pack>-v<version>.json`. They are applied to the database now
//! ([`crate::learner_store::StoragePackApplyStore`]); [`LegacyPackDir`] only
//! reads such a directory so `p2p-receive` can import it at start. Nothing
//! here writes to it.

// Fail-loud on untrusted input; production paths never unwrap. Tests assert
// on known-good fixtures and are exempt.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)
)]

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use ferrosa_memory_core::remote_identity::{InstanceId, InstanceSigningIdentity};

use crate::learner_ingest::StagedPack;

/// The on-disk device key file (mode 0600).
#[derive(Debug, Serialize, Deserialize)]
pub struct DeviceKeyFile {
    /// The device's instance id.
    pub instance_id: Uuid,
    /// The 32-byte Ed25519 secret, hex. NEVER logged or transmitted.
    pub secret_hex: String,
}

/// Errors from CLI support paths. All fail-closed.
#[derive(Debug, thiserror::Error)]
pub enum PeerCliError {
    #[error("io on {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("device key file {0}: {1}")]
    KeyFile(PathBuf, String),
    #[error("serialize: {0}")]
    Serde(#[from] serde_json::Error),
}

fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> PeerCliError + '_ {
    move |source| PeerCliError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Generate a fresh device identity and write its key file (0600).
/// Returns the identity so the caller can print the public key + fingerprint
/// for gateway registration.
pub fn keygen(out: &Path) -> Result<InstanceSigningIdentity, PeerCliError> {
    let identity = InstanceSigningIdentity::generate(InstanceId(Uuid::new_v4()));
    let file = DeviceKeyFile {
        instance_id: identity.instance_id.0,
        secret_hex: hex_encode(&identity.secret_bytes()),
    };
    let json = serde_json::to_vec_pretty(&file)?;
    // Write-then-rename so a crash never leaves a partial secret file.
    let tmp = out.with_extension("tmp");
    std::fs::write(&tmp, &json).map_err(io_err(&tmp))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            .map_err(io_err(&tmp))?;
    }
    std::fs::rename(&tmp, out).map_err(io_err(out))?;
    Ok(identity)
}

/// Load a device identity from its key file.
pub fn load_identity(path: &Path) -> Result<InstanceSigningIdentity, PeerCliError> {
    let bytes = std::fs::read(path).map_err(io_err(path))?;
    let file: DeviceKeyFile = serde_json::from_slice(&bytes)?;
    let secret = parse_hex32(&file.secret_hex).ok_or_else(|| {
        PeerCliError::KeyFile(path.to_path_buf(), "secret must be 64 hex chars".into())
    })?;
    Ok(InstanceSigningIdentity::from_secret_bytes(
        InstanceId(file.instance_id),
        secret,
    ))
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

fn parse_hex32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    // The length check above guarantees 32 whole pairs and an empty remainder;
    // `as_chunks` yields `&[u8; 2]`, so the pair length is known at compile time.
    let (pairs, _remainder) = hex.as_bytes().as_chunks::<2>();
    for (i, chunk) in pairs.iter().enumerate() {
        let hi = hex_digit(*chunk.first()?)?;
        let lo = hex_digit(*chunk.get(1)?)?;
        *out.get_mut(i)? = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Legacy pack directory (read-only import source)
// ---------------------------------------------------------------------------

/// A landing directory the pre-database `p2p-receive` applied packs into.
///
/// Read-only. Each pack's applied version is its highest
/// `applied-<pack>-v<version>.json`; a lower file is a superseded apply and
/// staging files (`staged-*`) were never applied, so neither is read.
pub struct LegacyPackDir {
    dir: PathBuf,
}

impl LegacyPackDir {
    /// Open an existing directory. A missing directory is an error: the
    /// caller named it as holding applied packs.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, PeerCliError> {
        let dir = dir.into();
        let meta = std::fs::metadata(&dir).map_err(io_err(&dir))?;
        if !meta.is_dir() {
            return Err(PeerCliError::Io {
                path: dir,
                source: std::io::Error::other("not a directory"),
            });
        }
        Ok(Self { dir })
    }

    /// The directory this reads.
    pub fn path(&self) -> &Path {
        &self.dir
    }

    /// Every pack with an applied file, and its highest applied version, in
    /// pack id order.
    pub fn applied_heads(&self) -> Result<Vec<(Uuid, u64)>, PeerCliError> {
        let mut heads: std::collections::BTreeMap<Uuid, u64> = Default::default();
        for entry in std::fs::read_dir(&self.dir).map_err(io_err(&self.dir))? {
            let entry = entry.map_err(io_err(&self.dir))?;
            let name = entry.file_name();
            // A name that is not UTF-8 was not written by the directory store.
            let Some(name) = name.to_str() else { continue };
            if let Some((pack_id, version)) = parse_applied_name(name) {
                let max = heads.entry(pack_id).or_insert(version);
                *max = (*max).max(version);
            }
        }
        Ok(heads.into_iter().collect())
    }

    /// Read the pack applied as `version` of `pack_id`, checking the file
    /// holds the pack its name says.
    pub fn read_applied(&self, pack_id: Uuid, version: u64) -> anyhow::Result<StagedPack> {
        let path = self.dir.join(format!("applied-{pack_id}-v{version}.json"));
        let bytes = std::fs::read(&path).map_err(io_err(&path))?;
        let applied: StagedPack = serde_json::from_slice(&bytes)?;
        if (applied.pack_id, applied.pack_version) != (pack_id, version) {
            anyhow::bail!(
                "{} holds pack {} v{}, not {pack_id} v{version}",
                path.display(),
                applied.pack_id,
                applied.pack_version
            );
        }
        Ok(applied)
    }
}

/// `applied-<pack>-v<version>.json` → `(pack, version)`.
fn parse_applied_name(name: &str) -> Option<(Uuid, u64)> {
    let rest = name.strip_prefix("applied-")?;
    let pack_id = Uuid::parse_str(rest.get(..36)?).ok()?;
    let digits = rest.get(36..)?.strip_prefix("-v")?.strip_suffix(".json")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((pack_id, digits.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    /// `parse_hex32` decodes every byte value, and rejects malformed input.
    ///
    /// Cover for the `as_chunks::<2>()` rewrite: the decoder indexes into
    /// fixed-size pairs now, so a mistake here would silently mis-decode key
    /// material rather than fail to compile.
    #[test]
    fn parse_hex32_roundtrips_every_byte_value_and_rejects_garbage() {
        let mut key = [0u8; 32];
        for (i, slot) in key.iter_mut().enumerate() {
            // 0, 8, 16 ... 248 — spans the low and high nibble ranges.
            *slot = (i as u8).wrapping_mul(8);
        }
        let encoded = hex_encode(&key);
        assert_eq!(encoded.len(), 64);
        assert_eq!(parse_hex32(&encoded), Some(key));

        assert_eq!(parse_hex32(""), None, "empty input");
        assert_eq!(parse_hex32(&encoded[..62]), None, "too short");
        assert_eq!(parse_hex32(&format!("{encoded}00")), None, "too long");
        assert_eq!(parse_hex32(&"zz".repeat(32)), None, "non-hex digits");
    }

    #[test]
    fn keygen_roundtrips_through_the_key_file() {
        let dir = std::env::temp_dir().join(format!("t36-keygen-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("device.key.json");
        let generated = keygen(&path).expect("keygen");
        let loaded = load_identity(&path).expect("load");
        assert_eq!(loaded.instance_id, generated.instance_id);
        assert_eq!(
            loaded.public_identity().public_key_fingerprint,
            generated.public_identity().public_key_fingerprint
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "key file must be 0600");
        }
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn applied_file_names_parse_only_in_their_own_shape() {
        let id = Uuid::from_u128(0x3e8);
        assert_eq!(
            parse_applied_name(&format!("applied-{id}-v12.json")),
            Some((id, 12))
        );
        assert_eq!(
            parse_applied_name(&format!("staged-{id}-v3-0a9f.json")),
            None
        );
        assert_eq!(parse_applied_name(&format!("staged-{id}.json")), None);
        assert_eq!(
            parse_applied_name(&format!("applied-{id}-v3.json.tmp")),
            None
        );
        assert_eq!(parse_applied_name(&format!("applied-{id}-v.json")), None);
        assert_eq!(parse_applied_name("applied-not-a-uuid-v1.json"), None);
    }

    fn staged(pack_id: Uuid, version: u64) -> StagedPack {
        StagedPack {
            pack_id,
            pack_version: version,
            entities: vec![],
            folds: vec![],
            temporal: vec![],
            edges: vec![],
            provenance: vec![],
            ttl_expires_at: Some(Utc::now()),
            remote_id: Uuid::new_v4(),
        }
    }

    /// The legacy reader finds each pack's newest applied file, ignores
    /// staging and the ledger, and refuses a file that holds another pack.
    #[test]
    fn legacy_dir_reads_the_newest_applied_file_of_each_pack() {
        let dir = std::env::temp_dir().join(format!("legacy-packs-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let write = |name: String, pack: &StagedPack| {
            std::fs::write(
                dir.join(name),
                serde_json::to_vec_pretty(pack).expect("json"),
            )
            .expect("write");
        };
        write(format!("applied-{a}-v2.json"), &staged(a, 2));
        write(format!("applied-{a}-v3.json"), &staged(a, 3));
        write(format!("staged-{a}-v4-0a9f.json"), &staged(a, 4));
        write(format!("staged-{b}.json"), &staged(b, 9));
        write(format!("applied-{b}-v1.json"), &staged(a, 1));
        std::fs::write(dir.join("versions.json"), b"{}").expect("ledger");

        let legacy = LegacyPackDir::open(&dir).expect("open");
        assert_eq!(legacy.applied_heads().expect("heads"), vec![(a, 3), (b, 1)]);
        assert_eq!(legacy.read_applied(a, 3).expect("read").pack_version, 3);
        let err = legacy.read_applied(b, 1).expect_err("wrong pack in file");
        assert!(err.to_string().contains("not"), "{err}");
        std::fs::remove_dir_all(&dir).expect("cleanup");
        assert!(
            LegacyPackDir::open(&dir).is_err(),
            "a missing dir is an error"
        );
    }
}
