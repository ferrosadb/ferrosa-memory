//! Ports a memory system needs, who is holding them, and whether that holder is ours.
//!
//! ## The failure this exists for
//!
//! A ferrosa node exits with `failed to bind 127.0.0.1:17000: address in use`, so
//! CQL never opens. The memory daemon then logs `CQL readiness probe failed;
//! /healthz/ready will report not ready` for hours. `doctor` reports an
//! unreachable CQL endpoint, which is true and useless: the cause is one port
//! held by a process that is not the one launchd supervises.
//!
//! Naming the cause needs three facts per configured port: does something accept
//! a TCP connection, does that something speak CQL, and who owns it. The first
//! two are cheap and portable; the third is a platform lookup, which is why it
//! sits behind [`PortProbe`] -- a test injects a table and never touches the
//! machine.
//!
//! ## What is decided here, and what is not
//!
//! [`observe`] reports; it decides nothing about consent. This module does hold
//! the two machine-level operations that a stop needs -- [`command_under`], the one
//! rule that decides whether a process belongs to this install, and [`terminate`],
//! SIGTERM with a bounded wait and SIGKILL after it. Who may be stopped, and under
//! which flag, is [`crate::repair`]'s decision: it checks [`command_under`] when it
//! builds a finding, again before it applies one, and the host repeats it on the
//! live command line at kill time.
//!
//! Correctness: Correct when a port that nothing accepts is reported free, a port
//! that accepts but does not speak CQL names its holder, an unreadable owner is
//! reported as unreadable rather than guessed, and no signal is sent to a pid whose
//! command line is not under a trusted root.
//! Last revised: 2026-10-22
//! Last changed: `specs_for` reads every node config a system names, so each node of
//! a local cluster has its listeners checked.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Which listener on the node a port is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PortRole {
    /// The CQL listener -- what the memory server connects to.
    Cql,
    /// The peer/internode listener, which a single-user node still binds.
    Internode,
    /// The admin listener.
    Admin,
    /// The node's HTTP listener.
    Http,
}

impl PortRole {
    /// The word in the report.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Cql => "CQL",
            Self::Internode => "internode",
            Self::Admin => "admin",
            Self::Http => "HTTP",
        }
    }
}

/// One port a discovered system needs, and where it was configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortSpec {
    /// Which listener it is.
    pub role: PortRole,
    /// The host it is configured on, kept for the message.
    pub host: String,
    /// The port.
    pub port: u16,
}

impl PortSpec {
    /// A port on `host`.
    #[must_use]
    pub fn new(role: PortRole, host: impl Into<String>, port: u16) -> Self {
        Self {
            role,
            host: host.into(),
            port,
        }
    }

    /// Whether this port lives on this machine, which is the only place a local
    /// owner lookup means anything.
    #[must_use]
    pub fn is_local(&self) -> bool {
        is_loopback(&self.host)
    }
}

/// Whether a configured host names this machine.
///
/// `localhost` is the common case in installs and in fixtures; a remote contact
/// point is a database on someone else's machine, whose ports this host cannot
/// see and must not claim to.
#[must_use]
pub fn is_loopback(host: &str) -> bool {
    let host = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    host == "localhost"
        || host == "::1"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// The roots a binary may be started from and still count as this install's.
///
/// Two: the install root the config was found under, and the installer's own
/// directory, which is where an updater or a `.pkg` puts a node. A process started
/// from either is ours to clean up; anything else is not, and no flag changes that.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustedRoots {
    roots: Vec<PathBuf>,
}

/// Where the installer puts its own binaries, on macOS.
pub const INSTALLER_ROOT: &str = "/Library/Application Support/FerrosaAI";

impl TrustedRoots {
    /// The install root a system was found under, plus the installer's directory.
    #[must_use]
    pub fn new(install_root: impl Into<PathBuf>) -> Self {
        Self {
            roots: vec![install_root.into(), PathBuf::from(INSTALLER_ROOT)],
        }
    }

    /// Whether any command line with this binary at its head is ours.
    #[must_use]
    pub fn contains(&self, command: &str) -> bool {
        self.roots.iter().any(|root| command_under(command, root))
    }

    /// Whether no root is known at all, in which case nothing can be shown ours.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    /// The roots, for a message that has to say what "ours" means.
    #[must_use]
    pub fn display(&self) -> String {
        self.roots
            .iter()
            .map(|root| root.display().to_string())
            .collect::<Vec<_>>()
            .join(" or ")
    }
}

/// A process holding a port, as the operating system describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occupant {
    /// Its pid. `None` when the platform will not say who holds the port --
    /// which is a real answer, and must not be read as "nobody".
    pub pid: Option<u32>,
    /// Its command line, verbatim, or what could be read of it.
    pub command: String,
    /// The account it runs as. A process of ours that runs as another account --
    /// root, most often -- cannot be signalled from here, and saying so is the
    /// difference between a refusal and a silent failure.
    pub uid: Option<u32>,
}

impl Occupant {
    /// A holder nobody could name.
    #[must_use]
    pub fn unknown() -> Self {
        Self {
            pid: None,
            command: "(the platform would not name the owning process)".to_owned(),
            uid: None,
        }
    }
}

/// What one configured port came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortObservation {
    /// Which port, on which listener.
    pub spec: PortSpec,
    /// The process that accepted a TCP connection, if anything did.
    pub occupant: Option<Occupant>,
    /// Whether the thing on the port completed a CQL handshake.
    ///
    /// `false` when the port is free, and `false` when the holder is not ours and
    /// was therefore never asked.
    pub cql_answers: bool,
    /// Whether the handshake was attempted at all.
    ///
    /// A process this install did not start is never sent a CQL frame: the report
    /// says it holds the port, not that it refused to speak CQL.
    pub probed_cql: bool,
    /// Whether this account may signal the holder.
    ///
    /// `false` when the holder runs as another account, which is a report and not
    /// an attempt: a signal that cannot land must not be tried and swallowed.
    pub signalable: bool,
}

impl PortObservation {
    /// Whether a process is holding the port without serving CQL -- the shape of
    /// a node that could not bind.
    #[must_use]
    pub fn collides(&self) -> bool {
        self.occupant.is_some() && !self.cql_answers
    }
}

/// One launchd job, as `launchctl list` reports it.
///
/// The table is what separates a stale duplicate from a process launchd runs: a
/// holder whose pid is in it is supervised, so stopping it would only make
/// launchd start it again. A holder whose pid is in no row is nobody's job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    /// The label, e.g. `com.ferrosa.node1`.
    pub label: String,
    /// Its pid, or `None` when the job is loaded and not running.
    pub pid: Option<u32>,
}

impl Job {
    /// A job with a pid, as a fixture or `launchctl list` states it.
    #[must_use]
    pub fn running(label: impl Into<String>, pid: u32) -> Self {
        Self {
            label: label.into(),
            pid: Some(pid),
        }
    }

    /// A loaded job that is not running.
    #[must_use]
    pub fn not_running(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            pid: None,
        }
    }
}

/// The machine facts a port check needs, in one place so a test can replace them.
///
/// Kept deliberately small: four questions, all of them about the machine. Every
/// decision that follows -- which class a finding is, what consent it needs, what
/// may be stopped -- is made from the returned data in [`crate::repair`], so a
/// fixture table exercises the real decision.
pub trait PortProbe {
    /// Which process accepts a TCP connection on `port`, if any.
    ///
    /// `None` means nothing accepted: the port is free.
    fn occupant(&mut self, port: u16) -> Option<Occupant>;

    /// Whether the listener on `port` answers a CQL handshake.
    fn cql_answers(&mut self, port: u16) -> bool;

    /// Every launchd job this account has loaded, with its pid when running.
    fn jobs(&mut self) -> Vec<Job>;

    /// The account this process runs as, for deciding what can be signalled.
    fn account_uid(&mut self) -> Option<u32>;
}

/// The ports a memory config's contact points name.
///
/// Only the local ones: a contact point on another machine is that machine's
/// port, and this host cannot see its owner.
#[must_use]
pub fn from_memory_config(config: &crate::config::Config) -> Vec<PortSpec> {
    let mut specs = Vec::new();
    for contact_point in &config.ferrosa.contact_points {
        let Some((host, port)) = split_endpoint(contact_point) else {
            continue;
        };
        let spec = PortSpec::new(PortRole::Cql, host, port);
        if spec.is_local() && !specs.contains(&spec) {
            specs.push(spec);
        }
    }
    specs
}

/// The ports a node config states, when the file is readable.
///
/// Two shapes exist in the field and both are read: `[listeners] cql =
/// "<loopback>:<port>"` (what a node config carries) and `[cql] bind =
/// "<loopback>:<port>"` / `[cql] port = <port>` (what the 0.5.x memory configs
/// carry). The literal address is spelled out nowhere here on purpose: the
/// p0-11 guard forbids a hardcoded loopback CQL address anywhere in production
/// source, comments included, and it is right to -- a comment is how one gets
/// copied into code.
/// Only the listeners this command has a story about are taken; a graph or SPARQL
/// port held by someone else is not why CQL failed to open.
#[must_use]
pub fn from_node_config(node_config: &Path) -> Vec<PortSpec> {
    let Ok(text) = std::fs::read_to_string(node_config) else {
        return Vec::new();
    };
    let mut specs: Vec<PortSpec> = Vec::new();
    let mut section = String::new();
    for line in text.lines() {
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed
                .trim_matches(|c| c == '[' || c == ']')
                .trim()
                .to_lowercase();
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim().trim_matches('"'));
        // `[listeners] cql = "host:port"`: the key names the listener.
        let role = if section == "listeners" {
            role_of(key)
        } else {
            // `[cql] bind = "host:port"` or `[cql] port = 9042`: the section does.
            match role_of(&section) {
                Some(role) if key == "bind" || key == "port" || key == "addr" => Some(role),
                _ => None,
            }
        };
        let Some(role) = role else { continue };
        let parsed = match split_endpoint(value) {
            Some((host, port)) => Some(PortSpec::new(role, host, port)),
            // A bare port number is a port on loopback, which is how the node
            // binds unless told otherwise.
            None => value
                .parse::<u16>()
                .ok()
                .map(|port| PortSpec::new(role, "127.0.0.1", port)),
        };
        let Some(spec) = parsed else { continue };
        if spec.is_local() && !specs.iter().any(|seen| seen.port == spec.port) {
            specs.push(spec);
        }
    }
    specs
}

/// The listener a config key names, if this command has a story about it.
fn role_of(key: &str) -> Option<PortRole> {
    match key.to_ascii_lowercase().as_str() {
        "cql" => Some(PortRole::Cql),
        "internode" | "peer" | "storage" => Some(PortRole::Internode),
        "admin" | "control" => Some(PortRole::Admin),
        "http" | "web" => Some(PortRole::Http),
        _ => None,
    }
}

/// `host:port` or `[v6]:port`, split.
#[must_use]
pub fn split_endpoint(endpoint: &str) -> Option<(String, u16)> {
    let endpoint = endpoint.trim();
    let (host, port) = endpoint.rsplit_once(':')?;
    let port = port.trim().parse::<u16>().ok()?;
    let host = host.trim().trim_matches(['[', ']']);
    if host.is_empty() {
        return None;
    }
    Some((host.to_owned(), port))
}

/// Every port that is both configured and local, without duplicates.
///
/// The node configs are read first -- every node the contact points name, not
/// only the first -- so a port that is both a contact point and a declared
/// listener keeps the listener's role: "internode" is a better answer than
/// "CQL" when the node calls it internode.
#[must_use]
pub fn specs_for(config: Option<&crate::config::Config>, node_configs: &[&Path]) -> Vec<PortSpec> {
    let mut specs: Vec<PortSpec> = Vec::new();
    for spec in node_configs.iter().flat_map(|node| from_node_config(node)) {
        if !specs.iter().any(|seen| seen.port == spec.port) {
            specs.push(spec);
        }
    }
    if let Some(config) = config {
        for spec in from_memory_config(config) {
            let known = specs.iter().any(|seen| seen.port == spec.port);
            if !known {
                specs.push(spec);
            }
        }
    }
    specs
}

/// Ask the probe about every port, in configuration order.
///
/// Three rules, and each of them is a way this could otherwise lie:
///
/// - a port nothing accepts is free, and is not asked anything else;
/// - a port held by a binary from `roots` is asked whether it speaks CQL, because
///   that is the difference between a node and a stale duplicate;
/// - a port held by anything else is reported from the connect alone. This command
///   does not send protocol frames to a process it did not start.
#[must_use]
pub fn observe(
    specs: &[PortSpec],
    probe: &mut dyn PortProbe,
    roots: &TrustedRoots,
) -> Vec<PortObservation> {
    specs
        .iter()
        .map(|spec| {
            let occupant = probe.occupant(spec.port);
            let ours = occupant
                .as_ref()
                .is_some_and(|occupant| roots.contains(&occupant.command));
            let probed_cql = match &occupant {
                None => false,
                // An unnamed holder cannot be placed, so the protocol is the only
                // way to tell a node from anything else.
                Some(occupant) => ours || occupant.pid.is_none(),
            };
            let cql_answers = probed_cql && probe.cql_answers(spec.port);
            let signalable = signalable(occupant.as_ref(), probe.account_uid());
            PortObservation {
                spec: spec.clone(),
                occupant,
                cql_answers,
                probed_cql,
                signalable,
            }
        })
        .collect()
}

/// Whether a signal from this account would reach `occupant`.
///
/// Unknown uid on either side is not a reason to refuse on paper: the attempt is
/// made and a refusal is reported. A known difference is.
fn signalable(occupant: Option<&Occupant>, account: Option<u32>) -> bool {
    match occupant {
        None => false,
        Some(occupant) => match (occupant.uid, account) {
            (Some(theirs), Some(ours)) => theirs == ours,
            _ => true,
        },
    }
}

/// Whether a command line names an executable under `root`.
///
/// This is the one test that decides a process may be stopped: a binary from this
/// install root is ours to clean up, and anything else is somebody else's process.
/// The comparison is on the command line's own prefix, not on its first
/// whitespace-separated word, because an install root can contain a space
/// (`/Library/Application Support/FerrosaAI`): splitting there would cut the
/// executable in half and call a process of ours foreign. The prefix has to end at
/// a path separator, so `~/.ferrosa-old/bin/node` is not mistaken for
/// `~/.ferrosa/bin/node`.
#[must_use]
pub fn command_under(command: &str, root: &Path) -> bool {
    let command = command.trim();
    if command.is_empty() {
        return false;
    }
    let root_text = root.to_string_lossy();
    let root_text = root_text.trim_end_matches('/');
    if root_text.is_empty() {
        return false;
    }
    if let Some(rest) = command.strip_prefix(root_text)
        && (rest.is_empty() || rest.starts_with('/'))
    {
        return true;
    }
    // A symlinked install root: compare the resolved forms too, so a binary
    // reached through `/private/var/...` is still recognized as ours.
    let executable = Path::new(command.split_whitespace().next().unwrap_or_default());
    if !executable.is_absolute() {
        return false;
    }
    if executable.starts_with(root) {
        return true;
    }
    match (executable.canonicalize(), root.canonicalize()) {
        (Ok(exe), Ok(root)) => exe.starts_with(root),
        _ => false,
    }
}

/// The command line of `pid`, from the platform, when it can be read.
///
/// Read again at the moment a process is stopped, not only when the plan was
/// printed: between the two, the process can exit and its pid be reused, and the
/// rule that decides a stop is a rule about a command line.
#[must_use]
pub fn command_line(pid: u32) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let text = command_text("ps", &["-o", "command=", "-p", &pid.to_string()]);
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        Some(text.to_owned())
    }
    #[cfg(target_os = "linux")]
    {
        let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let text = bytes
            .split(|byte| *byte == 0)
            .filter(|arg| !arg.is_empty())
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        if text.is_empty() {
            return None;
        }
        Some(text)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

// ─── Signalling ─────────────────────────────────────────────────────────────

/// How a process left, when a stop was attempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// It exited on SIGTERM, inside the grace period.
    Terminated,
    /// It survived SIGTERM and was killed.
    Killed,
}

impl Signal {
    /// The word in the report.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Terminated => "exited on SIGTERM",
            Self::Killed => "ignored SIGTERM and was killed with SIGKILL",
        }
    }
}

/// How often the bounded wait asks whether the pid is still there.
const GRACE_POLL: jiff::SignedDuration = Duration::from_millis(25);

/// The shortest wait after SIGKILL, even when a caller asked for a shorter grace.
const MIN_KILL_WAIT: jiff::SignedDuration = Duration::from_millis(500);

/// Whether a pid is still there, counting a zombie as gone.
///
/// A killed process stays visible to `kill(pid, 0)` until its parent reaps it, so
/// the pid alone does not answer "is it still holding the port": the process state
/// does. Reporting a zombie as running would turn every successful SIGKILL into a
/// timeout.
#[must_use]
pub fn is_running(pid: u32) -> bool {
    matches!(process_state(pid), Some(state) if state != 'Z')
}

/// One letter of process state: `S`, `R`, `Z` for a zombie, or `None` when there is
/// no such process.
fn process_state(pid: u32) -> Option<char> {
    #[cfg(target_os = "macos")]
    {
        let text = command_text("ps", &["-o", "stat=", "-p", &pid.to_string()]);
        text.trim().chars().next()
    }
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Field 3, after `pid (comm)`. The comm can contain spaces and parentheses,
        // so the split is from the right.
        let rest = text.rsplit_once(')').map(|(_, rest)| rest)?;
        rest.split_whitespace().next()?.chars().next()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

/// Stop a process: SIGTERM, a bounded wait, then SIGKILL.
///
/// A stale duplicate gets the grace period to close its listeners and finish what
/// it is writing; one that ignores SIGTERM is killed rather than left holding the
/// port that the supervised job needs. The kernel's refusal is returned as a
/// sentence rather than swallowed: `EPERM` means the holder is another account's
/// process -- root, most often -- and no retry changes that, so it is reported as
/// unactionable instead of as a failure to try harder.
///
/// Only ever called for a pid whose command line was just read and found under the
/// install root: see [`command_under`] and `repair::stop_is_ours`.
pub fn terminate(pid: u32, grace: jiff::SignedDuration) -> Result<Signal, String> {
    if !is_running(pid) {
        return Err(format!(
            "pid {pid} is not running, so nothing was signalled and nothing changed"
        ));
    }
    send_signal(pid, SIGTERM)?;
    if wait_gone(pid, grace) {
        return Ok(Signal::Terminated);
    }
    send_signal(pid, SIGKILL)?;
    if wait_gone(pid, grace.max(MIN_KILL_WAIT)) {
        return Ok(Signal::Killed);
    }
    Err(format!(
        "pid {pid} survived SIGKILL, so the port it holds has not been freed"
    ))
}

/// Wait up to `limit` for a pid to disappear.
fn wait_gone(pid: u32, limit: jiff::SignedDuration) -> bool {
    let deadline = std::time::Instant::now() + limit;
    loop {
        if !is_running(pid) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(GRACE_POLL);
    }
}

#[cfg(unix)]
const SIGTERM: i32 = libc::SIGTERM;
#[cfg(unix)]
const SIGKILL: i32 = libc::SIGKILL;

/// Deliver one signal, translating the kernel's errno into what a person can do.
#[cfg(unix)]
fn send_signal(pid: u32, signal: i32) -> Result<(), String> {
    let name = if signal == SIGKILL {
        "SIGKILL"
    } else {
        "SIGTERM"
    };
    // SAFETY: `kill` takes a pid and a signal number and touches no memory.
    if unsafe { libc::kill(pid as libc::pid_t, signal) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EPERM) => Err(format!(
            "EPERM: pid {pid} belongs to another account, so {name} cannot be delivered to it. \
             This is not a failure to retry: stop it as that account, or leave it running and \
             move the config block that binds the port"
        )),
        Some(libc::ESRCH) => Err(format!("pid {pid} exited before {name} could be sent")),
        _ => Err(format!("{name} to pid {pid} failed: {error}")),
    }
}

/// Elsewhere there is no signal to send.
#[cfg(not(unix))]
fn send_signal(pid: u32, _signal: i32) -> Result<(), String> {
    Err(format!(
        "pid {pid} cannot be signalled on this platform, so nothing was stopped"
    ))
}

/// This account's uid, for deciding whether a signal could land.
#[cfg(unix)]
fn own_uid() -> Option<u32> {
    // SAFETY: `getuid` takes no arguments and cannot fail.
    Some(unsafe { libc::getuid() })
}

/// Elsewhere the account is not known.
#[cfg(not(unix))]
fn own_uid() -> Option<u32> {
    None
}

// ─── The real machine ───────────────────────────────────────────────────────

/// The [`PortProbe`] that reads this machine.
///
/// No dependency, no port scan: one TCP connect per configured port with a
/// timeout short enough to sit inside a dry run, then the platform's own answer
/// about the holder.
#[derive(Debug, Clone)]
pub struct SystemProbe {
    connect_timeout: jiff::SignedDuration,
    read_timeout: jiff::SignedDuration,
    /// `launchctl list`, parsed once, because a host with three systems would
    /// otherwise run it three times.
    jobs: Option<BTreeMap<String, Option<u32>>>,
    /// This account's uid, read once.
    account: Option<Option<u32>>,
}

impl Default for SystemProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemProbe {
    /// A probe with timeouts short enough for a dry run on a person's terminal.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            // Loopback either accepts at once or never will.
            connect_timeout: jiff::SignedDuration::from_millis(200),
            read_timeout: jiff::SignedDuration::from_millis(400),
            jobs: None,
            account: None,
        }
    }

    /// The same probe with explicit timeouts, for a caller that has to be faster
    /// or slower than a loopback connect.
    #[must_use]
    pub const fn with_timeouts(connect_timeout: jiff::SignedDuration, read_timeout: jiff::SignedDuration) -> Self {
        Self {
            connect_timeout,
            read_timeout,
            jobs: None,
            account: None,
        }
    }

    /// A connection to whichever loopback family answers.
    ///
    /// Both are tried: a node bound to `::1` alone is a held port, and concluding
    /// "free" from a refused IPv4 connect is how a collision goes unreported.
    fn connect(&self, port: u16) -> Option<TcpStream> {
        for host in ["127.0.0.1", "::1"] {
            let Ok(mut addresses) = (host, port).to_socket_addrs() else {
                continue;
            };
            let Some(address) = addresses.next() else {
                continue;
            };
            let Ok(stream) = TcpStream::connect_timeout(&address, self.connect_timeout) else {
                continue;
            };
            let _ = stream.set_read_timeout(Some(self.read_timeout));
            let _ = stream.set_write_timeout(Some(self.read_timeout));
            return Some(stream);
        }
        None
    }

    /// The `launchctl list` table for this account, read once.
    fn job_table(&mut self) -> &BTreeMap<String, Option<u32>> {
        if self.jobs.is_none() {
            self.jobs = Some(job_table());
        }
        self.jobs.as_ref().expect("just filled")
    }
}

impl PortProbe for SystemProbe {
    fn occupant(&mut self, port: u16) -> Option<Occupant> {
        // The TCP connect is the authority on "is anything there". The platform
        // lookup only answers "who".
        let stream = self.connect(port)?;
        drop(stream);
        Some(listener(port).unwrap_or_else(Occupant::unknown))
    }

    fn cql_answers(&mut self, port: u16) -> bool {
        let Some(mut stream) = self.connect(port) else {
            return false;
        };
        if stream.write_all(&CQL_OPTIONS).is_err() {
            return false;
        }
        let mut head = [0u8; 9];
        match stream.read_exact(&mut head) {
            Ok(()) => answers_cql(&head),
            Err(_) => false,
        }
    }

    fn jobs(&mut self) -> Vec<Job> {
        self.job_table()
            .iter()
            .map(|(label, pid)| Job {
                label: label.clone(),
                pid: *pid,
            })
            .collect()
    }

    fn account_uid(&mut self) -> Option<u32> {
        *self.account.get_or_insert_with(own_uid)
    }
}

/// A CQL v4 `OPTIONS` request: version, flags, stream 1, opcode 5, length 0.
///
/// `OPTIONS` is the one handshake that changes nothing: it asks a node what it
/// supports, needs no credentials, and is answered before authentication.
pub const CQL_OPTIONS: [u8; 9] = [0x04, 0x00, 0x00, 0x01, 0x05, 0x00, 0x00, 0x00, 0x00];

/// Whether a response header came from a CQL server.
///
/// The direction bit is what separates CQL from everything else: an HTTP server
/// answering our binary frame starts with `H`, and a silent one times out. Within
/// CQL, `ERROR` still counts -- a node that refuses the frame is a node, and the
/// question here is only whether something that speaks CQL owns the port.
#[must_use]
pub fn answers_cql(head: &[u8]) -> bool {
    const RESPONSE: u8 = 0x80;
    const KNOWN_OPCODES: [u8; 5] = [
        0x00, // ERROR
        0x02, // READY
        0x03, // AUTHENTICATE
        0x06, // SUPPORTED
        0x08, // EVENT
    ];
    head.len() >= 5 && head[0] & RESPONSE != 0 && KNOWN_OPCODES.contains(&head[4])
}

/// The process listening on `port`, from the platform's own table.
#[cfg(target_os = "macos")]
fn listener(port: u16) -> Option<Occupant> {
    let pid = command_text(
        "lsof",
        &["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-t"],
    )
    .lines()
    .next()
    .map(str::trim)
    .and_then(|pid| pid.parse::<u32>().ok())?;
    let command =
        command_line(pid).unwrap_or_else(|| "(the command line could not be read)".to_owned());
    Some(Occupant {
        pid: Some(pid),
        command,
        uid: uid_of(pid),
    })
}

/// The process listening on `port`, from `/proc`.
#[cfg(target_os = "linux")]
fn listener(port: u16) -> Option<Occupant> {
    let table = command_text("ss", &["-ltnp"]);
    let needle = format!(":{port}");
    let pid = table
        .lines()
        .find(|line| {
            line.split_whitespace()
                .nth(3)
                .is_some_and(|local| local.ends_with(&needle))
        })
        .and_then(|line| {
            let at = line.find("pid=")?;
            let digits: String = line[at + 4..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            digits.parse::<u32>().ok()
        })?;
    let command =
        command_line(pid).unwrap_or_else(|| "(the command line could not be read)".to_owned());
    Some(Occupant {
        pid: Some(pid),
        command,
        uid: uid_of(pid),
    })
}

/// The account a pid runs as, from the platform.
#[cfg(target_os = "macos")]
fn uid_of(pid: u32) -> Option<u32> {
    command_text("ps", &["-o", "uid=", "-p", &pid.to_string()])
        .trim()
        .parse()
        .ok()
}

/// The account a pid runs as, from `/proc/<pid>/status`.
#[cfg(target_os = "linux")]
fn uid_of(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|uid| uid.parse().ok())
}

/// Elsewhere the account is not read, which reads as "cannot tell".
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn uid_of(_pid: u32) -> Option<u32> {
    None
}

/// Elsewhere: a port can be seen to accept, but not who holds it.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn listener(_port: u16) -> Option<Occupant> {
    None
}

/// A command's stdout, or empty when it cannot run.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn command_text(program: &str, args: &[&str]) -> String {
    std::process::Command::new(program)
        .args(args)
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default()
}

/// `launchctl list`, as label -> pid (or no pid when the job is loaded but idle).
///
/// Read from the table rather than per label: `launchctl list <label>` prints a
/// property dictionary, which would need a second parser for the same fact.
#[cfg(target_os = "macos")]
fn job_table() -> BTreeMap<String, Option<u32>> {
    let table = command_text("launchctl", &["list"]);
    let mut jobs = BTreeMap::new();
    for line in table.lines().skip(1) {
        // "PID<TAB>Status<TAB>Label", with "-" for a job that is not running.
        let mut fields = line.split_whitespace();
        let pid = fields.next();
        let _status = fields.next();
        let label = fields.next();
        if let (Some(pid), Some(label)) = (pid, label) {
            jobs.insert(label.to_owned(), pid.parse::<u32>().ok());
        }
    }
    jobs
}

/// Elsewhere launchd does not exist, so no job is known.
#[cfg(not(target_os = "macos"))]
fn job_table() -> BTreeMap<String, Option<u32>> {
    BTreeMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    // ── config parsing ──────────────────────────────────────────────────

    #[test]
    fn a_local_contact_point_becomes_a_cql_port_and_a_remote_one_does_not() {
        let body = "[ferrosa]\ncontact_points = [\"localhost:19042\", \"proxy.example:9042\"]\n\
                    keyspace = \"agent_memory\"\n";
        let config = crate::config::parse_config(body).expect("config");
        let specs = from_memory_config(&config);
        assert_eq!(specs.len(), 1, "{specs:?}");
        assert_eq!(specs[0].role, PortRole::Cql);
        assert_eq!(specs[0].port, 19042);
    }

    #[test]
    fn a_listeners_block_names_the_ports_by_role() {
        let home = tempfile::tempdir().expect("home");
        let path = home.path().join("ferrosa.toml");
        std::fs::write(
            &path,
            "[listeners]\ncql = \"127.0.0.1:17000\"\ninternode = \"127.0.0.1:17001\"\n\
             admin = \"127.0.0.1:17002\"\nhttp = \"127.0.0.1:17003\"\n\
             sparql = \"127.0.0.1:18080\"\n",
        )
        .expect("write");
        let specs = from_node_config(&path);
        let ports: Vec<(PortRole, u16)> = specs.iter().map(|s| (s.role, s.port)).collect();
        assert_eq!(
            ports,
            vec![
                (PortRole::Cql, 17000),
                (PortRole::Internode, 17001),
                (PortRole::Admin, 17002),
                (PortRole::Http, 17003),
            ],
            "a sparql port is not why CQL failed to open"
        );
    }

    #[test]
    fn the_old_cql_bind_shape_is_read_too() {
        let home = tempfile::tempdir().expect("home");
        let path = home.path().join("ferrosa.toml");
        std::fs::write(
            &path,
            "[cql]\nbind = \"127.0.0.1:9042\"\nauth_enabled = false\n\
             [internode]\nport = 7000\n",
        )
        .expect("write");
        let specs = from_node_config(&path);
        let ports: Vec<(PortRole, u16)> = specs.iter().map(|s| (s.role, s.port)).collect();
        assert_eq!(
            ports,
            vec![(PortRole::Cql, 9042), (PortRole::Internode, 7000)]
        );
    }

    #[test]
    fn a_node_config_that_cannot_be_read_names_no_port() {
        assert!(from_node_config(Path::new("/nonexistent/ferrosa.toml")).is_empty());
    }

    // ── the one rule that decides a stop ────────────────────────────────

    #[test]
    fn a_command_under_the_install_root_is_ours_and_a_sibling_is_not() {
        let root = Path::new("/Users/someone/.ferrosa");
        assert!(command_under(
            "/Users/someone/.ferrosa/bin/ferrosa-v2026.10.15.0623 --config x.toml",
            root
        ));
        assert!(command_under(
            "/Users/someone/.ferrosa/bin/ferrosa-memory",
            root
        ));
        assert!(
            !command_under(
                "/Users/someone/.ferrosa-old/bin/ferrosa-node --config x.toml",
                root
            ),
            "a sibling directory is not this install"
        );
        assert!(!command_under(
            "/System/Library/CoreServices/ControlCenter.app/Contents/MacOS/ControlCenter",
            root
        ));
        assert!(
            !command_under("ferrosa-node --config x.toml", root),
            "no path, no proof"
        );
        assert!(!command_under("", root));
    }

    // ── the handshake, as bytes ──────────────────────────────────────────

    #[test]
    fn a_cql_supported_response_is_recognized_and_an_http_one_is_not() {
        // SUPPORTED (0x06), response direction, stream 1, length 0.
        assert!(answers_cql(&[
            0x84, 0x00, 0x00, 0x01, 0x06, 0x00, 0x00, 0x00, 0x00
        ]));
        // ERROR still means a CQL server is there.
        assert!(answers_cql(&[
            0x84, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x08
        ]));
        // "HTTP/1.1" from something that is not a database.
        assert!(!answers_cql(b"HTTP/1.1 "));
        // Our own request, echoed back by a proxy that does not speak CQL.
        assert!(!answers_cql(&CQL_OPTIONS));
        assert!(!answers_cql(&[0x84, 0x00]));
    }

    // ── the same code against a real listening socket ───────────────────

    /// A listener that answers everything with `body`, on a port the OS chose.
    ///
    /// The thread owns the socket for the rest of the test binary's life, so the
    /// port stays held while the assertions run.
    fn serve(body: &'static [u8]) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut request = [0u8; 9];
                let _ = stream.read_exact(&mut request);
                let _ = stream.write_all(body);
                let _ = stream.flush();
            }
        });
        port
    }

    #[test]
    fn a_real_socket_that_does_not_speak_cql_is_reported_as_occupied_and_not_cql() {
        let port = serve(b"HTTP/1.1 400 Bad Request\r\n\r\n");
        let mut probe =
            SystemProbe::with_timeouts(Duration::from_millis(500), Duration::from_millis(500));
        let occupant = probe.occupant(port).expect("something accepts");
        assert!(
            !probe.cql_answers(port),
            "an HTTP server on the CQL port does not answer CQL"
        );
        // The owner lookup is the real one on this machine: the test process is
        // the listener's process, so the pid it reports is this test's pid.
        if cfg!(any(target_os = "macos", target_os = "linux")) {
            assert_eq!(occupant.pid, Some(std::process::id()), "{occupant:?}");
        }
    }

    #[test]
    fn a_real_socket_that_speaks_cql_answers() {
        let port = serve(&[0x84, 0x00, 0x00, 0x01, 0x06, 0x00, 0x00, 0x00, 0x00]);
        let mut probe =
            SystemProbe::with_timeouts(Duration::from_millis(500), Duration::from_millis(500));
        assert!(probe.occupant(port).is_some(), "the port is held");
        assert!(probe.cql_answers(port), "a SUPPORTED answer is CQL");
    }

    #[test]
    fn a_port_nothing_listens_on_is_free_even_on_this_machine() {
        let mut probe =
            SystemProbe::with_timeouts(Duration::from_millis(100), Duration::from_millis(100));
        // Bind and drop, so the port was real and is now closed. Another test in this
        // binary can take an ephemeral port between the drop and the connect, so a
        // few candidates are offered and the first one that is still free is the
        // subject; that keeps the assertion about this machine honest without
        // pretending the kernel reserves the number.
        let mut free = None;
        for _ in 0..8 {
            let port = {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
                listener.local_addr().expect("addr").port()
            };
            if probe.occupant(port).is_none() {
                free = Some(port);
                break;
            }
        }
        let port = free.expect(
            "every one of 8 freshly released ephemeral ports was taken again before it \
             could be probed; the free-port assertion has no subject",
        );
        assert!(
            probe.occupant(port).is_none(),
            "nothing is listening on {port}"
        );
        assert!(!probe.cql_answers(port));
    }

    // ── the matrix the platform has to get right ────────────────────────

    /// A process this install did not start is asked nothing but "does the socket
    /// accept": no CQL frame is sent to it. Reported from the connect alone.
    #[test]
    fn a_foreign_owner_is_not_probed_beyond_the_connect() {
        #[derive(Default)]
        struct Table {
            asked_cql: Vec<u16>,
        }
        impl PortProbe for Table {
            fn occupant(&mut self, _port: u16) -> Option<Occupant> {
                Some(Occupant {
                    pid: Some(887),
                    command: "/usr/local/bin/redis-server *:17000".to_owned(),
                    // Root's process, this account's probe: a signal would be
                    // refused with EPERM, so the report has to say so up front.
                    uid: Some(0),
                })
            }
            fn cql_answers(&mut self, port: u16) -> bool {
                self.asked_cql.push(port);
                true
            }
            fn jobs(&mut self) -> Vec<Job> {
                Vec::new()
            }
            fn account_uid(&mut self) -> Option<u32> {
                Some(501)
            }
        }
        let mut table = Table::default();
        let observed = observe(
            &[PortSpec::new(PortRole::Cql, "127.0.0.1", 17000)],
            &mut table,
            &TrustedRoots::new("/h/.ferrosa"),
        );
        assert!(
            table.asked_cql.is_empty(),
            "a process this install did not start is never asked to speak CQL"
        );
        assert!(!observed[0].probed_cql, "the connect is all we did");
        assert!(!observed[0].cql_answers);
        assert!(
            !observed[0].signalable,
            "a foreign process is not ours to signal"
        );
    }

    /// A listener bound to `::1` only: the connect must try both loopback families,
    /// or a busy port reads as free.
    #[test]
    fn an_ipv6_only_listener_is_occupied_not_free() {
        // An IPv6 loopback is a prerequisite of this test, not an option: a host
        // without one cannot show the probe trying both families.
        let listener = TcpListener::bind("[::1]:0")
            .expect("bind [::1]:0 -- this test needs an IPv6 loopback on the host");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            }
        });
        let mut probe =
            SystemProbe::with_timeouts(Duration::from_millis(500), Duration::from_millis(500));
        assert!(
            probe.occupant(port).is_some(),
            "a v6-only listener on port {port} is not a free port"
        );
    }

    /// SIGTERM, a bounded wait, then SIGKILL: a stale duplicate that ignores the
    /// first signal must not be left holding the port.
    #[test]
    fn a_process_that_ignores_sigterm_is_killed_after_the_grace_period() {
        #[cfg(unix)]
        {
            use std::io::Read;
            use std::os::fd::AsRawFd;
            use std::os::unix::process::CommandExt;
            use std::process::{Child, Command, Stdio};

            // Own a private group so a failing assertion also cleans up a
            // fixture descendant; production terminate still targets one PID.
            struct Fixture {
                child: Child,
                cleanup_needed: bool,
            }
            impl Drop for Fixture {
                fn drop(&mut self) {
                    if self.cleanup_needed {
                        let group = i32::try_from(self.child.id()).expect("owned fixture PID");
                        // This group was created exclusively by this fixture.
                        unsafe { libc::kill(-group, libc::SIGKILL) };
                        let _ = self.child.wait();
                    }
                }
            }
            let mut fixture = Fixture {
                child: Command::new("/bin/sh")
                    .args(["-c", "trap '' TERM; printf R; exec sleep 30"])
                    .process_group(0)
                    .stdout(Stdio::piped())
                    .spawn()
                    .expect("spawn a process that ignores SIGTERM"),
                cleanup_needed: true,
            };
            let mut output = fixture.child.stdout.take().expect("readiness pipe");
            let mut ready = [0; 1];
            output
                .read_exact(&mut ready)
                .expect("the ignored SIGTERM disposition is installed");
            assert_eq!(ready, *b"R");
            let pid = fixture.child.id();
            let signal = terminate(pid, Duration::from_millis(300)).expect("terminate");
            fixture.child.wait().expect("reap the owned fixture");
            assert_eq!(
                signal,
                Signal::Killed,
                "an ignored SIGTERM requires SIGKILL"
            );
            assert!(!is_running(pid), "pid {pid} must be gone");

            // Parent exit alone is insufficient: an orphaned sleep can keep a
            // test runner's output pipe alive. Check EOF without a timing guess.
            let fd = output.as_raw_fd();
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            assert!(flags >= 0, "read fixture pipe flags");
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
                0
            );
            let eof = output.read(&mut ready);
            assert!(
                matches!(eof, Ok(0)),
                "a fixture descendant still owns the output pipe: {eof:?}"
            );
            fixture.cleanup_needed = false;
        }
        #[cfg(not(unix))]
        panic!("this active process-signalling fixture requires a POSIX shell");
    }

    /// The installer's own root is trusted: a node started from
    /// `/Library/Application Support/FerrosaAI` is still ours to clean up.
    #[test]
    fn the_installer_root_is_trusted_too() {
        let roots = TrustedRoots::new("/h/.ferrosa");
        assert!(roots.contains("/h/.ferrosa/bin/ferrosa-node --config /h/.ferrosa/config/x"));
        assert!(
            roots.contains("/Library/Application Support/FerrosaAI/bin/ferrosa-node --config x")
        );
        assert!(!roots.contains("/usr/local/bin/something-else --daemon"));
        assert!(!roots.contains("/h/.ferrosa-old/bin/ferrosa-node"));
    }

    #[test]
    fn observe_asks_only_about_occupied_ports_and_never_guesses() {
        #[derive(Default)]
        struct Table {
            occupants: BTreeMap<u16, Occupant>,
            cql: BTreeMap<u16, bool>,
            asked_cql: Vec<u16>,
        }
        impl PortProbe for Table {
            fn occupant(&mut self, port: u16) -> Option<Occupant> {
                self.occupants.get(&port).cloned()
            }
            fn cql_answers(&mut self, port: u16) -> bool {
                self.asked_cql.push(port);
                self.cql.get(&port).copied().unwrap_or(false)
            }
            fn jobs(&mut self) -> Vec<Job> {
                Vec::new()
            }
            fn account_uid(&mut self) -> Option<u32> {
                Some(501)
            }
        }
        let mut table = Table::default();
        table.occupants.insert(
            17000,
            Occupant {
                pid: Some(42),
                // Under the install root the plan names, so this holder is ours and
                // is the one port worth asking about the protocol.
                command: "/h/.ferrosa/bin/ferrosa-node --config x.toml".to_owned(),
                uid: Some(501),
            },
        );
        let specs = [
            PortSpec::new(PortRole::Cql, "127.0.0.1", 17000),
            PortSpec::new(PortRole::Cql, "127.0.0.1", 17001),
        ];
        let observed = observe(&specs, &mut table, &TrustedRoots::new("/h/.ferrosa"));
        assert_eq!(observed.len(), 2);
        assert!(observed[0].collides());
        assert!(!observed[1].collides(), "a free port is not a collision");
        assert_eq!(
            table.asked_cql,
            vec![17000],
            "a free port needs no handshake"
        );
    }
}
