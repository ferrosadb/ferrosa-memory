//! The local permission to read a folder.
//!
//! A grant is one small file in a private directory beside the server's config
//! (`<config name>.folders/`). It is the only thing that lets a server read a
//! path: the command line writes it for the person who ran it, and neither a
//! tool a client can call nor a row in the database can add one. What was read
//! is in the database; only the permission is a file.
//!
//! The directory also holds the lock that picks the one process that reads
//! folders, and `<folder>.check` files that ask it to look at a folder again.
//!
//! Correctness: a grant counts only when this user owns the file, nobody else
//! can write to it, it is not a link, and the id inside matches its name.

use std::io::{Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Most folders one configuration may have.
pub const MAX_FOLDERS: usize = 16;

const MAX_GRANT_BYTES: u64 = 64 * 1024;
const INSTALLATION_FILE: &str = "installation-id";
const LOCK_FILE: &str = "worker.lock";

/// What the person asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Wanted {
    /// Keep the folder in memory.
    Active,
    /// Keep what is stored, read nothing.
    Paused,
    /// Delete what is stored, then the grant.
    Removed,
}

/// Permission to read one folder for one tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub id: Uuid,
    pub tenant: Uuid,
    /// The folder with every link resolved. `None` only for a removal asked
    /// for on a machine that has no grant for the folder.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// The folder's name in results and listings.
    pub label: String,
    /// Read only files matching one of these patterns. Empty means every file.
    #[serde(default)]
    pub files: Vec<String>,
    pub wanted: Wanted,
}

/// The grants of one configuration.
#[derive(Debug, Clone)]
pub struct GrantStore {
    dir: PathBuf,
}

impl GrantStore {
    /// The store beside `config`. Two names for one config share a store.
    #[must_use]
    pub fn beside(config: &Path) -> Self {
        let config = config.canonicalize().unwrap_or_else(|_| config.to_owned());
        Self {
            dir: config.with_extension("folders"),
        }
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Create the directory if needed and check that only this user can use it.
    ///
    /// # Errors
    ///
    /// It cannot be created, or another user could have put a grant in it.
    pub fn prepare(&self) -> anyhow::Result<()> {
        use std::os::unix::fs::DirBuilderExt as _;
        let mut builder = std::fs::DirBuilder::new();
        match builder.mode(0o700).create(&self.dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("creating {}", self.dir.display())),
        }
        let meta = std::fs::symlink_metadata(&self.dir)
            .with_context(|| format!("checking {}", self.dir.display()))?;
        ensure!(meta.is_dir(), "{} is not a directory", self.dir.display());
        check_owner(&self.dir, &meta)
    }

    /// The file whose lock picks the one process that reads folders.
    #[must_use]
    pub fn lock_path(&self) -> PathBuf {
        self.dir.join(LOCK_FILE)
    }

    /// Whether a process reads the folders at this moment.
    #[must_use]
    pub fn has_reader(&self) -> bool {
        // A lock that cannot be opened is held by nobody we could wait for.
        std::fs::File::open(self.lock_path())
            .is_ok_and(|file| matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
    }

    /// Every grant, and a sentence for each file that is not a usable one.
    ///
    /// # Errors
    ///
    /// The directory exists and cannot be read.
    pub fn list(&self) -> anyhow::Result<(Vec<Grant>, Vec<String>)> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", self.dir.display())),
        };
        let (mut grants, mut problems) = (Vec::new(), Vec::new());
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            match read_grant(&path) {
                Ok(grant) => grants.push(grant),
                Err(e) => problems.push(format!("ignoring {}: {e:#}", path.display())),
            }
        }
        grants.sort_by(|a, b| (&a.label, a.id).cmp(&(&b.label, b.id)));
        Ok((grants, problems))
    }

    /// Store `grant`, replacing the one for the same folder.
    ///
    /// # Errors
    ///
    /// The directory is not private, or the file cannot be written.
    pub fn save(&self, grant: &Grant) -> anyhow::Result<()> {
        self.prepare()?;
        self.replace(
            &format!("{}.json", grant.id),
            &serde_json::to_vec_pretty(grant)?,
        )
    }

    /// Delete the grant of `folder`. A grant already gone is a success.
    ///
    /// # Errors
    ///
    /// The file exists and cannot be deleted.
    pub fn delete(&self, folder: Uuid) -> anyhow::Result<()> {
        for name in [format!("{folder}.check"), format!("{folder}.json")] {
            let path = self.dir.join(name);
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| format!("deleting {}", path.display()));
                }
            }
        }
        Ok(())
    }

    /// Ask the process that reads folders to look at `folder` again.
    ///
    /// # Errors
    ///
    /// This process cannot write to the directory.
    pub fn request_check(&self, folder: Uuid) -> anyhow::Result<()> {
        self.replace(
            &format!("{folder}.check"),
            Uuid::new_v4().to_string().as_bytes(),
        )
    }

    /// The last request to look at `folder` again. Each request is different
    /// from the one before.
    ///
    /// # Errors
    ///
    /// There is one, and it cannot be read.
    pub fn check_request(&self, folder: Uuid) -> anyhow::Result<Option<String>> {
        let path = self.dir.join(format!("{folder}.check"));
        match std::fs::read_to_string(&path) {
            Ok(request) => Ok(Some(request)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// The id of the folder at `path`: the same each time the folder is added
    /// here, and different on every other installation, so two machines that
    /// share a database never take each other's folder for their own.
    ///
    /// # Errors
    ///
    /// The installation id cannot be read or created.
    pub fn folder_id(&self, tenant: Uuid, path: &Path) -> anyhow::Result<Uuid> {
        use std::os::unix::ffi::OsStrExt as _;
        self.prepare()?;
        let mut name = self.installation_id()?.as_bytes().to_vec();
        name.extend_from_slice(path.as_os_str().as_bytes());
        Ok(Uuid::new_v5(&tenant, &name))
    }

    fn installation_id(&self) -> anyhow::Result<Uuid> {
        let path = self.dir.join(INSTALLATION_FILE);
        if !path.exists() {
            let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
            write!(file, "{}", Uuid::new_v4())?;
            match file.persist_noclobber(&path) {
                Ok(_) => {}
                Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.error).context("saving the installation id"),
            }
        }
        std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?
            .trim()
            .parse()
            .with_context(|| format!("{} does not hold an id", path.display()))
    }

    fn replace(&self, name: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let path = self.dir.join(name);
        let mut file = tempfile::NamedTempFile::new_in(&self.dir)
            .with_context(|| format!("writing to {}", self.dir.display()))?;
        file.write_all(bytes)?;
        file.as_file().sync_all()?;
        file.persist(&path)
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }
}

fn check_owner(path: &Path, meta: &std::fs::Metadata) -> anyhow::Result<()> {
    let me = rustix::process::geteuid().as_raw();
    ensure!(
        meta.uid() == me,
        "{} belongs to another user",
        path.display()
    );
    ensure!(
        meta.permissions().mode() & 0o022 == 0,
        "other users can write to {}",
        path.display()
    );
    Ok(())
}

fn read_grant(path: &Path) -> anyhow::Result<Grant> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "not a file");
    check_owner(path, &meta)?;
    ensure!(meta.len() <= MAX_GRANT_BYTES, "too large for a grant");
    let mut bytes = Vec::new();
    file.take(MAX_GRANT_BYTES).read_to_end(&mut bytes)?;
    let grant: Grant = serde_json::from_slice(&bytes)?;
    ensure!(
        path.file_stem()
            .is_some_and(|stem| *stem == *grant.id.to_string()),
        "the id inside is not the file's name"
    );
    ensure!(
        grant.path.as_ref().is_none_or(|path| path.is_absolute()),
        "the folder is not an absolute path"
    );
    Ok(grant)
}

/// System directories no one keeps notes in.
const SYSTEM: [&str; 11] = [
    "/dev",
    "/proc",
    "/sys",
    "/etc",
    "/private/etc",
    "/boot",
    "/System",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
];

/// Directories that belong to the system as a whole, while a folder in them can
/// be a person's own: `/usr/local/src`, `/var/log/app`, `/Volumes/Archive`.
const SHARED: [&str; 17] = [
    "/usr",
    "/usr/bin",
    "/usr/lib",
    "/usr/local",
    "/usr/share",
    "/var",
    "/private",
    "/private/var",
    "/opt",
    "/run",
    "/srv",
    "/mnt",
    "/media",
    "/Volumes",
    "/Library",
    "/Applications",
    "/nix",
];

/// Directories in a home that hold credentials.
const CREDENTIALS: [&str; 10] = [
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".password-store",
    ".config/gcloud",
    ".config/gh",
    "Library/Keychains",
];

/// Directories in a home that hold some of those among other things.
const SETTINGS: [&str; 2] = [".config", "Library"];

/// The folder at `path` with links resolved, if it may be monitored.
///
/// `private` are directories the server uses itself: neither they, nor
/// anything in them, nor a folder that contains one may be read.
///
/// # Errors
///
/// A sentence saying why this folder is refused.
pub fn check_root(
    path: &Path,
    home: Option<&Path>,
    private: &[PathBuf],
) -> Result<PathBuf, String> {
    let shown = path.display();
    let root = path
        .canonicalize()
        .map_err(|e| format!("cannot open {shown}: {e}"))?;
    if !root.is_dir() {
        return Err(format!("{shown} is not a folder"));
    }
    if root.to_str().is_none() {
        return Err(format!("the name of {shown} is not valid UTF-8"));
    }
    if root
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .count()
        == 0
        || SYSTEM.iter().any(|dir| root.starts_with(dir))
        || SHARED.iter().any(|dir| root == Path::new(dir))
    {
        return Err(format!("{shown} is a system folder"));
    }
    if let Some(home) = home.and_then(|home| home.canonicalize().ok()) {
        if home.starts_with(&root) {
            return Err(format!(
                "{shown} contains your whole home folder; name the folders you want instead"
            ));
        }
        if CREDENTIALS
            .iter()
            .any(|dir| root.starts_with(home.join(dir)))
        {
            return Err(format!("{shown} holds credentials"));
        }
        if SETTINGS.iter().any(|dir| root == home.join(dir)) {
            return Err(format!(
                "{shown} holds the settings of all programs, with their credentials; name the \
                 folders in it you want instead"
            ));
        }
    }
    for dir in private {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        if root.starts_with(&dir) || dir.starts_with(&root) {
            return Err(format!(
                "{shown} overlaps {}, which the memory server uses itself",
                dir.display()
            ));
        }
    }
    Ok(root)
}

/// The grant whose folder contains `root` or is contained in it. A folder in
/// two grants would be stored twice.
#[must_use]
pub fn overlapping<'a>(grants: &'a [Grant], root: &Path) -> Option<&'a Grant> {
    grants.iter().find(|grant| {
        grant
            .path
            .as_ref()
            .is_some_and(|path| path.starts_with(root) || root.starts_with(path))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, GrantStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = GrantStore::beside(&dir.path().join("memory.toml"));
        store.prepare().unwrap();
        (dir, store)
    }

    fn grant(path: &str) -> Grant {
        Grant {
            id: Uuid::new_v4(),
            tenant: Uuid::from_u128(7),
            path: Some(path.into()),
            label: "notes".into(),
            files: Vec::new(),
            wanted: Wanted::Active,
        }
    }

    #[test]
    fn a_saved_grant_is_listed_and_a_deleted_one_is_not() {
        let (_dir, store) = store();
        let grant = grant("/srv/notes");
        store.save(&grant).unwrap();
        assert_eq!(store.list().unwrap(), (vec![grant.clone()], vec![]));
        store.delete(grant.id).unwrap();
        store.delete(grant.id).unwrap();
        assert_eq!(store.list().unwrap(), (vec![], vec![]));
    }

    #[test]
    fn a_grant_someone_else_could_have_written_does_not_count() {
        let (_dir, store) = store();
        let shared = grant("/srv/shared");
        store.save(&shared).unwrap();
        let path = store.dir().join(format!("{}.json", shared.id));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();

        let renamed = grant("/srv/renamed");
        store.save(&renamed).unwrap();
        std::fs::rename(
            store.dir().join(format!("{}.json", renamed.id)),
            store.dir().join(format!("{}.json", Uuid::new_v4())),
        )
        .unwrap();

        let target = store.dir().join("target");
        std::fs::write(&target, serde_json::to_vec(&grant("/srv/link")).unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, store.dir().join("link.json")).unwrap();

        let (grants, problems) = store.list().unwrap();
        assert_eq!(grants, vec![]);
        assert_eq!(problems.len(), 3, "{problems:?}");
    }

    #[test]
    fn a_shared_directory_is_refused() {
        let (_dir, store) = store();
        std::fs::set_permissions(store.dir(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(store.save(&grant("/srv/notes")).is_err());
    }

    #[test]
    fn a_folder_keeps_its_id_and_another_installation_has_its_own() {
        let (_a, here) = store();
        let (_b, there) = store();
        let (tenant, path) = (Uuid::from_u128(7), Path::new("/srv/notes"));
        let id = here.folder_id(tenant, path).unwrap();
        assert_eq!(here.folder_id(tenant, path).unwrap(), id);
        assert_ne!(here.folder_id(Uuid::from_u128(8), path).unwrap(), id);
        assert_ne!(there.folder_id(tenant, path).unwrap(), id);
    }

    #[test]
    fn each_request_to_look_again_differs() {
        let (_dir, store) = store();
        let id = Uuid::new_v4();
        assert_eq!(store.check_request(id).unwrap(), None);
        store.request_check(id).unwrap();
        let first = store.check_request(id).unwrap();
        store.request_check(id).unwrap();
        assert!(first.is_some() && store.check_request(id).unwrap() != first);
    }

    #[test]
    fn folders_that_must_not_be_read_are_refused() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        for dir in [
            "notes/sub",
            ".ssh",
            "ferrosa/config",
            ".config/gh",
            ".config/nvim",
        ] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        std::fs::write(home.join("file"), "x").unwrap();
        let private = [home.join("ferrosa/config")];
        let check = |path: &Path| check_root(path, Some(&home), &private);

        for allowed in ["notes", ".config/nvim"] {
            assert_eq!(check(&home.join(allowed)).unwrap(), home.join(allowed));
        }
        for refused in [
            Path::new("/"),
            Path::new("/etc"),
            Path::new("/usr"),
            Path::new("/var"),
            &home.join(".config"),
            &home.join(".config/gh"),
            &home,
            home.parent().unwrap(),
            &home.join(".ssh"),
            &home.join("ferrosa"),
            &home.join("ferrosa/config"),
            &home.join("file"),
            &home.join("absent"),
        ] {
            assert!(check(refused).is_err(), "{}", refused.display());
        }
    }

    #[test]
    fn a_folder_inside_or_around_another_overlaps_it() {
        let grants = [grant("/srv/notes")];
        for path in ["/srv/notes", "/srv/notes/sub", "/srv"] {
            assert!(overlapping(&grants, Path::new(path)).is_some(), "{path}");
        }
        assert!(overlapping(&grants, Path::new("/srv/notes2")).is_none());
    }
}
