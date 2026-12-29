//! What the program does when it cannot start.
use model_http::testing;
use std::path::{Path, PathBuf};
use std::process::Command;

const PROGRAM: &str = env!("CARGO_BIN_EXE_ferrosa-gliner-server");

/// Run the program and return its log. It must fail before it takes its port.
fn refused(args: &[&str]) -> String {
    let log = testing::refused(PROGRAM, args);
    assert!(!log.contains("listening"), "{log}");
    log
}

fn export() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for name in ["encoder_fp16.onnx", "boundary_manifest.json"] {
        std::fs::write(dir.path().join(name), "").unwrap();
    }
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
fn a_file_that_is_not_onnx_runtime_is_named() {
    let dir = export();
    let library = dir.path().join("encoder_fp16.onnx");
    let library = library.to_str().unwrap();
    let model = dir.path().to_str().unwrap();
    let log = refused(&["--model", model, "--onnxruntime", library]);
    assert!(log.contains(library), "{log}");
    assert!(log.contains("1.17"), "{log}");
}

/// A library that says how the telemetry switch stands when it is loaded. It
/// does not hold the switch's name, unless `TEXTS` does.
const LIBRARY: &str = r#"
#include <stdio.h>
#include <stdlib.h>
const char texts[] = TEXTS;
__attribute__((constructor)) static void loaded(void) {
    char name[] = "ORT-DISABLE-TELEMETRY";
    name[3] = name[11] = '_';
    const char *value = getenv(name);
    fprintf(stderr, "loaded with the switch at %s\n", value ? value : "nothing");
}
"#;

/// Build [`LIBRARY`] with `texts` in it. It is not ONNX Runtime, so the
/// program gives up after loading it.
fn library(dir: &Path, texts: &str) -> PathBuf {
    let source = dir.join("library.c");
    std::fs::write(&source, LIBRARY).unwrap();
    let library = dir.join("library");
    let built = Command::new("cc")
        .arg(format!("-DTEXTS={texts:?}"))
        .args(["-shared", "-fPIC", "-o"])
        .args([&library, &source])
        .status()
        .expect("a C compiler, which linking Rust needs too");
    assert!(built.success());
    library
}

/// Run the program with `library` in an environment that asks for telemetry.
fn load(model: &Path, library: &Path) -> String {
    let output = Command::new(PROGRAM)
        .args(["--listen", "127.0.0.1:0", "--model"])
        .arg(model)
        .arg("--onnxruntime")
        .arg(library)
        .env("ORT_DISABLE_TELEMETRY", "0")
        .output()
        .unwrap();
    assert!(!output.status.success());
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn telemetry_is_off_before_the_library_is_loaded() {
    let dir = export();
    let texts = "events.data.microsoft.com ORT_DISABLE_TELEMETRY";
    let log = load(dir.path(), &library(dir.path(), texts));
    assert!(log.contains("loaded with the switch at 1"), "{log}");
}

#[test]
fn a_library_that_cannot_be_kept_from_reporting_is_not_loaded() {
    let dir = export();
    let library = library(dir.path(), "events.data.microsoft.com");
    let log = load(dir.path(), &library);
    assert!(log.contains("sends telemetry to Microsoft"), "{log}");
    assert!(!log.contains("loaded with the switch"), "{log}");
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

#[test]
fn a_bad_tagger_file_is_named() {
    let dir = export();
    let model = dir.path().to_str().unwrap();
    let file = dir.path().join("tagger.json");
    let tagger = file.to_str().unwrap();
    let sha256 = "0".repeat(64);
    let args = ["--model", model, "--tagger", tagger];
    let args = [&args[..], &["--tagger-sha256", &sha256]].concat();
    let log = refused(&args);
    assert!(log.contains(tagger), "{log}");
    std::fs::write(&file, "{}").unwrap();
    let log = refused(&args);
    assert!(log.contains(tagger) && log.contains(&sha256), "{log}");
}

#[test]
fn the_tagger_needs_a_checksum() {
    let args = ["--model", "x", "--tagger", "y"];
    let log = refused(&args);
    assert!(log.contains("--tagger-sha256"), "{log}");
    let log = refused(&[&args[..], &["--tagger-sha256", "12"]].concat());
    assert!(log.contains("64 hexadecimal digits"), "{log}");
}
