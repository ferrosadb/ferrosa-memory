//! Atomic, per-harness persistence for local multi-memory profiles.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::multi_memory::MemoryProfile;

#[derive(Debug, Error)]
pub enum ProfileStoreError {
    #[error("invalid harness id `{0}`")]
    InvalidHarnessId(String),
    #[error("profile stored for `{stored}` does not match requested harness `{requested}`")]
    ProfileIdentityMismatch { requested: String, stored: String },
    #[error("profile I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("profile JSON is invalid: {0}")]
    Json(#[from] serde_json::Error),
}

/// Stores non-secret profile configuration. Authentication material is owned
/// by the local credential provider and must not be placed in these files.
#[derive(Debug, Clone)]
pub struct MemoryProfileStore {
    root: PathBuf,
}

impl MemoryProfileStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The shared same-machine profile directory used by the listener and the
    /// local MCP helper. Override it in tests or managed installations with
    /// `FERROSA_MEMORY_PROFILE_DIR`.
    pub fn for_current_user() -> Self {
        let root = std::env::var_os("FERROSA_MEMORY_PROFILE_DIR")
            .map(PathBuf::from)
            .or_else(dirs::config_dir)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("ferrosa-memory")
            .join("profiles");
        Self::new(root)
    }

    pub fn save(&self, profile: &MemoryProfile) -> Result<(), ProfileStoreError> {
        let destination = self.profile_path(&profile.harness_id)?;
        fs::create_dir_all(&self.root)?;
        set_private_directory_permissions(&self.root)?;

        let bytes = serde_json::to_vec_pretty(profile)?;
        let mut temporary = tempfile::NamedTempFile::new_in(&self.root)?;
        temporary.write_all(&bytes)?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(destination)
            .map_err(|error| error.error)?;
        Ok(())
    }

    pub fn load(&self, harness_id: &str) -> Result<Option<MemoryProfile>, ProfileStoreError> {
        let path = self.profile_path(harness_id)?;
        match fs::read(path) {
            Ok(bytes) => {
                let profile: MemoryProfile = serde_json::from_slice(&bytes)?;
                if profile.harness_id != harness_id {
                    return Err(ProfileStoreError::ProfileIdentityMismatch {
                        requested: harness_id.to_owned(),
                        stored: profile.harness_id,
                    });
                }
                Ok(Some(profile))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn profile_path(&self, harness_id: &str) -> Result<PathBuf, ProfileStoreError> {
        if harness_id.is_empty()
            || !harness_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(ProfileStoreError::InvalidHarnessId(harness_id.to_owned()));
        }
        Ok(self.root.join(format!("{harness_id}.json")))
    }
}

#[cfg(unix)]
fn set_private_directory_permissions(path: &Path) -> Result<(), std::io::Error> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn set_private_directory_permissions(_path: &Path) -> Result<(), std::io::Error> {
    Ok(())
}
