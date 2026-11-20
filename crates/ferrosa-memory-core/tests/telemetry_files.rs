//! Exercise physical diagnostic sinks through the real process initializer.
//! Correctness: application files and duplicate stderr remain bounded across
//! restarts, and every emitter invocation writes and verifies actual log data.
//! Last revised: 2026-11-02
//! Last changed: Added active retention and duplicate-sink regression coverage.

use ferrosa_memory_core::telemetry::{TelemetryPlan, init};
use std::{
    fs::File,
    process::{Command, Stdio},
};

const FILE_BUDGET: u64 = 10 * 1024 * 1024;
const MAX_FILES: usize = 5;

#[cfg(unix)]
#[test]
fn factory_refuses_non_regular_files_without_open_hangs() {
    use ferrosa_memory_core::telemetry::{DiagnosticLogRetention, bounded_file_writer};
    use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _};
    let policy = DiagnosticLogRetention::default();
    if let Some(dir) = std::env::var_os("FMEM_LOG_FIFO_TEST_DIR") {
        let dir = std::path::Path::new(&dir);
        assert!(
            std::fs::symlink_metadata(dir.join("pipe.log"))
                .unwrap()
                .file_type()
                .is_fifo()
        );
        assert!(bounded_file_writer(dir, "pipe.log", policy).is_err());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("pipe.log");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::fs::symlink_metadata(&fifo)
            .unwrap()
            .file_type()
            .is_fifo()
    );
    // A real reader lets the old append-only constructor return, exposing
    // acceptance of a non-regular sink without hanging the behavioral RED.
    let reader = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo)
        .unwrap();
    let error = bounded_file_writer(dir.path(), "pipe.log", policy)
        .err()
        .expect("a diagnostic byte counter must refuse a FIFO even when open succeeds");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    drop(reader);

    // The no-reader case is isolated in an owned child. Its existing process
    // startup budget is a deadlock guard, not a performance assertion.
    struct OwnedChild {
        child: std::process::Child,
        reaped: bool,
    }
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            if !self.reaped {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }
    let mut child = OwnedChild {
        child: Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "factory_refuses_non_regular_files_without_open_hangs",
                "--nocapture",
            ])
            .env("FMEM_LOG_FIFO_TEST_DIR", dir.path())
            .env("RUST_BACKTRACE", "0")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
        reaped: false,
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        if let Some(status) = child.child.try_wait().unwrap() {
            child.reaped = true;
            assert!(status.success());
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "diagnostic open hung on a FIFO without a reader"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let lock_fifo = dir.path().join("lock.log.writer.lock");
    assert!(
        Command::new("mkfifo")
            .arg(&lock_fifo)
            .status()
            .unwrap()
            .success()
    );
    let error = bounded_file_writer(dir.path(), "lock.log", policy)
        .err()
        .expect("ownership coordination must also refuse non-regular inodes");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(!dir.path().join("lock.log").exists());
}

#[test]
fn competing_process_cannot_open_same_log_and_drop_preserves_lock_inode() {
    use ferrosa_memory_core::telemetry::{DiagnosticLogRetention, bounded_file_writer};
    use std::io::{Read as _, Seek as _, Write as _};
    let file_name = "shared.log";
    let policy = DiagnosticLogRetention::default();
    if let Some(mode) = std::env::var_os("FMEM_LOG_LOCK_TEST_MODE") {
        let dir = std::env::var_os("FMEM_LOG_LOCK_TEST_DIR").expect("owned child directory");
        let dir = std::path::Path::new(&dir);
        match mode.to_str().unwrap() {
            "compete" => {
                let error = bounded_file_writer(dir, file_name, policy)
                    .err()
                    .expect("another process must not own a second byte counter for the same file");
                assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
            }
            "acquire" => {
                let mut writer = bounded_file_writer(dir, file_name, policy).unwrap();
                writer.write_all(b"child-writer\n").unwrap();
                writer.flush().unwrap();
                assert!(std::fs::metadata(dir.join(file_name)).unwrap().len() > 0);
            }
            _ => panic!("invalid lock fixture mode"),
        }
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut writer = bounded_file_writer(dir.path(), file_name, policy).unwrap();
    writer.write_all(b"parent-writer\n").unwrap();
    writer.flush().unwrap();
    let child = |mode| {
        let mut error = tempfile::tempfile().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "competing_process_cannot_open_same_log_and_drop_preserves_lock_inode",
                "--nocapture",
            ])
            .env("FMEM_LOG_LOCK_TEST_MODE", mode)
            .env("FMEM_LOG_LOCK_TEST_DIR", dir.path())
            .env("RUST_BACKTRACE", "0")
            .stdout(Stdio::null())
            .stderr(Stdio::from(error.try_clone().unwrap()))
            .status()
            .unwrap();
        if !status.success() {
            error.rewind().unwrap();
            let mut diagnostic = String::new();
            error
                .take(16 * 1024)
                .read_to_string(&mut diagnostic)
                .unwrap();
            panic!("actual lock child failed: {diagnostic}");
        }
    };
    child("compete");
    let lock = dir.path().join(format!("{file_name}.writer.lock"));
    assert_eq!(std::fs::metadata(&lock).unwrap().len(), 0);
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(&lock).unwrap().ino()
    };
    drop(writer);
    assert!(lock.is_file(), "ownership inode must never be unlinked");
    child("acquire");
    let _reopened = bounded_file_writer(dir.path(), file_name, policy).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(std::fs::metadata(&lock).unwrap().ino(), inode);
    }
}

#[test]
fn public_bounded_writer_preserves_exact_filename_and_shared_retention() {
    use ferrosa_memory_core::telemetry::{DiagnosticLogRetention, bounded_file_writer};
    use std::io::Write as _;
    let directory = tempfile::tempdir().unwrap();
    let file_name = "streamer.stderr.custom";
    let unrelated = directory.path().join("streamer.stderr.custom.notes");
    let coordination = directory.path().join(format!("{file_name}.writer.lock"));
    std::fs::write(&unrelated, b"preserve unrelated file").unwrap();
    let policy = DiagnosticLogRetention {
        max_file_bytes: 11,
        max_files: 3,
        max_age: std::time::Duration::from_secs(7 * 24 * 60 * 60),
    };
    let mut writer = bounded_file_writer(directory.path(), file_name, policy).unwrap();
    writer
        .write_all(b"0123456789012345678901234567890123456789")
        .unwrap();
    writer.flush().unwrap();
    assert!(directory.path().join(file_name).is_file());
    assert!(!directory.path().join(format!("{file_name}.log")).exists());
    let mut segments = 0;
    let mut total = 0;
    for entry in std::fs::read_dir(directory.path()).unwrap() {
        let entry = entry.unwrap();
        if entry.path() == unrelated {
            continue;
        }
        if entry.path() == coordination {
            assert_eq!(entry.metadata().unwrap().len(), 0);
            continue;
        }
        let length = entry.metadata().unwrap().len();
        assert!(length <= policy.max_file_bytes);
        segments += 1;
        total += length;
    }
    assert!(segments <= policy.max_files);
    assert!(total <= policy.max_file_bytes * policy.max_files as u64);
    assert_eq!(
        std::fs::read(&unrelated).unwrap(),
        b"preserve unrelated file"
    );
    assert_eq!(
        bounded_file_writer(directory.path(), "../escape", policy)
            .err()
            .unwrap()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    assert_eq!(
        bounded_file_writer(directory.path(), "..", policy)
            .err()
            .unwrap()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    // Preserve the existing synchronous caller while sharing the bounded owner.
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(writer))
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        tracing::warn!("public bounded MakeWriter fixture event");
    });
    for entry in std::fs::read_dir(directory.path()).unwrap() {
        let entry = entry.unwrap();
        if entry.path() != unrelated {
            assert!(entry.metadata().unwrap().len() <= policy.max_file_bytes);
        }
    }
}

fn emitter_command(dir: &std::path::Path, count: usize) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "emit_real_telemetry_log", "--nocapture"])
        .env("FMEM_TELEMETRY_TEST_DIR", dir)
        .env("FMEM_TELEMETRY_TEST_EVENTS", count.to_string())
        .env("RUST_LOG", "warn")
        .env_remove("FERROSA_DIAGNOSTIC_LOG_MAX_FILE_BYTES")
        .env_remove("FERROSA_DIAGNOSTIC_LOG_MAX_FILES")
        .env_remove("FERROSA_DIAGNOSTIC_LOG_MAX_AGE_SECS");
    command
}

#[test]
fn emit_real_telemetry_log() {
    let scratch = tempfile::tempdir().unwrap();
    let dir = std::env::var_os("FMEM_TELEMETRY_TEST_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| scratch.path().to_owned());
    let count = std::env::var("FMEM_TELEMETRY_TEST_EVENTS")
        .map(|value| value.parse::<usize>().unwrap())
        .unwrap_or(2);
    assert!(count <= 14_000, "fixture event count must remain bounded");
    if std::env::var_os("FMEM_TELEMETRY_TEST_DIR").is_none() {
        // Every ordinary invocation executes real writes in an isolated child;
        // a user's RUST_LOG=off or invalid personal retention settings cannot
        // turn the fixture into a setup failure or a silent no-op.
        let status = emitter_command(&dir, count)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "isolated emitter must execute");
    } else {
        let plan = TelemetryPlan {
            sentry_dsn: None,
            debug_log_dir: Some(dir.clone()),
        };
        let guard = init("retention-fixture", &plan, "warn");
        let payload = "x".repeat(4096);
        for sequence in 0..count {
            tracing::warn!(sequence, payload, "retention-fixture-event");
        }
        drop(guard);
    }
    assert!(
        std::fs::read_dir(dir)
            .unwrap()
            .any(|entry| entry.unwrap().metadata().unwrap().len() > 0),
        "the child must really persist diagnostics on every invocation"
    );
}

#[test]
fn application_files_and_duplicate_stderr_stay_bounded_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    for events in [14_000, 2] {
        let stderr = tempfile::tempfile().unwrap();
        let status = emitter_command(dir.path(), events)
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr.try_clone().unwrap()))
            .status()
            .unwrap();
        assert!(
            status.success(),
            "the real telemetry emitter must execute successfully"
        );
        let files = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.file_name().unwrap() != "retention-fixture.log.writer.lock")
            .collect::<Vec<_>>();
        assert_eq!(
            std::fs::metadata(dir.path().join("retention-fixture.log.writer.lock"))
                .unwrap()
                .len(),
            0
        );
        assert!(files.len() <= MAX_FILES, "including active: {files:?}");
        let sizes = files
            .iter()
            .map(|path| File::open(path).unwrap().metadata().unwrap().len())
            .collect::<Vec<_>>();
        assert!(
            sizes.iter().all(|size| *size <= FILE_BUDGET),
            "each physical application log must stay at or below 10MiB: {sizes:?}"
        );
        assert!(sizes.iter().sum::<u64>() <= FILE_BUDGET * MAX_FILES as u64);
        assert!(
            stderr.metadata().unwrap().len() < 16 * 1024,
            "canonical application file must prevent bulk duplicate tracing payload on stderr"
        );
    }
}

#[test]
fn configured_smaller_retention_is_applied_by_the_real_initializer() {
    let dir = tempfile::tempdir().unwrap();
    let status = emitter_command(dir.path(), 2)
        .env("FERROSA_DIAGNOSTIC_LOG_MAX_FILE_BYTES", "1024")
        .env("FERROSA_DIAGNOSTIC_LOG_MAX_FILES", "3")
        .env("FERROSA_DIAGNOSTIC_LOG_MAX_AGE_SECS", "60")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    let sizes = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_name() != "retention-fixture.log.writer.lock")
        .map(|entry| entry.metadata().unwrap().len())
        .collect::<Vec<_>>();
    assert_eq!(sizes.len(), 3, "active plus at most two archives");
    assert!(sizes.iter().all(|size| *size <= 1024));
}

#[test]
fn emitter_ignores_unrelated_user_log_filter_and_retention_overrides() {
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "emit_real_telemetry_log", "--nocapture"])
        .env_remove("FMEM_TELEMETRY_TEST_DIR")
        .env("RUST_LOG", "off")
        .env("FERROSA_DIAGNOSTIC_LOG_MAX_FILES", "0")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(
        status.success(),
        "the emitter fixture must isolate user log preferences and execute actual writes"
    );
}
