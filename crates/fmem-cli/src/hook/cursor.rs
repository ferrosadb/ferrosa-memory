//! The transcript read position (ADR-001 §3, D047).
//!
//! A session transcript is a JSONL file that grows without bound in a day of work,
//! so the hook does not read it whole. It seeks to a recorded byte offset and
//! streams forward. This module owns that offset and the five failure behaviours
//! around it.
//!
//! # What is not obvious
//!
//! **The cursor is not a fact about the work.** It is a local read position, so it
//! is never synced to fmem storage or the gateway, and nothing but the hook writes
//! it. A `doctor` run reads it to report, and that is all.
//!
//! **Backfill is not distrust.** `backfilled: true` means "this turn was located by
//! searching backwards, not by resuming at a known offset" — what the person sees
//! when a transcript was rotated mid-turn. It never means the artifacts are wrong.
//!
//! **The offset advances only after the commit succeeds.** A hook killed between
//! commit and rename re-reads its last chunk; §1.3's identity-based `artifact_id`
//! makes that re-read a no-op rather than a duplicate. That is the pair of
//! guarantees that lets a crash be cheap.
//!
//! **An offset equal to the file length is the cheapest path in the program.** It is
//! the duplicate-hook case: nothing to read, no turn written, no notification, exit
//! 0.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::payload::session_key;
use super::vocab::Harness;

/// The trailing window read when there is no usable cursor (§3.3). 2 MiB.
pub const BACKFILL_BYTES: u64 = 2 * 1024 * 1024;

/// The cursor format's version. A file that claims another is treated as missing.
pub const CURSOR_VERSION: u32 = 1;

/// One `(harness, native session id)` read position — the file's body (§3.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub version: u32,
    pub harness: String,
    /// The native id **verbatim**, not the digest. This is what makes a digest
    /// collision detectable rather than silently merged.
    pub session_id: String,
    pub transcript_path: String,
    /// The device the transcript was on, so a file that moved between mounts — same
    /// path, different file — is not read as a continuation.
    pub device: u64,
    pub inode: u64,
    pub offset: u64,
    pub updated_at: String,
}

/// Why the cursor could not be resumed, which decides whether a turn is backfilled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorFault {
    /// No file. The first invocation for a session.
    Missing,
    /// Unparseable, or a `version` this build does not know.
    Unreadable,
    /// The file names a different native session id — a digest collision, or a
    /// session id reused across harnesses.
    ForeignSession,
    /// `offset > file length`: the file shrank, so an offset past EOF is never read
    /// as if it were the middle of the file.
    Shrank,
    /// A different file at the same path, or a different path: a rotated or copied
    /// transcript keeps its content but not its identity, and resuming by offset
    /// would silently skip the first `offset` bytes of a different file.
    Replaced,
}

impl CursorFault {
    /// The reason recorded on the turn's `extraction.reason` (§3.3).
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Missing => "cursor_missing",
            Self::Unreadable => "cursor_replaced",
            Self::ForeignSession => "cursor_replaced",
            Self::Shrank => "cursor_shrank",
            Self::Replaced => "transcript_replaced",
        }
    }
}

/// Where the hook starts reading, and whether that is a backfill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Start {
    /// The byte offset to seek to.
    pub offset: u64,
    /// Whether this turn was located by searching backwards (§3.3). Every artifact
    /// it produces carries this.
    pub backfilled: bool,
}

/// The cursor directory (§3.1): `${FERROSA_HOOK_STATE_DIR:-<hooks>}/cursor`.
#[must_use]
pub fn cursor_root(state_dir: Option<&Path>, home: Option<&Path>) -> PathBuf {
    if let Some(dir) = state_dir {
        return dir.join("cursor");
    }
    home.map(|home| home.join(".config").join("ferrosa-memory").join("hooks"))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("cursor")
}

/// One session's cursor file and its lock.
#[derive(Debug, Clone)]
pub struct CursorFile {
    pub path: PathBuf,
    pub lock: PathBuf,
}

impl CursorFile {
    /// `<root>/<harness>/<session-key>.json`, with its sibling `.lock`.
    #[must_use]
    pub fn resolve(root: &Path, harness: Harness, native_session_id: &str) -> Self {
        let dir = root.join(harness.id());
        let key = session_key(native_session_id);
        Self {
            path: dir.join(format!("{key}.json")),
            lock: dir.join(format!("{key}.lock")),
        }
    }

    /// Read the cursor, or say why it cannot be resumed.
    ///
    /// Every fault is returned as `Err`, and the caller treats all of them the same
    /// way — backfill — while recording which one it was. Collapsing them into one
    /// `None` here would lose the reason the turn reports.
    pub fn read(&self, native_session_id: &str) -> Result<Cursor, CursorFault> {
        let body = std::fs::read_to_string(&self.path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                CursorFault::Missing
            } else {
                CursorFault::Unreadable
            }
        })?;
        let cursor: Cursor = serde_json::from_str(&body).map_err(|_| CursorFault::Unreadable)?;
        if cursor.version != CURSOR_VERSION {
            return Err(CursorFault::Unreadable);
        }
        if cursor.session_id != native_session_id {
            return Err(CursorFault::ForeignSession);
        }
        Ok(cursor)
    }

    /// Write the cursor: a temp file in the same directory, renamed over the target,
    /// mode `0600`.
    ///
    /// Rename is the only atomic replace that survives a kill without leaving a
    /// half-written cursor. The temp file is created with the mode rather than
    /// chmod-ed after, so there is no window in which the file is world-readable.
    pub fn write(&self, cursor: &Cursor) -> std::io::Result<()> {
        let dir = self
            .path
            .parent()
            .ok_or_else(|| std::io::Error::other("cursor path has no parent"))?;
        std::fs::create_dir_all(dir)?;
        let body = serde_json::to_string_pretty(cursor)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        let temp = self.path.with_extension("json.tmp");
        write_private(&temp, body.as_bytes())?;
        std::fs::rename(&temp, &self.path)
    }

    /// Take the session's exclusive lock, or say it is already held.
    ///
    /// §3.1: a second invocation that cannot take the lock exits 0 **without
    /// reading** — the first one is already covering this turn, and blocking would
    /// blow the 2 s budget.
    ///
    /// Returns a guard that releases on drop.
    pub fn try_lock(&self) -> Option<CursorLock> {
        let dir = self.lock.parent()?;
        std::fs::create_dir_all(dir).ok()?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&self.lock)
            .ok()?;
        match try_lock_exclusive(&file) {
            true => Some(CursorLock { _file: file }),
            false => None,
        }
    }
}

/// Held for the duration of one read-and-commit (§3.1).
#[derive(Debug)]
pub struct CursorLock {
    _file: std::fs::File,
}

impl Drop for CursorLock {
    fn drop(&mut self) {
        // Closing the file releases the lock; nothing to do explicitly, and doing
        // nothing is what keeps this correct on every platform the process exits by
        // any route.
    }
}

/// `flock(LOCK_EX | LOCK_NB)` without a dependency, or a best-effort answer where
/// the platform has no `flock`.
///
/// A lock that cannot be taken fails **closed** (we do not read), which is the safe
/// direction: two hooks that both read produce duplicate artifacts, one that skips
/// produces none, and the next turn picks it up.
#[cfg(unix)]
fn try_lock_exclusive(file: &std::fs::File) -> bool {
    use std::os::unix::io::AsRawFd;
    // `flock` is in libc, which the workspace does not depend on directly; the
    // raw syscall wrapper is small enough to declare here rather than add a crate
    // for one call. SAFETY: a valid fd from an open file, and flock takes no
    // pointer.
    unsafe extern "C" {
        fn flock(fd: std::ffi::c_int, operation: std::ffi::c_int) -> std::ffi::c_int;
    }
    const LOCK_EX: std::ffi::c_int = 2;
    const LOCK_NB: std::ffi::c_int = 4;
    // SAFETY: `file` owns a valid descriptor for the duration of the call.
    unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) == 0 }
}

#[cfg(not(unix))]
fn try_lock_exclusive(_file: &std::fs::File) -> bool {
    true
}

/// Write `body` to `path` with mode `0600`, creating or truncating it.
fn write_private(path: &Path, body: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?
    };
    #[cfg(not(unix))]
    let mut file = std::fs::File::create(path)?;
    file.write_all(body)?;
    file.sync_all()
}

/// The identity of the file on disk, for the `Replaced` check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    pub device: u64,
    pub inode: u64,
    pub len: u64,
}

impl FileIdentity {
    #[must_use]
    pub fn read(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                device: meta.dev(),
                inode: meta.ino(),
                len: meta.len(),
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self {
                device: 0,
                inode: 0,
                len: meta.len(),
            })
        }
    }
}

/// Decide where to start reading (§3.3), given the cursor and the file as it is now.
///
/// This is the whole of the five failure behaviours as one function, so each arm is
/// testable without a filesystem and a caller cannot invent a sixth.
#[must_use]
pub fn plan(
    cursor: Result<Cursor, CursorFault>,
    identity: FileIdentity,
    transcript_path: &Path,
) -> (Start, Option<CursorFault>) {
    let backfill = Start {
        offset: identity.len.saturating_sub(BACKFILL_BYTES),
        backfilled: true,
    };
    match cursor {
        Ok(cursor) => {
            // A different file at this path, or a different path entirely: a
            // rotated or copied transcript keeps its content but not its identity.
            if cursor.transcript_path != transcript_path.display().to_string()
                || (cursor.device != 0 && cursor.device != identity.device)
                || (cursor.inode != 0 && cursor.inode != identity.inode)
            {
                return (backfill, Some(CursorFault::Replaced));
            }
            if cursor.offset > identity.len {
                // An offset past EOF is never read as the middle of the file: that
                // is how a JSONL reader returns garbage lines and blames the
                // transcript.
                return (backfill, Some(CursorFault::Shrank));
            }
            // Equal offsets are the duplicate-hook case and the cheapest path in the
            // program: nothing to read, no turn, no notification.
            (
                Start {
                    offset: cursor.offset,
                    backfilled: false,
                },
                None,
            )
        }
        Err(fault) => (backfill, Some(fault)),
    }
}

/// Lines read from `offset`, capped (§3's "Hard caps per invocation").
#[derive(Debug, Clone, Default)]
pub struct ReadWindow {
    pub lines: Vec<String>,
    /// The offset after the last complete line, which is what the new cursor
    /// records. A trailing partial line is not consumed.
    pub end: u64,
    pub caps: Vec<super::vocab::Cap>,
}

/// How many lines one invocation reads. §3.
pub const MAX_LINES: usize = 20_000;

/// Read whole lines from `offset`, never more than [`MAX_LINES`] or the trailing
/// window the start already bounds.
///
/// A trailing partial line is left unconsumed: a harness appending the last line may
/// not have finished writing it, and consuming half a JSON object would make the
/// next invocation skip its beginning.
pub fn read_lines(path: &Path, start: Start) -> std::io::Result<ReadWindow> {
    use std::io::{BufRead, BufReader, Seek, SeekFrom};
    let file = std::fs::File::open(path)?;
    let mut reader = BufReader::new(file);
    reader.seek(SeekFrom::Start(start.offset))?;
    let mut window = ReadWindow {
        end: start.offset,
        ..ReadWindow::default()
    };
    let mut consumed = start.offset;
    let mut buffer = String::new();
    loop {
        buffer.clear();
        // `read_line` keeps the terminator, which `lines()` strips — and that
        // terminator is the difference between a whole record and one still being
        // written. A final line with no newline is not consumed: a harness may be
        // mid-write, and taking half a JSON object would make the next invocation
        // skip its beginning.
        let read = reader.read_line(&mut buffer)?;
        if read == 0 {
            break;
        }
        if !buffer.ends_with('\n') {
            break;
        }
        if window.lines.len() >= MAX_LINES {
            window.caps.push(super::vocab::Cap::Lines);
            break;
        }
        consumed += read as u64;
        let line = buffer.strip_suffix('\n').unwrap_or(&buffer);
        let line = line.strip_suffix('\r').unwrap_or(line);
        window.lines.push(line.to_owned());
        window.end = consumed;
    }
    Ok(window)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hook::vocab::Cap;

    fn cursor(offset: u64, device: u64, inode: u64, path: &str) -> Cursor {
        Cursor {
            version: CURSOR_VERSION,
            harness: "alter-zero".into(),
            session_id: "abc".into(),
            transcript_path: path.to_owned(),
            device,
            inode,
            offset,
            updated_at: "2026-11-09T18:04:11Z".into(),
        }
    }

    fn identity(len: u64) -> FileIdentity {
        FileIdentity {
            device: 7,
            inode: 11,
            len,
        }
    }

    #[test]
    fn a_usable_cursor_resumes_without_backfill() {
        let path = Path::new("/t.jsonl");
        let (start, fault) = plan(Ok(cursor(100, 7, 11, "/t.jsonl")), identity(500), path);
        assert_eq!(
            start,
            Start {
                offset: 100,
                backfilled: false
            }
        );
        assert_eq!(fault, None);
    }

    #[test]
    fn a_missing_cursor_backfills_the_trailing_two_mebibytes() {
        let (start, fault) = plan(
            Err(CursorFault::Missing),
            identity(9_000_000),
            Path::new("/t"),
        );
        assert_eq!(start.offset, 9_000_000 - BACKFILL_BYTES);
        assert!(start.backfilled);
        assert_eq!(fault, Some(CursorFault::Missing));
    }

    #[test]
    fn a_small_file_backfills_from_zero_rather_than_underflowing() {
        let (start, _) = plan(Err(CursorFault::Missing), identity(10), Path::new("/t"));
        assert_eq!(start.offset, 0);
        assert!(start.backfilled);
    }

    #[test]
    fn a_shrunk_file_backfills_because_an_offset_past_eof_is_never_the_middle() {
        let (start, fault) = plan(
            Ok(cursor(5_000, 7, 11, "/t")),
            identity(100),
            Path::new("/t"),
        );
        assert!(start.backfilled);
        assert_eq!(start.offset, 0);
        assert_eq!(fault, Some(CursorFault::Shrank));
        assert_eq!(fault.map(CursorFault::reason), Some("cursor_shrank"));
    }

    #[test]
    fn a_replaced_file_backfills_even_at_an_in_range_offset() {
        // The trap: same path, same length, different inode. Resuming by offset
        // would silently skip the first `offset` bytes of a different file.
        let (start, fault) = plan(Ok(cursor(100, 7, 99, "/t")), identity(500), Path::new("/t"));
        assert!(start.backfilled);
        assert_eq!(fault, Some(CursorFault::Replaced));
    }

    #[test]
    fn a_different_path_backfills_even_with_the_same_inode() {
        let (start, fault) = plan(
            Ok(cursor(100, 7, 11, "/old.jsonl")),
            identity(500),
            Path::new("/new.jsonl"),
        );
        assert!(start.backfilled);
        assert_eq!(fault, Some(CursorFault::Replaced));
    }

    #[test]
    fn an_equal_offset_is_the_duplicate_hook_path() {
        // §3.3: nothing to read, no turn, no artifact, no notification, exit 0.
        let (start, fault) = plan(Ok(cursor(500, 7, 11, "/t")), identity(500), Path::new("/t"));
        assert_eq!(
            start,
            Start {
                offset: 500,
                backfilled: false
            },
            "the offset is where the file ends, so read_lines returns nothing"
        );
        assert_eq!(fault, None);
    }

    #[test]
    fn an_unreadable_or_foreign_cursor_is_backfilled_and_reports_why() {
        for fault in [CursorFault::Unreadable, CursorFault::ForeignSession] {
            let (start, reported) = plan(Err(fault), identity(100), Path::new("/t"));
            assert!(start.backfilled);
            assert_eq!(reported.map(CursorFault::reason), Some("cursor_replaced"));
        }
    }

    #[test]
    fn the_cursor_path_is_keyed_by_harness_and_a_digest() {
        let a = CursorFile::resolve(Path::new("/c"), Harness::ClaudeCode, "sess/../x");
        let b = CursorFile::resolve(Path::new("/c"), Harness::AlterZero, "sess/../x");
        assert!(a.path.starts_with("/c/claude-code"));
        assert!(b.path.starts_with("/c/alter-zero"));
        assert_ne!(a.path, b.path, "two harnesses keep separate read positions");
        // The hostile id never reaches the path.
        assert!(!a.path.display().to_string().contains(".."));
    }

    #[test]
    fn a_cursor_round_trips_and_a_version_or_session_mismatch_is_a_fault() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = CursorFile::resolve(dir.path(), Harness::AlterZero, "abc");
        let written = cursor(42, 7, 11, "/t.jsonl");
        file.write(&written).expect("write");
        assert_eq!(file.read("abc"), Ok(written));

        // A different native id under the same digest — a collision — is refused
        // rather than merged.
        assert_eq!(file.read("other"), Err(CursorFault::ForeignSession));

        let mut stale = cursor(42, 7, 11, "/t.jsonl");
        stale.version = 99;
        file.write(&stale).expect("write");
        assert_eq!(file.read("abc"), Err(CursorFault::Unreadable));
    }

    #[test]
    fn a_missing_cursor_file_reads_as_missing_not_unreadable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = CursorFile::resolve(dir.path(), Harness::Codex, "abc");
        assert_eq!(file.read("abc"), Err(CursorFault::Missing));
    }

    #[test]
    fn the_cursor_file_is_private() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().expect("tempdir");
            let file = CursorFile::resolve(dir.path(), Harness::AlterZero, "abc");
            file.write(&cursor(1, 1, 1, "/t")).expect("write");
            let mode = std::fs::metadata(&file.path)
                .expect("meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "a read position is not a shared file");
        }
    }

    #[test]
    fn the_second_invocation_gets_no_lock_and_the_first_still_holds_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = CursorFile::resolve(dir.path(), Harness::AlterZero, "abc");
        let held = file.try_lock().expect("first lock");
        // §3.1: the second exits 0 without reading rather than blocking.
        assert!(file.try_lock().is_none(), "a second hook must not read");
        drop(held);
        assert!(file.try_lock().is_some(), "the lock releases on drop");
    }

    #[test]
    fn read_lines_consumes_whole_lines_only_and_leaves_a_partial_tail() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, "{\"a\":1}\n{\"a\":2}\n{\"partial\":").expect("write");
        let window = read_lines(
            &path,
            Start {
                offset: 0,
                backfilled: false,
            },
        )
        .expect("read");
        assert_eq!(window.lines.len(), 2, "the partial tail is not consumed");
        assert_eq!(window.lines[0], "{\"a\":1}");
        assert_eq!(window.end, 16, "offset after the second newline");
        assert!(window.caps.is_empty());
    }

    #[test]
    fn read_lines_resumes_from_an_offset() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, "one\ntwo\nthree\n").expect("write");
        let window = read_lines(
            &path,
            Start {
                offset: 4,
                backfilled: false,
            },
        )
        .expect("read");
        assert_eq!(window.lines, vec!["two", "three"]);
    }

    #[test]
    fn a_read_past_the_end_is_empty_and_is_not_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, "one\n").expect("write");
        let window = read_lines(
            &path,
            Start {
                offset: 4,
                backfilled: false,
            },
        )
        .expect("read");
        assert!(window.lines.is_empty());
        assert_eq!(window.end, 4);
    }

    #[test]
    fn the_line_cap_is_recorded_rather_than_silently_applied() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.jsonl");
        let body: String = (0..MAX_LINES + 5).map(|i| format!("{i}\n")).collect();
        std::fs::write(&path, body).expect("write");
        let window = read_lines(
            &path,
            Start {
                offset: 0,
                backfilled: false,
            },
        )
        .expect("read");
        assert_eq!(window.lines.len(), MAX_LINES);
        assert_eq!(
            window.caps,
            vec![Cap::Lines],
            "a hit is recorded, never swallowed"
        );
    }
}
