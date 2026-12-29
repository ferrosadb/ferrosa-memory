//! The memory systems configured on this host.
//!
//! One host can run several memory systems. A system is named by its **MCP
//! port**, because that is the thing that is already unique per instance,
//! already in each instance's config, and already what an operator uses to tell
//! two of them apart.
//!
//! Correctness: Correct when every configured system is found once, and a config
//! that cannot be read is reported rather than dropped.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// One memory system on this host, identified by its MCP port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemorySystem {
    /// The MCP port the daemon serves on. The system's local name.
    pub port: u16,
    /// Config file this was discovered from, so a message can point at something
    /// the operator can open.
    pub config_path: PathBuf,
}

impl MemorySystem {
    /// The stable id this system is listed and selected by: `local:<port>`.
    #[must_use]
    pub fn server_id(&self) -> String {
        format!("local:{}", self.port)
    }
}

/// Find the memory systems configured under `root`.
///
/// Reads `config/*.toml` for a `[server] http_port`, which is what the daemon
/// itself is configured by. Discovering from config rather than from listening
/// sockets is deliberate: a system that is installed but stopped still needs to
/// be listed, and a port that happens to be open is not evidence that a memory
/// system owns it.
///
/// # Errors
///
/// A config directory that exists and cannot be read.
pub fn discover(root: &Path) -> Result<Vec<MemorySystem>> {
    let config_dir = root.join("config");
    let entries = match std::fs::read_dir(&config_dir) {
        Ok(e) => e,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Vec::new());
        }
        Err(source) => {
            return Err(source).with_context(|| format!("reading {}", config_dir.display()));
        }
    };

    let mut found = Vec::new();
    for entry in entries {
        // Skipped, not fatal, so one bad entry cannot stop an operator acting
        // on a system that is fine — but said, so a system that vanished from
        // the list has a reason on screen.
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                eprintln!("fmem: skipping an entry of {}: {e}", config_dir.display());
                continue;
            }
        };
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) => {
                eprintln!("fmem: skipping {}: {e}", path.display());
                continue;
            }
        };
        if let Some(port) = http_port_from_toml(&text) {
            found.push(MemorySystem {
                port,
                config_path: path,
            });
        }
    }
    found.sort_by_key(|s| s.port);
    found.dedup_by_key(|s| s.port);
    Ok(found)
}

/// Pull `[server] http_port` out of a config file.
///
/// Returns `None` for a file that parses but is not a memory-system config —
/// the config directory holds ferrosa node configs and http-auth too, and a
/// missing `[server]` table is the normal way to tell them apart, not an error.
#[must_use]
pub fn http_port_from_toml(text: &str) -> Option<u16> {
    let parsed: toml::Value = toml::from_str(text).ok()?;
    let port = parsed.get("server")?.get("http_port")?.as_integer()?;
    u16::try_from(port).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, body: &str) {
        std::fs::write(dir.join(name), body).expect("write config");
    }

    fn memory_config(port: u16) -> String {
        format!("[server]\ntransport = \"http\"\nhttp_port = {port}\n")
    }

    #[test]
    fn a_configured_system_is_found_with_its_config() {
        let tmp = tempfile::tempdir().expect("tmp");
        let cfg = tmp.path().join("config");
        std::fs::create_dir_all(&cfg).expect("mkdir");
        write(&cfg, "ferrosa-memory.toml", &memory_config(43971));

        let found = discover(tmp.path()).expect("discovers");
        assert_eq!(
            found,
            [MemorySystem {
                port: 43971,
                config_path: cfg.join("ferrosa-memory.toml"),
            }]
        );
    }

    #[test]
    fn several_systems_are_listed_in_port_order() {
        let tmp = tempfile::tempdir().expect("tmp");
        let cfg = tmp.path().join("config");
        std::fs::create_dir_all(&cfg).expect("mkdir");
        write(&cfg, "one.toml", &memory_config(43972));
        write(&cfg, "two.toml", &memory_config(43971));

        let found = discover(tmp.path()).expect("discovers");
        let ids: Vec<_> = found.iter().map(MemorySystem::server_id).collect();
        assert_eq!(ids, ["local:43971", "local:43972"]);
    }

    /// Config files that are not memory systems must not be counted.
    ///
    /// The real config directory holds ferrosa node configs and http-auth
    /// alongside ferrosa-memory.toml. Counting those would list servers that do
    /// not exist.
    #[test]
    fn non_memory_configs_are_ignored() {
        let tmp = tempfile::tempdir().expect("tmp");
        let cfg = tmp.path().join("config");
        std::fs::create_dir_all(&cfg).expect("mkdir");
        write(&cfg, "ferrosa-memory.toml", &memory_config(43971));
        write(
            &cfg,
            "ferrosa-node1.toml",
            "[cluster]\nseed = \"127.0.0.1\"\n",
        );
        write(&cfg, "http-auth.toml", "[users]\nadmin = \"x\"\n");
        write(&cfg, "not-toml.json", "{}");

        let found = discover(tmp.path()).expect("discovers");
        assert_eq!(found.len(), 1, "found: {found:?}");
        assert_eq!(found[0].port, 43971);
    }

    /// A config that does not parse is skipped, not fatal.
    ///
    /// A half-written file in the config directory must not stop an operator
    /// using a system that is fine.
    #[test]
    fn an_unparseable_config_is_skipped() {
        let tmp = tempfile::tempdir().expect("tmp");
        let cfg = tmp.path().join("config");
        std::fs::create_dir_all(&cfg).expect("mkdir");
        write(&cfg, "broken.toml", "this is not [ valid toml");
        write(&cfg, "ferrosa-memory.toml", &memory_config(43971));

        let found = discover(tmp.path()).expect("discovers");
        assert_eq!(found.len(), 1);
    }

    /// A missing root is an empty host, not an error.
    #[test]
    fn a_missing_config_directory_is_empty_not_fatal() {
        let tmp = tempfile::tempdir().expect("tmp");
        let found = discover(&tmp.path().join("nope")).expect("no error");
        assert!(found.is_empty());
    }

    #[test]
    fn a_port_is_read_from_the_server_table() {
        assert_eq!(
            http_port_from_toml("[server]\nhttp_port = 43971\n"),
            Some(43971)
        );
        assert_eq!(http_port_from_toml("[cluster]\nhttp_port = 43971\n"), None);
        assert_eq!(http_port_from_toml("[server]\nbind_addr = \"x\"\n"), None);
        // Out of u16 range must not silently truncate.
        assert_eq!(http_port_from_toml("[server]\nhttp_port = 99999\n"), None);
    }
}
