//! Which memory systems this host actually runs, and how we know.
//!
//! ## The fault this exists for
//!
//! `doctor` used to read the auth posture from ONE guessed path,
//! `<install root>/config/ferrosa.toml`. On a host that runs three nodes from
//! their own launchd jobs -- each with `FERROSA_CONFIG` pointing at its own file
//! -- that file does not exist, so doctor printed "could not read a `[cql]` auth
//! posture" and then ran its live checks against the first contact point it
//! found. The diagnosis was about a system that host does not run.
//!
//! A host is not one system. It is whatever the operator's own launchd jobs,
//! environment and process table say it is, and the plain one-system install is
//! a special case of that rather than the only case.
//!
//! ## Where systems come from, in priority order
//!
//! 1. **explicit** -- `--config`, then `FERROSA_MEMORY_CONFIG`.
//! 2. **install layout** -- `~/.ferrosa/config/ferrosa-memory*.toml`. The glob
//!    matters: a host may carry `ferrosa-memory.toml`, `-http.toml` and
//!    `-stdio.toml`, and looking at only the first is how the other two become
//!    invisible.
//! 3. **launchd** -- `~/Library/LaunchAgents/com.ferrosa*.plist` whose
//!    `EnvironmentVariables` name `FERROSA_MEMORY_CONFIG` or `FERROSA_CONFIG`.
//!    The plist is what the machine actually runs, so it outranks a process
//!    listing that may have been started by hand.
//! 4. **processes** -- `ps -Ao pid,command` lines naming a `.toml`.
//!
//! Deduplication is by RESOLVED path: two sources naming the same file are one
//! system, and the sources are kept so the report can say how it was found
//! twice. A job that names only `FERROSA_CONFIG` is a node, not a memory
//! server; it is kept as a node-only system unless a memory system already
//! carries that same node config, and then it is the same system.
//!
//! ## Read-only
//!
//! Nothing here writes, creates or touches a file. Tests pass fixture plists
//! through [`ScanInputs`] and a literal `ps` listing, so the real launchd
//! directory is never involved.
//!
//! Correctness: Correct when every source that names a config yields one entry
//! per resolved path, the priority order decides which entry survives a
//! duplicate, and a source that cannot be read yields nothing rather than a
//! guessed path.
//! Last revised: 2026-10-22
//! Last changed: A memory system's node configs follow its contact points, not the
//! `ferrosa.toml` beside it; plists with integers are read; only Ferrosa processes
//! count as evidence.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// How a system was found. Ordered by priority where it is compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FoundBy {
    /// `--config`, or `FERROSA_MEMORY_CONFIG` in this process's environment.
    Flag,
    /// A file the installer writes: `~/.ferrosa/config/ferrosa-memory*.toml`.
    InstallLayout,
    /// A launchd job's `EnvironmentVariables`.
    Launchd,
    /// A running process whose command line names a `.toml`.
    Process,
}

impl FoundBy {
    /// The words an operator sees.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Flag => "--config / FERROSA_MEMORY_CONFIG",
            Self::InstallLayout => "install layout",
            Self::Launchd => "launchd",
            Self::Process => "running process",
        }
    }
}

/// One memory system as this host describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSystem {
    /// Its memory config, when a source named one.
    ///
    /// `None` for a launchd job that only names `FERROSA_CONFIG`: that job is a
    /// node, and saying so is more useful than inventing a memory config for it.
    pub memory_config: Option<PathBuf>,
    /// The node config this system's database reads, when known: the node
    /// serving its first contact point.
    pub node_config: Option<PathBuf>,
    /// The other nodes its contact points name, in contact-point order. Empty
    /// for a single node.
    pub peer_node_configs: Vec<PathBuf>,
    /// The launchd label, e.g. `com.ferrosa.memory`.
    pub launchd_label: Option<String>,
    /// The plist that named it, when a plist did.
    pub plist: Option<PathBuf>,
    /// Every way it was found, priority order, first one is authoritative.
    pub sources: Vec<FoundBy>,
}

impl DiscoveredSystem {
    /// The first (highest-priority) way it was found.
    #[must_use]
    pub fn found_by(&self) -> FoundBy {
        self.sources.first().copied().unwrap_or(FoundBy::Process)
    }

    /// What to call it on screen.
    ///
    /// The launchd label when there is one, because that is the name the
    /// operator's own `launchctl list` shows; otherwise the memory config's
    /// directory and file name, which is what they can find on disk.
    #[must_use]
    pub fn label(&self) -> String {
        if let Some(label) = &self.launchd_label {
            return label.clone();
        }
        match (&self.memory_config, &self.node_config) {
            (Some(path), _) => path.file_name().map_or_else(
                || path.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            ),
            (None, Some(path)) => format!("node {}", path.display()),
            (None, None) => "(unnamed system)".to_owned(),
        }
    }

    /// Every node config this system reads: its own, then its peers'.
    #[must_use]
    pub fn node_configs(&self) -> Vec<&Path> {
        self.node_config
            .iter()
            .chain(&self.peer_node_configs)
            .map(PathBuf::as_path)
            .collect()
    }

    /// Whether this entry describes a memory server rather than only a node.
    #[must_use]
    pub const fn serves_memory(&self) -> bool {
        self.memory_config.is_some()
    }
}

/// Everything the scan reads, passed in so a fixture can stand in for a host.
#[derive(Debug, Clone)]
pub struct ScanInputs {
    /// The home directory the install layout and plists live under.
    pub home: PathBuf,
    /// `--config`: a memory config named on the command line.
    pub explicit: Option<PathBuf>,
    /// This process's `FERROSA_MEMORY_CONFIG` and `FERROSA_CONFIG`, if set.
    pub env_memory_config: Option<PathBuf>,
    /// Where launchd jobs are read from; `None` disables plist discovery.
    pub launch_agents: Option<PathBuf>,
    /// The whole `ps -Ao pid,command` listing, verbatim.
    pub processes: String,
}

impl ScanInputs {
    /// The inputs a host scan reads from the real machine.
    #[must_use]
    pub fn host(home: &Path) -> Self {
        let env_path = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| !path.as_os_str().is_empty())
        };
        Self {
            home: home.to_path_buf(),
            explicit: None,
            env_memory_config: env_path("FERROSA_MEMORY_CONFIG"),
            launch_agents: Some(home.join("Library").join("LaunchAgents")),
            processes: ps_listing(),
        }
    }

    /// Inputs with every OS probe switched off: fixtures only.
    #[must_use]
    pub fn fixture(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
            explicit: None,
            env_memory_config: None,
            launch_agents: None,
            processes: String::new(),
        }
    }
}

/// `ps -Ao pid,command`, or empty when the command cannot run.
fn ps_listing() -> String {
    std::process::Command::new("ps")
        .args(["-Ao", "pid,command"])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default()
}

/// Enumerate this host's memory systems.
#[must_use]
pub fn discover(inputs: &ScanInputs) -> Vec<DiscoveredSystem> {
    let mut found: Vec<DiscoveredSystem> = Vec::new();

    // 1. explicit --config, then the environment.
    for (path, source) in [
        (inputs.explicit.clone(), FoundBy::Flag),
        (inputs.env_memory_config.clone(), FoundBy::Flag),
    ] {
        let Some(path) = path else { continue };
        found.push(DiscoveredSystem {
            memory_config: Some(path.clone()),
            node_config: node_config_for(&path),
            peer_node_configs: Vec::new(),
            launchd_label: None,
            plist: None,
            sources: vec![source],
        });
    }

    // 2. the install layout, including the -http and -stdio variants.
    for path in install_configs(&inputs.home) {
        found.push(DiscoveredSystem {
            memory_config: Some(path.clone()),
            node_config: node_config_for(&path),
            peer_node_configs: Vec::new(),
            launchd_label: None,
            plist: None,
            sources: vec![FoundBy::InstallLayout],
        });
    }

    // 3. launchd jobs: what the machine actually runs.
    if let Some(dir) = &inputs.launch_agents {
        for job in launchd_jobs(dir) {
            if job.memory_config.is_none() && job.node_config.is_none() {
                continue;
            }
            let memory_config = job.memory_config.clone();
            let node_config = job
                .node_config
                .clone()
                .or_else(|| memory_config.as_deref().and_then(node_config_for));
            found.push(DiscoveredSystem {
                memory_config,
                node_config,
                peer_node_configs: Vec::new(),
                launchd_label: job.label,
                plist: Some(job.plist),
                sources: vec![FoundBy::Launchd],
            });
        }
    }

    // 4. processes: a config named on a command line.
    for path in process_configs(&inputs.processes) {
        if is_memory_config(&path) {
            found.push(DiscoveredSystem {
                memory_config: Some(path.clone()),
                node_config: node_config_for(&path),
                peer_node_configs: Vec::new(),
                launchd_label: None,
                plist: None,
                sources: vec![FoundBy::Process],
            });
        } else {
            found.push(DiscoveredSystem {
                memory_config: None,
                node_config: Some(path),
                peer_node_configs: Vec::new(),
                launchd_label: None,
                plist: None,
                sources: vec![FoundBy::Process],
            });
        }
    }

    attach_nodes(&mut found, &inputs.home);
    dedupe(found)
}

/// Collapse duplicates by resolved path, then drop node-only entries a memory
/// system already accounts for.
fn dedupe(found: Vec<DiscoveredSystem>) -> Vec<DiscoveredSystem> {
    // Key: the resolved memory config, or `node:` + resolved node config. The
    // two kinds never collapse into each other -- a node job and the memory job
    // that talks to it are two things on the machine, and doctor reports both.
    let mut order: Vec<String> = Vec::new();
    let mut by_key: BTreeMap<String, DiscoveredSystem> = BTreeMap::new();
    for system in found {
        let key = match (&system.memory_config, &system.node_config) {
            (Some(path), _) => format!("memory:{}", resolve(path)),
            (None, Some(path)) => format!("node:{}", resolve(path)),
            (None, None) => continue,
        };
        match by_key.get_mut(&key) {
            // The first occurrence decides what the entry says; later ones only
            // add the fact that they found it too, and fill in a field the
            // earlier source did not know.
            Some(known) => {
                for source in &system.sources {
                    if !known.sources.contains(source) {
                        known.sources.push(*source);
                        known.sources.sort();
                    }
                }
                if known.launchd_label.is_none() {
                    known.launchd_label.clone_from(&system.launchd_label);
                    known.plist.clone_from(&system.plist);
                }
                if known.node_config.is_none() {
                    known.node_config.clone_from(&system.node_config);
                }
                if known.peer_node_configs.is_empty() {
                    known
                        .peer_node_configs
                        .clone_from(&system.peer_node_configs);
                }
            }
            None => {
                order.push(key.clone());
                by_key.insert(key, system);
            }
        }
    }

    let node_configs_of_memory: Vec<String> = by_key
        .values()
        .filter(|system| system.memory_config.is_some())
        .flat_map(|system| system.node_config.iter().chain(&system.peer_node_configs))
        .map(|path| resolve(path))
        .collect();

    order
        .iter()
        .filter_map(|key| by_key.get(key).cloned())
        .filter(|system| {
            // A node-only entry that a memory system already names is the same
            // stack seen twice: the memory job is the one with the live checks.
            if system.memory_config.is_some() {
                return true;
            }
            match system.node_config.as_deref() {
                Some(path) => !node_configs_of_memory
                    .iter()
                    .any(|seen| *seen == resolve(path)),
                None => true,
            }
        })
        .collect()
}

/// Point each memory system at the node configs its contact points name.
///
/// The `ferrosa.toml` beside a memory config is a guess, and on an adopted
/// host it is the wrong one: the memory server connects to its contact points,
/// and the nodes serving those may each have a config of their own. So the
/// candidates -- every node config a launchd job or process names, and the
/// install layout's own -- are matched by the CQL port they bind. A config that
/// states no CQL port cannot contradict anything and is left as it was; one
/// that states a different port is not this system's node, and with no match
/// the answer is "unknown" rather than that file.
fn attach_nodes(found: &mut [DiscoveredSystem], home: &Path) {
    let mut candidates: Vec<PathBuf> = found
        .iter()
        .filter(|system| system.memory_config.is_none())
        .filter_map(|system| system.node_config.clone())
        .chain(install_node_configs(home))
        .collect();
    let mut seen = Vec::new();
    candidates.retain(|path| {
        let key = resolve(path);
        let fresh = !seen.contains(&key);
        seen.push(key);
        fresh
    });
    for system in found.iter_mut() {
        let Some(memory) = system.memory_config.as_deref() else {
            continue;
        };
        let ports = contact_ports(memory);
        if ports.is_empty() {
            continue;
        }
        let current = system.node_config.clone();
        let mut matched: Vec<PathBuf> = Vec::new();
        for port in &ports {
            // The config the system already names wins a tie: it is the one
            // its own job's environment points at.
            let hit = current
                .iter()
                .chain(&candidates)
                .find(|path| cql_port(path) == Some(*port));
            if let Some(path) = hit
                && !matched.iter().any(|known| resolve(known) == resolve(path))
            {
                matched.push(path.clone());
            }
        }
        if matched.is_empty() {
            let contradicts = current
                .as_deref()
                .and_then(cql_port)
                .is_some_and(|port| !ports.contains(&port));
            if contradicts {
                system.node_config = None;
            }
            continue;
        }
        system.node_config = Some(matched.remove(0));
        system.peer_node_configs = matched;
    }
}

/// The local CQL ports a memory config connects to, in contact-point order.
fn contact_ports(memory_config: &Path) -> Vec<u16> {
    std::fs::read_to_string(memory_config)
        .ok()
        .and_then(|body| crate::config::parse_config(&body).ok())
        .map(|config| {
            crate::ports::from_memory_config(&config)
                .into_iter()
                .map(|spec| spec.port)
                .collect()
        })
        .unwrap_or_default()
}

/// The CQL port a node config binds, when it states one.
fn cql_port(node_config: &Path) -> Option<u16> {
    crate::ports::from_node_config(node_config)
        .into_iter()
        .find(|spec| spec.role == crate::ports::PortRole::Cql)
        .map(|spec| spec.port)
}

/// The install layout's node configs: `ferrosa*.toml` that is not a memory
/// config (`ferrosa.toml`, `ferrosa-node1.toml`, ...).
fn install_node_configs(home: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(home.join(".ferrosa").join("config")) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with("ferrosa")
                        && !name.starts_with("ferrosa-memory")
                        && name.ends_with(".toml")
                })
        })
        .collect();
    paths.sort();
    paths
}

/// A path as the filesystem resolves it, so two names for one file are one.
fn resolve(path: &Path) -> String {
    std::fs::canonicalize(path).map_or_else(
        |_| path.display().to_string(),
        |real| real.display().to_string(),
    )
}

/// The install layout's memory configs, in name order.
fn install_configs(home: &Path) -> Vec<PathBuf> {
    let dir = home.join(".ferrosa").join("config");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                return false;
            };
            // The exact prefix the installer writes, so `ferrosa-memory.toml`,
            // `ferrosa-memory-http.toml` and `ferrosa-memory-stdio.toml` all
            // count and `ferrosa.toml` (the node) does not.
            name.starts_with("ferrosa-memory") && name.ends_with(".toml")
        })
        .collect();
    paths.sort();
    paths
}

/// The node config that belongs to a memory config, when one is beside it.
///
/// `ferrosa-memory.toml` -> `ferrosa.toml` in the same directory. Only a real
/// file: a guessed sibling that does not exist would make `doctor` read
/// `Unknown` where the truth is "this install has no node config of its own".
fn node_config_for(memory_config: &Path) -> Option<PathBuf> {
    let dir = memory_config.parent()?;
    let node = dir.join("ferrosa.toml");
    (node.is_file() && node != memory_config).then_some(node)
}

/// One launchd job, reduced to what a memory system needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchdJob {
    /// `Label`, or the file stem when the plist does not state one.
    pub label: Option<String>,
    /// The plist it came from.
    pub plist: PathBuf,
    /// `EnvironmentVariables.FERROSA_MEMORY_CONFIG`.
    pub memory_config: Option<PathBuf>,
    /// `EnvironmentVariables.FERROSA_CONFIG`.
    pub node_config: Option<PathBuf>,
    /// `ProgramArguments`, first element: the binary the job runs.
    pub program: Option<PathBuf>,
}

/// Every `com.ferrosa*.plist` under `dir` that names one of the two configs.
#[must_use]
pub fn launchd_jobs(dir: &Path) -> Vec<LaunchdJob> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("com.ferrosa") && name.ends_with(".plist"))
        })
        .collect();
    paths.sort();
    paths
        .iter()
        .filter_map(|path| {
            let body = std::fs::read_to_string(path).ok()?;
            let job = parse_plist_job(&body, path)?;
            (job.memory_config.is_some() || job.node_config.is_some()).then_some(job)
        })
        .collect()
}

/// Read one plist's body into a job. `None` when it is not a plist dict.
#[must_use]
pub fn parse_plist_job(body: &str, path: &Path) -> Option<LaunchdJob> {
    let root = parse_plist(body)?;
    let label = root
        .get("Label")
        .and_then(Node::as_string)
        .map(str::to_owned)
        .or_else(|| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        });
    let env = root.get("EnvironmentVariables");
    let env_value = |name: &str| {
        env.and_then(|env| env.get(name))
            .and_then(Node::as_string)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let program = root
        .get("ProgramArguments")
        .and_then(Node::as_array)
        .and_then(|args| args.first())
        .and_then(Node::as_string)
        .map(PathBuf::from)
        .or_else(|| {
            root.get("Program")
                .and_then(Node::as_string)
                .map(PathBuf::from)
        });
    Some(LaunchdJob {
        label,
        plist: path.to_path_buf(),
        memory_config: env_value("FERROSA_MEMORY_CONFIG"),
        node_config: env_value("FERROSA_CONFIG"),
        program,
    })
}

/// The `.toml` paths a `ps` listing names, first occurrence per path.
#[must_use]
pub fn process_configs(listing: &str) -> Vec<PathBuf> {
    let mut seen: Vec<PathBuf> = Vec::new();
    for line in listing.lines().skip(1) {
        // The pid is the first field; the rest is the command, which may itself
        // contain spaces, so it is not split on whitespace beyond the pid.
        let Some((_pid, command)) = line.trim_start().split_once(char::is_whitespace) else {
            continue;
        };
        // Only a Ferrosa binary's arguments are evidence. An editor, a language
        // server or `cargo --manifest-path` names a `.toml` too, and reading
        // those reported `Cargo.toml` as a node on the dev Mac.
        if !is_ferrosa_program(command.split_whitespace().next().unwrap_or("")) {
            continue;
        }
        for token in command.split_whitespace() {
            let token = token.trim_matches(|c| c == '"' || c == '\'' || c == ',');
            if !token.ends_with(".toml") {
                continue;
            }
            let path = PathBuf::from(token);
            // Relative names in an argument are the process's own cwd, which we
            // cannot see; only absolute paths are evidence about this host.
            if !path.is_absolute() {
                continue;
            }
            if !seen.contains(&path) {
                seen.push(path);
            }
        }
    }
    seen
}

/// Whether a command line's program is one of Ferrosa's binaries
/// (`ferrosa`, `ferrosa-v2026.10.15.0623`, `ferrosa-memory-mcp`, ...).
fn is_ferrosa_program(program: &str) -> bool {
    Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("ferrosa"))
}

/// Whether a path named by a process is a memory config rather than a node's.
///
/// The file name is the first evidence; a `<install>/config/ferrosa.toml` is a
/// node, and `ferrosa-memory*.toml` is memory. Anything else is decided by
/// whether the file carries a `[ferrosa]` table, which only the memory config
/// has.
#[must_use]
pub fn is_memory_config(path: &Path) -> bool {
    let named_memory = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("ferrosa-memory"));
    if named_memory {
        return true;
    }
    std::fs::read_to_string(path)
        .map(|body| body.lines().any(|line| line.trim() == "[ferrosa]"))
        .unwrap_or(false)
}

// ─── A minimal plist reader ─────────────────────────────────────────────────
//
// launchd plists are XML property lists. Rather than pull a dependency for two
// keys, this reads the subset a plist may use: nested dicts, arrays, strings and
// the self-closing scalars. A job whose plist this cannot read yields no system,
// which is the honest outcome: guessing at a config path is how doctor ended up
// diagnosing a system the host does not run.

/// One value in a property list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    /// A `<dict>`: its keys in document order, so `EnvironmentVariables` can be
    /// found without a map allocation per level.
    Dict(Vec<(String, Node)>),
    /// An `<array>`.
    Array(Vec<Node>),
    /// A `<string>`, unescaped.
    String(String),
    /// A scalar this reader does not interpret (`<true/>`, `<integer>`).
    Scalar,
}

impl Node {
    /// A dict entry by key. The reader keeps document order rather than
    /// building a map, so this is a linear scan over a handful of keys.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Dict(entries) => entries
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value),
            _ => None,
        }
    }

    /// This value as an array.
    #[must_use]
    pub fn as_array(&self) -> Option<&[Node]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    /// This value as a string.
    #[must_use]
    pub fn as_string(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }
}

/// Parse a plist document into its root value.
#[must_use]
pub fn parse_plist(body: &str) -> Option<Node> {
    let mut reader = Reader {
        bytes: body.as_bytes(),
        at: 0,
    };
    reader.skip_misc();
    if reader.consume("<plist") {
        reader.skip_tag_tail();
    }
    reader.value()
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    /// Step over whitespace and the declarations that may precede the root:
    /// the XML declaration, comments and the doctype.
    fn skip_misc(&mut self) {
        loop {
            self.skip_space();
            let Some(rest) = self.bytes.get(self.at..) else {
                return;
            };
            let consumed = if rest.starts_with(b"<?") {
                find(rest, b"?>").map(|end| end + 2)
            } else if rest.starts_with(b"<!--") {
                find(rest, b"-->").map(|end| end + 3)
            } else if rest.starts_with(b"<!DOCTYPE") {
                // A doctype may carry an internal subset `[ ... ]`; the first
                // `>` inside it does not end the declaration.
                find(rest, b"[")
                    .and_then(|open| find(&rest[open..], b"]>").map(|end| open + end + 2))
                    .or_else(|| find(rest, b">").map(|end| end + 1))
            } else {
                None
            };
            match consumed {
                Some(advance) => self.at += advance,
                None => return,
            }
        }
    }

    /// Consume `marker` when it is next, having stepped over whitespace.
    fn consume(&mut self, marker: &str) -> bool {
        self.skip_space();
        let rest = &self.bytes[self.at..];
        if rest.starts_with(marker.as_bytes()) {
            self.at += marker.len();
            return true;
        }
        false
    }

    fn skip_space(&mut self) {
        while self
            .bytes
            .get(self.at)
            .is_some_and(|byte| byte.is_ascii_whitespace())
        {
            self.at += 1;
        }
    }

    /// Consume the `>` that ends the tag just started, ignoring attributes.
    fn skip_tag_tail(&mut self) {
        while let Some(byte) = self.bytes.get(self.at) {
            self.at += 1;
            if *byte == b'>' {
                return;
            }
        }
    }

    fn value(&mut self) -> Option<Node> {
        self.skip_misc();
        if self.consume("<dict") {
            self.skip_tag_tail();
            let mut entries = Vec::new();
            loop {
                self.skip_misc();
                if self.consume("</dict>") {
                    return Some(Node::Dict(entries));
                }
                // A key, then its value.
                if !self.consume("<key>") {
                    return None;
                }
                let key = self.text_until("</key>")?;
                let value = self.value()?;
                entries.push((key, value));
            }
        }
        if self.consume("<array") {
            self.skip_tag_tail();
            let mut items = Vec::new();
            loop {
                self.skip_misc();
                if self.consume("</array>") {
                    return Some(Node::Array(items));
                }
                items.push(self.value()?);
            }
        }
        if self.consume("<string>") {
            return Some(Node::String(self.text_until("</string>")?));
        }
        if self.consume("<") {
            // `<true/>`, `<integer>4</integer>` and friends: a scalar whose
            // value this reader does not interpret. A self-closing tag ends at
            // its `>`; any other runs to its closing tag, which has to be
            // stepped over too -- stopping at the opening `>` left `4</integer>`
            // as the next "key", so every plist with an integer read as nothing.
            let name = self.tag_name();
            self.skip_tag_tail();
            if self.bytes.get(self.at.saturating_sub(2)) != Some(&b'/') {
                self.text_until(&format!("</{name}>"))?;
            }
            return Some(Node::Scalar);
        }
        None
    }

    /// The element name at the cursor, which sits just past a `<`.
    fn tag_name(&self) -> String {
        let rest = &self.bytes[self.at..];
        let end = rest
            .iter()
            .position(|byte| byte.is_ascii_whitespace() || *byte == b'/' || *byte == b'>')
            .unwrap_or(rest.len());
        String::from_utf8_lossy(&rest[..end]).into_owned()
    }

    /// Everything up to `end`, with the XML entities a path could carry.
    fn text_until(&mut self, end: &str) -> Option<String> {
        let rest = &self.bytes[self.at..];
        let offset = find(rest, end.as_bytes())?;
        let text = String::from_utf8_lossy(&rest[..offset]).into_owned();
        self.at += offset + end.len();
        Some(unescape(&text))
    }
}

/// The first offset of `needle` in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (0..=haystack.len() - needle.len()).find(|start| haystack[*start..].starts_with(needle))
}

/// The five XML entities a plist string may carry.
fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plist(label: &str, env: &[(&str, &str)], program: &str) -> String {
        let mut body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{label}</string>
    <key>ProgramArguments</key>
    <array><string>{program}</string><string>--serve</string></array>
    <key>EnvironmentVariables</key>
    <dict>
"#
        );
        for (key, value) in env {
            body.push_str(&format!(
                "        <key>{key}</key><string>{value}</string>\n"
            ));
        }
        body.push_str("    </dict>\n    <key>RunAtLoad</key><true/>\n</dict>\n</plist>\n");
        body
    }

    struct Fleet {
        home: tempfile::TempDir,
        agents: tempfile::TempDir,
    }

    impl Fleet {
        fn new() -> Self {
            let home = tempfile::tempdir().expect("home");
            let agents = tempfile::tempdir().expect("agents");
            std::fs::create_dir_all(home.path().join(".ferrosa").join("config"))
                .expect("config dir");
            Self { home, agents }
        }

        fn write(&self, dir: &Path, name: &str, body: &str) -> PathBuf {
            let path = dir.join(name);
            std::fs::write(&path, body).expect("fixture file");
            path
        }

        fn memory_config(&self, name: &str, port: u16) -> PathBuf {
            self.write(
                &self.home.path().join(".ferrosa").join("config"),
                name,
                &format!(
                    "[ferrosa]\ncontact_points = [\"127.0.0.1:{port}\"]\nkeyspace = \"agent_memory\"\nusername = \"ferrosa_user\"\npassword = \"x\"\n"
                ),
            )
        }

        fn inputs(&self) -> ScanInputs {
            ScanInputs {
                home: self.home.path().to_path_buf(),
                explicit: None,
                env_memory_config: None,
                launch_agents: Some(self.agents.path().to_path_buf()),
                processes: String::new(),
            }
        }
    }

    #[test]
    fn one_install_yields_one_system() {
        let fleet = Fleet::new();
        let config = fleet.memory_config("ferrosa-memory.toml", 9042);
        let systems = discover(&fleet.inputs());
        assert_eq!(systems.len(), 1, "{systems:?}");
        assert_eq!(systems[0].memory_config.as_deref(), Some(config.as_path()));
        assert_eq!(systems[0].found_by(), FoundBy::InstallLayout);
        assert!(systems[0].serves_memory());
    }

    #[test]
    fn the_http_and_stdio_variants_are_separate_systems() {
        let fleet = Fleet::new();
        fleet.memory_config("ferrosa-memory.toml", 9042);
        fleet.memory_config("ferrosa-memory-http.toml", 9043);
        fleet.memory_config("ferrosa-memory-stdio.toml", 9044);
        let systems = discover(&fleet.inputs());
        assert_eq!(systems.len(), 3, "{systems:?}");
    }

    #[test]
    fn a_node_config_beside_a_memory_config_is_attached_to_it() {
        let fleet = Fleet::new();
        let memory = fleet.memory_config("ferrosa-memory.toml", 9042);
        fleet.write(
            memory.parent().expect("dir"),
            "ferrosa.toml",
            "[cql]\nauth_enabled = false\n",
        );
        let systems = discover(&fleet.inputs());
        assert_eq!(systems.len(), 1, "the node config is not a second system");
        assert_eq!(
            systems[0].node_config.as_deref().and_then(Path::file_name),
            Some(std::ffi::OsStr::new("ferrosa.toml"))
        );
    }

    #[test]
    fn a_launchd_job_naming_a_memory_config_is_discovered() {
        let fleet = Fleet::new();
        let memory = fleet.memory_config("ferrosa-memory.toml", 9042);
        let node = fleet.write(
            memory.parent().expect("dir"),
            "node-two.toml",
            "[cql]\nauth_enabled = true\n",
        );
        fleet.write(
            fleet.agents.path(),
            "com.ferrosa.memory.plist",
            &plist(
                "com.ferrosa.memory",
                &[
                    (
                        "FERROSA_MEMORY_CONFIG",
                        memory.to_str().expect("utf-8 fixture path"),
                    ),
                    ("FERROSA_CONFIG", node.to_str().expect("utf-8 fixture path")),
                ],
                "/Users/x/.ferrosa/bin/ferrosa-memory",
            ),
        );

        let systems = discover(&fleet.inputs());
        assert_eq!(systems.len(), 1, "one path, found twice: {systems:?}");
        assert_eq!(
            systems[0].launchd_label.as_deref(),
            Some("com.ferrosa.memory")
        );
        // Same file, seen by two sources; the install layout wins the ordering.
        assert_eq!(
            systems[0].sources,
            vec![FoundBy::InstallLayout, FoundBy::Launchd]
        );
        assert_eq!(systems[0].node_config.as_deref(), Some(node.as_path()));
    }

    #[test]
    fn an_unrelated_plist_is_ignored() {
        let fleet = Fleet::new();
        let memory = fleet.memory_config("ferrosa-memory.toml", 9042);
        // Right prefix, names no config: a node-only job with no environment.
        fleet.write(
            fleet.agents.path(),
            "com.ferrosa.coordinator.plist",
            &plist("com.ferrosa.coordinator", &[], "/usr/local/bin/coordinator"),
        );
        // Right shape, wrong publisher.
        fleet.write(
            fleet.agents.path(),
            "com.example.thing.plist",
            &plist(
                "com.example.thing",
                &[(
                    "FERROSA_MEMORY_CONFIG",
                    "/tmp/elsewhere/ferrosa-memory.toml",
                )],
                "/usr/local/bin/thing",
            ),
        );
        let systems = discover(&fleet.inputs());
        assert_eq!(systems.len(), 1, "{systems:?}");
        assert_eq!(systems[0].memory_config.as_deref(), Some(memory.as_path()));
    }

    #[test]
    fn duplicate_paths_collapse_to_one_system() {
        let fleet = Fleet::new();
        let memory = fleet.memory_config("ferrosa-memory.toml", 9042);
        fleet.write(
            fleet.agents.path(),
            "com.ferrosa.memory.plist",
            &plist(
                "com.ferrosa.memory",
                &[(
                    "FERROSA_MEMORY_CONFIG",
                    memory.to_str().expect("utf-8 fixture path"),
                )],
                "/Users/x/.ferrosa/bin/ferrosa-memory",
            ),
        );
        let systems = discover(&ScanInputs {
            home: fleet.home.path().to_path_buf(),
            explicit: Some(memory.clone()),
            env_memory_config: Some(memory.clone()),
            launch_agents: Some(fleet.agents.path().to_path_buf()),
            processes: format!(
                "  PID COMMAND\n1234 {}/ferrosa-memory-mcp --config {} --serve\n",
                fleet.home.path().join(".ferrosa/bin").display(),
                memory.display()
            ),
        });
        assert_eq!(systems.len(), 1, "{systems:?}");
        assert_eq!(
            systems[0].sources,
            vec![
                FoundBy::Flag,
                FoundBy::InstallLayout,
                FoundBy::Launchd,
                FoundBy::Process
            ]
        );
    }

    #[test]
    fn a_node_only_job_is_its_own_system_and_says_it_serves_no_memory() {
        let fleet = Fleet::new();
        let node = fleet.write(
            fleet.home.path().join(".ferrosa").join("config").as_path(),
            "ferrosa.toml",
            "[cql]\nauth_enabled = true\n",
        );
        fleet.write(
            fleet.agents.path(),
            "com.ferrosa.ferrosa.plist",
            &plist(
                "com.ferrosa.ferrosa",
                &[("FERROSA_CONFIG", node.to_str().expect("utf-8 path"))],
                "/Users/x/.ferrosa/bin/ferrosa",
            ),
        );
        let systems = discover(&fleet.inputs());
        assert_eq!(systems.len(), 1, "{systems:?}");
        assert!(!systems[0].serves_memory());
        assert_eq!(systems[0].node_config.as_deref(), Some(node.as_path()));
        assert_eq!(
            systems[0].launchd_label.as_deref(),
            Some("com.ferrosa.ferrosa")
        );
    }

    #[test]
    fn a_memory_config_and_the_node_job_that_carries_it_collapse_to_one() {
        // The dev host's shape: com.ferrosa.memory names both, and a separate
        // com.ferrosa.ferrosa names the node alone. That is one stack.
        let fleet = Fleet::new();
        let memory = fleet.memory_config("ferrosa-memory.toml", 9042);
        let node = fleet.write(
            memory.parent().expect("dir"),
            "ferrosa.toml",
            "[cql]\nauth_enabled = false\n",
        );
        fleet.write(
            fleet.agents.path(),
            "com.ferrosa.memory.plist",
            &plist(
                "com.ferrosa.memory",
                &[
                    (
                        "FERROSA_MEMORY_CONFIG",
                        memory.to_str().expect("utf-8 path"),
                    ),
                    ("FERROSA_CONFIG", node.to_str().expect("utf-8 path")),
                ],
                "/Users/x/.ferrosa/bin/ferrosa-memory",
            ),
        );
        fleet.write(
            fleet.agents.path(),
            "com.ferrosa.ferrosa.plist",
            &plist(
                "com.ferrosa.ferrosa",
                &[("FERROSA_CONFIG", node.to_str().expect("utf-8 path"))],
                "/Users/x/.ferrosa/bin/ferrosa",
            ),
        );
        let systems = discover(&fleet.inputs());
        assert_eq!(systems.len(), 1, "{systems:?}");
        assert!(systems[0].serves_memory());
        assert_eq!(
            systems[0].launchd_label.as_deref(),
            Some("com.ferrosa.memory")
        );
    }

    #[test]
    fn three_nodes_from_their_own_jobs_are_three_systems() {
        let fleet = Fleet::new();
        let dir = fleet.home.path().join(".ferrosa").join("config");
        for (index, port) in [(1, 19042), (2, 19043), (3, 19044)] {
            let node = fleet.write(
                &dir,
                &format!("ferrosa-{index}.toml"),
                "[cql]\nauth_enabled = true\n",
            );
            let memory = fleet.write(
                &dir,
                &format!("ferrosa-memory-{index}.toml"),
                &format!(
                    "[ferrosa]\ncontact_points = [\"127.0.0.1:{port}\"]\nkeyspace = \"agent_memory\"\nusername = \"ferrosa_user\"\npassword = \"x\"\n"
                ),
            );
            fleet.write(
                fleet.agents.path(),
                &format!("com.ferrosa.memory-{index}.plist"),
                &plist(
                    &format!("com.ferrosa.memory-{index}"),
                    &[
                        (
                            "FERROSA_MEMORY_CONFIG",
                            memory.to_str().expect("utf-8 path"),
                        ),
                        ("FERROSA_CONFIG", node.to_str().expect("utf-8 path")),
                    ],
                    "/Users/x/.ferrosa/bin/ferrosa-memory",
                ),
            );
        }
        let systems = discover(&fleet.inputs());
        assert_eq!(systems.len(), 3, "{systems:?}");
        let labels: Vec<&str> = systems
            .iter()
            .filter_map(|system| system.launchd_label.as_deref())
            .collect();
        assert_eq!(
            labels,
            vec![
                "com.ferrosa.memory-1",
                "com.ferrosa.memory-2",
                "com.ferrosa.memory-3"
            ]
        );
    }

    #[test]
    fn a_process_naming_a_memory_config_is_discovered() {
        let fleet = Fleet::new();
        let memory = fleet.memory_config("elsewhere.toml", 9042);
        // Not in the install layout directory, so only the process names it.
        let systems = discover(&ScanInputs {
            home: fleet.home.path().to_path_buf(),
            explicit: None,
            env_memory_config: None,
            launch_agents: None,
            processes: format!(
                "  PID COMMAND\n99 /opt/ferrosa/bin/ferrosa-memory-mcp --config {}\n",
                memory.display()
            ),
        });
        assert_eq!(systems.len(), 1, "{systems:?}");
        assert_eq!(systems[0].found_by(), FoundBy::Process);
        assert!(systems[0].serves_memory());
    }

    #[test]
    fn a_node_process_naming_a_node_config_is_not_a_memory_system() {
        let fleet = Fleet::new();
        let node = fleet.write(
            fleet.home.path().join(".ferrosa").join("config").as_path(),
            "ferrosa.toml",
            "[cql]\nauth_enabled = false\n",
        );
        let systems = discover(&ScanInputs {
            home: fleet.home.path().to_path_buf(),
            explicit: None,
            env_memory_config: None,
            launch_agents: None,
            processes: format!(
                "  PID COMMAND\n7 /Users/x/.ferrosa/bin/ferrosa --config {}\n",
                node.display()
            ),
        });
        assert_eq!(systems.len(), 1, "{systems:?}");
        assert!(!systems[0].serves_memory());
    }

    /// The control for the glob: `ferrosa.toml` alone is not a memory system,
    /// so a host with only a node install is not reported as a broken memory
    /// system.
    #[test]
    fn a_node_only_install_layout_yields_nothing() {
        let fleet = Fleet::new();
        fleet.write(
            fleet.home.path().join(".ferrosa").join("config").as_path(),
            "ferrosa.toml",
            "[cql]\nauth_enabled = false\n",
        );
        assert!(discover(&fleet.inputs()).is_empty());
    }

    #[test]
    fn a_plist_naming_nothing_is_ignored() {
        let fleet = Fleet::new();
        fleet.memory_config("ferrosa-memory.toml", 9042);
        fleet.write(
            fleet.agents.path(),
            "com.ferrosa.plain.plist",
            &plist("com.ferrosa.plain", &[("PATH", "/usr/bin")], "/bin/true"),
        );
        let systems = discover(&fleet.inputs());
        assert_eq!(systems.len(), 1, "{systems:?}");
        assert_eq!(systems[0].found_by(), FoundBy::InstallLayout);
    }

    #[test]
    fn an_unreadable_plist_yields_nothing_rather_than_a_guess() {
        let fleet = Fleet::new();
        fleet.write(
            fleet.agents.path(),
            "com.ferrosa.broken.plist",
            "<plist><dict><key>Label</key><string>com.ferrosa.broken</string>",
        );
        assert!(discover(&fleet.inputs()).is_empty());
    }

    /// The dev Mac: the memory config's contact points are three nodes, each
    /// with its own config and launchd job. The `ferrosa.toml` beside the
    /// memory config is the old single-node config -- 9042, auth on -- and
    /// nothing runs it. Reading that one made repair check 17000 against the
    /// wrong node and offer to turn off auth in a file no node reads.
    #[test]
    fn a_memory_config_follows_its_contact_points_to_the_nodes_serving_them() {
        let fleet = Fleet::new();
        let dir = fleet.home.path().join(".ferrosa").join("config");
        fleet.write(
            &dir,
            "ferrosa-memory.toml",
            "[ferrosa]\ncontact_points = [\"localhost:19042\", \"localhost:19043\", \"localhost:19044\"]\n\
             keyspace = \"agent_memory\"\nusername = \"ferrosa_user\"\npassword = \"x\"\n",
        );
        fleet.write(
            &dir,
            "ferrosa.toml",
            "[listeners]\ncql = \"127.0.0.1:9042\"\n[internode]\nbind = \"127.0.0.1:17000\"\n\
             [cql]\nauth_enabled = true\n",
        );
        let mut nodes = Vec::new();
        for n in 1..=3u16 {
            let node = fleet.write(
                &dir,
                &format!("ferrosa-node{n}.toml"),
                &format!(
                    "[cql]\nbind = \"127.0.0.1:{}\"\nauth_enabled = false\n\
                     [internode]\nbind = \"127.0.0.1:{}\"\n",
                    19041 + n,
                    16999 + n
                ),
            );
            fleet.write(
                fleet.agents.path(),
                &format!("com.ferrosa.node{n}.plist"),
                &plist(
                    &format!("com.ferrosa.node{n}"),
                    &[("FERROSA_CONFIG", node.to_str().expect("utf-8 path"))],
                    "/h/.ferrosa/bin/run-ferrosa-node.sh",
                ),
            );
            nodes.push(node);
        }

        let systems = discover(&fleet.inputs());
        assert_eq!(
            systems.len(),
            1,
            "the three nodes are this memory system's, not three more: {systems:?}"
        );
        assert_eq!(systems[0].node_config.as_deref(), Some(nodes[0].as_path()));
        assert_eq!(systems[0].peer_node_configs, nodes[1..].to_vec());
    }

    /// The default install: the contact point is the `ferrosa.toml` beside the
    /// memory config, which is still the node it reads.
    #[test]
    fn the_node_config_beside_a_memory_config_is_kept_when_it_serves_the_contact_point() {
        let fleet = Fleet::new();
        let memory = fleet.memory_config("ferrosa-memory.toml", 9042);
        let node = fleet.write(
            memory.parent().expect("dir"),
            "ferrosa.toml",
            "[listeners]\ncql = \"127.0.0.1:9042\"\n[cql]\nauth_enabled = true\n",
        );
        let systems = discover(&fleet.inputs());
        assert_eq!(systems.len(), 1, "{systems:?}");
        assert_eq!(systems[0].node_config.as_deref(), Some(node.as_path()));
        assert!(systems[0].peer_node_configs.is_empty());
    }

    /// A sibling that states a CQL port the memory config never connects to
    /// is not its node, and nothing else serves the contact point: say
    /// "unknown" rather than read the wrong file.
    #[test]
    fn a_sibling_serving_another_port_is_not_the_node() {
        let fleet = Fleet::new();
        fleet.memory_config("ferrosa-memory.toml", 19042);
        fleet.write(
            &fleet.home.path().join(".ferrosa").join("config"),
            "ferrosa.toml",
            "[listeners]\ncql = \"127.0.0.1:9042\"\n[cql]\nauth_enabled = true\n",
        );
        let systems = discover(&fleet.inputs());
        assert_eq!(systems.len(), 1, "{systems:?}");
        assert_eq!(systems[0].node_config, None, "{systems:?}");
    }

    /// A node plist as the dev Mac's adoption writes it: keys in sorted order,
    /// tabs, integers and nested dicts beside the environment. Discovery read
    /// none of the three node jobs on that host.
    #[test]
    fn a_node_plist_with_integers_and_nested_dicts_is_read() {
        let body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<plist version=\"1.0\">
<dict>
\t<key>EnvironmentVariables</key>
\t<dict>
\t\t<key>FERROSA_CONFIG</key>
\t\t<string>/h/.ferrosa/config/ferrosa-node1.toml</string>
\t\t<key>RUST_LOG</key>
\t\t<string>info</string>
\t</dict>
\t<key>HardResourceLimits</key>
\t<dict>
\t\t<key>NumberOfFiles</key>
\t\t<integer>65536</integer>
\t</dict>
\t<key>KeepAlive</key>
\t<dict>
\t\t<key>SuccessfulExit</key>
\t\t<false/>
\t</dict>
\t<key>Label</key>
\t<string>com.ferrosa.node1</string>
\t<key>ProgramArguments</key>
\t<array>
\t\t<string>/h/.ferrosa/bin/run-ferrosa-node.sh</string>
\t\t<string>node1</string>
\t\t<string>/h/.ferrosa/bin/ferrosa-v2026.10.15.0623</string>
\t</array>
\t<key>RunAtLoad</key>
\t<true/>
\t<key>ThrottleInterval</key>
\t<integer>10</integer>
</dict>
</plist>
";
        let job = parse_plist_job(
            body,
            Path::new("/h/Library/LaunchAgents/com.ferrosa.node1.plist"),
        )
        .expect("the plist is read");
        assert_eq!(job.label.as_deref(), Some("com.ferrosa.node1"));
        assert_eq!(
            job.node_config.as_deref(),
            Some(Path::new("/h/.ferrosa/config/ferrosa-node1.toml"))
        );
    }

    /// Any process can have a `.toml` on its command line -- an editor, a
    /// language server, `cargo --manifest-path`. Only a Ferrosa binary's
    /// argument says something about a Ferrosa system.
    #[test]
    fn a_toml_named_by_a_process_that_is_not_ferrosa_is_not_a_system() {
        let fleet = Fleet::new();
        let systems = discover(&ScanInputs {
            home: fleet.home.path().to_path_buf(),
            explicit: None,
            env_memory_config: None,
            launch_agents: None,
            processes: "  PID COMMAND\n\
                 11 /opt/homebrew/bin/rust-analyzer --manifest /src/app/Cargo.toml\n\
                 12 /usr/bin/vim /src/app/pyproject.toml\n"
                .to_owned(),
        });
        assert!(systems.is_empty(), "{systems:?}");
    }

    #[test]
    fn a_relative_config_argument_is_not_evidence() {
        assert!(
            process_configs("  PID COMMAND\n1 ferrosa-memory --config ./ferrosa-memory.toml\n")
                .is_empty()
        );
    }
}
