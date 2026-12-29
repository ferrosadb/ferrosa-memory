//! Module: the tenant a single-user (stdio) server serves, stable across starts.
//!
//! Every row belongs to a tenant. An agent starts a new stdio server for each
//! session, so the tenant has to be the same one every time: a server that
//! picks its own on each start stores rows the next one cannot see.
//!
//! The order:
//! 1. `[server] tenant_id` in the config, when set.
//! 2. The id saved beside the config by an earlier start.
//! 3. First start only: a new random id, saved before it is used.
//!
//! The id is saved in `<config name>.tenant-id` next to the config file, so two
//! configs for two databases keep two tenants, and moving the config directory
//! moves the tenant with it. HTTP servers do not use this: they take the tenant
//! from each caller's credentials.
//!
//! Correctness: Correct when every start with the same config resolves the same
//! tenant, when servers racing on a first start all serve the one id that was
//! saved, and when an id that cannot be read or saved stops the start instead of
//! being replaced by a new one.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use uuid::Uuid;

/// The extension of the saved id, replacing the config's own.
const EXTENSION: &str = "tenant-id";

/// A saved id is one UUID and a newline. Anything larger is not our file.
const MAX_FILE_BYTES: u64 = 256;

/// Where a resolved tenant came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// `[server] tenant_id`.
    Config,
    /// Saved by an earlier start.
    Saved,
    /// Created and saved by this start.
    Created,
}

/// The tenant to serve, and where it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTenant {
    pub id: Uuid,
    pub source: Source,
}

/// Why no tenant could be resolved. The server must not start on any of these.
#[derive(Debug, thiserror::Error)]
pub enum LocalTenantError {
    #[error(
        "[server] tenant_id {0:?} is not a UUID; correct it, or remove it to use the saved one"
    )]
    InvalidConfigured(String),
    #[error(
        "{} does not hold a tenant id. Your memories are stored under the id it used to hold: \
         restore the file, or set [server] tenant_id. Deleting it starts an empty memory",
        .0.display()
    )]
    InvalidSaved(PathBuf),
    #[error("cannot read the saved tenant id {}: {source}", path.display())]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(
        "cannot save a tenant id to {}: {source}. Make the directory writable, or set \
         [server] tenant_id to a UUID you generate",
        path.display()
    )]
    Save {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// Where the id for `config_path` is saved.
#[must_use]
pub fn saved_path(config_path: &Path) -> PathBuf {
    config_path.with_extension(EXTENSION)
}

/// Resolve the tenant: configured, else saved in `saved`, else created there.
pub fn resolve(configured: Option<&str>, saved: &Path) -> Result<LocalTenant, LocalTenantError> {
    if let Some(raw) = configured {
        let id = Uuid::parse_str(raw.trim())
            .map_err(|_| LocalTenantError::InvalidConfigured(raw.to_owned()))?;
        return Ok(LocalTenant {
            id,
            source: Source::Config,
        });
    }
    if let Some(id) = read_saved(saved)? {
        return Ok(LocalTenant {
            id,
            source: Source::Saved,
        });
    }
    create(saved)
}

/// The saved id, or `None` when nothing has been saved yet.
///
/// # Errors
///
/// The file is there and cannot be read, or does not hold an id.
pub fn read_saved(path: &Path) -> Result<Option<Uuid>, LocalTenantError> {
    let read_error = |source| LocalTenantError::Read {
        path: path.to_path_buf(),
        source,
    };
    let size = match std::fs::metadata(path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(read_error(error)),
    };
    if size > MAX_FILE_BYTES {
        return Err(LocalTenantError::InvalidSaved(path.to_path_buf()));
    }
    let bytes = std::fs::read(path).map_err(read_error)?;
    std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| Uuid::parse_str(text.trim()).ok())
        .map(Some)
        .ok_or_else(|| LocalTenantError::InvalidSaved(path.to_path_buf()))
}

/// Save a new id, or adopt the one another server saved first.
///
/// The id is written in full to a temporary file and then moved into place only
/// if nothing is there, so a second server never replaces the first one's id
/// and never reads half of it.
fn create(path: &Path) -> Result<LocalTenant, LocalTenantError> {
    let save_error = |source| LocalTenantError::Save {
        path: path.to_path_buf(),
        source,
    };
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(dir).map_err(save_error)?;
    let id = Uuid::new_v4();
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(save_error)?;
    writeln!(file, "{id}").map_err(save_error)?;
    file.as_file().sync_all().map_err(save_error)?;
    match file.persist_noclobber(path) {
        Ok(_) => {
            // The name must survive a power cut too, not only the contents.
            #[cfg(unix)]
            std::fs::File::open(dir)
                .and_then(|dir| dir.sync_all())
                .map_err(save_error)?;
            Ok(LocalTenant {
                id,
                source: Source::Created,
            })
        }
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            let id = read_saved(path)?
                .ok_or_else(|| LocalTenantError::InvalidSaved(path.to_path_buf()))?;
            Ok(LocalTenant {
                id,
                source: Source::Saved,
            })
        }
        Err(error) => Err(save_error(error.error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIGURED: &str = "00000000-0000-0000-0000-000000000123";

    fn saved_in(dir: &tempfile::TempDir) -> PathBuf {
        saved_path(&dir.path().join("ferrosa-memory.toml"))
    }

    #[test]
    fn the_id_sits_beside_its_config_and_is_named_after_it() {
        assert_eq!(
            saved_path(Path::new("/etc/fmem/work.toml")),
            Path::new("/etc/fmem/work.tenant-id")
        );
        assert_eq!(
            saved_path(Path::new("ferrosa-memory.toml")),
            Path::new("ferrosa-memory.tenant-id")
        );
    }

    #[test]
    fn the_first_start_creates_an_id_and_later_starts_reuse_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = saved_in(&dir);
        let first = resolve(None, &path).unwrap();
        assert_eq!(first.source, Source::Created);
        for _ in 0..3 {
            let later = resolve(None, &path).unwrap();
            assert_eq!((later.id, later.source), (first.id, Source::Saved));
        }
    }

    #[test]
    fn a_configured_id_wins_and_saves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = saved_in(&dir);
        let tenant = resolve(Some(CONFIGURED), &path).unwrap();
        assert_eq!(tenant.id, Uuid::parse_str(CONFIGURED).unwrap());
        assert_eq!(tenant.source, Source::Config);
        assert!(!path.exists());
    }

    #[test]
    fn a_malformed_configured_id_is_an_error_not_a_new_tenant() {
        let dir = tempfile::tempdir().unwrap();
        let path = saved_in(&dir);
        for raw in ["", "not-a-uuid"] {
            let error = resolve(Some(raw), &path).unwrap_err();
            assert!(matches!(error, LocalTenantError::InvalidConfigured(_)));
        }
        assert!(!path.exists());
    }

    #[test]
    fn a_damaged_saved_id_is_an_error_and_is_left_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let path = saved_in(&dir);
        for damaged in [&b""[..], b"half-a-uu", b"\xff\xfe", &[b'a'; 4096]] {
            std::fs::write(&path, damaged).unwrap();
            let error = resolve(None, &path).unwrap_err();
            assert!(matches!(error, LocalTenantError::InvalidSaved(_)));
            assert!(error.to_string().contains(&path.display().to_string()));
            assert_eq!(std::fs::read(&path).unwrap(), damaged);
        }
    }

    #[test]
    fn a_directory_that_cannot_hold_the_id_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, "").unwrap();
        let error = resolve(None, &blocker.join("ferrosa-memory.tenant-id")).unwrap_err();
        assert!(error.to_string().contains("tenant id"), "{error}");
    }

    #[test]
    fn servers_racing_on_a_first_start_all_serve_one_tenant() {
        const SERVERS: usize = 16;
        let dir = tempfile::tempdir().unwrap();
        let path = saved_in(&dir);
        let gate = std::sync::Barrier::new(SERVERS);
        let tenants: Vec<LocalTenant> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..SERVERS)
                .map(|_| {
                    scope.spawn(|| {
                        gate.wait();
                        resolve(None, &path).unwrap()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(tenants.iter().all(|t| t.id == tenants[0].id));
        let created = tenants.iter().filter(|t| t.source == Source::Created);
        assert_eq!(created.count(), 1);
        // Only the id is left behind, no temporary files.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
