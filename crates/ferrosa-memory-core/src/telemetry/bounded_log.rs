//! Bound physical diagnostic storage independently of message frequency.
//! Correctness: writes never exceed the configured file size; byte/day rollover
//! and restart prune only this service's archives with bounded metadata memory.
//! Last revised: 2026-11-02
//! Last changed: Added finite byte/count/age retention and retryable I/O errors.

use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub(super) const DEFAULT_MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
pub(super) const DEFAULT_MAX_FILES: usize = 5;
const DEFAULT_MAX_AGE: jiff::SignedDuration = Duration::from_secs(7 * 24 * 60 * 60);

/// Retention for one diagnostic stream, including its active file.
#[derive(Debug, Clone, Copy)]
pub struct Retention {
    /// Maximum bytes in any segment (default: 10 MiB).
    pub max_file_bytes: u64,
    /// Maximum segment count including active (default: five).
    pub max_files: usize,
    /// Maximum age pruned on open and rollover (default: seven days).
    pub max_age: jiff::SignedDuration,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_files: DEFAULT_MAX_FILES,
            max_age: DEFAULT_MAX_AGE,
        }
    }
}

impl Retention {
    /// Read the shared `FERROSA_DIAGNOSTIC_LOG_*` policy overrides.
    pub fn from_env() -> io::Result<Self> {
        let defaults = Self::default();
        let value = |name: &str, default: u64| -> io::Result<u64> {
            match std::env::var(name) {
                Ok(raw) => raw.parse::<u64>().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, format!("invalid {name}"))
                }),
                Err(std::env::VarError::NotPresent) => Ok(default),
                Err(error) => Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
            }
        };
        let policy = Self {
            max_file_bytes: value(
                "FERROSA_DIAGNOSTIC_LOG_MAX_FILE_BYTES",
                defaults.max_file_bytes,
            )?,
            max_files: usize::try_from(value(
                "FERROSA_DIAGNOSTIC_LOG_MAX_FILES",
                defaults.max_files as u64,
            )?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "log file count overflow"))?,
            max_age: jiff::SignedDuration::from_secs(value(
                "FERROSA_DIAGNOSTIC_LOG_MAX_AGE_SECS",
                defaults.max_age.as_secs(),
            )?),
        };
        policy.validate()?;
        Ok(policy)
    }

    fn validate(self) -> io::Result<()> {
        if self.max_file_bytes == 0
            || self.max_file_bytes > 1024 * 1024 * 1024
            || !(1..=64).contains(&self.max_files)
            || self.max_age.is_zero()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "diagnostic retention requires 1..=1GiB/file, 1..=64 files and positive age",
            ));
        }
        Ok(())
    }
}

/// Owned by tracing-appender's single background writer. Concurrent producers
/// use its existing bounded queue; neither directory scanning nor file I/O runs
/// on a request's Tokio worker. At most 64 archive metadata records are retained.
pub(super) struct BoundedLog {
    _ownership: DiagnosticOwnership,
    directory: PathBuf,
    base: String,
    policy: Retention,
    file: File,
    length: u64,
    day: u64,
    rotation: u64,
    failed_writes: u64,
    outage_failed_writes: u64,
    last_failure_report: Option<SystemTime>,
}

/// Same persistent coordination inode used by the service launcher. Closing a
/// descriptor alone is insufficient if a fork inherited its open description.
struct DiagnosticOwnership(File);

impl DiagnosticOwnership {
    fn acquire(path: &Path) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
                .mode(0o600);
        }
        let file = options.open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "diagnostic ownership lock must be a regular file",
            ));
        }
        if metadata.len() != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "diagnostic ownership lock must remain empty",
            ));
        }
        file.try_lock().map_err(io::Error::from)?;
        Ok(Self(file))
    }
}

impl Drop for DiagnosticOwnership {
    fn drop(&mut self) {
        if let Err(error) = self.0.unlock() {
            eprintln!("ferrosa: diagnostic ownership unlock failed: {error}");
        }
        // The inode remains: unlinking would let a new writer lock another
        // inode while an existing owner still holds the old one.
    }
}

fn day(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() / 86_400
}

fn open_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "diagnostic output must be a regular file",
        ));
    }
    Ok(file)
}

impl BoundedLog {
    pub fn open(directory: &Path, service: &str, policy: Retention) -> io::Result<Self> {
        Self::open_at(directory, service, policy, SystemTime::now())
    }

    pub(super) fn open_named(
        directory: &Path,
        file_name: &str,
        policy: Retention,
    ) -> io::Result<Self> {
        Self::open_named_at(directory, file_name, policy, SystemTime::now())
    }

    fn open_at(
        directory: &Path,
        service: &str,
        policy: Retention,
        now: SystemTime,
    ) -> io::Result<Self> {
        if service.is_empty() || service.contains(['/', '\\']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid diagnostic service name",
            ));
        }
        Self::open_named_at(directory, &format!("{service}.log"), policy, now)
    }

    fn open_named_at(
        directory: &Path,
        file_name: &str,
        policy: Retention,
        now: SystemTime,
    ) -> io::Result<Self> {
        policy.validate()?;
        if file_name.is_empty()
            || matches!(file_name, "." | "..")
            || file_name.contains(['/', '\\'])
            || file_name.ends_with(".writer.lock")
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid diagnostic file name",
            ));
        }
        std::fs::create_dir_all(directory)?;
        let base = file_name.to_owned();
        let ownership =
            DiagnosticOwnership::acquire(&directory.join(format!("{base}.writer.lock")))?;
        let file = open_file(&directory.join(&base))?;
        let metadata = file.metadata()?;
        let modified = metadata.modified()?;
        let mut length = metadata.len();
        // Files created by the historical unbounded writer cannot be carried
        // forward above the declared cap. Retention discards those diagnostics;
        // it never truncates application data or another service's files.
        if length > policy.max_file_bytes
            || now.duration_since(modified).unwrap_or_default() >= policy.max_age
        {
            file.set_len(0)?;
            length = 0;
        }
        let writer = Self {
            _ownership: ownership,
            directory: directory.to_owned(),
            base,
            policy,
            file,
            length,
            day: day(if length == 0 { now } else { modified }),
            rotation: 0,
            failed_writes: 0,
            outage_failed_writes: 0,
            last_failure_report: None,
        };
        writer.prune(policy.max_files - 1, now)?;
        Ok(writer)
    }

    /// Keep a bounded newest set while streaming directory entries. Legacy
    /// daily names and this writer's numeric archives share the same budget.
    fn prune(&self, keep: usize, now: SystemTime) -> io::Result<()> {
        let prefix = format!("{}.", self.base);
        let mut newest = Vec::with_capacity(keep + 1);
        for entry in std::fs::read_dir(&self.directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(suffix) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
                continue;
            };
            if suffix.is_empty()
                || suffix == "writer.lock"
                || !suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b'-')
                || !entry.file_type()?.is_file()
            {
                continue;
            }
            let metadata = entry.metadata()?;
            let modified = metadata.modified()?;
            let path = entry.path();
            if metadata.len() > self.policy.max_file_bytes
                || now.duration_since(modified).unwrap_or_default() >= self.policy.max_age
            {
                std::fs::remove_file(path)?;
                continue;
            }
            newest.push((modified, path));
            newest.sort_unstable();
            if newest.len() > keep {
                let (_, oldest) = newest.remove(0);
                std::fs::remove_file(oldest)?;
            }
        }
        Ok(())
    }

    fn rotate(&mut self, now: SystemTime) -> io::Result<()> {
        self.file.flush()?;
        if !std::fs::symlink_metadata(self.directory.join(&self.base))?
            .file_type()
            .is_file()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "active diagnostic path is no longer a regular file",
            ));
        }
        if self.policy.max_files == 1 {
            self.file.set_len(0)?;
        } else {
            // Reserve capacity BEFORE adding another physical file. Failure
            // returns an error with the active file still within its byte cap.
            self.prune(self.policy.max_files - 2, now)?;
            let timestamp = now
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            self.rotation += 1;
            let archive = self.directory.join(format!(
                "{}.{timestamp}-{}-{}",
                self.base,
                std::process::id(),
                self.rotation
            ));
            std::fs::rename(self.directory.join(&self.base), &archive)?;
            match open_file(&self.directory.join(&self.base)) {
                Ok(file) => self.file = file,
                Err(error) => {
                    // Restore the active pathname so the same writer retries
                    // normally once an external I/O condition clears.
                    std::fs::rename(archive, self.directory.join(&self.base))?;
                    return Err(error);
                }
            }
        }
        self.length = 0;
        self.day = day(now);
        Ok(())
    }

    fn write_at(&mut self, input: &[u8], now: SystemTime) -> io::Result<usize> {
        if input.is_empty() {
            return Ok(0);
        }
        if self.length == self.policy.max_file_bytes || (self.length > 0 && self.day != day(now)) {
            self.rotate(now)?;
        }
        let capacity =
            usize::try_from(self.policy.max_file_bytes - self.length).unwrap_or(usize::MAX);
        // Oversize events stream across bounded segments via Write::write_all;
        // no complete event or file is accumulated inside this writer.
        let count = self.file.write(&input[..input.len().min(capacity)])?;
        self.length += count as u64;
        Ok(count)
    }

    fn record_failure(&mut self, error: io::Error, now: SystemTime) -> io::Error {
        self.failed_writes = self.failed_writes.saturating_add(1);
        self.outage_failed_writes = self.outage_failed_writes.saturating_add(1);
        let report_due = self.last_failure_report.is_none_or(|last| {
            now.duration_since(last).unwrap_or_default() >= Duration::from_secs(60)
        });
        if report_due {
            let class = match error.kind() {
                io::ErrorKind::PermissionDenied
                | io::ErrorKind::InvalidInput
                | io::ErrorKind::NotFound => "configuration_or_permission",
                _ => "transient_io",
            };
            // The existing tracing worker discards returned I/O errors. This
            // independent bounded edge reaches the installer's residual sink
            // without recursively logging through the failed application file.
            eprintln!(
                "ferrosa: diagnostic file I/O failing; service={} class={class} failed_writes={} outage_failed_writes={}: {error}",
                self.base, self.failed_writes, self.outage_failed_writes
            );
            self.last_failure_report = Some(now);
        }
        io::Error::new(
            error.kind(),
            format!(
                "{error}; failed_writes={} outage_failed_writes={}",
                self.failed_writes, self.outage_failed_writes
            ),
        )
    }

    fn record_recovery(&mut self) {
        if self.outage_failed_writes > 0 {
            eprintln!(
                "ferrosa: diagnostic file I/O recovered; service={} failed_writes={} outage_failed_writes={}",
                self.base, self.failed_writes, self.outage_failed_writes
            );
            self.outage_failed_writes = 0;
            self.last_failure_report = None;
        }
    }
}

impl Write for BoundedLog {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        let now = SystemTime::now();
        match self.write_at(input, now) {
            Ok(count) => {
                if count > 0 {
                    self.record_recovery();
                }
                Ok(count)
            }
            Err(error) => Err(self.record_failure(error, now)),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file
            .flush()
            .map_err(|error| self.record_failure(error, SystemTime::now()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> Retention {
        Retention {
            max_file_bytes: 16,
            max_files: 3,
            ..Retention::default()
        }
    }

    fn assert_bounds(directory: &Path, policy: Retention) {
        let sizes = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| {
                if entry.file_name() == "fixture.log.writer.lock" {
                    assert_eq!(entry.metadata().unwrap().len(), 0);
                    false
                } else {
                    true
                }
            })
            .map(|entry| entry.metadata().unwrap().len())
            .collect::<Vec<_>>();
        assert!(
            sizes.len() <= policy.max_files,
            "active counts toward the cap: {sizes:?}"
        );
        assert!(
            sizes.iter().all(|size| *size <= policy.max_file_bytes),
            "{sizes:?}"
        );
        assert!(sizes.iter().sum::<u64>() <= policy.max_file_bytes * policy.max_files as u64);
    }

    #[test]
    fn dropping_writer_unlocks_even_with_an_inherited_open_description() {
        let directory = tempfile::tempdir().unwrap();
        let writer = BoundedLog::open(directory.path(), "fixture", policy()).unwrap();
        // try_clone shares the open file description just as fork inheritance
        // does. Keep it alive to prove Drop explicitly unlocks, rather than
        // relying on the final descriptor being closed.
        let inherited = writer._ownership.0.try_clone().unwrap();
        drop(writer);
        let _next = BoundedLog::open(directory.path(), "fixture", policy())
            .expect("writer Drop must unlock despite an inherited descriptor");
        assert_eq!(inherited.metadata().unwrap().len(), 0);
        assert!(directory.path().join("fixture.log.writer.lock").is_file());
    }

    #[test]
    fn oversize_event_streams_across_bounded_segments_and_keeps_latest_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = BoundedLog::open(directory.path(), "fixture", policy()).unwrap();
        let payload = (0_u8..128).collect::<Vec<_>>();
        writer.write_all(&payload).unwrap();
        writer.flush().unwrap();
        assert_bounds(directory.path(), policy());
        assert_eq!(
            std::fs::read(directory.path().join("fixture.log")).unwrap(),
            payload[112..]
        );
    }

    #[test]
    fn restart_appends_without_resetting_retention_accounting() {
        let directory = tempfile::tempdir().unwrap();
        {
            let mut writer = BoundedLog::open(directory.path(), "fixture", policy()).unwrap();
            writer.write_all(b"before").unwrap();
        }
        let mut writer = BoundedLog::open(directory.path(), "fixture", policy()).unwrap();
        writer.write_all(b"after").unwrap();
        assert_eq!(
            std::fs::read(directory.path().join("fixture.log")).unwrap(),
            b"beforeafter"
        );
        writer.write_all(&[b'x'; 100]).unwrap();
        assert_bounds(directory.path(), policy());
    }

    #[test]
    fn midnight_rotates_and_age_pruning_leaves_unrelated_files_alone() {
        let directory = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        for name in ["fixture.log.2020-01-01", "unrelated.log.2020-01-01"] {
            let file = File::create(directory.path().join(name)).unwrap();
            file.set_times(
                std::fs::FileTimes::new()
                    .set_modified(now - DEFAULT_MAX_AGE - Duration::from_secs(1)),
            )
            .unwrap();
        }
        let mut writer = BoundedLog::open_at(directory.path(), "fixture", policy(), now).unwrap();
        assert!(!directory.path().join("fixture.log.2020-01-01").exists());
        assert!(directory.path().join("unrelated.log.2020-01-01").exists());
        writer.write_at(b"day-one", now).unwrap();
        writer
            .write_at(b"day-two", now + Duration::from_secs(86_400))
            .unwrap();
        assert_eq!(
            std::fs::read(directory.path().join("fixture.log")).unwrap(),
            b"day-two"
        );
        assert_eq!(
            std::fs::read_dir(directory.path())
                .unwrap()
                .filter(|entry| entry.as_ref().unwrap().file_name() != "fixture.log.writer.lock")
                .count(),
            3
        );
    }

    #[test]
    fn rotation_failure_is_explicit_and_the_same_writer_recovers() {
        let directory = tempfile::tempdir().unwrap();
        let active = directory.path().join("fixture.log");
        let parked = directory.path().join("parked");
        let mut writer = BoundedLog::open(directory.path(), "fixture", policy()).unwrap();
        writer.write_all(&[b'x'; 16]).unwrap();
        std::fs::rename(&active, &parked).unwrap();
        std::fs::create_dir(&active).unwrap();
        let error = writer.write(b"r").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(
            error.to_string().contains("failed_writes=1"),
            "the non-blocking worker must not erase physical write failure accounting: {error}"
        );
        assert_eq!(std::fs::metadata(&parked).unwrap().len(), 16);
        std::fs::remove_dir(&active).unwrap();
        std::fs::rename(&parked, &active).unwrap();
        writer.write_all(b"recovered").unwrap();
        assert_eq!(std::fs::read(&active).unwrap(), b"recovered");
        assert_bounds(directory.path(), policy());
        assert_eq!(writer.failed_writes, 1);
        assert_eq!(writer.outage_failed_writes, 0);
        assert!(writer.last_failure_report.is_none());
        writer.write_all(&[b'x'; 7]).unwrap();
        std::fs::rename(&active, &parked).unwrap();
        std::fs::create_dir(&active).unwrap();
        let second = writer.write(b"r").unwrap_err();
        assert!(
            second
                .to_string()
                .contains("failed_writes=2 outage_failed_writes=1")
        );
        std::fs::remove_dir(&active).unwrap();
        std::fs::rename(&parked, &active).unwrap();
        writer.write_all(b"second-recovery").unwrap();
        assert_eq!(writer.failed_writes, 2);
        assert_eq!(writer.outage_failed_writes, 0);
    }

    #[test]
    fn concurrent_producers_share_one_bounded_writer_and_flush_last_record() {
        // WorkerGuard::drop waits only one second and silently gives up its
        // shutdown acknowledgment. Under a busy workspace suite that is not a
        // flush barrier. Acknowledge the actual final write+flush causally;
        // keep the same producer count and file budgets under all scheduler loads.
        struct AcknowledgedWriter {
            writer: BoundedLog,
            completed: Option<std::sync::mpsc::SyncSender<io::Result<()>>>,
            final_record_written: bool,
            bytes_left: usize,
        }
        impl Write for AcknowledgedWriter {
            fn write(&mut self, input: &[u8]) -> io::Result<usize> {
                match self.writer.write(input) {
                    Ok(count) => {
                        self.bytes_left = self
                            .bytes_left
                            .checked_sub(count)
                            .expect("fixture byte bound");
                        if self.bytes_left == 0 {
                            self.final_record_written = true;
                        }
                        Ok(count)
                    }
                    Err(error) => {
                        if let Some(completed) = self.completed.take() {
                            let _ = completed
                                .send(Err(io::Error::new(error.kind(), "fixture write failed")));
                        }
                        Err(error)
                    }
                }
            }
            fn flush(&mut self) -> io::Result<()> {
                let result = self.writer.flush();
                if (self.final_record_written || result.is_err())
                    && let Some(completed) = self.completed.take()
                {
                    let report = result
                        .as_ref()
                        .map(|_| ())
                        .map_err(|error| io::Error::new(error.kind(), "fixture flush failed"));
                    let _ = completed.send(report);
                }
                result
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let policy = Retention {
            max_file_bytes: 64,
            ..policy()
        };
        let appender = BoundedLog::open(directory.path(), "fixture", policy).unwrap();
        let (completed, completion) = std::sync::mpsc::sync_channel(1);
        let appender = AcknowledgedWriter {
            writer: appender,
            completed: Some(completed),
            final_record_written: false,
            bytes_left: 4 * 50 * 32 + b"final-record".len(),
        };
        let (mut writer, guard) = tracing_appender::non_blocking(appender);
        let producers = (0..4)
            .map(|_| {
                let mut writer = writer.clone();
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        writer.write_all(&[b'x'; 32]).unwrap();
                    }
                })
            })
            .collect::<Vec<_>>();
        for producer in producers {
            producer.join().unwrap();
        }
        writer.write_all(b"final-record").unwrap();
        completion
            .recv()
            .expect("worker must acknowledge or report failure")
            .expect("final record must reach a successful physical flush");
        drop(writer);
        drop(guard);
        assert_bounds(directory.path(), policy);
        assert!(
            std::fs::read(directory.path().join("fixture.log"))
                .unwrap()
                .ends_with(b"final-record")
        );
    }

    #[test]
    fn a_single_file_policy_stays_bounded_without_renaming_the_active_path() {
        let directory = tempfile::tempdir().unwrap();
        let policy = Retention {
            max_files: 1,
            ..policy()
        };
        let mut writer = BoundedLog::open(directory.path(), "fixture", policy).unwrap();
        writer.write_all(&[b'x'; 40]).unwrap();
        assert_bounds(directory.path(), policy);
        assert_eq!(
            std::fs::metadata(directory.path().join("fixture.log"))
                .unwrap()
                .len(),
            8
        );
    }

    #[test]
    fn startup_discards_oversize_legacy_files_and_bounds_recent_archive_count() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("fixture.log"), [b'x'; 32]).unwrap();
        std::fs::write(directory.path().join("fixture.log.2020-01-01"), [b'x'; 32]).unwrap();
        for sequence in 0..5 {
            std::fs::write(
                directory.path().join(format!("fixture.log.{sequence}")),
                [b'x'; 8],
            )
            .unwrap();
        }
        let _writer = BoundedLog::open(directory.path(), "fixture", policy()).unwrap();
        assert_eq!(
            std::fs::metadata(directory.path().join("fixture.log"))
                .unwrap()
                .len(),
            0
        );
        assert!(!directory.path().join("fixture.log.2020-01-01").exists());
        assert_bounds(directory.path(), policy());
    }

    #[test]
    fn invalid_limits_fail_before_creating_diagnostic_files() {
        let directory = tempfile::tempdir().unwrap();
        for policy in [
            Retention {
                max_file_bytes: 0,
                ..policy()
            },
            Retention {
                max_files: 0,
                ..policy()
            },
            Retention {
                max_files: 65,
                ..policy()
            },
            Retention {
                max_age: jiff::SignedDuration::ZERO,
                ..policy()
            },
        ] {
            assert!(BoundedLog::open(directory.path(), "fixture", policy).is_err());
        }
        assert!(
            std::fs::read_dir(directory.path())
                .unwrap()
                .next()
                .is_none()
        );
        assert!(BoundedLog::open(directory.path(), "../other", policy()).is_err());
    }

    #[test]
    fn write_failure_summaries_count_each_occurrence_and_reset_after_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let mut writer = BoundedLog::open(directory.path(), "fixture", policy()).unwrap();
        let now = SystemTime::now();
        let failure = || io::Error::new(io::ErrorKind::PermissionDenied, "fixture denied");
        drop(writer.record_failure(failure(), now));
        drop(writer.record_failure(failure(), now + Duration::from_secs(59)));
        assert_eq!(writer.failed_writes, 2);
        assert_eq!(writer.outage_failed_writes, 2);
        assert_eq!(writer.last_failure_report, Some(now));
        drop(writer.record_failure(failure(), now + Duration::from_secs(60)));
        assert_eq!(writer.failed_writes, 3);
        assert_eq!(
            writer.last_failure_report,
            Some(now + Duration::from_secs(60))
        );
        writer.write_all(b"recovered").unwrap();
        assert_eq!(writer.outage_failed_writes, 0);
        drop(writer.record_failure(failure(), now + Duration::from_secs(61)));
        assert_eq!(writer.failed_writes, 4);
        assert_eq!(writer.outage_failed_writes, 1);
        assert_eq!(
            writer.last_failure_report,
            Some(now + Duration::from_secs(61))
        );
    }
}
