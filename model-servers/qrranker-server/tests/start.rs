//! What the program does when it cannot start.
use model_http::testing::refused;

const PROGRAM: &str = env!("CARGO_BIN_EXE_ferrosa-qrranker-server");

#[cfg(not(any(feature = "metal", feature = "cuda")))]
#[test]
fn without_a_gpu_backend_it_says_how_to_build_one() {
    let log = refused(PROGRAM, &["--model", "/nonexistent"]);
    assert!(log.contains("--features metal"), "{log}");
    assert!(!log.contains("listening"), "{log}");
}

#[cfg(any(feature = "metal", feature = "cuda"))]
#[test]
fn a_missing_file_is_named() {
    let log = refused(PROGRAM, &["--model", "/nonexistent"]);
    assert!(log.contains("/nonexistent/tokenizer.json"), "{log}");
    assert!(!log.contains("model loaded"), "{log}");
}
