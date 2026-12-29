//! `fmem-<name>` helpers: commands a plugin adds at install time.
//!
//! `fmem` compiles in no command it does not own. Anything else is a helper
//! executable named `fmem-<name>`, found when it is asked for, the way git
//! finds `git-<name>`. An install's own helpers sit beside `fmem` and win over
//! PATH, so a stray copy elsewhere cannot shadow the one the install shipped.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

/// `fmem`'s global options, for a helper to parse exactly as `fmem` did. They
/// go before the helper's own arguments.
#[must_use]
pub fn global_options(system: Option<u16>) -> Vec<String> {
    system.map_or_else(Vec::new, |port| {
        vec!["--system".to_owned(), port.to_string()]
    })
}

/// The executable that serves `fmem <name>`.
///
/// # Errors
/// A name that could not be a helper (empty, or with a path separator), or no
/// helper beside this executable or on PATH. The error names both places.
pub fn locate(name: &str) -> Result<PathBuf> {
    let here = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let path = std::env::var_os("PATH");
    locate_in(name, here.as_deref(), path.as_deref())
}

/// [`locate`] against an explicit install directory and PATH value.
///
/// # Errors
/// As [`locate`].
pub fn locate_in(
    name: &str,
    install_dir: Option<&Path>,
    path: Option<&std::ffi::OsStr>,
) -> Result<PathBuf> {
    if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
        bail!("`{name}` is not a command fmem knows, and cannot name a helper");
    }
    let file = format!("fmem-{name}{}", std::env::consts::EXE_SUFFIX);
    let candidates = install_dir
        .into_iter()
        .map(Path::to_path_buf)
        .chain(path.map(std::env::split_paths).into_iter().flatten());
    for dir in candidates {
        let candidate = dir.join(&file);
        if is_executable(&candidate) {
            return Ok(candidate);
        }
    }
    let beside = install_dir.map_or_else(|| "nowhere".to_owned(), |d| d.display().to_string());
    bail!(
        "`{name}` is not a command fmem knows, and no `{file}` helper is installed \
         beside fmem ({beside}) or on PATH"
    )
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn helper(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(format!("fmem-{name}{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&path, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    #[test]
    fn the_global_options_round_trip_to_a_helper() {
        assert!(global_options(None).is_empty());
        assert_eq!(global_options(Some(43972)), ["--system", "43972"]);
    }

    #[test]
    fn the_install_directory_wins_over_path() {
        let install = tempfile::TempDir::new().unwrap();
        let elsewhere = tempfile::TempDir::new().unwrap();
        let ours = helper(install.path(), "inference");
        helper(elsewhere.path(), "inference");
        let path = std::env::join_paths([elsewhere.path()]).unwrap();
        let found = locate_in("inference", Some(install.path()), Some(&path)).unwrap();
        assert_eq!(found, ours);
    }

    #[test]
    fn a_helper_only_on_path_is_found() {
        let install = tempfile::TempDir::new().unwrap();
        let elsewhere = tempfile::TempDir::new().unwrap();
        let theirs = helper(elsewhere.path(), "inference");
        let path = std::env::join_paths([elsewhere.path()]).unwrap();
        let found = locate_in("inference", Some(install.path()), Some(&path)).unwrap();
        assert_eq!(found, theirs);
    }

    #[test]
    fn no_helper_is_an_error_naming_where_it_looked() {
        let install = tempfile::TempDir::new().unwrap();
        let error = locate_in("inference", Some(install.path()), None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("fmem-inference"), "{error}");
        assert!(
            error.contains(&install.path().display().to_string()),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_is_not_executable_is_not_a_helper() {
        use std::os::unix::fs::PermissionsExt;
        let install = tempfile::TempDir::new().unwrap();
        let path = helper(install.path(), "inference");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(locate_in("inference", Some(install.path()), None).is_err());
    }

    #[test]
    fn a_name_with_a_path_in_it_is_refused() {
        for name in ["", "../x", "a/b", ".hidden"] {
            assert!(locate_in(name, None, None).is_err(), "{name:?}");
        }
    }
}
