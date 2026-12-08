//! Every process entry point installs the one rustls provider, once.
//!
//! The binaries are read from `cargo metadata`, not from a file glob: three
//! crates declare `[[bin]]` targets at paths a `src/bin/*.rs` glob does not
//! see (ferrosa-memory-mcp's `src/tools/*.rs`). A new binary that forgets the
//! call fails here, by name, instead of quietly letting its first HTTP client
//! or TLS server pick a provider of its own.

use std::path::PathBuf;
use std::process::Command;

/// The call every `main` makes first; see `ferrosa_memory_core::tls`.
const INSTALL_CALL: &str = "ferrosa_memory_core::tls::install_crypto_provider()";

fn workspace_binaries() -> Vec<(String, PathBuf)> {
    let output = Command::new(env!("CARGO"))
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run cargo metadata");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("cargo metadata emits JSON");
    let packages = metadata["packages"].as_array().expect("packages array");
    let mut binaries = Vec::new();
    for package in packages {
        for target in package["targets"].as_array().expect("targets array") {
            let is_bin = target["kind"]
                .as_array()
                .expect("kind array")
                .iter()
                .any(|kind| kind == "bin");
            if is_bin {
                let name = target["name"].as_str().expect("target name").to_string();
                let path = PathBuf::from(target["src_path"].as_str().expect("src_path"));
                binaries.push((name, path));
            }
        }
    }
    binaries
}

#[test]
fn every_binary_installs_the_provider_exactly_once() {
    let binaries = workspace_binaries();
    // The workspace has 12 today; a metadata read that found almost none
    // would make the loop below pass without checking anything.
    assert!(
        binaries.len() >= 12,
        "found only {} binaries: {binaries:?}",
        binaries.len()
    );

    let mut wrong = Vec::new();
    for (name, path) in &binaries {
        let source = std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        let calls = source.matches(INSTALL_CALL).count();
        if calls != 1 {
            wrong.push(format!("{name} ({}): {calls} calls", path.display()));
        }
    }
    assert!(
        wrong.is_empty(),
        "every binary's entry point must call `{INSTALL_CALL}` exactly once:\n{}",
        wrong.join("\n")
    );
}
