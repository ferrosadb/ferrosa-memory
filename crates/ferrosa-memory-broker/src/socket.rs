//! Where providers' sockets live, and the checks both sides make on them.
//!
//! The trust boundary is the user: the directory is this user's and 0700,
//! each socket is 0600, and the uid on the other end of every connection is
//! checked by both halves. A directory another user can reach is never used.

use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use tokio::net::{UnixListener, UnixStream};

/// The providers' directory, given the Ferrosa prefix.
#[must_use]
pub fn providers_dir(prefix: &Path) -> PathBuf {
    prefix.join("run").join("providers")
}

/// The socket a provider with this id binds, inside `dir`.
#[must_use]
pub fn provider_socket(dir: &Path, provider: &str) -> PathBuf {
    dir.join(format!("{provider}.sock"))
}

/// The broker policy file, given the Ferrosa prefix.
#[must_use]
pub fn policy_path(prefix: &Path) -> PathBuf {
    prefix.join("config").join("broker.toml")
}

/// This process's effective uid.
#[must_use]
pub fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Refuse `dir` unless it is a real directory, owned by `uid`, mode 0700 or
/// tighter.
pub fn check_private_dir(dir: &Path, uid: u32) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(refusal(dir, "is not a directory"));
    }
    if meta.uid() != uid {
        return Err(refusal(
            dir,
            &format!("is owned by uid {}, not {uid}", meta.uid()),
        ));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(refusal(
            dir,
            &format!("has mode {:o}; it must be 0700", meta.mode() & 0o777),
        ));
    }
    Ok(())
}

/// Create `dir` 0700 if missing, then [`check_private_dir`] it.
pub fn ensure_private_dir(dir: &Path, uid: u32) -> io::Result<()> {
    match std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
    {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    check_private_dir(dir, uid)
}

/// Bind a provider's socket 0600 in a private directory.
///
/// A socket file left by a provider that died is replaced; one a live
/// provider answers on is a second provider with the same id, and refused.
pub async fn bind_provider(dir: &Path, provider: &str) -> io::Result<(UnixListener, PathBuf)> {
    ensure_private_dir(dir, effective_uid())?;
    let path = provider_socket(dir, provider);
    remove_stale_socket(&path).await?;
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    tracing::info!(socket = %path.display(), provider, "offering capabilities to Ferrosa Memory");
    Ok((listener, path))
}

async fn remove_stale_socket(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    if UnixStream::connect(path).await.is_ok() {
        return Err(refusal(
            path,
            "is being served by another live provider with the same id",
        ));
    }
    tracing::info!(socket = %path.display(), "removing a stale provider socket");
    std::fs::remove_file(path)
}

fn refusal(path: &Path, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("refusing {}: it {why}", path.display()),
    )
}

/// The uid of the process on the other end of a unix socket.
///
/// Linux has no `getpeereid`; it reports the peer through `SO_PEERCRED`.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: a valid connected socket fd, an out-pointer to an initialised
    // ucred and its exact size; getsockopt writes at most `len` bytes.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::addr_of_mut!(cred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::other(format!(
            "SO_PEERCRED returned {len} bytes, not a ucred"
        )));
    }
    Ok(cred.uid)
}

/// The uid of the process on the other end of a unix socket.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: a valid connected socket fd and two out-pointers to initialised
    // integers; getpeereid writes only those.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn short_tempdir() -> tempfile::TempDir {
        // sun_path is 104 bytes on macOS; the default temp dir can be long.
        tempfile::Builder::new()
            .prefix("br")
            .tempdir_in("/tmp")
            .expect("tempdir")
    }

    #[tokio::test]
    async fn a_provider_socket_is_private_and_a_live_duplicate_is_refused() {
        let prefix = short_tempdir();
        let dir = providers_dir(prefix.path());
        let (_live, path) = bind_provider(&dir, "listener").await.expect("bound");
        let dir_mode = std::fs::metadata(&dir).expect("dir").permissions().mode();
        assert_eq!(dir_mode & 0o777, 0o700);
        let mode = std::fs::metadata(&path).expect("sock").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let error = bind_provider(&dir, "listener").await.expect_err("refused");
        assert!(
            error.to_string().contains("another live provider"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_stale_socket_is_replaced() {
        let prefix = short_tempdir();
        let dir = providers_dir(prefix.path());
        let (stale, _) = bind_provider(&dir, "listener").await.expect("bound");
        drop(stale);
        bind_provider(&dir, "listener")
            .await
            .expect("stale replaced");
    }

    #[test]
    fn a_directory_others_can_reach_or_another_user_owns_is_refused() {
        let prefix = short_tempdir();
        let dir = prefix.path().join("open");
        std::fs::create_dir(&dir).expect("dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let error = check_private_dir(&dir, effective_uid()).expect_err("refused");
        assert!(error.to_string().contains("must be 0700"), "{error}");

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        check_private_dir(&dir, effective_uid()).expect("private");
        let foreign = effective_uid().wrapping_add(1);
        let error = check_private_dir(&dir, foreign).expect_err("refused");
        assert!(error.to_string().contains("owned by uid"), "{error}");
    }

    #[tokio::test]
    async fn the_peer_uid_of_a_local_connection_is_this_user() {
        let (a, _b) = UnixStream::pair().expect("pair");
        assert_eq!(peer_uid(&a).expect("uid"), effective_uid());
    }
}
