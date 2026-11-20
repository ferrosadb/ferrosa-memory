//! Module: the runtime picture `doctor` prints, so one paste is enough.
//!
//! ## The failure this exists for
//!
//! A customer's memory server was up and answering nothing. The decisive facts
//! were all knowable by the process at the moment it failed, and none of them
//! appeared in `doctor`'s output:
//!
//! - her node was serving CQL on 9042, the engine's compiled default, while her
//!   memory config dialled a different port;
//! - 1531 `CQL readiness probe failed` lines in her log;
//! - the installer's own repair never executed.
//!
//! Each of those needed a second question. The next failure has to be
//! diagnosable from `doctor` alone, without asking a person for a zip.
//!
//! ## Shape
//!
//! Six sections, each of which collects what it can and NAMES what it could not:
//!
//! 1. identity and versions -- what is running, from where, since when, and the
//!    config in effect with the reason it was chosen;
//! 2. resolved configuration -- every value that has caused or could cause a
//!    failure, marked `file` or `default`;
//! 3. running vs configured -- the ports, what is listening on each, and an
//!    explicit DISAGREEMENT line when the two do not agree;
//! 4. service supervision -- launchd or systemd, or the finding that there is
//!    no supervisor at all;
//! 5. files and permissions -- owner, mode, size, mtime, and what is unsafe;
//! 6. recent history -- the log tail, its ERROR/WARN counts, and restarts
//!    counted from repeated startup banners.
//!
//! ## Why the OS is not read here
//!
//! [`build`] is pure: it takes [`Sources`], which a caller fills from the
//! machine. That is what makes the report testable without a node, a launchd
//! domain or a log file -- the four faults above are reproduced as fixtures
//! rather than as a test that skips when the host is not the author's laptop.
//!
//! ## Secrets
//!
//! Nothing in [`Sources`] carries a secret *value*. Credentials are represented
//! as [`Presence`], which knows only whether a value is set and how long it is.
//! A password cannot reach the report because there is no field to put it in.
//!
//! Correctness: Correct when every configured endpoint is either matched to a
//! listener or named as a disagreement, every setting says whether the file or a
//! default supplied it, and a section that could not collect something says so
//! instead of printing nothing.
//! Last revised: 2026-10-21
//! Last changed: Created -- the paste-able runtime report.

use std::path::PathBuf;

use serde::Serialize;

// ─── Secrets ────────────────────────────────────────────────────────────────

/// Whether a secret is set, and how long it is -- never what it says.
///
/// The report is pasted into tickets and chats. A field that can hold a password
/// is a field that will one day be printed, so this type cannot hold one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Presence {
    /// Whether a value is set at all.
    pub set: bool,
    /// Its length in bytes, so a truncated or empty value is visible.
    pub bytes: usize,
}

impl Presence {
    /// Record a secret without keeping it.
    #[must_use]
    pub fn of(value: Option<&str>) -> Self {
        match value {
            Some(text) if !text.is_empty() => Self {
                set: true,
                bytes: text.len(),
            },
            _ => Self {
                set: false,
                bytes: 0,
            },
        }
    }

    /// What an operator sees.
    #[must_use]
    pub fn label(self) -> String {
        if self.set {
            format!("set ({} bytes)", self.bytes)
        } else {
            "not set".to_owned()
        }
    }
}

// ─── Where a value came from ─────────────────────────────────────────────────

/// Whether a setting came from the file or from a built-in default.
///
/// This distinction is the whole reason the customer's ports diverged: her file
/// said nothing about the CQL port, the engine's default of 9042 applied, and
/// nothing in the output distinguished "chosen" from "inherited".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Origin {
    /// The key is present in the file.
    File,
    /// The key is absent; the compiled default is in effect.
    Default,
}

impl Origin {
    /// The word an operator sees.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Default => "default",
        }
    }
}

/// One resolved configuration value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Setting {
    /// The dotted key, e.g. `server.http_port`.
    pub key: String,
    /// The value in effect.
    pub value: String,
    /// Where it came from.
    pub origin: Origin,
}

impl Setting {
    /// Build one.
    #[must_use]
    pub fn new(key: impl Into<String>, value: impl Into<String>, origin: Origin) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
            origin,
        }
    }
}

// ─── What the OS saw ─────────────────────────────────────────────────────────

/// What process owns a listener, when that is knowable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// The database node.
    Node,
    /// The memory server.
    Memory,
    /// Something else on the host.
    Other,
}

impl Kind {
    /// Classify a command line. The two binaries are told apart because a host
    /// runs both and their ports are compared separately.
    #[must_use]
    pub fn of(command: &str) -> Self {
        if command.contains("ferrosa-memory-mcp")
            || command.contains("ferrosa-memory ")
            || command.ends_with("/ferrosa-memory")
        {
            Self::Memory
        } else if command.contains("ferrosa") {
            Self::Node
        } else {
            Self::Other
        }
    }
}

/// How much of a command line the report carries.
pub const COMMAND_WIDTH: usize = 160;

/// One listening socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Listener {
    /// The address it is bound to, e.g. `127.0.0.1` or `0.0.0.0`.
    pub addr: String,
    /// The port.
    pub port: u16,
    /// The owning pid.
    pub pid: u32,
    /// Its command line, when readable.
    pub command: String,
}

impl Listener {
    /// Build one.
    ///
    /// The command line is cut at [`COMMAND_WIDTH`]. A paste is read by a person:
    /// one interpreter invocation of four thousand characters buries the port that
    /// matters, and nothing past the binary and its first arguments is needed to
    /// know whose socket this is.
    #[must_use]
    pub fn new(addr: &str, port: u16, pid: u32, command: &str) -> Self {
        let command = if command.chars().count() > COMMAND_WIDTH {
            let cut: String = command.chars().take(COMMAND_WIDTH).collect();
            format!("{cut}...")
        } else {
            command.to_owned()
        };
        Self {
            addr: addr.to_owned(),
            port,
            pid,
            command,
        }
    }

    /// Which binary owns it.
    #[must_use]
    pub fn kind(&self) -> Kind {
        Kind::of(&self.command)
    }

    /// `127.0.0.1:9042`.
    #[must_use]
    pub fn endpoint(&self) -> String {
        format!("{}:{}", self.addr, self.port)
    }
}

/// A port the configuration names, and the service that expects it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Endpoint {
    /// The service name, e.g. `cql`, `memory-http`.
    pub service: String,
    /// The address.
    pub addr: String,
    /// The port.
    pub port: u16,
    /// Whether the config stated it or a default supplied it.
    pub origin: Origin,
    /// The config file that named it.
    pub named_by: String,
}

impl Endpoint {
    /// `127.0.0.1:9042`.
    #[must_use]
    pub fn addr_port(&self) -> String {
        format!("{}:{}", self.addr, self.port)
    }
}

/// A port where the configuration and the machine do not agree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Disagreement {
    /// The service the config expected.
    pub service: String,
    /// What the config names.
    pub configured: String,
    /// What the machine actually does.
    pub observed: String,
}

impl Disagreement {
    /// The line an operator reads and quotes.
    #[must_use]
    pub fn line(&self) -> String {
        format!(
            "DISAGREEMENT {}: config names {}; observed {}",
            self.service, self.configured, self.observed
        )
    }
}

/// What a CQL handshake returned, or why it did not happen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum Cql {
    /// The node answered.
    Reached {
        /// Where it answered.
        endpoint: String,
        /// The protocol version it negotiated.
        protocol: Option<String>,
        /// The cluster name, when the handshake carries it cheaply.
        cluster_name: Option<String>,
        /// The keyspace's schema version, when readable.
        schema_version: Option<String>,
    },
    /// The connection failed.
    Unreachable {
        /// Where it was tried, and what the node said.
        detail: String,
    },
    /// No endpoint was configured to try.
    NotConfigured {
        /// Why not.
        detail: String,
    },
}

/// A file the install depends on, as the filesystem describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileFacts {
    /// Its role, e.g. `memory config`.
    pub role: String,
    /// The path.
    pub path: PathBuf,
    /// Owning user name, when resolvable.
    pub owner: Option<String>,
    /// Owning uid.
    pub uid: Option<u32>,
    /// Permission bits, e.g. `0o600`.
    pub mode: Option<u32>,
    /// Size in bytes.
    pub size: Option<u64>,
    /// Modification time, RFC 3339.
    pub mtime: Option<String>,
    /// Whether the contents are a credential.
    pub secret: bool,
    /// Why the filesystem could not be asked, when it could not.
    pub problem: Option<String>,
}

impl FileFacts {
    /// Whether group or other can read it.
    #[must_use]
    pub fn world_or_group_readable(&self) -> bool {
        self.mode.is_some_and(|mode| mode & 0o044 != 0)
    }
}

/// One supervisor job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Job {
    /// The launchd label or systemd unit.
    pub name: String,
    /// What kind of supervisor owns it.
    pub mechanism: String,
    /// Whether the supervisor knows about it.
    pub loaded: bool,
    /// The state the supervisor reports.
    pub state: String,
    /// The last exit status, when reported.
    pub last_exit: Option<i32>,
    /// How many times it has restarted, when reported.
    pub restarts: Option<u32>,
    /// Why the state could not be read, when it could not.
    pub problem: Option<String>,
}

/// The log window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LogWindow {
    /// The path that was read.
    pub path: PathBuf,
    /// Whether it existed.
    pub present: bool,
    /// The last lines, with timestamps as written.
    pub lines: Vec<String>,
    /// `ERROR` lines in the window.
    pub errors: usize,
    /// `WARN` lines in the window.
    pub warnings: usize,
    /// Process starts counted from repeated startup banners.
    pub restarts: usize,
    /// Why the file could not be read, when it could not.
    pub problem: Option<String>,
}

// ─── Inputs ──────────────────────────────────────────────────────────────────

/// Everything the report needs, gathered by the caller.
///
/// No field can hold a secret: credentials arrive as [`Presence`].
#[derive(Debug, Clone, Default)]
pub struct Sources {
    /// When the report was collected, RFC 3339.
    pub collected_at: String,
    /// The host name.
    pub host: String,
    /// The account the report was collected as.
    pub user: String,
    /// The version of the memory server under diagnosis.
    pub version: String,
    /// `git describe`, when the build carries one.
    pub git_describe: Option<String>,
    /// The binary actually running.
    pub binary: Option<PathBuf>,
    /// Its pid.
    pub pid: Option<u32>,
    /// When it started, RFC 3339.
    pub started: Option<String>,
    /// How long it has been up.
    pub uptime: Option<String>,
    /// The memory config in effect.
    pub config: Option<PathBuf>,
    /// Why that config, in the words discovery uses.
    pub config_chosen_by: String,
    /// The node config beside it.
    pub node_config: Option<PathBuf>,
    /// The memory config's text, when readable.
    pub config_text: Option<String>,
    /// The node config's text, when readable.
    pub node_config_text: Option<String>,
    /// Why the config could not be read, when it could not.
    pub config_problem: Option<String>,
    /// Listening sockets.
    pub listeners: Vec<Listener>,
    /// Why the listeners could not be listed, when they could not.
    pub listener_problem: Option<String>,
    /// Supervisor jobs.
    pub jobs: Vec<Job>,
    /// Plainly, when nothing supervises this install.
    pub no_supervisor: bool,
    /// Files the install depends on.
    pub files: Vec<FileFacts>,
    /// The log window.
    pub log: LogWindow,
    /// The CQL probe.
    pub cql: Option<Cql>,
    /// This account's uid, so a file owner can be compared without a name lookup.
    pub uid: Option<u32>,
    /// The install root, so a listener can be attributed to this install.
    pub install_root: Option<PathBuf>,
    /// The data directory.
    pub data_dir: Option<PathBuf>,
    /// The log directory.
    pub log_dir: Option<PathBuf>,
}

// ─── The report ──────────────────────────────────────────────────────────────

/// The header every paste starts with.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Header {
    /// The host name.
    pub host: String,
    /// The account.
    pub user: String,
    /// When collected.
    pub collected_at: String,
}

/// Sections 1-6, in the order an operator reads them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Sections {
    /// What is running, from where, since when, config in effect.
    pub identity: Identity,
    /// Resolved configuration, file or default.
    pub configuration: Configuration,
    /// Running versus configured.
    pub runtime: Runtime,
    /// Supervision.
    pub supervision: Supervision,
    /// Files and permissions.
    pub files: Files,
    /// Recent history.
    pub history: History,
}

/// Section 1.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Identity {
    /// The version under diagnosis.
    pub version: String,
    /// `git describe`.
    pub git_describe: Option<String>,
    /// The binary path actually running.
    pub binary: Option<PathBuf>,
    /// Its pid.
    pub pid: Option<u32>,
    /// When it started.
    pub started: Option<String>,
    /// How long it has been up.
    pub uptime: Option<String>,
    /// The config in effect.
    pub config: Option<PathBuf>,
    /// How that config was chosen.
    pub config_chosen_by: String,
    /// The node config beside it.
    pub node_config: Option<PathBuf>,
}

/// Section 2.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Configuration {
    /// Values from the memory config.
    pub memory: Vec<Setting>,
    /// Values from the node config.
    pub node: Vec<Setting>,
    /// Credential presence, never values.
    pub secrets: Vec<Setting>,
    /// What could not be read, and why.
    pub gaps: Vec<String>,
}

/// Section 3.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Runtime {
    /// Every configured endpoint.
    pub endpoints: Vec<Endpoint>,
    /// Every listener, with the service it serves when known.
    pub listeners: Vec<ListenerRow>,
    /// Places the two do not agree.
    pub disagreements: Vec<Disagreement>,
    /// The CQL handshake.
    pub cql: Option<Cql>,
    /// What could not be collected, and why.
    pub gaps: Vec<String>,
}

/// One listener as the report prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListenerRow {
    /// The socket.
    pub endpoint: String,
    /// The port, for comparison: an address the OS prints as `*` and a config
    /// writes as `0.0.0.0` are the same socket.
    pub port: u16,
    /// The pid.
    pub pid: u32,
    /// The command line.
    pub command: String,
    /// Which binary.
    pub kind: Kind,
    /// The service the config expects here, when it expects one.
    pub configured_as: Option<String>,
    /// Whether the binary lives under this install's root.
    pub belongs_to_install: Option<bool>,
}

/// Section 4.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Supervision {
    /// `launchd`, `systemd`, or `none`.
    pub mechanism: String,
    /// The jobs.
    pub jobs: Vec<Job>,
    /// The finding when nothing supervises the install.
    pub finding: Option<String>,
}

/// Section 5.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Files {
    /// Every file, with what the filesystem said.
    pub entries: Vec<FileFacts>,
    /// What is unsafe about them.
    pub findings: Vec<String>,
}

/// Section 6.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct History {
    /// The log window.
    pub window: LogWindow,
    /// What the window shows, in one line.
    pub summary: String,
}

/// The whole report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    /// Host, user, collection time.
    pub header: Header,
    /// Sections 1-6.
    pub sections: Sections,
    /// Everything that could not be collected, in one list.
    pub gaps: Vec<String>,
    /// Whether anything was found wrong.
    pub problems: usize,
}

// ─── Building ────────────────────────────────────────────────────────────────

/// Build the report from what the caller collected.
#[must_use]
pub fn build(sources: &Sources) -> Report {
    let mut gaps: Vec<String> = Vec::new();
    if let Some(problem) = &sources.config_problem {
        gaps.push(problem.clone());
    }
    if let Some(problem) = &sources.listener_problem {
        gaps.push(format!("listening sockets: {problem}"));
    }
    if sources.config.is_none() && sources.config_problem.is_none() {
        gaps.push("no memory config was found for this system".to_owned());
    }

    let identity = identity(sources);
    let configuration = resolve_configuration(sources, &mut gaps);
    let runtime = resolve_runtime(sources, &mut gaps);
    let supervision = supervise(sources);
    let files = audit_files(sources);
    let history = history(sources);

    let mut problems =
        runtime.disagreements.len() + files.findings.len() + supervision.finding.is_some() as usize;
    if matches!(runtime.cql, Some(Cql::Unreachable { .. })) {
        problems += 1;
    }
    problems += configuration.gaps.len() + runtime.gaps.len();

    Report {
        header: Header {
            host: sources.host.clone(),
            user: sources.user.clone(),
            collected_at: sources.collected_at.clone(),
        },
        sections: Sections {
            identity,
            configuration,
            runtime,
            supervision,
            files,
            history,
        },
        gaps,
        problems,
    }
}

/// Section 1: what is running, and which config it is running from.
fn identity(sources: &Sources) -> Identity {
    Identity {
        version: sources.version.clone(),
        git_describe: sources.git_describe.clone(),
        binary: sources.binary.clone(),
        pid: sources.pid,
        started: sources.started.clone(),
        uptime: sources.uptime.clone(),
        config: sources.config.clone(),
        config_chosen_by: sources.config_chosen_by.clone(),
        node_config: sources.node_config.clone(),
    }
}

// ─── Reading a TOML file for what it STATES ──────────────────────────────────

/// Cut a trailing `# comment` without touching a `#` inside a string.
fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (index, character) in line.char_indices() {
        match character {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..index],
            _ => {}
        }
    }
    line
}

/// The raw right-hand side of `key` under `[section]`, when the file states it.
///
/// Presence is what distinguishes a value somebody chose from a compiled default
/// that silently won, and that distinction is the whole point of section 2. The
/// parser is deliberately section-tracked and line-oriented, like
/// [`crate::node_auth::cql_auth_posture`], so the two cannot disagree about the
/// same file.
#[must_use]
pub fn stated(doc: &str, section: &str, key: &str) -> Option<String> {
    let mut current = String::new();
    for line in doc.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            current = trimmed
                .trim_matches(|character| character == '[' || character == ']')
                .trim()
                .to_owned();
            continue;
        }
        if current != section {
            continue;
        }
        let body = strip_comment(trimmed).trim();
        let Some((left, right)) = body.split_once('=') else {
            continue;
        };
        if left.trim() != key {
            continue;
        }
        return Some(right.trim().to_owned());
    }
    None
}

/// A TOML scalar with its quotes removed.
fn scalar(raw: &str) -> String {
    raw.trim().trim_matches('"').to_owned()
}

/// A TOML string array's elements.
fn string_list(raw: &str) -> Vec<String> {
    raw.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(scalar)
        .filter(|item| !item.is_empty())
        .collect()
}

/// `127.0.0.1:9042` -> `("127.0.0.1", 9042)`.
///
/// A bare port (`9042`) is accepted because engine configs write both shapes.
fn split_bind(raw: &str) -> Option<(String, u16)> {
    let raw = scalar(raw);
    match raw.rsplit_once(':') {
        Some((addr, port)) => {
            let port = port.parse().ok()?;
            let addr = addr.trim_matches(|c| c == '[' || c == ']');
            let addr = if addr.is_empty() { "0.0.0.0" } else { addr };
            Some((addr.to_owned(), port))
        }
        None => Some(("127.0.0.1".to_owned(), raw.parse().ok()?)),
    }
}

/// One setting, marked with whether the file stated it.
fn push(
    out: &mut Vec<Setting>,
    doc: Option<&str>,
    section: &str,
    key: &str,
    default: &str,
) -> Option<String> {
    let dotted = format!("{section}.{key}");
    match doc.and_then(|doc| stated(doc, section, key)) {
        Some(raw) => {
            let value = scalar(&raw);
            out.push(Setting::new(dotted, value.clone(), Origin::File));
            Some(value)
        }
        None => {
            out.push(Setting::new(dotted, default, Origin::Default));
            None
        }
    }
}

// ─── Section 2 ───────────────────────────────────────────────────────────────

fn resolve_configuration(sources: &Sources, gaps: &mut Vec<String>) -> Configuration {
    let memory_doc = sources.config_text.as_deref();
    let node_doc = sources.node_config_text.as_deref();
    let mut memory = Vec::new();
    let mut node = Vec::new();
    let mut secrets = Vec::new();
    let mut problems = Vec::new();

    match (memory_doc, &sources.config) {
        (None, Some(path)) => problems.push(format!(
            "memory config {} was not read, so no value below is known",
            path.display()
        )),
        (None, None) => {
            problems.push("no memory config was found, so no value below is known".to_owned());
        }
        (Some(doc), _) => {
            push(&mut memory, Some(doc), "server", "transport", "stdio");
            push(&mut memory, Some(doc), "server", "bind_addr", "0.0.0.0");
            push(&mut memory, Some(doc), "server", "http_port", "8765");
            push(&mut memory, Some(doc), "server", "log_level", "info");
            push(
                &mut memory,
                Some(doc),
                "ferrosa",
                "keyspace",
                "agent_memory",
            );
            push(
                &mut memory,
                Some(doc),
                "ferrosa",
                "contact_points",
                "(none: a memory config must set it)",
            );
            push(&mut memory, Some(doc), "ferrosa", "username", "(none)");
            push(&mut memory, Some(doc), "viz", "enabled", "true");
            push(&mut memory, Some(doc), "viz", "port", "8766");
            push(
                &mut memory,
                Some(doc),
                "graph",
                "bolt_uri",
                "bolt://localhost:7687",
            );
            push(
                &mut memory,
                Some(doc),
                "graph",
                "http_url",
                "http://localhost:7474",
            );
            push(&mut memory, Some(doc), "sparql", "enabled", "false");
            push(
                &mut memory,
                Some(doc),
                "sparql",
                "http_url",
                crate::config::DEFAULT_FERROSA_SPARQL_HTTP_URL,
            );

            // Credentials: presence and length, never content. There is no field
            // in `Presence` for a value, so a password cannot be printed here even
            // by mistake.
            for key in ["password", "admin_password"] {
                let presence = Presence::of(
                    stated(doc, "ferrosa", key)
                        .as_deref()
                        .map(scalar)
                        .as_deref(),
                );
                secrets.push(Setting::new(
                    format!("ferrosa.{key}"),
                    presence.label(),
                    Origin::File,
                ));
            }
            // `[server].auth_file` decides whether the HTTP listener authenticates
            // at all. Its path is audited in section 5; its contents are never read.
            let auth_file = stated(doc, "server", "auth_file");
            secrets.push(Setting::new(
                "server.auth_file",
                if auth_file.is_some() {
                    format!("set ({} bytes)", auth_file.as_deref().map_or(0, str::len))
                } else {
                    "not set: the HTTP listener accepts every caller".to_owned()
                },
                if auth_file.is_some() {
                    Origin::File
                } else {
                    Origin::Default
                },
            ));
        }
    }

    match (node_doc, &sources.node_config) {
        (None, Some(path)) => problems.push(format!(
            "node config {} was not read, so its ports and auth posture are unknown",
            path.display()
        )),
        (None, None) => problems.push(
            "no node config was found, so the node's ports and auth posture are unknown".to_owned(),
        ),
        (Some(doc), _) => {
            push(&mut node, Some(doc), "cql", "bind", "127.0.0.1:9042");
            push(
                &mut node,
                Some(doc),
                "cql",
                "auth_enabled",
                "(not stated: the node's compiled default applies)",
            );
            push(&mut node, Some(doc), "internode", "bind", "127.0.0.1:17000");
            push(&mut node, Some(doc), "graph", "enabled", "true");
            push(&mut node, Some(doc), "graph", "bind", "127.0.0.1:7474");
            push(&mut node, Some(doc), "graph", "bolt_port", "7687");
            push(&mut node, Some(doc), "sparql", "enabled", "true");
            push(&mut node, Some(doc), "sparql", "bind", "127.0.0.1:8080");
            push(&mut node, Some(doc), "postgres", "bind", "127.0.0.1:5432");
            push(&mut node, Some(doc), "storage", "data_dir", "(not stated)");
            push(
                &mut node,
                Some(doc),
                "logging",
                "directory",
                "(stdout: nothing bounds the file)",
            );
        }
    }

    gaps.extend(problems.iter().cloned());
    Configuration {
        memory,
        node,
        secrets,
        gaps: problems,
    }
}

// ─── Section 3 ───────────────────────────────────────────────────────────────

/// The name the node config gives a file, for `named_by`.
fn name_of(path: Option<&PathBuf>) -> String {
    path.and_then(|path| path.file_name()).map_or_else(
        || "(unknown config)".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// Every port the configuration says should be listening.
///
/// `[ferrosa] contact_points` is deliberately absent: it is an address the memory
/// server DIALS, not one anything serves, so comparing it to listeners would
/// invent a failure. It is checked against the node's own CQL bind instead.
fn configured_endpoints(sources: &Sources) -> Vec<Endpoint> {
    let mut endpoints = Vec::new();
    let node_name = name_of(sources.node_config.as_ref());

    if let Some(doc) = sources.node_config_text.as_deref() {
        let add = |endpoints: &mut Vec<Endpoint>,
                   service: &str,
                   raw: Option<String>,
                   default: &str,
                   origin: Origin| {
            let value = raw
                .as_ref()
                .map_or_else(|| default.to_owned(), |raw| scalar(raw));
            let origin = if raw.is_some() { Origin::File } else { origin };
            if let Some((addr, port)) = split_bind(&value) {
                endpoints.push(Endpoint {
                    service: service.to_owned(),
                    addr,
                    port,
                    origin,
                    named_by: node_name.clone(),
                });
            }
        };

        add(
            &mut endpoints,
            "cql",
            stated(doc, "cql", "bind"),
            "127.0.0.1:9042",
            Origin::Default,
        );
        add(
            &mut endpoints,
            "internode",
            stated(doc, "internode", "bind"),
            "127.0.0.1:17000",
            Origin::Default,
        );

        let graph_on = stated(doc, "graph", "enabled").is_none_or(|raw| scalar(&raw) != "false");
        if graph_on {
            add(
                &mut endpoints,
                "graph",
                stated(doc, "graph", "bind"),
                "127.0.0.1:7474",
                Origin::Default,
            );
            let host = stated(doc, "graph", "bind")
                .and_then(|raw| split_bind(&raw))
                .map_or_else(|| "127.0.0.1".to_owned(), |(addr, _)| addr);
            let bolt = stated(doc, "graph", "bolt_port")
                .map(|raw| scalar(&raw))
                .unwrap_or_else(|| "7687".to_owned());
            let origin = if stated(doc, "graph", "bolt_port").is_some() {
                Origin::File
            } else {
                Origin::Default
            };
            if let Ok(port) = bolt.parse() {
                endpoints.push(Endpoint {
                    service: "bolt".to_owned(),
                    addr: host,
                    port,
                    origin,
                    named_by: node_name.clone(),
                });
            }
        }

        let sparql_on = stated(doc, "sparql", "enabled").is_none_or(|raw| scalar(&raw) != "false");
        if sparql_on {
            add(
                &mut endpoints,
                "sparql",
                stated(doc, "sparql", "bind"),
                "127.0.0.1:8080",
                Origin::Default,
            );
        }
        add(
            &mut endpoints,
            "postgres",
            stated(doc, "postgres", "bind"),
            "127.0.0.1:5432",
            Origin::Default,
        );
    }

    if let Some(doc) = sources.config_text.as_deref() {
        let memory_name = name_of(sources.config.as_ref());
        let transport = stated(doc, "server", "transport")
            .map(|raw| scalar(&raw))
            .unwrap_or_else(|| "stdio".to_owned());
        if transport == "http" {
            let addr = stated(doc, "server", "bind_addr")
                .map(|raw| scalar(&raw))
                .unwrap_or_else(|| "0.0.0.0".to_owned());
            let port = stated(doc, "server", "http_port")
                .map(|raw| scalar(&raw))
                .and_then(|raw| raw.parse().ok())
                .unwrap_or(8765u16);
            endpoints.push(Endpoint {
                service: "memory-http".to_owned(),
                addr,
                port,
                origin: if stated(doc, "server", "http_port").is_some() {
                    Origin::File
                } else {
                    Origin::Default
                },
                named_by: memory_name.clone(),
            });
        }
        let viz_on = stated(doc, "viz", "enabled").is_none_or(|raw| scalar(&raw) != "false");
        if viz_on {
            // Viz has no authentication: unset means loopback, whatever the
            // transport. Printed as an address because it is one.
            let addr = stated(doc, "viz", "bind_addr")
                .map(|raw| scalar(&raw))
                .unwrap_or_else(|| "127.0.0.1".to_owned());
            let port = stated(doc, "viz", "port")
                .map(|raw| scalar(&raw))
                .and_then(|raw| raw.parse().ok())
                .unwrap_or(8766u16);
            endpoints.push(Endpoint {
                service: "memory-viz".to_owned(),
                addr,
                port,
                origin: if stated(doc, "viz", "port").is_some() {
                    Origin::File
                } else {
                    Origin::Default
                },
                named_by: memory_name,
            });
        }
    }

    endpoints
}

/// Compare configured endpoints with the sockets that exist.
///
/// Three outcomes, and only three:
///
/// - configured and listening: agreement, not printed here;
/// - configured and NOT listening: the config names an address nothing serves;
/// - listening and not configured: something serves a port no config names.
///
/// A port named by neither side is not a disagreement: nothing claimed it and
/// nothing serves it.
///
/// The two-sided case is paired into one line ONLY when exactly one node endpoint
/// is unserved and exactly one node listener is unclaimed. With two candidates
/// each, which one is the other is a guess, and a guessed pairing sends the
/// reader to the wrong file.
#[must_use]
pub fn compare_ports(configured: &[Endpoint], listeners: &[Listener]) -> Vec<Disagreement> {
    let is_ours = |listener: &Listener| matches!(listener.kind(), Kind::Node | Kind::Memory);

    let mut unserved: Vec<&Endpoint> = configured
        .iter()
        .filter(|endpoint| {
            !listeners
                .iter()
                .any(|listener| listener.port == endpoint.port)
        })
        .collect();
    // Only a ferrosa or memory socket can be "a service listening where the config
    // does not name it". A host runs redis, an editor's language server and a print
    // daemon; listing those as disagreements would drown the one that matters.
    let mut unclaimed: Vec<&Listener> = listeners
        .iter()
        .filter(|listener| {
            is_ours(listener)
                && !configured
                    .iter()
                    .any(|endpoint| endpoint.port == listener.port)
        })
        .collect();

    let mut out = Vec::new();

    // A configured port held by a process that is neither ferrosa nor the memory
    // server is a collision: the config is right and the port is gone.
    for endpoint in configured {
        for listener in listeners {
            if listener.port == endpoint.port && !is_ours(listener) {
                out.push(Disagreement {
                    service: endpoint.service.clone(),
                    configured: endpoint.addr_port(),
                    observed: format!(
                        "the port is held by `{}` (pid {}), which is neither ferrosa nor the \
                         memory server",
                        listener.command, listener.pid
                    ),
                });
            }
        }
    }

    // Pair a stray node listener with the one node endpoint it must be serving.
    let unserved_node: Vec<&Endpoint> = unserved
        .iter()
        .copied()
        .filter(|endpoint| !endpoint.service.starts_with("memory-"))
        .collect();
    let unclaimed_node: Vec<&Listener> = unclaimed
        .iter()
        .copied()
        .filter(|listener| listener.kind() == Kind::Node || listener.kind() == Kind::Memory)
        .collect();
    if unserved_node.len() == 1 && unclaimed_node.len() == 1 {
        let endpoint = unserved_node[0];
        let listener = unclaimed_node[0];
        out.push(Disagreement {
            service: endpoint.service.clone(),
            configured: endpoint.addr_port(),
            observed: format!(
                "{} (pid {}, {})",
                listener.endpoint(),
                listener.pid,
                listener.command
            ),
        });
        unserved.retain(|candidate| candidate.service != endpoint.service);
        unclaimed.retain(|candidate| candidate.port != listener.port);
    }

    for endpoint in unserved {
        out.push(Disagreement {
            service: endpoint.service.clone(),
            configured: endpoint.addr_port(),
            observed: format!(
                "nothing is listening there ({} names it as {})",
                endpoint.named_by,
                endpoint.origin.label()
            ),
        });
    }
    for listener in unclaimed {
        out.push(Disagreement {
            service: "unclaimed".to_owned(),
            configured: "no configured port".to_owned(),
            observed: format!(
                "{} (pid {}, {}, not named by any config)",
                listener.endpoint(),
                listener.pid,
                listener.command
            ),
        });
    }
    out
}

fn resolve_runtime(sources: &Sources, gaps: &mut Vec<String>) -> Runtime {
    let endpoints = configured_endpoints(sources);
    let mut disagreements = compare_ports(&endpoints, &sources.listeners);
    let mut runtime_gaps: Vec<String> = Vec::new();

    // What memory DIALS versus what the node SERVES. This is the customer's
    // failure in one line: nothing compared these two files before.
    if let (Some(memory_doc), Some(node_doc)) = (
        sources.config_text.as_deref(),
        sources.node_config_text.as_deref(),
    ) && let Some(contact) = stated(memory_doc, "ferrosa", "contact_points")
        .and_then(|raw| string_list(&raw).into_iter().next())
        .and_then(|first| split_bind(&first))
        && let Some(served) = stated(node_doc, "cql", "bind").and_then(|raw| split_bind(&raw))
        && contact.1 != served.1
    {
        disagreements.push(Disagreement {
            service: "cql (what memory dials)".to_owned(),
            configured: format!("{}:{}", contact.0, contact.1),
            observed: format!(
                "the node config binds {}:{}; the memory server is dialling a port the node does not serve",
                served.0, served.1
            ),
        });
    }

    if sources.listeners.is_empty() && sources.listener_problem.is_none() {
        runtime_gaps.push("no listening socket was found, and no probe error was recorded: the listener list is empty".to_owned());
    }

    let listeners = sources
        .listeners
        .iter()
        .map(|listener| {
            let configured_as = endpoints
                .iter()
                .find(|endpoint| endpoint.port == listener.port)
                .map(|endpoint| endpoint.service.clone());
            let belongs_to_install = sources
                .install_root
                .as_ref()
                .map(|root| listener.command.starts_with(&root.display().to_string()));
            ListenerRow {
                endpoint: listener.endpoint(),
                port: listener.port,
                pid: listener.pid,
                command: listener.command.clone(),
                kind: listener.kind(),
                configured_as,
                belongs_to_install,
            }
        })
        .collect();

    if let Some(Cql::Unreachable { detail }) = &sources.cql {
        runtime_gaps.push(format!("cql handshake: {detail}"));
    }

    gaps.extend(runtime_gaps.iter().cloned());
    Runtime {
        endpoints,
        listeners,
        disagreements,
        cql: sources.cql.clone(),
        gaps: runtime_gaps,
    }
}

// ─── Section 4 ───────────────────────────────────────────────────────────────

fn supervise(sources: &Sources) -> Supervision {
    let mechanism = if sources.no_supervisor || sources.jobs.is_empty() {
        "none".to_owned()
    } else {
        sources.jobs[0].mechanism.clone()
    };
    let finding = if mechanism == "none" {
        Some(
            "no supervisor: nothing restarts this install after a crash or a reboot, and the \
             installer's own repair does not run at boot. That is a finding, not a detail -- a \
             dead memory server that nothing restarts looks exactly like a broken one."
                .to_owned(),
        )
    } else {
        None
    };
    Supervision {
        mechanism,
        jobs: sources.jobs.clone(),
        finding,
    }
}

// ─── Section 5 ───────────────────────────────────────────────────────────────

fn audit_files(sources: &Sources) -> Files {
    let mut findings = Vec::new();
    for entry in &sources.files {
        if let Some(problem) = &entry.problem {
            findings.push(format!(
                "could not read {} ({}): {problem}",
                entry.path.display(),
                entry.role
            ));
            continue;
        }
        if entry.secret && entry.world_or_group_readable() {
            findings.push(format!(
                "{} ({}) is readable by group or other (mode 0o{:03o}); a credential must be 0o600",
                entry.path.display(),
                entry.role,
                entry.mode.unwrap_or(0) & 0o777
            ));
        }
        // The uid is the fact; the name is a rendering of it. Comparing names
        // would call a directory-service rename an ownership fault.
        let another_account = match (entry.uid, sources.uid) {
            (Some(file), Some(mine)) => file != mine,
            _ => entry
                .owner
                .as_deref()
                .is_some_and(|owner| owner != sources.user),
        };
        if another_account {
            findings.push(format!(
                "{} ({}) is owned by `{}`, not the account the service runs as (`{}`)",
                entry.path.display(),
                entry.role,
                entry.owner.as_deref().unwrap_or("(owner unknown)"),
                sources.user
            ));
        }
    }
    Files {
        entries: sources.files.clone(),
        findings,
    }
}

// ─── Section 6 ───────────────────────────────────────────────────────────────

/// The line a process writes once, immediately after it is ready to serve.
///
/// Every restart writes it exactly once, so counting it counts starts. It is a
/// line the server already emits unconditionally (`main.rs`), not one added for
/// this report: a banner that exists only for the doctor could be dropped from a
/// build and take the restart count with it, silently.
pub const STARTUP_BANNER: &str = "metrics registered";

fn history(sources: &Sources) -> History {
    let mut window = sources.log.clone();
    window.errors = window
        .lines
        .iter()
        .filter(|line| line.contains("ERROR"))
        .count();
    window.warnings = window
        .lines
        .iter()
        .filter(|line| line.contains("WARN"))
        .count();
    window.restarts = window
        .lines
        .iter()
        .filter(|line| line.contains(STARTUP_BANNER))
        .count();

    let summary = if !window.present {
        format!(
            "no log at {} ({}); {} line(s) could not be read",
            window.path.display(),
            window
                .problem
                .as_deref()
                .unwrap_or("the file is absent and no probe error was recorded"),
            0
        )
    } else {
        format!(
            "{} line(s): {} ERROR, {} WARN, {} start(s) in this window",
            window.lines.len(),
            window.errors,
            window.warnings,
            window.restarts
        )
    };

    History { window, summary }
}

impl Report {
    /// The human report, paste-able as-is.
    ///
    /// Every section prints even when it collected nothing: a section that
    /// silently disappears is indistinguishable from a section that is fine.
    #[must_use]
    pub fn render(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();

        // The header: a paste has to say whose machine and when.
        let _ = writeln!(out, "Ferrosa Memory doctor: runtime report");
        let _ = writeln!(
            out,
            "host: {}    user: {}    collected: {}",
            self.header.host, self.header.user, self.header.collected_at
        );
        let _ = writeln!(
            out,
            "memory server {} ({})",
            self.sections.identity.version,
            self.sections
                .identity
                .git_describe
                .as_deref()
                .unwrap_or("no git describe in this build")
        );

        // ── 1 ──
        let identity = &self.sections.identity;
        let _ = writeln!(out, "\n== 1. identity and versions ==");
        let _ = writeln!(
            out,
            "  {:<22} {}",
            "binary",
            identity.binary.as_ref().map_or_else(
                || "(not known)".to_owned(),
                |path| path.display().to_string()
            )
        );
        let _ = writeln!(
            out,
            "  {:<22} {}",
            "pid",
            identity
                .pid
                .map_or_else(|| "(not running)".to_owned(), |pid| pid.to_string())
        );
        let _ = writeln!(
            out,
            "  {:<22} {}",
            "started",
            identity.started.as_deref().unwrap_or("(unknown)")
        );
        let _ = writeln!(
            out,
            "  {:<22} {}",
            "up for",
            identity.uptime.as_deref().unwrap_or("(unknown)")
        );
        let _ = writeln!(
            out,
            "  {:<22} {}",
            "config in effect",
            identity.config.as_ref().map_or_else(
                || "(none found)".to_owned(),
                |path| path.display().to_string()
            )
        );
        let _ = writeln!(out, "  {:<22} chosen by {}", "", identity.config_chosen_by);
        let _ = writeln!(
            out,
            "  {:<22} {}",
            "node config",
            identity.node_config.as_ref().map_or_else(
                || "(none found)".to_owned(),
                |path| path.display().to_string()
            )
        );

        // ── 2 ──
        let configuration = &self.sections.configuration;
        let _ = writeln!(out, "\n== 2. resolved configuration ==");
        let _ = writeln!(
            out,
            "  [file] means the key is present; [default] means the built-in value is what \
             is in effect"
        );
        for (heading, settings) in [
            ("memory config", &configuration.memory),
            ("node config", &configuration.node),
            (
                "credentials (presence only, never content)",
                &configuration.secrets,
            ),
        ] {
            let _ = writeln!(out, "  -- {heading} --");
            if settings.is_empty() {
                let _ = writeln!(out, "    (nothing collected)");
            }
            for setting in settings {
                let _ = writeln!(
                    out,
                    "    {:<28} {:<40} [{}]",
                    setting.key,
                    setting.value,
                    setting.origin.label()
                );
            }
        }
        for gap in &configuration.gaps {
            let _ = writeln!(out, "  cannot tell: {gap}");
        }

        // ── 3 ──
        let runtime = &self.sections.runtime;
        let _ = writeln!(
            out,
            "\n== 3. runtime: what is configured vs what is running =="
        );
        let _ = writeln!(out, "  -- configured ports --");
        if runtime.endpoints.is_empty() {
            let _ = writeln!(out, "    (no port could be resolved from either config)");
        }
        for endpoint in &runtime.endpoints {
            // By port: the OS prints `*:8765` where a config writes `0.0.0.0:8765`,
            // and calling that a mismatch would invent a fault on every default bind.
            let served = runtime
                .listeners
                .iter()
                .any(|listener| listener.port == endpoint.port);
            let _ = writeln!(
                out,
                "    {:<14} {:<24} {:<10} [{}]{}",
                endpoint.service,
                endpoint.addr_port(),
                endpoint.named_by,
                endpoint.origin.label(),
                if served {
                    ""
                } else {
                    "   <-- nothing is listening"
                }
            );
        }
        let _ = writeln!(out, "  -- listening sockets --");
        if runtime.listeners.is_empty() {
            let _ = writeln!(out, "    (none found)");
        }
        // Only this product's sockets and the ports the config names. A host runs
        // a browser, a language server and a print daemon; listing them is noise
        // that buries the line somebody has to act on.
        let mut unrelated = 0usize;
        for listener in &runtime.listeners {
            let related = matches!(listener.kind, Kind::Node | Kind::Memory)
                || listener.configured_as.is_some();
            if !related {
                unrelated += 1;
                continue;
            }
            let _ = writeln!(
                out,
                "    {:<24} pid {:<7} {:<10} {}{}",
                listener.endpoint,
                listener.pid,
                format!("{:?}", listener.kind).to_lowercase(),
                listener.command,
                match (
                    listener.configured_as.as_deref(),
                    listener.belongs_to_install
                ) {
                    (Some(service), _) => format!("   [{service}]"),
                    (None, Some(true)) =>
                        "   [this install, but no config names this port]".to_owned(),
                    (None, _) => "   [no config names this port]".to_owned(),
                }
            );
        }
        if unrelated > 0 {
            let _ = writeln!(
                out,
                "    ({unrelated} other listening socket(s) on this host, unrelated to this install)"
            );
        }
        if runtime.disagreements.is_empty() {
            let _ = writeln!(
                out,
                "  every configured port is served, and every listener is named"
            );
        }
        for disagreement in &runtime.disagreements {
            let _ = writeln!(out, "  {}", disagreement.line());
        }
        match &runtime.cql {
            Some(Cql::Reached {
                endpoint,
                protocol,
                cluster_name,
                schema_version,
            }) => {
                let _ = writeln!(
                    out,
                    "  cql handshake  reached {endpoint}: protocol {}, cluster {}, schema {}",
                    protocol.as_deref().unwrap_or("(not reported)"),
                    cluster_name.as_deref().unwrap_or("(not reported)"),
                    schema_version.as_deref().unwrap_or("(not readable)")
                );
            }
            Some(Cql::Unreachable { detail }) => {
                let _ = writeln!(out, "  cql handshake  unreachable: {detail}");
            }
            Some(Cql::NotConfigured { detail }) => {
                let _ = writeln!(out, "  cql handshake  not attempted: {detail}");
            }
            None => {
                let _ = writeln!(out, "  cql handshake  not attempted: no probe was run");
            }
        }
        for gap in &runtime.gaps {
            let _ = writeln!(out, "  cannot tell: {gap}");
        }

        // ── 4 ──
        let supervision = &self.sections.supervision;
        let _ = writeln!(out, "\n== 4. service supervision ==");
        let _ = writeln!(out, "  mechanism: {}", supervision.mechanism);
        if let Some(finding) = &supervision.finding {
            let _ = writeln!(out, "  FINDING {finding}");
        }
        for job in &supervision.jobs {
            let _ = writeln!(
                out,
                "    {:<28} {}  loaded={}  state={}  last-exit={}  restarts={}",
                job.name,
                job.mechanism,
                job.loaded,
                job.state,
                job.last_exit
                    .map_or_else(|| "unknown".to_owned(), |code| code.to_string()),
                job.restarts
                    .map_or_else(|| "not reported".to_owned(), |count| count.to_string())
            );
            if let Some(problem) = &job.problem {
                let _ = writeln!(out, "      cannot tell: {problem}");
            }
        }

        // ── 5 ──
        let files = &self.sections.files;
        let _ = writeln!(out, "\n== 5. files and permissions ==");
        if files.entries.is_empty() {
            let _ = writeln!(out, "  (no file was inspected)");
        }
        for entry in &files.entries {
            let _ = writeln!(
                out,
                "    {:<24} {:<22} {:<10} {:>8}  {}",
                entry.role,
                entry.mode.map_or_else(
                    || "(mode unknown)".to_owned(),
                    |mode| format!("0o{:03o}", mode & 0o777)
                ),
                entry.owner.as_deref().unwrap_or("(owner unknown)"),
                entry
                    .size
                    .map_or_else(|| "?".to_owned(), |size| size.to_string()),
                entry.mtime.as_deref().unwrap_or("(mtime unknown)")
            );
            let _ = writeln!(out, "      {}", entry.path.display());
            if let Some(problem) = &entry.problem {
                let _ = writeln!(out, "      cannot tell: {problem}");
            }
        }
        for finding in &files.findings {
            let _ = writeln!(out, "  FINDING {finding}");
        }

        // ── 6 ──
        let history = &self.sections.history;
        let _ = writeln!(out, "\n== 6. recent history ==");
        let _ = writeln!(out, "  log: {}", history.window.path.display());
        let _ = writeln!(out, "  {}", history.summary);
        if !history.window.present
            && let Some(problem) = &history.window.problem
        {
            let _ = writeln!(out, "  cannot tell: {problem}");
        }
        for line in &history.window.lines {
            let _ = writeln!(out, "    {line}");
        }

        // What the whole report could not collect, in one place.
        let _ = writeln!(out, "\n== what could not be collected ==");
        if self.gaps.is_empty() {
            let _ = writeln!(
                out,
                "  (nothing: every section collected what it asked for)"
            );
        }
        for gap in &self.gaps {
            let _ = writeln!(out, "  - {gap}");
        }

        let _ = writeln!(out, "\n{} problem(s) reported.", self.problems);
        out
    }

    /// The same data, structured.
    #[must_use]
    pub fn render_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or_else(|error| {
            serde_json::json!({
                "error": format!("could not serialise the report: {error}")
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEMORY_CONFIG: &str = r#"
[server]
transport = "http"
bind_addr = "127.0.0.1"
http_port = 8765
auth_file = "/Users/ana/.ferrosa/config/auth.json"

[ferrosa]
contact_points = ["127.0.0.1:19042"]
keyspace = "agent_memory"
username = "ferrosa_user"
password = "hunter2-do-not-print-this"

[viz]
enabled = true
port = 8766
"#;

    const NODE_CONFIG: &str = r#"
[cql]
bind = "127.0.0.1:19042"
auth_enabled = false

[internode]
bind = "127.0.0.1:17000"

[graph]
enabled = true
bind = "127.0.0.1:7474"
bolt_port = 7687

[sparql]
enabled = true
bind = "127.0.0.1:8080"

[postgres]
bind = "127.0.0.1:5432"
"#;

    /// A host where everything the config names is served.
    fn healthy() -> Sources {
        Sources {
            collected_at: "2026-10-21T09:00:00Z".to_owned(),
            host: "ana-mbp".to_owned(),
            user: "ana".to_owned(),
            version: "0.45.0".to_owned(),
            git_describe: Some("v0.45.0-3-gabc1234".to_owned()),
            binary: Some(PathBuf::from("/Users/ana/.ferrosa/bin/ferrosa-memory-mcp")),
            pid: Some(900),
            started: Some("2026-10-21T08:00:00Z".to_owned()),
            uptime: Some("1h0m".to_owned()),
            config: Some(PathBuf::from(
                "/Users/ana/.ferrosa/config/ferrosa-memory.toml",
            )),
            config_chosen_by: "install layout".to_owned(),
            node_config: Some(PathBuf::from("/Users/ana/.ferrosa/config/ferrosa.toml")),
            config_text: Some(MEMORY_CONFIG.to_owned()),
            node_config_text: Some(NODE_CONFIG.to_owned()),
            config_problem: None,
            listeners: vec![
                Listener::new("127.0.0.1", 19042, 4242, "/usr/local/bin/ferrosa"),
                Listener::new("127.0.0.1", 17000, 4242, "/usr/local/bin/ferrosa"),
                Listener::new("127.0.0.1", 7474, 4242, "/usr/local/bin/ferrosa"),
                Listener::new("127.0.0.1", 7687, 4242, "/usr/local/bin/ferrosa"),
                Listener::new("127.0.0.1", 8080, 4242, "/usr/local/bin/ferrosa"),
                Listener::new("127.0.0.1", 5432, 4242, "/usr/local/bin/ferrosa"),
                Listener::new(
                    "127.0.0.1",
                    8765,
                    900,
                    "/Users/ana/.ferrosa/bin/ferrosa-memory-mcp",
                ),
                Listener::new(
                    "127.0.0.1",
                    8766,
                    900,
                    "/Users/ana/.ferrosa/bin/ferrosa-memory-mcp",
                ),
            ],
            listener_problem: None,
            jobs: vec![Job {
                name: "com.ferrosa.memory".to_owned(),
                mechanism: "launchd".to_owned(),
                loaded: true,
                state: "running".to_owned(),
                last_exit: Some(0),
                restarts: Some(2),
                problem: None,
            }],
            no_supervisor: false,
            files: Vec::new(),
            log: LogWindow::default(),
            cql: Some(Cql::Reached {
                endpoint: "127.0.0.1:19042".to_owned(),
                protocol: Some("v5".to_owned()),
                cluster_name: Some("ferrosa".to_owned()),
                schema_version: None,
            }),
            uid: None,
            install_root: Some(PathBuf::from("/Users/ana/.ferrosa")),
            data_dir: Some(PathBuf::from("/Users/ana/.ferrosa/data")),
            log_dir: Some(PathBuf::from("/Users/ana/.ferrosa/logs")),
        }
    }

    // ── 3. running vs configured ─────────────────────────────────────────────

    #[test]
    fn a_port_the_config_names_and_nothing_serves_is_a_disagreement() {
        // The customer's shape: her memory config dialled 19042 and her node was
        // serving CQL on the engine default, 9042. Neither side said so.
        let mut sources = healthy();
        sources.listeners.retain(|listener| listener.port != 19042);
        sources.listeners.push(Listener::new(
            "127.0.0.1",
            9042,
            4242,
            "/usr/local/bin/ferrosa",
        ));

        let text = build(&sources).render();
        assert!(text.contains("DISAGREEMENT"), "{text}");
        assert!(
            text.contains("19042") && text.contains("9042"),
            "the line must name both ports: {text}"
        );
    }

    #[test]
    fn a_free_port_claiming_nothing_is_not_a_disagreement() {
        let configured = vec![Endpoint {
            service: "cql".to_owned(),
            addr: "127.0.0.1".to_owned(),
            port: 19042,
            origin: Origin::File,
            named_by: "ferrosa.toml".to_owned(),
        }];
        let listeners = vec![Listener::new(
            "127.0.0.1",
            19042,
            4242,
            "/usr/local/bin/ferrosa",
        )];
        // 19999 is named by neither side: nothing claimed it, nothing serves it.
        assert!(compare_ports(&configured, &listeners).is_empty());
    }

    #[test]
    fn a_healthy_host_has_no_disagreement_line() {
        let text = build(&healthy()).render();
        assert!(!text.contains("DISAGREEMENT"), "{text}");
    }

    // ── 2. resolved configuration ───────────────────────────────────────────

    #[test]
    fn a_value_the_file_states_is_marked_file_and_one_it_omits_is_marked_default() {
        let report = build(&healthy());
        let find = |key: &str| {
            report
                .sections
                .configuration
                .memory
                .iter()
                .find(|setting| setting.key == key)
                .unwrap_or_else(|| panic!("{key} missing from the report"))
        };
        assert_eq!(find("server.http_port").origin, Origin::File);
        assert_eq!(find("server.http_port").value, "8765");
        // `public_port` and `log_level` are absent from MEMORY_CONFIG, so the
        // built-in values are what is in effect -- and the report has to say so,
        // because a default that silently won is how the ports diverged.
        assert_eq!(find("server.log_level").origin, Origin::Default);
        assert_eq!(find("server.log_level").value, "info");
    }

    #[test]
    fn the_node_configs_cql_port_and_auth_posture_are_both_reported() {
        let report = build(&healthy());
        let keys: Vec<&str> = report
            .sections
            .configuration
            .node
            .iter()
            .map(|setting| setting.key.as_str())
            .collect();
        for expected in [
            "cql.bind",
            "cql.auth_enabled",
            "internode.bind",
            "postgres.bind",
        ] {
            assert!(keys.contains(&expected), "{expected} missing: {keys:?}");
        }
        let auth = report
            .sections
            .configuration
            .node
            .iter()
            .find(|setting| setting.key == "cql.auth_enabled")
            .expect("auth posture");
        assert_eq!(auth.value, "false");
        assert_eq!(auth.origin, Origin::File);
    }

    // ── secrets ─────────────────────────────────────────────────────────────

    #[test]
    fn a_password_in_the_config_never_reaches_the_report() {
        let report = build(&healthy());
        let text = report.render();
        assert!(
            !text.contains("hunter2-do-not-print-this"),
            "the password reached the output:\n{text}"
        );
        assert!(
            !report.render_json().to_string().contains("hunter2"),
            "the password reached the JSON"
        );
        // Presence and length, not content.
        let secret = report
            .sections
            .configuration
            .secrets
            .iter()
            .find(|setting| setting.key == "ferrosa.password")
            .expect("the password presence must be reported");
        assert_eq!(secret.value, "set (25 bytes)");
        // The auth file is named, but its contents are not read.
        assert!(text.contains("server.auth_file"));
        assert!(text.contains("set ("));
    }

    // ── degradation ─────────────────────────────────────────────────────────

    #[test]
    fn an_unreachable_cql_server_still_produces_a_report() {
        let mut sources = healthy();
        sources.cql = Some(Cql::Unreachable {
            detail: "Connection refused (os error 61) at 127.0.0.1:19042".to_owned(),
        });
        let text = build(&sources).render();
        assert!(text.contains("identity"), "the report still prints: {text}");
        assert!(
            text.contains("Connection refused"),
            "the section says why it could not connect: {text}"
        );
        assert!(text.contains("unreachable"), "the verdict is named: {text}");
    }

    #[test]
    fn a_missing_config_file_still_produces_a_report_and_names_the_path() {
        let mut sources = healthy();
        sources.config = Some(PathBuf::from(
            "/Users/ana/.ferrosa/config/ferrosa-memory.toml",
        ));
        sources.config_text = None;
        sources.config_problem = Some(
            "could not read /Users/ana/.ferrosa/config/ferrosa-memory.toml: No such file or directory (os error 2)"
                .to_owned(),
        );
        sources.node_config_text = None;
        let text = build(&sources).render();
        assert!(text.contains("identity"), "{text}");
        assert!(
            text.contains("/Users/ana/.ferrosa/config/ferrosa-memory.toml"),
            "the expected path is named: {text}"
        );
        assert!(
            text.contains("No such file or directory"),
            "and why it was not read: {text}"
        );
    }

    #[test]
    fn no_supervisor_at_all_is_a_finding_not_an_omission() {
        let mut sources = healthy();
        sources.jobs.clear();
        sources.no_supervisor = true;
        let text = build(&sources).render();
        assert!(
            text.contains("no supervisor"),
            "the absence is stated plainly: {text}"
        );
    }

    // ── 5. files ────────────────────────────────────────────────────────────

    #[test]
    fn a_group_readable_secret_is_flagged() {
        let mut sources = healthy();
        sources.files = vec![FileFacts {
            role: "http auth file".to_owned(),
            path: PathBuf::from("/Users/ana/.ferrosa/config/auth.json"),
            owner: Some("ana".to_owned()),
            uid: Some(501),
            mode: Some(0o644),
            size: Some(120),
            mtime: Some("2026-10-20T10:00:00Z".to_owned()),
            secret: true,
            problem: None,
        }];
        let text = build(&sources).render();
        assert!(
            text.contains("readable by group or other"),
            "a 0o644 secret must be flagged: {text}"
        );
        assert!(text.contains("0o644"), "the mode is named: {text}");
    }

    #[test]
    fn a_config_owned_by_another_user_is_flagged() {
        let mut sources = healthy();
        sources.files = vec![FileFacts {
            role: "memory config".to_owned(),
            path: PathBuf::from("/Users/ana/.ferrosa/config/ferrosa-memory.toml"),
            owner: Some("root".to_owned()),
            uid: Some(0),
            mode: Some(0o600),
            size: Some(400),
            mtime: None,
            secret: false,
            problem: None,
        }];
        let text = build(&sources).render();
        assert!(
            text.contains("not the account the service runs as"),
            "an owner mismatch must be flagged: {text}"
        );
    }

    // ── 6. history ───────────────────────────────────────────────────────────

    #[test]
    fn the_log_window_counts_errors_warnings_and_restarts_from_repeated_banners() {
        let mut sources = healthy();
        sources.log = LogWindow {
            path: PathBuf::from("/Users/ana/.ferrosa/logs/memory.log"),
            present: true,
            lines: vec![
                "2026-10-21T07:00:00Z INFO ferrosa-memory-mcp: metrics registered".to_owned(),
                "2026-10-21T07:00:01Z WARN cql: reconnect attempt 1".to_owned(),
                "2026-10-21T07:05:00Z ERROR CQL readiness probe failed".to_owned(),
                "2026-10-21T07:05:01Z ERROR CQL readiness probe failed".to_owned(),
                "2026-10-21T08:00:00Z INFO ferrosa-memory-mcp: metrics registered".to_owned(),
            ],
            errors: 0,
            warnings: 0,
            restarts: 0,
            problem: None,
        };
        let report = build(&sources);
        // Counted from the lines, not taken on faith.
        assert_eq!(report.sections.history.window.errors, 2);
        assert_eq!(report.sections.history.window.warnings, 1);
        assert_eq!(
            report.sections.history.window.restarts, 2,
            "two startup banners means two starts"
        );
        let text = report.render();
        assert!(text.contains("2 ERROR"), "{text}");
    }

    #[test]
    fn an_absent_log_names_the_path_it_expected() {
        let mut sources = healthy();
        sources.log = LogWindow {
            path: PathBuf::from("/Users/ana/.ferrosa/logs/memory.log"),
            present: false,
            problem: Some("No such file or directory (os error 2)".to_owned()),
            ..LogWindow::default()
        };
        let text = build(&sources).render();
        assert!(
            text.contains("/Users/ana/.ferrosa/logs/memory.log"),
            "the expected path is named: {text}"
        );
    }

    // ── 7. output shape ──────────────────────────────────────────────────────

    #[test]
    fn the_json_has_the_same_sections_as_the_human_report() {
        let report = build(&healthy());
        let json = report.render_json();
        let text = json.to_string();
        // It parses.
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        for section in [
            "identity",
            "configuration",
            "runtime",
            "supervision",
            "files",
            "history",
        ] {
            assert!(
                parsed["sections"].get(section).is_some(),
                "{section} missing from the JSON: {}",
                parsed["sections"]
            );
            assert!(
                report.render().contains(section),
                "{section} missing from the human report"
            );
        }
        assert_eq!(parsed["header"]["host"], "ana-mbp");
        assert_eq!(parsed["header"]["user"], "ana");
        assert_eq!(parsed["header"]["collected_at"], "2026-10-21T09:00:00Z");
    }

    #[test]
    fn the_report_names_the_host_the_user_and_the_time_it_was_collected() {
        let text = build(&healthy()).render();
        assert!(text.contains("ana-mbp"), "{text}");
        assert!(text.contains("ana"), "{text}");
        assert!(text.contains("2026-10-21T09:00:00Z"), "{text}");
    }

    // ── what could not be collected ──────────────────────────────────────────

    /// The machine this report exists for: nothing was collected and nothing runs.
    fn bare() -> Sources {
        Sources {
            collected_at: "2026-10-21T09:00:00Z".to_owned(),
            host: "ana-mbp".to_owned(),
            user: "ana".to_owned(),
            version: "0.45.0".to_owned(),
            config_chosen_by: "nothing named one".to_owned(),
            ..Sources::default()
        }
    }

    /// The body of a section, by its heading.
    fn section<'a>(text: &'a str, heading: &str) -> &'a str {
        text.split(heading)
            .nth(1)
            .unwrap_or_else(|| panic!("{heading} missing from:\n{text}"))
    }

    #[test]
    fn a_report_that_collected_everything_says_so_instead_of_printing_nothing() {
        let report = build(&healthy());
        assert!(
            report.gaps.is_empty(),
            "a healthy host has no gaps: {:?}",
            report.gaps
        );
        let text = report.render();
        let roll_up = section(&text, "== what could not be collected ==");
        assert!(
            roll_up.contains("(nothing: every section collected what it asked for)"),
            "an empty roll-up must say it is empty, not print a bare heading:\n{roll_up}"
        );
    }

    #[test]
    fn every_gap_is_listed_in_the_roll_up_and_in_the_section_that_hit_it() {
        let mut sources = healthy();
        sources.config_problem = Some(
            "could not read /Users/ana/.ferrosa/config/ferrosa-memory.toml: Permission denied \
             (os error 13)"
                .to_owned(),
        );
        sources.listener_problem = Some(
            "neither `lsof` nor `ss` could be run, so no listening socket is known".to_owned(),
        );
        sources.listeners.clear();
        sources.cql = Some(Cql::Unreachable {
            detail: "Connection refused (os error 61) at 127.0.0.1:19042".to_owned(),
        });

        let report = build(&sources);
        assert_eq!(
            report.gaps.len(),
            3,
            "one per thing that could not be collected: {:?}",
            report.gaps
        );

        let text = report.render();
        let roll_up = section(&text, "== what could not be collected ==");
        for gap in &report.gaps {
            assert!(
                roll_up.contains(&format!("  - {gap}")),
                "the roll-up must carry every gap as its own line.\nmissing: {gap}\n{roll_up}"
            );
        }
        // The same reasons appear where they were hit, so a reader who stops at
        // section 3 is not left thinking the section was complete.
        let runtime = section(&text, "== 3. runtime:");
        assert!(
            runtime.contains("listening sockets: neither `lsof` nor `ss`"),
            "section 3 names its own gap:\n{runtime}"
        );
        assert!(
            runtime.contains("Connection refused"),
            "and the failed probe:\n{runtime}"
        );
        let configuration = section(&text, "== 2. resolved configuration ==");
        assert!(
            configuration.contains("Permission denied"),
            "section 2 names its own gap:\n{configuration}"
        );
    }

    #[test]
    fn a_probe_that_returned_nothing_and_no_error_is_a_gap_not_a_clean_sweep() {
        let mut sources = healthy();
        sources.listeners.clear();
        assert_eq!(
            sources.listener_problem, None,
            "no probe error was recorded"
        );
        let report = build(&sources);
        assert!(
            report
                .gaps
                .iter()
                .any(|gap| gap.contains("the listener list is empty")),
            "an empty listener list with no error is indistinguishable from a healthy host \
             unless it is called out: {:?}",
            report.gaps
        );
        assert!(
            report
                .render()
                .contains("cannot tell: no listening socket was found"),
            "and it reaches the reader"
        );
    }

    // ── sections that degrade ─────────────────────────────────────────────────

    #[test]
    fn a_host_that_collected_nothing_prints_every_section_and_says_what_is_missing() {
        let text = build(&bare()).render();

        for heading in [
            "== 1. identity and versions ==",
            "== 2. resolved configuration ==",
            "== 3. runtime: what is configured vs what is running ==",
            "== 4. service supervision ==",
            "== 5. files and permissions ==",
            "== 6. recent history ==",
            "== what could not be collected ==",
        ] {
            assert!(text.contains(heading), "{heading} was dropped:\n{text}");
        }
        // Never a heading with nothing under it: that reads as "fine".
        let lines: Vec<&str> = text.lines().collect();
        for (index, line) in lines.iter().enumerate() {
            if line.starts_with("== ") {
                assert!(
                    lines
                        .get(index + 1)
                        .is_some_and(|next| !next.trim().is_empty()),
                    "`{line}` printed nothing under it:\n{text}"
                );
            }
        }

        // Section 1: no process, no config, no build stamp.
        assert!(text.contains("no git describe in this build"), "{text}");
        assert!(
            text.contains("(not known)"),
            "the binary is unknown, and says so:\n{text}"
        );
        assert!(text.contains("(not running)"), "no pid:\n{text}");
        assert!(text.contains("(none found)"), "no config:\n{text}");

        // Section 2: no file was read, so no value is claimed.
        assert!(
            text.contains("no memory config was found, so no value below is known"),
            "{text}"
        );
        assert!(text.contains("(nothing collected)"), "{text}");

        // Section 3: no port resolved, no socket found, no probe run.
        assert!(
            text.contains("(no port could be resolved from either config)"),
            "{text}"
        );
        assert!(
            text.contains("(none found)"),
            "no listening socket:\n{text}"
        );
        assert!(
            text.contains("cql handshake  not attempted: no probe was run"),
            "{text}"
        );

        // Section 4: nothing restarts this install, and that is a finding.
        assert!(text.contains("mechanism: none"), "{text}");
        assert!(text.contains("FINDING no supervisor"), "{text}");

        // Section 5: no row invented.
        assert!(text.contains("(no file was inspected)"), "{text}");

        // Section 6: the log it looked for is named.
        assert!(text.contains("no log at"), "{text}");
    }

    #[test]
    fn a_config_that_could_not_be_read_says_no_value_below_is_known() {
        let mut sources = healthy();
        sources.config_text = None;
        sources.node_config_text = None;
        let text = build(&sources).render();
        assert!(
            text.contains("was not read, so no value below is known"),
            "the memory side:\n{text}"
        );
        assert!(
            text.contains("its ports and auth posture are unknown"),
            "the node side:\n{text}"
        );
    }

    #[test]
    fn a_cql_probe_that_never_ran_says_why_instead_of_looking_healthy() {
        let mut sources = healthy();
        sources.cql = Some(Cql::NotConfigured {
            detail: "the memory config names no contact_points".to_owned(),
        });
        assert!(
            build(&sources).render().contains(
                "cql handshake  not attempted: the memory config names no contact_points"
            ),
        );
        sources.cql = None;
        assert!(
            build(&sources)
                .render()
                .contains("cql handshake  not attempted: no probe was run")
        );
    }

    #[test]
    fn a_job_the_supervisor_will_not_describe_prints_unknown_rather_than_zero() {
        let mut sources = healthy();
        sources.jobs = vec![Job {
            name: "com.ferrosa.memory".to_owned(),
            mechanism: "launchd".to_owned(),
            loaded: false,
            state: "unknown".to_owned(),
            last_exit: None,
            restarts: None,
            problem: Some(
                "`launchctl list com.ferrosa.memory` printed no job dictionary: the label is not \
                 loaded"
                    .to_owned(),
            ),
        }];
        let text = build(&sources).render();
        assert!(text.contains("last-exit=unknown"), "{text}");
        assert!(
            text.contains("restarts=not reported"),
            "a count that was not reported is not 0:\n{text}"
        );
        assert!(
            text.contains("cannot tell: `launchctl list com.ferrosa.memory`"),
            "{text}"
        );
    }

    #[test]
    fn a_file_the_doctor_could_not_stat_is_a_finding_that_names_the_reason() {
        let mut sources = healthy();
        sources.files = vec![FileFacts {
            role: "http auth file".to_owned(),
            path: PathBuf::from("/Users/ana/.ferrosa/config/auth.json"),
            owner: None,
            uid: None,
            mode: None,
            size: None,
            mtime: None,
            secret: true,
            problem: Some("Permission denied (os error 13)".to_owned()),
        }];
        let text = build(&sources).render();
        assert!(
            text.contains("could not read /Users/ana/.ferrosa/config/auth.json (http auth file)"),
            "the row is still printed, with its role:\n{text}"
        );
        assert!(text.contains("(mode unknown)"), "{text}");
        assert!(text.contains("(owner unknown)"), "{text}");
        assert!(
            text.contains("cannot tell: Permission denied (os error 13)"),
            "{text}"
        );
    }

    // ── secrets by presence ───────────────────────────────────────────────────

    #[test]
    fn an_auth_file_the_config_names_is_reported_present_and_one_it_omits_as_open() {
        let report = build(&healthy());
        let set = report
            .sections
            .configuration
            .secrets
            .iter()
            .find(|setting| setting.key == "server.auth_file")
            .expect("server.auth_file is always reported");
        assert_eq!(set.origin, Origin::File);
        assert!(set.value.starts_with("set ("), "{}", set.value);

        let mut unauthenticated = healthy();
        unauthenticated.config_text = Some(
            MEMORY_CONFIG
                .lines()
                .filter(|line| !line.contains("auth_file"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let report = build(&unauthenticated);
        let unset = report
            .sections
            .configuration
            .secrets
            .iter()
            .find(|setting| setting.key == "server.auth_file")
            .expect("server.auth_file is always reported");
        assert_eq!(
            unset.origin,
            Origin::Default,
            "nothing in the file stated it"
        );
        assert!(
            unset.value.contains("accepts every caller"),
            "an absent auth file is a posture, not a blank: {}",
            unset.value
        );
    }

    // ── 3. what is listening ──────────────────────────────────────────────────

    #[test]
    fn memory_dialling_a_port_the_node_does_not_bind_is_its_own_line() {
        // The customer's shape minus the second fault: the node serves 9042 and
        // is listening there, and memory dials 19042 anyway.
        let mut sources = healthy();
        sources.node_config_text = Some(NODE_CONFIG.replace("127.0.0.1:19042", "127.0.0.1:9042"));
        sources.listeners.retain(|listener| listener.port != 19042);
        sources.listeners.push(Listener::new(
            "127.0.0.1",
            9042,
            4242,
            "/usr/local/bin/ferrosa",
        ));

        let text = build(&sources).render();
        assert!(text.contains("cql (what memory dials)"), "{text}");
        assert!(
            text.contains("the node config binds 127.0.0.1:9042"),
            "the line names what the node actually does:\n{text}"
        );
    }

    #[test]
    fn a_port_held_by_an_unrelated_daemon_says_which_program_took_it() {
        let configured = vec![Endpoint {
            service: "memory-http".to_owned(),
            addr: "127.0.0.1".to_owned(),
            port: 8765,
            origin: Origin::File,
            named_by: "ferrosa-memory.toml".to_owned(),
        }];
        let listeners = vec![Listener::new("127.0.0.1", 8765, 77, "/usr/sbin/cupsd")];
        let out = compare_ports(&configured, &listeners);
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].observed.contains("cupsd"), "{out:?}");
        assert!(
            out[0]
                .observed
                .contains("neither ferrosa nor the memory server"),
            "{out:?}"
        );
    }

    #[test]
    fn one_unserved_port_and_one_stray_listener_are_one_disagreement_not_two() {
        let configured = vec![Endpoint {
            service: "cql".to_owned(),
            addr: "127.0.0.1".to_owned(),
            port: 9042,
            origin: Origin::File,
            named_by: "ferrosa.toml".to_owned(),
        }];
        let listeners = vec![Listener::new(
            "127.0.0.1",
            19042,
            4242,
            "/usr/local/bin/ferrosa",
        )];
        let out = compare_ports(&configured, &listeners);
        assert_eq!(
            out.len(),
            1,
            "two halves of one fault read as two faults: {out:?}"
        );
        assert!(out[0].observed.contains("19042"), "{out:?}");
        assert!(out[0].configured.contains("9042"), "{out:?}");
    }

    #[test]
    fn a_memory_port_nothing_serves_is_named_with_the_file_and_the_origin() {
        let configured = vec![Endpoint {
            service: "memory-http".to_owned(),
            addr: "127.0.0.1".to_owned(),
            port: 8765,
            origin: Origin::Default,
            named_by: "ferrosa-memory.toml".to_owned(),
        }];
        let out = compare_ports(&configured, &[]);
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(
            out[0].observed.contains("nothing is listening there"),
            "{out:?}"
        );
        assert!(
            out[0].observed.contains("ferrosa-memory.toml") && out[0].observed.contains("default"),
            "the line has to say the value was inherited, not chosen: {out:?}"
        );
    }

    #[test]
    fn a_host_full_of_other_peoples_sockets_counts_them_instead_of_listing_them() {
        let mut sources = healthy();
        sources
            .listeners
            .push(Listener::new("127.0.0.1", 631, 88, "/usr/sbin/cupsd"));
        sources.listeners.push(Listener::new(
            "127.0.0.1",
            5000,
            89,
            "/usr/bin/python3 -m http.server",
        ));
        sources.listeners.push(Listener::new(
            "127.0.0.1",
            9999,
            900,
            "/Users/ana/.ferrosa/bin/ferrosa-memory-mcp",
        ));

        let text = build(&sources).render();
        assert!(
            text.contains("(2 other listening socket(s) on this host, unrelated to this install)"),
            "noise is counted, not printed:\n{text}"
        );
        assert!(
            !text.contains("cupsd"),
            "an unrelated socket is not listed:\n{text}"
        );
        assert!(
            text.contains("[this install, but no config names this port]"),
            "a socket from this install that no config places is named as such:\n{text}"
        );
    }

    // ── what the parsers read out of a file ───────────────────────────────────

    #[test]
    fn the_engines_three_bind_spellings_are_all_read_and_a_fourth_is_refused() {
        assert_eq!(
            split_bind("\"127.0.0.1:9042\""),
            Some(("127.0.0.1".to_owned(), 9042)),
            "quoted, as a TOML file writes it"
        );
        assert_eq!(
            split_bind("[::1]:9042"),
            Some(("::1".to_owned(), 9042)),
            "IPv6 in brackets"
        );
        assert_eq!(
            split_bind("9042"),
            Some(("127.0.0.1".to_owned(), 9042)),
            "a bare port is loopback, as the engine reads it"
        );
        assert_eq!(
            split_bind(":9042"),
            Some(("0.0.0.0".to_owned(), 9042)),
            "an empty host is every address"
        );
        assert_eq!(
            split_bind("127.0.0.1:not-a-port"),
            None,
            "a malformed bind must not become port 0"
        );
    }

    #[test]
    fn a_hash_inside_a_quoted_value_is_part_of_the_value_and_one_outside_is_a_comment() {
        let doc =
            "[ferrosa]\npassword = \"a#b#c\"  # the real one\nusername = \"ana\" # a comment\n";
        assert_eq!(
            stated(doc, "ferrosa", "password").as_deref(),
            Some("\"a#b#c\""),
            "cutting at the first # would truncate the credential it reports the length of"
        );
        assert_eq!(
            stated(doc, "ferrosa", "username").as_deref().map(scalar),
            Some("ana".to_owned())
        );
        assert_eq!(
            stated(doc, "cql", "password"),
            None,
            "a key in another section is not this section's"
        );
    }

    #[test]
    fn a_node_config_that_states_no_bind_is_reported_as_the_compiled_default() {
        let mut sources = healthy();
        sources.node_config_text = Some(
            "[cql]\nauth_enabled = true\n\n[graph]\nenabled = false\n\n[sparql]\nenabled = false\n"
                .to_owned(),
        );
        sources.listeners.clear();
        sources.listener_problem = Some("lsof is not installed".to_owned());

        let report = build(&sources);
        let endpoints = &report.sections.runtime.endpoints;
        let services: Vec<&str> = endpoints.iter().map(|e| e.service.as_str()).collect();
        for expected in ["cql", "internode", "postgres"] {
            assert!(
                services.contains(&expected),
                "{expected} missing: {services:?}"
            );
        }
        for absent in ["graph", "bolt", "sparql"] {
            assert!(
                !services.contains(&absent),
                "{absent} is disabled in the file and must not be reported as a port: {services:?}"
            );
        }
        let cql = endpoints
            .iter()
            .find(|endpoint| endpoint.service == "cql")
            .expect("cql");
        assert_eq!(cql.port, 9042);
        assert_eq!(cql.addr, "127.0.0.1");
        assert_eq!(
            cql.origin,
            Origin::Default,
            "nothing in this file named the CQL port, and the report has to say so"
        );
    }

    #[test]
    fn a_bolt_port_that_is_not_a_number_is_not_invented_as_a_listener() {
        let mut sources = healthy();
        sources.node_config_text = Some(
            "[cql]\nbind = \"127.0.0.1:19042\"\n\n[graph]\nenabled = true\nbind = \
             \"127.0.0.1:7474\"\nbolt_port = \"seven\"\n"
                .to_owned(),
        );
        sources.listeners.clear();
        sources.listener_problem = Some("lsof is not installed".to_owned());
        let report = build(&sources);
        assert!(
            !report
                .sections
                .runtime
                .endpoints
                .iter()
                .any(|endpoint| endpoint.service == "bolt"),
            "a bolt_port the file cannot mean must be a gap, not port 0"
        );
    }

    #[test]
    fn a_memory_config_with_no_server_section_does_not_invent_an_http_port() {
        let mut sources = healthy();
        sources.config_text = Some(
            "[ferrosa]\ncontact_points = [\"127.0.0.1:19042\"]\n\n[viz]\nenabled = false\n"
                .to_owned(),
        );
        sources.listeners.clear();
        sources.listener_problem = Some("lsof is not installed".to_owned());
        let report = build(&sources);
        let services: Vec<&str> = report
            .sections
            .runtime
            .endpoints
            .iter()
            .map(|endpoint| endpoint.service.as_str())
            .collect();
        assert!(
            !services.contains(&"memory-http") && !services.contains(&"memory-viz"),
            "stdio and a disabled viz listen on nothing: {services:?}"
        );
        let transport = report
            .sections
            .configuration
            .memory
            .iter()
            .find(|setting| setting.key == "server.transport")
            .expect("the transport is always reported");
        assert_eq!(transport.value, "stdio");
        assert_eq!(transport.origin, Origin::Default);
    }

    // ── one command line, two binaries ────────────────────────────────────────

    #[test]
    fn a_four_thousand_character_command_line_does_not_bury_the_port() {
        let long = format!("/usr/bin/python3 -c {}", "x".repeat(4_000));
        let listener = Listener::new("127.0.0.1", 8765, 900, &long);
        assert_eq!(
            listener.command.chars().count(),
            COMMAND_WIDTH + 3,
            "cut at the width, plus the ellipsis"
        );
        assert!(listener.command.ends_with("..."), "and visibly cut");
        assert_eq!(listener.kind(), Kind::Other, "python is neither binary");
        assert_eq!(
            Kind::of("/Users/ana/.ferrosa/bin/ferrosa-memory"),
            Kind::Memory,
            "a memory server invoked without an extension is still the memory server"
        );
        assert_eq!(
            Listener::new("0.0.0.0", 9042, 1, "/usr/local/bin/ferrosa").endpoint(),
            "0.0.0.0:9042"
        );
    }

    // ── JSON and the paste say the same thing ────────────────────────────────

    #[test]
    fn the_json_carries_the_same_sections_gaps_and_disagreements_as_the_paste() {
        let mut sources = bare();
        sources.config = Some(PathBuf::from(
            "/Users/ana/.ferrosa/config/ferrosa-memory.toml",
        ));
        sources.config_problem = Some(
            "could not read /Users/ana/.ferrosa/config/ferrosa-memory.toml: Permission denied"
                .to_owned(),
        );
        sources.cql = Some(Cql::Unreachable {
            detail: "Connection refused (os error 61)".to_owned(),
        });

        let report = build(&sources);
        let json = report.render_json();
        let parsed: serde_json::Value =
            serde_json::from_str(&json.to_string()).expect("valid JSON");

        let sections = parsed["sections"].as_object().expect("a sections object");
        let text = report.render();
        for name in sections.keys() {
            assert!(
                text.contains(name.as_str()),
                "{name} is in the JSON and not in the paste:\n{text}"
            );
        }
        assert_eq!(parsed["gaps"], serde_json::json!(report.gaps));
        assert_eq!(
            parsed["problems"],
            serde_json::json!(report.problems),
            "the JSON and the paste must count the same problems"
        );
        assert_eq!(
            parsed["sections"]["runtime"]["cql"]["detail"], "Connection refused (os error 61)",
            "the failed probe's words survive both formats"
        );
        assert!(text.contains("Connection refused (os error 61)"), "{text}");
        assert!(
            text.ends_with(&format!("{} problem(s) reported.\n", report.problems)),
            "the paste states the count it is a paste of:\n{text}"
        );
    }

    #[test]
    fn render_json_of_a_report_with_nothing_in_it_is_still_a_complete_document() {
        let report = build(&bare());
        let parsed: serde_json::Value =
            serde_json::from_str(&report.render_json().to_string()).expect("valid JSON");
        for section in [
            "identity",
            "configuration",
            "runtime",
            "supervision",
            "files",
            "history",
        ] {
            assert!(
                parsed["sections"].get(section).is_some(),
                "{section} missing: {}",
                parsed["sections"]
            );
        }
        let gaps = parsed["gaps"].as_array().expect("a gaps array");
        assert_eq!(gaps.len(), report.gaps.len());
        assert!(
            gaps.iter().any(|gap| gap
                .as_str()
                .is_some_and(|gap| gap.contains("no memory config"))),
            "a host with no config says so in JSON too: {gaps:?}"
        );
        assert_eq!(
            parsed["sections"]["supervision"]["mechanism"], "none",
            "nothing supervises it, and the JSON says which"
        );
        assert!(
            parsed["sections"]["supervision"]["finding"]
                .as_str()
                .is_some_and(|finding| finding.contains("no supervisor"))
        );
    }
}
