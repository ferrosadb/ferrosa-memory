//! Listing a folder without leaving it.
//!
//! Every file and folder is opened step by step from the folder itself, and no
//! step follows a link, so nothing a link points to is read, also when a link
//! replaces a folder during the listing. The tree is streamed: entries go to
//! the caller as they are found and only the folders still to visit are held.
//!
//! Correctness: whatever the listing did not see is either named in
//! [`Found::Unread`] or is not there. A caller deletes what is stored for
//! files not seen, so a folder that could not be read must be named. Every path
//! is reported as the folder itself spells it: where a volume takes `a.md` for
//! `A.md`, a changed name would otherwise look like two files.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs::File;
use std::io::Read as _;
use std::ops::ControlFlow;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use super::select::{Kind, Selection, Skip, is_build_output};

const MAX_DEPTH: usize = 64;
const MAX_IGNORE_FILE_BYTES: u64 = 1024 * 1024;

/// Enough of a file's metadata to tell that it changed. The change time and
/// the inode catch an edit that kept the size and put the old time back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Signature {
    pub size: u64,
    pub modified_ns: i64,
    pub changed_ns: i64,
    pub inode: u64,
}

impl Signature {
    fn of(stat: &Stat) -> Self {
        Self {
            size: u64::try_from(stat.st_size).unwrap_or(0),
            modified_ns: nanoseconds(stat.st_mtime, stat.st_mtime_nsec),
            changed_ns: nanoseconds(stat.st_ctime, stat.st_ctime_nsec),
            inode: stat.st_ino,
        }
    }
}

/// The types of the two fields differ between systems.
fn nanoseconds(seconds: i64, rest: impl TryInto<i64>) -> i64 {
    seconds
        .wrapping_mul(1_000_000_000)
        .wrapping_add(rest.try_into().unwrap_or(0))
}

/// The number of names of a file, whose type differs between systems too.
fn names(count: impl Into<u64>) -> u64 {
    count.into()
}

/// Something the listing came across. Paths are relative to the folder, with
/// `/` between names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    File {
        path: String,
        signature: Signature,
        kind: Kind,
        /// It has more than one name.
        linked: bool,
    },
    /// A file, or a folder with everything in it, that is not read.
    Skipped {
        path: String,
        reason: Skip,
        /// A folder, so everything in it is skipped too.
        folder: bool,
    },
    /// A folder whose content is unknown.
    Unread { path: String },
}

/// An open monitored folder.
#[derive(Debug)]
pub struct Root {
    path: PathBuf,
    dir: OwnedFd,
    device: u64,
    pub inode: u64,
}

impl Root {
    /// # Errors
    ///
    /// The folder is missing, is not a folder, or may not be opened.
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let dir = rustix::fs::open(path, flags, Mode::empty())?;
        let stat = rustix::fs::fstat(&dir)?;
        // Listing needs a permission that opening may not.
        Dir::read_from(&dir)?.next().transpose()?;
        Ok(Self {
            path: path.to_owned(),
            dir,
            device: device(&stat),
            inode: stat.st_ino,
        })
    }

    /// Where `path` is on this machine.
    #[must_use]
    pub fn full_path(&self, path: &str) -> PathBuf {
        if path.is_empty() {
            self.path.clone()
        } else {
            self.path.join(path)
        }
    }

    /// Open the folder `path` one name at a time, following no link.
    fn open_dir(&self, path: &str) -> rustix::io::Result<OwnedFd> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut at = rustix::fs::openat(&self.dir, ".", flags, Mode::empty())?;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            if name == ".." {
                return Err(Errno::INVAL);
            }
            at = rustix::fs::openat(&at, name, flags, Mode::empty())?;
        }
        Ok(at)
    }

    /// Open the regular file `path` for reading.
    ///
    /// # Errors
    ///
    /// It is gone, is not a regular file of this volume, or may not be read.
    pub fn open_file(&self, path: &str) -> std::io::Result<(File, Signature)> {
        let (parent, name) = split(path);
        let dir = self.open_dir(parent)?;
        // Not blocking, so that a pipe put in a file's place cannot hang this.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = File::from(rustix::fs::openat(&dir, name, flags, Mode::empty())?);
        let stat = rustix::fs::fstat(&file)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || device(&stat) != self.device
        {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        Ok((file, Signature::of(&stat)))
    }

    /// The signature of the regular file `path` and how many names it has;
    /// `None` when no regular file is there.
    ///
    /// # Errors
    ///
    /// Whether it is there could not be found out.
    pub fn look(&self, path: &str) -> std::io::Result<Option<(Signature, u64)>> {
        let (parent, name) = split(path);
        let stat = self
            .open_dir(parent)
            .and_then(|dir| rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW));
        match stat {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {
                Ok(Some((Signature::of(&stat), names(stat.st_nlink))))
            }
            Ok(_) | Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// `dev_t` is signed on macOS and unsigned on Linux; only equality matters.
fn device(stat: &Stat) -> u64 {
    #[cfg(target_os = "macos")]
    return u64::from(stat.st_dev.cast_unsigned());
    #[cfg(not(target_os = "macos"))]
    return stat.st_dev;
}

/// Whether the content is still in the cloud, so that opening the file would
/// download it.
fn not_downloaded(stat: &Stat) -> bool {
    #[cfg(target_os = "macos")]
    {
        const SF_DATALESS: u32 = 0x4000_0000;
        stat.st_flags & SF_DATALESS != 0
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = stat;
        false
    }
}

/// The ignore files of one folder, and those of the folders above it.
struct Rules {
    /// The folder they are in, relative to the monitored folder.
    dir: String,
    git: Option<Gitignore>,
    fmem: Option<Gitignore>,
    above: Option<Rc<Rules>>,
}

impl Rules {
    fn read(dir: &OwnedFd, path: &str, above: Option<Rc<Rules>>) -> Result<Rc<Self>, UnknownRules> {
        Ok(Rc::new(Self {
            dir: path.to_owned(),
            git: read_ignore_file(dir, ".gitignore")?,
            fmem: read_ignore_file(dir, ".fmemignore")?,
            above,
        }))
    }

    /// The nearest rule about `path` decides; `.fmemignore` files are asked
    /// before `.gitignore` files, so they can bring back what git ignores.
    fn ignore(&self, path: &str, is_dir: bool) -> bool {
        self.decide(path, is_dir, |rules| rules.fmem.as_ref())
            .or_else(|| self.decide(path, is_dir, |rules| rules.git.as_ref()))
            .unwrap_or(false)
    }

    fn decide<'a>(
        &'a self,
        path: &str,
        is_dir: bool,
        file: impl Fn(&'a Self) -> Option<&'a Gitignore>,
    ) -> Option<bool> {
        let mut at = Some(self);
        while let Some(rules) = at {
            let below = path
                .strip_prefix(rules.dir.as_str())
                .map(|rest| rest.trim_start_matches('/'));
            if let (Some(file), Some(below)) = (file(rules), below) {
                let decision = file.matched(below, is_dir);
                if !decision.is_none() {
                    return Some(decision.is_ignore());
                }
            }
            at = rules.above.as_deref();
        }
        None
    }
}

/// The rules in the file `name`, or `None` when there is no such file.
///
/// # Errors
///
/// There is one, and what it says is not known.
fn read_ignore_file(dir: &OwnedFd, name: &'static str) -> Result<Option<Gitignore>, UnknownRules> {
    let unknown = |error: String| {
        tracing::debug!(name, %error, "an ignore file could not be read");
        UnknownRules(name)
    };
    // Like git, this follows no link.
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match rustix::fs::openat(dir, name, flags, Mode::empty()) {
        Ok(file) => File::from(file),
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(unknown(error.to_string())),
    };
    let mut bytes = Vec::new();
    let read = file.take(MAX_IGNORE_FILE_BYTES + 1).read_to_end(&mut bytes);
    read.map_err(|error| unknown(error.to_string()))?;
    if bytes.len() as u64 > MAX_IGNORE_FILE_BYTES {
        return Err(unknown("it is too long".into()));
    }
    let mut builder = GitignoreBuilder::new("");
    for line in String::from_utf8_lossy(&bytes).lines() {
        // Like git, a line that is not a pattern matches nothing.
        if let Err(error) = builder.add_line(None, line) {
            tracing::debug!(name, %error, "a line of an ignore file is not a pattern");
        }
    }
    let rules = builder.build();
    rules.map(Some).map_err(|error| unknown(error.to_string()))
}

/// The ignore file with this name cannot be read. Nothing it may be about is
/// read then: it can name what a person wants to keep out.
struct UnknownRules(&'static str);

impl UnknownRules {
    /// Report the ignore file of `dir`, and that `unread` is not known.
    fn report(
        &self,
        dir: &str,
        unread: String,
        out: &mut dyn FnMut(Found) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        out(Found::Skipped {
            path: join(dir, self.0),
            reason: Skip::Unreadable,
            folder: false,
        })?;
        out(Found::Unread { path: unread })
    }
}

/// How the names in the places to list are really spelled.
struct Spelling<'a> {
    places: &'a BTreeSet<String>,
    /// For each folder looked into, by its path as given: the names wanted in
    /// it, and as what they are there. Each folder is read once.
    folders: HashMap<String, HashMap<String, String>>,
}

impl Spelling<'_> {
    /// The real name of the entry `name` of the folder `dir`, whose path was
    /// given as `path`; `None` when it is gone.
    fn of(&mut self, dir: &OwnedFd, path: &str, name: &str) -> rustix::io::Result<Option<String>> {
        if !self.folders.contains_key(path) {
            let names = self.read(dir, path)?;
            self.folders.insert(path.to_owned(), names);
        }
        Ok(self.folders[path].get(name).cloned())
    }

    fn read(&self, dir: &OwnedFd, path: &str) -> rustix::io::Result<HashMap<String, String>> {
        let below = join(path, "");
        let wanted: BTreeSet<&str> = self
            .places
            .range(below.clone()..)
            .map_while(|place| place.strip_prefix(below.as_str()))
            .filter_map(|rest| rest.split('/').next())
            .collect();
        let mut found = HashMap::new();
        let mut inodes = HashMap::new();
        for name in &wanted {
            if let Ok(stat) = rustix::fs::statat(dir, *name, AtFlags::SYMLINK_NOFOLLOW) {
                inodes.insert(stat.st_ino, *name);
            }
        }
        for entry in Dir::read_from(dir)? {
            let entry = entry?;
            let Ok(real) = std::str::from_utf8(entry.file_name().to_bytes()) else {
                continue;
            };
            if wanted.contains(real) {
                found.insert(real.to_owned(), real.to_owned());
            } else if let Some(given) = inodes.get(&entry.ino()) {
                // Kept only if no entry has the name as given.
                let real = real.to_owned();
                found.entry((*given).to_owned()).or_insert(real);
            }
        }
        Ok(found)
    }
}

/// A folder still to be listed.
struct Pending {
    path: String,
    depth: usize,
    rules: Option<Rc<Rules>>,
}

/// One listing.
pub struct Walk<'a> {
    pub root: &'a Root,
    pub selection: &'a Selection,
    /// Called with each folder before it is listed, so that a change made
    /// during the listing is seen by whatever watches the folder.
    pub entering: &'a mut dyn FnMut(&Path),
}

impl Walk<'_> {
    /// List everything at and below each of `places` (`""` is the whole
    /// folder), which may also be files, or be gone. Stops early when `out`
    /// breaks.
    pub fn run(
        &mut self,
        places: &BTreeSet<String>,
        out: &mut dyn FnMut(Found) -> ControlFlow<()>,
    ) {
        let mut spelling = Spelling {
            places,
            folders: HashMap::new(),
        };
        for place in places {
            if let Some(first) = self.approach(place, &mut spelling, out)
                && self.descend(first, out).is_break()
            {
                return;
            }
        }
    }

    fn descend(
        &mut self,
        first: Pending,
        out: &mut dyn FnMut(Found) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let mut pending = vec![first];
        while let Some(next) = pending.pop() {
            let path = next.path.clone();
            match self.list(next, &mut pending, out) {
                Ok(ControlFlow::Continue(())) => {}
                Ok(ControlFlow::Break(())) => return ControlFlow::Break(()),
                // Gone since it was found: its files are gone too.
                Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) if !path.is_empty() => {}
                Err(error) => {
                    tracing::debug!(%path, %error, "a folder could not be listed");
                    out(Found::Unread { path })?;
                }
            }
        }
        ControlFlow::Continue(())
    }

    /// Apply the rules above `start` to it, and report it if it is a file.
    fn approach(
        &mut self,
        start: &str,
        spelling: &mut Spelling<'_>,
        out: &mut dyn FnMut(Found) -> ControlFlow<()>,
    ) -> Option<Pending> {
        let mut at = Pending {
            path: String::new(),
            depth: 0,
            rules: None,
        };
        let mut given = String::new();
        for name in start.split('/').filter(|name| !name.is_empty()) {
            let found = self.root.open_dir(&at.path).and_then(|dir| {
                let stat = rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
                let real = spelling.of(&dir, &given, name)?.ok_or(Errno::NOENT)?;
                Ok((dir, stat, real))
            });
            given = join(&given, name);
            let (dir, stat, real) = match found {
                Ok(found) => found,
                Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return None,
                Err(_) => {
                    // Whatever it is about, the caller must not take it for gone.
                    let _: ControlFlow<()> = out(Found::Unread { path: start.into() });
                    return None;
                }
            };
            match Rules::read(&dir, &at.path, at.rules.take()) {
                Ok(rules) => at.rules = Some(rules),
                Err(unknown) => {
                    let _: ControlFlow<()> = unknown.report(&at.path, start.into(), out);
                    return None;
                }
            }
            match self.entry(&dir, &at, &real, &stat) {
                Entry::Folder(next) => at = next,
                Entry::Reported(found) => {
                    let _: ControlFlow<()> = out(found);
                    return None;
                }
            }
        }
        Some(at)
    }

    fn list(
        &mut self,
        mut at: Pending,
        pending: &mut Vec<Pending>,
        out: &mut dyn FnMut(Found) -> ControlFlow<()>,
    ) -> rustix::io::Result<ControlFlow<()>> {
        let dir = self.root.open_dir(&at.path)?;
        (self.entering)(&self.root.full_path(&at.path));
        at.rules = match Rules::read(&dir, &at.path, at.rules.take()) {
            Ok(rules) => Some(rules),
            Err(unknown) => return Ok(unknown.report(&at.path, at.path.clone(), out)),
        };
        for entry in Dir::read_from(&dir)? {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            let Ok(name) = std::str::from_utf8(name) else {
                let shown = OsStr::from_bytes(name).to_string_lossy();
                let path = join(&at.path, &shown);
                let found = Found::Skipped {
                    path,
                    reason: Skip::Name,
                    folder: false,
                };
                if out(found).is_break() {
                    return Ok(ControlFlow::Break(()));
                }
                continue;
            };
            let stat = match rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(Errno::NOENT) => continue,
                Err(e) => return Err(e),
            };
            match self.entry(&dir, &at, name, &stat) {
                Entry::Folder(next) => pending.push(next),
                Entry::Reported(found) => {
                    if out(found).is_break() {
                        return Ok(ControlFlow::Break(()));
                    }
                }
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    /// What to do with one entry of the folder `at`.
    fn entry(&self, dir: &OwnedFd, at: &Pending, name: &str, stat: &Stat) -> Entry {
        let path = join(&at.path, name);
        let ignored = |is_dir| at.rules.as_ref().is_some_and(|r| r.ignore(&path, is_dir));
        let skip = |reason| {
            Entry::Reported(Found::Skipped {
                path: path.clone(),
                reason,
                folder: FileType::from_raw_mode(stat.st_mode) == FileType::Directory,
            })
        };
        if name.starts_with('.') {
            return skip(Skip::Hidden);
        }
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory if ignored(true) => skip(Skip::Ignored),
            FileType::Directory if device(stat) != self.root.device => skip(Skip::OtherVolume),
            FileType::Directory if not_downloaded(stat) => skip(Skip::NotDownloaded),
            FileType::Directory if at.depth + 1 >= MAX_DEPTH => skip(Skip::TooDeep),
            FileType::Directory if build_output(dir, name) => skip(Skip::BuildOutput),
            FileType::Directory => Entry::Folder(Pending {
                path,
                depth: at.depth + 1,
                rules: at.rules.clone(),
            }),
            FileType::RegularFile if ignored(false) => skip(Skip::Ignored),
            FileType::RegularFile => {
                let signature = Signature::of(stat);
                match self.selection.classify(&path, signature.size) {
                    Err(reason) => skip(reason),
                    Ok(_) if not_downloaded(stat) => skip(Skip::NotDownloaded),
                    Ok(kind) => Entry::Reported(Found::File {
                        path,
                        signature,
                        kind,
                        linked: names(stat.st_nlink) > 1,
                    }),
                }
            }
            FileType::Symlink => skip(Skip::Link),
            _ => skip(Skip::Special),
        }
    }
}

enum Entry {
    Folder(Pending),
    Reported(Found),
}

fn build_output(dir: &OwnedFd, name: &str) -> bool {
    let exists = |path: &str| {
        rustix::fs::statat(dir.as_fd(), path, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile)
    };
    is_build_output(name, exists, |marker| exists(&format!("{name}/{marker}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct Tree(tempfile::TempDir);

    impl Tree {
        fn new(files: &[(&str, &str)]) -> Self {
            let tree = Self(tempfile::tempdir().unwrap());
            for (path, text) in files {
                tree.write(path, text);
            }
            tree
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.0.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        /// The files read, and the reasons of the rest.
        fn list(&self, start: &str) -> (Vec<String>, BTreeMap<String, Skip>) {
            self.list_all(&[start])
        }

        fn list_all(&self, places: &[&str]) -> (Vec<String>, BTreeMap<String, Skip>) {
            let root = Root::open(self.0.path()).unwrap();
            let selection = Selection::new(&[]).unwrap();
            let (mut files, mut skipped) = (Vec::new(), BTreeMap::new());
            let mut walk = Walk {
                root: &root,
                selection: &selection,
                entering: &mut |_| {},
            };
            let places = places.iter().map(|place| (*place).to_owned()).collect();
            walk.run(&places, &mut |found| {
                match found {
                    Found::File { path, .. } => files.push(path),
                    Found::Skipped { path, reason, .. } => {
                        skipped.insert(path, reason);
                    }
                    Found::Unread { path } => {
                        skipped.insert(path, Skip::Unreadable);
                    }
                }
                ControlFlow::Continue(())
            });
            files.sort();
            (files, skipped)
        }
    }

    #[test]
    fn nested_files_are_found_and_the_rest_has_a_reason() {
        let tree = Tree::new(&[
            ("a.md", "a"),
            ("sub/deep/b.rs", "b"),
            (".env", "x"),
            (".git/config", "x"),
            ("node_modules/pkg/index.js", "x"),
            ("target/notes.md", "kept: no Cargo.toml beside it"),
            ("crate/Cargo.toml", ""),
            ("crate/target/debug/out.txt", "x"),
            ("logo.png", "x"),
        ]);
        std::os::unix::fs::symlink("/etc/hosts", tree.0.path().join("link")).unwrap();
        std::os::unix::fs::symlink("/etc", tree.0.path().join("linked-dir")).unwrap();

        let (files, skipped) = tree.list("");
        assert_eq!(
            files,
            [
                "a.md",
                "crate/Cargo.toml",
                "sub/deep/b.rs",
                "target/notes.md"
            ]
        );
        let want = [
            (".env", Skip::Hidden),
            (".git", Skip::Hidden),
            ("crate/target", Skip::BuildOutput),
            ("link", Skip::Link),
            ("linked-dir", Skip::Link),
            ("logo.png", Skip::Format),
            ("node_modules", Skip::BuildOutput),
        ];
        assert_eq!(
            skipped,
            want.into_iter().map(|(p, r)| (p.to_owned(), r)).collect()
        );
    }

    #[test]
    fn ignore_files_apply_below_themselves_and_the_nearest_decides() {
        let tree = Tree::new(&[
            (".gitignore", "*.tmp\n/private/\ngenerated.md\n"),
            ("a.tmp", ""),
            ("private/x.md", ""),
            ("sub/private/y.md", "only the top one is ignored"),
            ("sub/.gitignore", "!keep.tmp\n"),
            ("sub/keep.tmp", ""),
            ("sub/drop.tmp", ""),
            (".fmemignore", "!generated.md\nsecret-plans.md\n"),
            ("generated.md", "git ignores it, .fmemignore brings it back"),
            ("secret-plans.md", ""),
        ]);
        let (files, skipped) = tree.list("");
        assert_eq!(files, ["generated.md", "sub/keep.tmp", "sub/private/y.md"]);
        for path in ["a.tmp", "private", "sub/drop.tmp", "secret-plans.md"] {
            assert_eq!(skipped.get(path), Some(&Skip::Ignored), "{path}");
        }
    }

    #[test]
    fn ignore_files_above_the_folder_do_not_apply() {
        let tree = Tree::new(&[(".gitignore", "*"), ("inner/a.md", "a")]);
        let inner = Tree(tempfile::tempdir_in(tree.0.path()).unwrap());
        inner.write("b.md", "b");
        assert_eq!(inner.list("").0, ["b.md"]);
    }

    #[test]
    fn a_partial_listing_obeys_the_rules_above_it() {
        let tree = Tree::new(&[
            (".gitignore", "out/\n"),
            ("out/a.md", ""),
            ("docs/a.md", ""),
            ("docs/more/b.md", ""),
            ("other/c.md", ""),
        ]);
        assert_eq!(tree.list("docs").0, ["docs/a.md", "docs/more/b.md"]);
        assert_eq!(tree.list("docs/a.md").0, ["docs/a.md"]);
        assert_eq!(tree.list("out/a.md").0, Vec::<String>::new());
        assert_eq!(tree.list("gone/x.md"), Default::default());
        assert_eq!(tree.list(".git/HEAD"), Default::default());
    }

    /// On a volume that ignores case every spelling opens the file. Elsewhere
    /// the other spellings are gone, which is the same answer.
    #[test]
    fn a_file_is_reported_as_the_folder_spells_it() {
        let tree = Tree::new(&[("Docs/Guide.md", ""), ("Docs/other.md", ""), ("b.md", "")]);
        let ignores_case = tree.0.path().join("DOCS").exists();
        let real = |place: &str| {
            let all = tree.list(place).0;
            assert!(ignores_case || all.is_empty(), "{place}: {all:?}");
            all
        };
        for place in ["docs/guide.md", "Docs/guide.md", "docs/Guide.md"] {
            assert!(real(place).iter().all(|path| path == "Docs/Guide.md"));
        }
        assert!(real("docs").iter().all(|path| path.starts_with("Docs/")));
        assert!(real("B.md").iter().all(|path| path == "b.md"));
        let (files, _) = tree.list_all(&["Docs/Guide.md", "Docs/gone.md", "b.md"]);
        assert_eq!(files, ["Docs/Guide.md", "b.md"]);
    }

    #[test]
    fn an_unreadable_folder_is_reported_as_unknown() {
        use std::os::unix::fs::PermissionsExt as _;
        let tree = Tree::new(&[("shut/a.md", ""), ("b.md", "")]);
        let shut = tree.0.path().join("shut");
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (files, skipped) = tree.list("");
        let direct = tree.list("shut/a.md");
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(files, ["b.md"]);
        assert_eq!(skipped.get("shut"), Some(&Skip::Unreadable));
        assert_eq!(direct.1.get("shut/a.md"), Some(&Skip::Unreadable));
    }

    #[test]
    fn a_folder_whose_ignore_file_cannot_be_read_is_not_read_either() {
        let tree = Tree::new(&[
            ("a.md", ""),
            ("linked/private.md", ""),
            ("linked/deep/private.md", ""),
            ("long/.gitignore", &"#".repeat(1024 * 1024 + 1)),
            ("long/private.md", ""),
            ("bytes/private.md", ""),
            ("bytes/b.md", ""),
        ]);
        let ignore = tree.0.path().join("linked/.fmemignore");
        std::os::unix::fs::symlink("/etc/hosts", ignore).unwrap();
        let ignore = tree.0.path().join("bytes/.gitignore");
        std::fs::write(ignore, b"\xff\nprivate.md\n").unwrap();

        let (files, skipped) = tree.list("");
        assert_eq!(files, ["a.md", "bytes/b.md"]);
        let unreadable = ["linked", "linked/.fmemignore", "long", "long/.gitignore"];
        for path in unreadable {
            assert_eq!(skipped.get(path), Some(&Skip::Unreadable), "{path}");
        }
        let (files, skipped) = tree.list("linked/deep/private.md");
        assert_eq!(files, Vec::<String>::new());
        let unread = skipped.get("linked/deep/private.md");
        assert_eq!(unread, Some(&Skip::Unreadable), "taken for gone");
    }

    #[test]
    fn a_file_is_not_opened_through_a_link() {
        let tree = Tree::new(&[("real/a.md", "a")]);
        let outside = Tree::new(&[("a.md", "outside")]);
        std::os::unix::fs::symlink(outside.0.path(), tree.0.path().join("dir")).unwrap();
        std::os::unix::fs::symlink(outside.0.path().join("a.md"), tree.0.path().join("a.md"))
            .unwrap();
        let root = Root::open(tree.0.path()).unwrap();
        assert!(root.open_file("real/a.md").is_ok());
        for path in ["dir/a.md", "a.md", "real/../real/a.md", "real"] {
            assert!(root.open_file(path).is_err(), "{path}");
        }
        assert_eq!(root.look("a.md").unwrap(), None);
        assert!(root.look("real/a.md").unwrap().is_some());
    }
}
