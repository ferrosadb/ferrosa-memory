//! Where `fmem` keeps its files, and which old ones it no longer reads.
//!
//! Correctness: Correct when every command resolves the same root, and a file an
//! older fmem left there is named rather than silently skipped.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Environment variable naming the Ferrosa root.
pub const ROOT_ENV: &str = "FERROSA_HOME";

/// Entries of `config/` that older versions of fmem wrote and this one neither
/// reads nor writes.
const UNUSED: [&str; 3] = ["fmem.toml", "credentials.toml", "devices"];

/// The Ferrosa root directory.
///
/// `FERROSA_HOME` first so a test, or a second install, can point somewhere
/// else without touching the operator's real one.
#[must_use]
pub fn root() -> PathBuf {
    if let Ok(dir) = std::env::var(ROOT_ENV) {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    home().join(".ferrosa")
}

fn home() -> PathBuf {
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
}

/// The files and directories under `root` that an older fmem left and this one
/// ignores. They are reported, never read, changed or removed.
///
/// # Errors
///
/// A path whose existence cannot be determined.
pub fn unused_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for name in UNUSED {
        let path = root.join("config").join(name);
        if path
            .try_exists()
            .with_context(|| format!("look for {}", path.display()))?
        {
            found.push(path);
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_files_that_exist_are_reported_as_unused() {
        let tmp = tempfile::tempdir().expect("tmp");
        assert!(unused_files(tmp.path()).expect("empty root").is_empty());

        let config = tmp.path().join("config");
        std::fs::create_dir_all(config.join("devices")).expect("mkdir");
        std::fs::write(config.join("fmem.toml"), "").expect("write");
        std::fs::write(config.join("servers.toml"), "schema_version = 2\n").expect("write");
        assert_eq!(
            unused_files(tmp.path()).expect("list"),
            [config.join("fmem.toml"), config.join("devices")]
        );
    }
}
