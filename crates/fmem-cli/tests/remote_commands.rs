//! Smoke-test the public `fmem` remote command flow through the compiled binary.
//! Correctness: Correct when list, add, and default selection share persisted state.
//! Last revised: 2026-10-15
//! Last changed: Default selection now reports the unified server id (t_982b7c43).

use std::process::{Command, Output};

use tempfile::TempDir;

fn fmem(home: &TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fmem"))
        .env("FERROSA_HOME", home.path())
        .args(args)
        .output()
        .expect("run fmem CLI")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("fmem stdout is UTF-8")
}

#[test]
fn list_add_and_set_default_work_through_the_cli() {
    let home = TempDir::new().expect("temporary Ferrosa home");

    let listed = fmem(&home, &["list"]);
    assert!(listed.status.success());
    let listing = stdout(&listed);
    assert!(listing.contains("Account memory servers unavailable"));
    assert!(listing.contains("No memory servers are known"));

    let added_mac = fmem(&home, &["remote", "add", "mac-memory.example"]);
    assert!(
        added_mac.status.success(),
        "{}",
        String::from_utf8_lossy(&added_mac.stderr)
    );
    assert!(stdout(&added_mac).contains("Added remote 'mac-memory.example'"));

    let added_gpu = fmem(
        &home,
        &[
            "remote",
            "add",
            "http://gpu-memory.local:8080",
            "--name",
            "gpu",
        ],
    );
    assert!(
        added_gpu.status.success(),
        "{}",
        String::from_utf8_lossy(&added_gpu.stderr)
    );
    assert!(stdout(&added_gpu).contains("Added remote 'gpu'"));

    let selected = fmem(&home, &["remote", "set", "gpu", "default"]);
    assert!(
        selected.status.success(),
        "{}",
        String::from_utf8_lossy(&selected.stderr)
    );
    assert!(
        stdout(&selected).contains("Default memory server is remote:gpu-memory.local:8080 (gpu)")
    );

    let listed = fmem(&home, &["list"]);
    assert!(listed.status.success());
    let listing = stdout(&listed);
    assert!(listing.contains("mac-memory.example"));
    assert!(
        listing.lines().any(|l| l.starts_with('*')
            && l.contains("remote:gpu-memory.local:8080")
            && l.contains("gpu")),
        "the default is marked: {listing}"
    );
    assert!(listing.contains("http://gpu-memory.local:8080/"));
}
