//! `ferrosa-memory setup` as a COMMAND: the config it writes holds the database
//! password, so only its owner may read it.
//!
//! Correct when the file is owner-only after a first setup, and after one that
//! finds a config that was open to others, whose backup is closed too.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn setup(home: &Path) {
    let output = Command::new(env!("CARGO_BIN_EXE_ferrosa-memory"))
        .args(["setup", "--yes"])
        .env("HOME", home)
        .env_remove("SHELL")
        .env_remove("FERROSA_MEMORY_CONFIG")
        .env_remove("FERROSA_CONFIG")
        .output()
        .expect("run ferrosa-memory setup");
    assert!(output.status.success(), "{output:?}");
}

/// The config and every backup of it, each with its mode.
fn modes(config: &Path) -> Vec<(PathBuf, u32)> {
    std::fs::read_dir(config.parent().unwrap())
        .expect("the config directory")
        .map(|entry| {
            let path = entry.unwrap().path();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            (path, mode & 0o777)
        })
        .collect()
}

#[test]
fn setup_keeps_the_config_and_its_backup_to_their_owner() {
    let home = std::env::temp_dir().join(format!("fmem-setup-{}", std::process::id()));
    std::fs::create_dir_all(&home).expect("home");
    let config = home.join(".ferrosa/config/ferrosa-memory.toml");

    setup(&home);
    assert_eq!(modes(&config), [(config.clone(), 0o600)]);

    std::fs::write(&config, "# an older config\n").unwrap();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644)).unwrap();
    setup(&home);
    let files = modes(&config);
    assert_eq!(files.len(), 2, "the config and its backup: {files:?}");
    assert!(files.iter().all(|(_, mode)| *mode == 0o600), "{files:?}");
    std::fs::remove_dir_all(&home).expect("clean up");
}
