//! An installation in a temporary prefix: this build's `fmem` in `bin/` with a
//! stand-in server beside it, a config, and an empty home.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

/// Answers as the real server does: it exits with a startup error when it is given
/// no config, and its config here says how it should behave after that.
const SERVER: &str = r#"#!/bin/sh
if [ ! -f "$FERROSA_MEMORY_CONFIG" ]; then
  echo "ferrosa-memory-mcp: startup error: no memory config found" >&2
  exit 1
fi
read -r mode < "$FERROSA_MEMORY_CONFIG"
n=0
while read -r request; do
  n=$((n+1))
  case "$n$mode" in
    1*) echo '{"jsonrpc":"2.0","id":1,"result":{"serverInfo":{"name":"ferrosa-memory-mcp","version":"VERSION"}}}' ;;
    2connecting) echo "{\"jsonrpc\":\"2.0\",\"id\":$n,\"error\":{\"code\":-32603,\"message\":\"not yet\"}}" ;;
    *) echo "{\"jsonrpc\":\"2.0\",\"id\":$n,\"error\":{\"code\":-32602,\"message\":\"no item\"}}" ;;
  esac
done
"#;

/// The server script, written once before any test starts a process: a file still
/// open for writing in one thread cannot be run by a process another forks.
fn server() -> &'static Path {
    static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let dir = DIR.get_or_init(|| tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap());
        let path = dir.path().join("server");
        let script = SERVER.replace("VERSION", env!("CARGO_PKG_VERSION"));
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    })
}

pub struct Installed {
    dir: tempfile::TempDir,
}

impl Installed {
    pub fn new() -> Self {
        let server = server();
        // Links need one filesystem, so not the system's temporary directory.
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        for sub in ["prefix/bin", "prefix/config", "home", "folder"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        let installed = Self { dir };
        std::fs::hard_link(
            env!("CARGO_BIN_EXE_fmem"),
            installed.path("prefix/bin/fmem"),
        )
        .unwrap();
        std::fs::hard_link(server, installed.server()).unwrap();
        std::fs::write(installed.config(), "ready\n").unwrap();
        installed
    }

    pub fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    pub fn home(&self) -> PathBuf {
        self.path("home")
    }

    pub fn server(&self) -> PathBuf {
        self.path("prefix/bin/ferrosa-memory-mcp")
    }

    pub fn config(&self) -> PathBuf {
        self.path("prefix/config/ferrosa-memory.toml")
    }

    /// Run `fmem` with nothing from this machine's own setup in reach.
    pub fn fmem(&self, args: &[&str]) -> Output {
        Command::new(self.path("prefix/bin/fmem"))
            .args(args)
            .current_dir(self.path("folder"))
            .env_clear()
            .env("HOME", self.home())
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    }
}

pub fn text(output: &Output) -> String {
    let (out, err) = (&output.stdout, &output.stderr);
    String::from_utf8_lossy(out).into_owned() + &String::from_utf8_lossy(err)
}
