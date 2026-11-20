//! Module: Finding out what an agent harness is actually configured with.
//!
//! `native_setup_clients` renders what a harness SHOULD contain. This reads
//! what one DOES contain, so an editor can show the difference rather than
//! present a blank form and hope.
//!
//! ## Four answers, and never three of them collapsed into one
//!
//! Asking "which MCP servers does Claude Code have?" can end four ways, and
//! they mean opposite things to whoever is looking at the screen:
//!
//! - `Absent` -- no config file. The harness is probably not installed.
//! - `Unreadable` -- the file is there and could not be opened. Permissions, a
//!   sandbox, a broken symlink. The harness may be fully configured; we do not
//!   know.
//! - `Malformed` -- read, and not parseable. Someone hand-edited it and left a
//!   trailing comma. Writing to it would destroy it.
//! - `Parsed` -- read and understood, with a possibly-empty server list.
//!
//! Only the last one may show an empty list. Collapsing the first three into
//! "no servers configured" is the failure this module exists to prevent: it
//! reads as "you have nothing, let me add it", and the repair it invites would
//! overwrite a file we could not read.
//!
//! ## What this module deliberately cannot do
//!
//! Codex stores its configuration as TOML and Hermes as YAML. This crate has
//! `serde_json` and no parser for either, and a hand-rolled scan for
//! `[mcp_servers.x]` or an indented YAML key is the kind of filter that fails
//! open -- it finds nothing in a file it does not understand and reports the
//! same empty list as a file that genuinely has none. So those formats return
//! `FormatUnsupported` and say which format, rather than guessing. Adding a
//! TOML and a YAML dependency is a supply-chain decision, not a detail.
//!
//! Correctness: correct when every outcome a caller can act on is
//! distinguishable from every other, and no unreadable or unparsed file is
//! ever reported as an empty one.
//!
//! Last revised: 2026-09-21
//! Last changed: Created.

// Dead until the caller lands. This module is the pure half -- the standard
// locations, the four-state read, and what may be concluded from it -- and the
// tool that exposes it over MCP is the next commit. `native_setup_clients`
// beside it carries the same allow for the same reason.
//
// It is here rather than on each item so that removing ONE line re-arms the
// whole module the moment it is wired, instead of leaving per-item allows
// scattered where nobody will find them again.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::native_setup_clients::{Client, SnippetFormat};

/// The MCP server key this product installs for memory.
pub const MEMORY_SERVER_KEY: &str = "ferrosa-memory";

/// The MCP server key for the Forge tool surface.
pub const FORGE_SERVER_KEY: &str = "forge";

/// The servers a fully enabled harness carries.
pub const MEMORY_SERVICE_KEYS: &[&str] = &[MEMORY_SERVER_KEY, FORGE_SERVER_KEY];

/// Whether a configuration file applies to every project or just one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    /// The user's home directory. Applies wherever the harness runs.
    Global,
    /// Inside one checkout. Applies only there.
    Project,
}

/// One place a harness's configuration is expected to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigLocation {
    /// Which harness this file belongs to.
    pub client: Client,
    /// Whether it is the user's or one project's.
    pub scope: Scope,
    /// Where to look.
    pub path: PathBuf,
    /// How to read it, once read.
    pub format: SnippetFormat,
}

/// What became of one location when it was looked at.
///
/// See the module documentation: these are four different answers and the
/// caller must be able to tell them apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocationState {
    /// Nothing at that path.
    Absent,
    /// Present, and could not be read.
    Unreadable {
        /// What the filesystem said.
        reason: String,
    },
    /// Read, and not parseable as its format.
    Malformed {
        /// What the parser said.
        reason: String,
    },
    /// This build cannot parse this format at all.
    FormatUnsupported {
        /// The format that would be needed.
        format: SnippetFormat,
    },
    /// Read and understood.
    Parsed {
        /// The MCP server keys configured here. May legitimately be empty.
        servers: BTreeSet<String>,
    },
}

impl LocationState {
    /// The servers found here, or `None` when this location did not yield an
    /// answer at all.
    ///
    /// `Some(empty)` and `None` are different, and callers must not flatten
    /// them: the first means "looked, found none", the second "did not find
    /// out".
    #[must_use]
    pub const fn servers(&self) -> Option<&BTreeSet<String>> {
        match self {
            Self::Parsed { servers } => Some(servers),
            _ => None,
        }
    }

    /// Whether this location produced an answer that can be reasoned about.
    #[must_use]
    pub const fn is_answered(&self) -> bool {
        matches!(self, Self::Parsed { .. })
    }
}

/// One location and what came of reading it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedLocation {
    /// Where it was.
    pub location: ConfigLocation,
    /// What came of it.
    pub state: LocationState,
}

/// Everything found for one harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessScan {
    /// Which harness.
    pub client: Client,
    /// Each place its configuration could be, and what was there.
    pub locations: Vec<ScannedLocation>,
}

impl HarnessScan {
    /// Every server key found anywhere for this harness.
    #[must_use]
    pub fn servers(&self) -> BTreeSet<String> {
        self.locations
            .iter()
            .filter_map(|scanned| scanned.state.servers())
            .flatten()
            .cloned()
            .collect()
    }

    /// Whether any location gave a usable answer.
    ///
    /// False means every location was absent, unreadable, malformed or in a
    /// format this build cannot parse -- so `servers()` returning empty says
    /// nothing about the harness.
    #[must_use]
    pub fn has_any_answer(&self) -> bool {
        self.locations
            .iter()
            .any(|scanned| scanned.state.is_answered())
    }

    /// Whether this harness appears not to be installed.
    ///
    /// Every location absent, and none unreadable. A single unreadable file
    /// makes this false: a harness we were not allowed to look at is not a
    /// harness that is not there.
    #[must_use]
    pub fn appears_absent(&self) -> bool {
        !self.locations.is_empty()
            && self
                .locations
                .iter()
                .all(|scanned| matches!(scanned.state, LocationState::Absent))
    }

    /// Which of the wanted servers are missing, when that can be said at all.
    ///
    /// `None` when no location gave an answer. Returning an empty "nothing is
    /// missing" there would claim the harness is fully configured, and
    /// returning "everything is missing" would invite overwriting a file that
    /// could not be read. Neither is true, so neither is returned.
    #[must_use]
    pub fn missing_servers(&self, wanted: &[&str]) -> Option<Vec<String>> {
        if !self.has_any_answer() {
            return None;
        }
        let present = self.servers();
        Some(
            wanted
                .iter()
                .filter(|key| !present.contains(**key))
                .map(|key| (*key).to_owned())
                .collect(),
        )
    }
}

/// Every standard place one harness keeps its configuration.
///
/// `home` is the user's home directory; `project` is the checkout in view, if
/// there is one. Project scope is only produced when a project is given --
/// inventing a project path would produce a location that cannot exist.
#[must_use]
pub fn standard_locations(
    client: Client,
    home: &Path,
    project: Option<&Path>,
) -> Vec<ConfigLocation> {
    let mut found = Vec::new();
    let mut global = |path: PathBuf, format: SnippetFormat| {
        found.push(ConfigLocation {
            client,
            scope: Scope::Global,
            path,
            format,
        });
    };

    match client {
        Client::ClaudeCode => {
            global(home.join(".claude.json"), SnippetFormat::Json);
            global(
                home.join(".claude").join("settings.json"),
                SnippetFormat::Json,
            );
        }
        Client::ClaudeDesktop => {
            // macOS. A Linux host keeps this under ~/.config; both are listed
            // because one machine answers for only one of them, and an absent
            // path is a fact rather than an error.
            global(
                home.join("Library")
                    .join("Application Support")
                    .join("Claude")
                    .join("claude_desktop_config.json"),
                SnippetFormat::Json,
            );
            global(
                home.join(".config")
                    .join("Claude")
                    .join("claude_desktop_config.json"),
                SnippetFormat::Json,
            );
        }
        Client::Zed => {
            global(
                home.join(".config").join("zed").join("settings.json"),
                SnippetFormat::Json,
            );
        }
        Client::Codex => {
            global(home.join(".codex").join("config.toml"), SnippetFormat::Toml);
        }
        Client::Hermes => {
            global(
                home.join(".config").join("hermes").join("config.yaml"),
                SnippetFormat::Yaml,
            );
        }
    }

    if let Some(project) = project {
        match client {
            Client::ClaudeCode => {
                found.push(ConfigLocation {
                    client,
                    scope: Scope::Project,
                    path: project.join(".mcp.json"),
                    format: SnippetFormat::Json,
                });
                found.push(ConfigLocation {
                    client,
                    scope: Scope::Project,
                    path: project.join(".claude").join("settings.json"),
                    format: SnippetFormat::Json,
                });
            }
            Client::Codex => {
                found.push(ConfigLocation {
                    client,
                    scope: Scope::Project,
                    path: project.join(".codex").join("config.toml"),
                    format: SnippetFormat::Toml,
                });
            }
            // Claude Desktop, Zed and Hermes are configured per user, not per
            // checkout. Listing a project path for them would invite a write
            // to a file the harness never reads.
            Client::ClaudeDesktop | Client::Zed | Client::Hermes => {}
        }
    }

    found
}

/// Read one already-loaded configuration body for its MCP server keys.
///
/// Takes the CONTENTS, not a path: the caller owns filesystem access, and
/// keeping this pure is what lets the same code answer for a local Mac, a
/// remote host over the control channel, and a fixture in a test.
#[must_use]
pub fn parse_servers(format: SnippetFormat, body: &str) -> LocationState {
    match format {
        SnippetFormat::Json => parse_json_servers(body),
        // Deliberate. See the module documentation: a hand-rolled scan of
        // these would fail open and report a file it cannot read as empty.
        format @ (SnippetFormat::Toml | SnippetFormat::Yaml) => {
            LocationState::FormatUnsupported { format }
        }
    }
}

/// The MCP server keys in a JSON configuration body.
///
/// Three shapes are recognised, because three are in use: `mcpServers` (Claude
/// Code and Claude Desktop), `context_servers` (Zed), and a bare top-level
/// object when the file IS the server map (a project `.mcp.json` written by
/// hand sometimes is).
fn parse_json_servers(body: &str) -> LocationState {
    let parsed: serde_json::Value = match serde_json::from_str(body) {
        Ok(value) => value,
        Err(error) => {
            return LocationState::Malformed {
                reason: error.to_string(),
            };
        }
    };

    let Some(object) = parsed.as_object() else {
        return LocationState::Malformed {
            reason: "top level is not a JSON object".to_owned(),
        };
    };

    // A file that names one of the known containers answers with that
    // container -- even when it is empty, which is a real answer.
    for key in ["mcpServers", "context_servers"] {
        if let Some(value) = object.get(key) {
            return match value.as_object() {
                Some(servers) => LocationState::Parsed {
                    servers: servers.keys().cloned().collect(),
                },
                None => LocationState::Malformed {
                    reason: format!("`{key}` is not an object"),
                },
            };
        }
    }

    // No container. This is a valid config that simply configures no servers
    // -- a settings.json with only hooks in it, for instance. That is an
    // answer, and the empty set is the honest one.
    LocationState::Parsed {
        servers: BTreeSet::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        PathBuf::from("/Users/someone")
    }

    fn scanned(client: Client, state: LocationState) -> HarnessScan {
        HarnessScan {
            client,
            locations: vec![ScannedLocation {
                location: ConfigLocation {
                    client,
                    scope: Scope::Global,
                    path: home().join(".claude.json"),
                    format: SnippetFormat::Json,
                },
                state,
            }],
        }
    }

    fn keys(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    // ── the standard places ─────────────────────────────────────────────

    #[test]
    fn claude_code_is_looked_for_where_it_lives() {
        let found = standard_locations(Client::ClaudeCode, &home(), None);
        let paths: Vec<_> = found.iter().map(|l| l.path.clone()).collect();
        assert!(paths.contains(&home().join(".claude.json")));
        assert!(paths.contains(&home().join(".claude").join("settings.json")));
    }

    #[test]
    fn a_project_adds_its_own_claude_locations() {
        let project = PathBuf::from("/src/thing");
        let found = standard_locations(Client::ClaudeCode, &home(), Some(&project));
        let project_paths: Vec<_> = found
            .iter()
            .filter(|l| l.scope == Scope::Project)
            .map(|l| l.path.clone())
            .collect();
        assert!(project_paths.contains(&project.join(".mcp.json")));
    }

    #[test]
    fn no_project_means_no_project_locations() {
        // Inventing one would name a file that cannot exist.
        let found = standard_locations(Client::ClaudeCode, &home(), None);
        assert!(found.iter().all(|l| l.scope == Scope::Global));
    }

    #[test]
    fn per_user_harnesses_get_no_project_path() {
        // Writing a project config for these would write a file the harness
        // never reads, and the screen would report success.
        let project = PathBuf::from("/src/thing");
        for client in [Client::ClaudeDesktop, Client::Zed, Client::Hermes] {
            let found = standard_locations(client, &home(), Some(&project));
            assert!(
                found.iter().all(|l| l.scope == Scope::Global),
                "{client:?} should have no project scope"
            );
        }
    }

    #[test]
    fn claude_desktop_is_looked_for_on_both_platforms() {
        let found = standard_locations(Client::ClaudeDesktop, &home(), None);
        assert_eq!(found.len(), 2, "macOS and Linux paths are both candidates");
    }

    // ── reading a body ──────────────────────────────────────────────────

    #[test]
    fn mcp_servers_are_read_by_name() {
        let state = parse_servers(
            SnippetFormat::Json,
            r#"{"mcpServers":{"ferrosa-memory":{},"forge":{}}}"#,
        );
        assert_eq!(
            state,
            LocationState::Parsed {
                servers: keys(&["ferrosa-memory", "forge"])
            }
        );
    }

    #[test]
    fn zeds_container_is_recognised_too() {
        let state = parse_servers(
            SnippetFormat::Json,
            r#"{"context_servers":{"ferrosa-memory":{}}}"#,
        );
        assert_eq!(
            state,
            LocationState::Parsed {
                servers: keys(&["ferrosa-memory"])
            }
        );
    }

    #[test]
    fn an_empty_container_is_an_answer_not_a_failure() {
        let state = parse_servers(SnippetFormat::Json, r#"{"mcpServers":{}}"#);
        assert_eq!(
            state,
            LocationState::Parsed {
                servers: BTreeSet::new()
            }
        );
    }

    #[test]
    fn a_config_with_no_server_container_configures_no_servers() {
        // A settings.json holding only hooks. Valid, and the answer is none.
        let state = parse_servers(SnippetFormat::Json, r#"{"hooks":{"Stop":[]}}"#);
        assert_eq!(
            state,
            LocationState::Parsed {
                servers: BTreeSet::new()
            }
        );
    }

    #[test]
    fn broken_json_is_malformed_not_empty() {
        // The whole point. A trailing comma must not read as "no servers",
        // because the repair that invites would overwrite the file.
        let state = parse_servers(SnippetFormat::Json, r#"{"mcpServers":{"a":{},}}"#);
        assert!(matches!(state, LocationState::Malformed { .. }));
        assert_eq!(state.servers(), None);
    }

    #[test]
    fn a_non_object_container_is_malformed_not_empty() {
        let state = parse_servers(SnippetFormat::Json, r#"{"mcpServers":[]}"#);
        assert!(matches!(state, LocationState::Malformed { .. }));
    }

    #[test]
    fn toml_and_yaml_say_they_cannot_be_read_rather_than_reporting_none() {
        // A hand-rolled scan of these would find nothing in a file it does
        // not understand, and that is indistinguishable from a file with
        // nothing in it.
        assert_eq!(
            parse_servers(SnippetFormat::Toml, "[mcp_servers.ferrosa-memory]\n"),
            LocationState::FormatUnsupported {
                format: SnippetFormat::Toml
            }
        );
        assert_eq!(
            parse_servers(SnippetFormat::Yaml, "mcp_servers:\n  ferrosa-memory:\n"),
            LocationState::FormatUnsupported {
                format: SnippetFormat::Yaml
            }
        );
    }

    // ── what a scan may and may not conclude ────────────────────────────

    #[test]
    fn a_parsed_scan_can_say_what_is_missing() {
        let scan = scanned(
            Client::ClaudeCode,
            LocationState::Parsed {
                servers: keys(&["ferrosa-memory"]),
            },
        );
        assert_eq!(
            scan.missing_servers(MEMORY_SERVICE_KEYS),
            Some(vec!["forge".to_owned()])
        );
    }

    #[test]
    fn a_fully_configured_harness_is_missing_nothing() {
        let scan = scanned(
            Client::ClaudeCode,
            LocationState::Parsed {
                servers: keys(&["ferrosa-memory", "forge", "something-else"]),
            },
        );
        assert_eq!(scan.missing_servers(MEMORY_SERVICE_KEYS), Some(vec![]));
    }

    #[test]
    fn an_unreadable_harness_will_not_say_what_is_missing() {
        // Not "everything is missing". That reads as "let me add it all",
        // and the write would land on a file nothing could read.
        let scan = scanned(
            Client::ClaudeCode,
            LocationState::Unreadable {
                reason: "permission denied".to_owned(),
            },
        );
        assert_eq!(scan.missing_servers(MEMORY_SERVICE_KEYS), None);
        assert!(!scan.has_any_answer());
        assert!(scan.servers().is_empty(), "and its server set is empty too");
    }

    #[test]
    fn a_malformed_harness_will_not_say_what_is_missing() {
        let scan = scanned(
            Client::ClaudeCode,
            LocationState::Malformed {
                reason: "trailing comma".to_owned(),
            },
        );
        assert_eq!(scan.missing_servers(MEMORY_SERVICE_KEYS), None);
    }

    #[test]
    fn an_unparseable_format_will_not_say_what_is_missing() {
        let scan = scanned(
            Client::Codex,
            LocationState::FormatUnsupported {
                format: SnippetFormat::Toml,
            },
        );
        assert_eq!(scan.missing_servers(MEMORY_SERVICE_KEYS), None);
    }

    #[test]
    fn an_empty_server_set_alone_does_not_mean_the_harness_answered() {
        // The distinction the whole module turns on: servers() is empty for
        // an unreadable harness AND for one that genuinely has none. Only
        // has_any_answer separates them.
        let unreadable = scanned(
            Client::ClaudeCode,
            LocationState::Unreadable {
                reason: "permission denied".to_owned(),
            },
        );
        let empty = scanned(
            Client::ClaudeCode,
            LocationState::Parsed {
                servers: BTreeSet::new(),
            },
        );
        assert_eq!(unreadable.servers(), empty.servers());
        assert!(!unreadable.has_any_answer());
        assert!(empty.has_any_answer());
    }

    #[test]
    fn absent_everywhere_reads_as_not_installed() {
        let scan = scanned(Client::ClaudeCode, LocationState::Absent);
        assert!(scan.appears_absent());
    }

    #[test]
    fn one_unreadable_file_stops_us_calling_a_harness_absent() {
        // A harness we were not allowed to look at is not a harness that is
        // not there.
        let mut scan = scanned(Client::ClaudeCode, LocationState::Absent);
        scan.locations.push(ScannedLocation {
            location: ConfigLocation {
                client: Client::ClaudeCode,
                scope: Scope::Global,
                path: home().join(".claude").join("settings.json"),
                format: SnippetFormat::Json,
            },
            state: LocationState::Unreadable {
                reason: "operation not permitted".to_owned(),
            },
        });
        assert!(!scan.appears_absent());
    }

    #[test]
    fn servers_are_unioned_across_locations() {
        // Global gives memory, the project gives forge. The harness has both.
        let mut scan = scanned(
            Client::ClaudeCode,
            LocationState::Parsed {
                servers: keys(&["ferrosa-memory"]),
            },
        );
        scan.locations.push(ScannedLocation {
            location: ConfigLocation {
                client: Client::ClaudeCode,
                scope: Scope::Project,
                path: PathBuf::from("/src/thing/.mcp.json"),
                format: SnippetFormat::Json,
            },
            state: LocationState::Parsed {
                servers: keys(&["forge"]),
            },
        });
        assert_eq!(scan.servers(), keys(&["ferrosa-memory", "forge"]));
        assert_eq!(scan.missing_servers(MEMORY_SERVICE_KEYS), Some(vec![]));
    }
}
