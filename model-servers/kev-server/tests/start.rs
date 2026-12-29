//! What the program does when it cannot start.
use model_http::testing::refused;

const PROGRAM: &str = env!("CARGO_BIN_EXE_ferrosa-kev-server");

#[cfg(not(any(feature = "metal", feature = "cuda")))]
#[test]
fn without_a_gpu_backend_the_cpu_must_be_asked_for() {
    let log = refused(PROGRAM, &["--model", "/nonexistent"]);
    assert!(log.contains("--features metal"), "{log}");
    assert!(log.contains("--cpu"), "{log}");
    assert!(!log.contains("listening"), "{log}");
}

#[test]
fn a_missing_file_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().to_str().unwrap();
    let log = refused(PROGRAM, &["--cpu", "--model", dir]);
    assert!(log.contains(&format!("opening {dir}/")), "{log}");
    assert!(!log.contains("model loaded"), "{log}");
}
