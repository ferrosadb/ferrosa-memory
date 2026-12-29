//! What the program does when it cannot start.
use std::process::Command;

/// Run the program and return its log. It must fail.
fn refused(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_ferrosa-gliner-server"))
        .args(["--listen", "127.0.0.1:0"])
        .args(args)
        .env_remove("ORT_DYLIB_PATH")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(!log.contains("listening"), "{log}");
    log
}

fn export() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("encoder_fp16.onnx"), "").unwrap();
    dir
}

#[test]
fn without_onnx_runtime_it_says_how_to_get_it() {
    let dir = export();
    let library = "/nonexistent/libonnxruntime.so";
    let model = dir.path().to_str().unwrap();
    let log = refused(&["--model", model, "--onnxruntime", library]);
    assert!(log.contains(library), "{log}");
    assert!(log.contains("brew install onnxruntime"), "{log}");
}

#[test]
fn without_weights_it_names_the_directory() {
    let dir = tempfile::tempdir().unwrap();
    let model = dir.path().to_str().unwrap();
    let log = refused(&["--model", model]);
    assert!(log.contains(model), "{log}");
}

#[test]
fn another_export_needs_a_name_of_its_own() {
    let log = refused(&["--model", "x", "--checksums", "y"]);
    assert!(log.contains("--model-name"), "{log}");
}
