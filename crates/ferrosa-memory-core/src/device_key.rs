//! The device key file: generation (0600, write-then-rename) and loading.
//!
//! The key file format the gateway enrollment and `fmem` share. Moved out of
//! the p2p crate for the public tree; the pack-directory readers that lived
//! beside it stay private (they need the pack format).
use crate::remote_identity::{InstanceId, InstanceSigningIdentity};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;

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
