//! Module: gather the runtime picture `doctor` reports, from this machine.
//!
//! `ferrosa_memory_core::doctor_bundle` decides what the report SAYS; this
//! decides what it is told. The split is deliberate: the parsers below are pure
//! functions over captured command output, so the report's honesty about a
//! launchd domain, an `ss` listing or an unreadable log is tested against the
//! real shapes those commands print, not against this laptop's state.
//!
//! Every probe here fails soft. A host without `lsof`, a launchctl that refuses,
//! a log directory that was never created: each becomes a `None` plus a reason,
//! and the report carries on. A doctor that dies on the machine it was meant to
//! diagnose has no value at all.
//!
//! Correctness: Correct when each parser accepts the real output shape of the
//! command it names, and a command that cannot run yields an error string rather
//! than an empty list that reads as "nothing is there".
//! Last revised: 2026-10-21
//! Last changed: Created -- the collector behind the runtime report.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use ferrosa_memory_core::discovery;
use ferrosa_memory_core::doctor_bundle::{Cql, FileFacts, Job, Listener, LogWindow, Sources};

/// How many log lines the report carries by default.
pub const DEFAULT_LOG_LINES: usize = 50;

/// What the caller knows before any probe runs.
pub struct Inputs<'a> {
    /// The discovered system.
    pub system: &'a discovery::DiscoveredSystem,
    /// The install root, so a listener can be attributed to this install.
    pub install_root: &'a Path,
    /// The data directory the plan names.
    pub data_dir: &'a Path,
    /// The log directory the plan names.
    pub log_dir: &'a Path,
    /// This account's uid, when known.
    pub uid: Option<u32>,
    /// How many log lines to carry.
    pub log_lines: usize,
    /// The CQL probe already run by the caller, if any.
    pub cql: Option<Cql>,
    /// The supervisor jobs the caller already knows about, when it knows them.
    ///
    /// `None` asks this host. That answer is the one thing here that cannot be
    /// the same on every machine — a launchd label exists on macOS and the
    /// systemd unit exists on Linux — so a caller that must not inherit the
    /// machine's init system passes the jobs it decided on instead.
    pub supervisor: Option<&'a [Job]>,
}

/// Gather everything the report can know about this system.
#[must_use]
pub fn gather(inputs: &Inputs<'_>) -> Sources {
    let host = hostname();
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| format!("uid {}", inputs.uid.unwrap_or(0)));

    let processes = ps_listing();
    let commands = parse_ps(&processes);
    let (listeners, listener_problem) = listening_sockets(&commands);

    let config = inputs.system.memory_config.clone();
    let node_config = inputs.system.node_config.clone();
    let (config_text, config_problem) = read_optional(config.as_deref(), "memory config");
    let (node_text, node_problem) = read_optional(node_config.as_deref(), "node config");

    let (binary, pid, started, uptime) = running_process(&commands, config.as_deref());
    let jobs = match inputs.supervisor {
        Some(known) => known.to_vec(),
        None => supervisor_jobs(inputs.system),
    };
    let no_supervisor = jobs.is_empty();

    let mut files = Vec::new();
    if let Some(path) = &config {
        files.push(file_facts("memory config", path, false));
    }
    if let Some(path) = &node_config {
        files.push(file_facts("node config", path, false));
    }
    if let Some(path) = config_text
        .as_deref()
        .and_then(|body| ferrosa_memory_core::doctor_bundle::stated(body, "server", "auth_file"))
    {
        let auth_path = PathBuf::from(path.trim().trim_matches('"'));
        files.push(file_facts("http auth file", &auth_path, true));
    }
    files.push(file_facts("data directory", inputs.data_dir, false));
    files.push(file_facts("log directory", inputs.log_dir, false));

    let log = log_window(inputs.system, inputs.log_dir, inputs.log_lines);

    Sources {
        collected_at: now_rfc3339(),
        host,
        user,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        git_describe: ferrosa_memory_core::telemetry::build_git_sha().map(str::to_owned),
        binary,
        pid,
        started,
        uptime,
        config,
        config_chosen_by: inputs
            .system
            .sources
            .iter()
            .map(|source| source.label())
            .collect::<Vec<_>>()
            .join(", "),
        node_config,
        config_text,
        node_config_text: node_text,
        config_problem: config_problem.or(node_problem),
        listeners,
        listener_problem,
        jobs,
        no_supervisor,
        files,
        log,
        cql: inputs.cql.clone(),
        install_root: Some(inputs.install_root.to_path_buf()),
        data_dir: Some(inputs.data_dir.to_path_buf()),
        log_dir: Some(inputs.log_dir.to_path_buf()),
        uid: inputs.uid,
    }
}

/// Ask the node what it is: the CQL handshake, and the metadata it will give up.
///
/// The protocol and cluster name come from `system.local` rather than from the
/// negotiated session because the driver does not expose the negotiated version;
/// reporting the node's own advertisement is honest, calling it "negotiated"
/// would not be.
#[must_use]
pub fn handshake(
    config: &ferrosa_memory_core::config::Config,
    runtime: &mut tokio::runtime::Runtime,
) -> Cql {
    let endpoint = config.ferrosa.contact_points.join(", ");
    let outcome = runtime.block_on(async {
        let session = ferrosa_memory_core::cql_storage::connect_session(
            &config.ferrosa,
            &config.ferrosa.username,
            &config.ferrosa.password,
        )
        .await?;
        ferrosa_memory_core::cql_storage::query_cluster_info(
            session.as_ref(),
            &config.ferrosa.keyspace,
        )
        .await
    });
    match outcome {
        Ok(info) => Cql::Reached {
            endpoint,
            protocol: info.native_protocol_version,
            cluster_name: info.cluster_name,
            schema_version: info.schema_version,
        },
        Err(error) => Cql::Unreachable {
            detail: format!("{endpoint}: {error:#}"),
        },
    }
}

// ─── Pure parsers ────────────────────────────────────────────────────────────

/// `ps -Ao pid,command` into pid -> full command line.
///
/// The full argv matters: `lsof` truncates a process name to sixteen characters,
/// and `ferrosa-memory-mcp` cut at sixteen is indistinguishable from `ferrosa` by
/// prefix. Attributing the listener to the wrong binary is how a report blames
/// the node for the memory server's port.
#[must_use]
pub fn parse_ps(listing: &str) -> BTreeMap<u32, String> {
    listing
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let (pid, command) = line.split_once(char::is_whitespace)?;
            let pid: u32 = pid.parse().ok()?;
            Some((pid, command.trim().to_owned()))
        })
        .collect()
}

/// Split `host:port`, tolerating `*:port`, `[::1]:port` and a bare port.
fn split_endpoint(raw: &str) -> Option<(String, u16)> {
    match raw.rsplit_once(':') {
        Some((host, port)) => {
            let port: u16 = port.parse().ok()?;
            let host = host.trim_matches(|c| c == '[' || c == ']');
            let host = match host {
                "" | "*" => "0.0.0.0".to_owned(),
                other => other.to_owned(),
            };
            Some((host, port))
        }
        // `ss` prints a bare `*` for an unbound address in some versions.
        None => raw.parse().ok().map(|port| ("0.0.0.0".to_owned(), port)),
    }
}

/// `lsof -nP -iTCP -sTCP:LISTEN -Fpcn`, joined with a `ps` table.
///
/// The field form is used rather than the column form because process names and
/// IPv6 addresses both contain spaces and colons in the column form.
#[must_use]
pub fn parse_lsof_fields(fields: &str, commands: &BTreeMap<u32, String>) -> Vec<Listener> {
    let mut listeners = Vec::new();
    let mut pid: Option<u32> = None;
    // lsof prints one `n` per socket inside a `p` block, so each `n` is emitted as
    // it is read. Buffering until the next `p` keeps only the last socket of each
    // process -- which is how the listener that mattered went missing.
    for line in fields.lines() {
        let Some((tag, rest)) = line.split_at_checked(1) else {
            continue;
        };
        match tag {
            "p" => pid = rest.trim().parse().ok(),
            "n" => {
                let (Some(pid), Some((addr, port))) = (pid, split_endpoint(rest.trim())) else {
                    continue;
                };
                let command = commands
                    .get(&pid)
                    .cloned()
                    .unwrap_or_else(|| "(command not readable)".to_owned());
                listeners.push(Listener::new(&addr, port, pid, &command));
            }
            // `c` is the truncated command name; `ps` has the real argv, so it is
            // never trusted for attribution.
            _ => {}
        }
    }
    listeners
}

/// `ss -ltnp` lines, joined with a `ps` table.
#[must_use]
pub fn parse_ss(listing: &str, commands: &BTreeMap<u32, String>) -> Vec<Listener> {
    let mut listeners = Vec::new();
    for line in listing.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() < 4 || !tokens[0].eq_ignore_ascii_case("LISTEN") {
            continue;
        }
        let Some((addr, port)) = split_endpoint(tokens[3]) else {
            continue;
        };
        // `users:(("ferrosa",pid=4242,fd=12))` -- absent without root or CAP_NET_ADMIN.
        let pid = line
            .split("pid=")
            .nth(1)
            .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|digits| digits.parse::<u32>().ok());
        let Some(pid) = pid else { continue };
        let command = commands
            .get(&pid)
            .cloned()
            .unwrap_or_else(|| "(command not readable)".to_owned());
        listeners.push(Listener::new(&addr, port, pid, &command));
    }
    listeners
}

/// `launchctl list <label>` into a job.
///
/// launchd reports no restart count, so `restarts` stays `None` rather than being
/// derived from anything: a number that looks measured and is not is worse than
/// "not reported".
#[must_use]
pub fn parse_launchctl(label: &str, body: &str) -> Job {
    let field = |key: &str| -> Option<String> {
        let needle = format!("\"{key}\" = ");
        body.lines()
            .find(|line| line.trim_start().starts_with(&needle))
            .map(|line| {
                line.trim_start()
                    .trim_start_matches(&needle)
                    .trim_end_matches(';')
                    .trim()
                    .trim_matches('"')
                    .to_owned()
            })
    };
    let pid = field("PID").and_then(|pid| pid.parse::<u32>().ok());
    let last_exit = field("LastExitStatus").and_then(|code| code.parse::<i32>().ok());
    let loaded = body.contains('{');
    let state = match (pid, last_exit) {
        (Some(pid), _) => format!("running (pid {pid})"),
        (None, Some(0)) => "loaded, not running (last exit 0)".to_owned(),
        (None, Some(code)) => format!("loaded, not running (last exit {code})"),
        (None, None) => "loaded, not running (launchd reported no pid or exit)".to_owned(),
    };
    Job {
        name: label.to_owned(),
        mechanism: "launchd".to_owned(),
        loaded,
        state,
        last_exit,
        restarts: None,
        problem: if loaded {
            None
        } else {
            Some(format!(
                "`launchctl list {label}` printed no job dictionary: the label is not loaded"
            ))
        },
    }
}

/// `systemctl --user show <unit> -p ...` into a job.
#[must_use]
pub fn parse_systemctl(unit: &str, body: &str) -> Job {
    let field = |key: &str| -> Option<String> {
        body.lines()
            .find_map(|line| line.strip_prefix(&format!("{key}=")))
            .map(|value| value.trim().to_owned())
    };
    let active = field("ActiveState").unwrap_or_else(|| "(unknown)".to_owned());
    let sub = field("SubState").unwrap_or_default();
    let loaded = field("LoadState").map_or(active != "inactive", |state| state != "not-found");
    Job {
        name: unit.to_owned(),
        mechanism: "systemd".to_owned(),
        loaded,
        state: if sub.is_empty() {
            active
        } else {
            format!("{active}/{sub}")
        },
        last_exit: field("ExecMainStatus").and_then(|code| code.parse::<i32>().ok()),
        restarts: field("NRestarts").and_then(|count| count.parse::<u32>().ok()),
        problem: if loaded {
            None
        } else {
            Some(format!(
                "`systemctl show {unit}` reported LoadState=not-found"
            ))
        },
    }
}

// ─── The probes ──────────────────────────────────────────────────────────────

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    Command::new(program)
        .args(args)
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .map_err(|error| format!("could not run `{program}`: {error}"))
}

fn hostname() -> String {
    run("hostname", &[])
        .map(|text| text.trim().to_owned())
        .ok()
        .filter(|text| !text.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "(host name not readable)".to_owned())
}

fn now_rfc3339() -> String {
    jiff::Timestamp::now().to_string()
}

fn ps_listing() -> String {
    run("ps", &["-Ao", "pid,command"]).unwrap_or_default()
}

/// Listening TCP sockets, and why they could not be listed when they could not.
fn listening_sockets(commands: &BTreeMap<u32, String>) -> (Vec<Listener>, Option<String>) {
    // macOS. The field form avoids the column form's ambiguity around IPv6.
    if let Ok(fields) = run("lsof", &["-nP", "-iTCP", "-sTCP:LISTEN", "-Fpcn"]) {
        return (parse_lsof_fields(&fields, commands), None);
    }
    // Linux.
    if let Ok(listing) = run("ss", &["-ltnp"]) {
        return (parse_ss(&listing, commands), None);
    }
    (
        Vec::new(),
        Some(
            "neither `lsof` nor `ss` could be run, so no listening socket is known. This is \
             not the same as nothing listening."
                .to_owned(),
        ),
    )
}

/// Read a file, distinguishing "absent" from "unreadable" from "read".
fn read_optional(path: Option<&Path>, role: &str) -> (Option<String>, Option<String>) {
    let Some(path) = path else {
        return (None, None);
    };
    match std::fs::read_to_string(path) {
        Ok(body) => (Some(body), None),
        Err(error) => (
            None,
            Some(format!("could not read {role} {}: {error}", path.display())),
        ),
    }
}

/// The memory server's own process, as `ps` describes it.
///
/// Matched by the config it was given on its command line, because that is the
/// identity that matters: a host can run several, and the one answering a
/// different config is not this system.
fn running_process(
    commands: &BTreeMap<u32, String>,
    config: Option<&Path>,
) -> (Option<PathBuf>, Option<u32>, Option<String>, Option<String>) {
    let wanted = config.map(|path| path.display().to_string());
    let candidate = commands.iter().find(|(_, command)| {
        if !command.contains("ferrosa-memory") {
            return false;
        }
        match &wanted {
            Some(path) => command.contains(path.as_str()),
            // No config named: only accept the serving binary, not this doctor.
            None => !command.contains(" ferrosa-memory doctor") && !command.contains(" doctor"),
        }
    });
    let Some((pid, command)) = candidate else {
        return (None, None, None, None);
    };
    let pid = *pid;
    // argv[0] is the binary; anything after it is arguments.
    let binary = command
        .split_whitespace()
        .next()
        .map(PathBuf::from)
        .filter(|_| !command.starts_with('/') || command.contains('/'));

    let timing = run("ps", &["-p", &pid.to_string(), "-o", "lstart=,etime="]).unwrap_or_default();
    let timing = timing.trim();
    // `lstart` is five whitespace-separated words, `etime` the last token after it.
    let (started, uptime) = match timing.rsplit_once(char::is_whitespace) {
        Some((head, tail)) if !head.trim().is_empty() => {
            (Some(head.trim().to_owned()), Some(tail.trim().to_owned()))
        }
        _ => (None, None),
    };
    (binary, Some(pid), started, uptime)
}

/// The supervisor jobs, or none.
fn supervisor_jobs(system: &discovery::DiscoveredSystem) -> Vec<Job> {
    let mut jobs = Vec::new();
    if let Some(label) = &system.launchd_label {
        match run("launchctl", &["list", label]) {
            Ok(body) => jobs.push(parse_launchctl(label, &body)),
            Err(error) => jobs.push(Job {
                name: label.clone(),
                mechanism: "launchd".to_owned(),
                loaded: false,
                state: "unknown".to_owned(),
                last_exit: None,
                restarts: None,
                problem: Some(format!(
                    "the job is named by a plist but its state could not be read: {error}"
                )),
            }),
        }
        return jobs;
    }
    // A host with the job's files but no label may still run a systemd unit. The
    // unit name is the one systemd/ferrosa-memory.service is installed under.
    if cfg!(target_os = "linux")
        && let Ok(body) = run(
            "systemctl",
            &[
                "--user",
                "show",
                "ferrosa-memory.service",
                "-p",
                "ActiveState,SubState,ExecMainStatus,NRestarts,LoadState",
            ],
        )
    {
        jobs.push(parse_systemctl("ferrosa-memory.service", &body));
    }
    jobs
}

/// Owner, mode, size and mtime, or why the filesystem would not say.
fn file_facts(role: &str, path: &Path, secret: bool) -> FileFacts {
    match std::fs::metadata(path) {
        Ok(metadata) => {
            #[cfg(unix)]
            let (uid, mode, size, mtime) =
                {
                    use std::os::unix::fs::MetadataExt as _;
                    (
                        Some(metadata.uid()),
                        Some(metadata.mode()),
                        Some(metadata.size()),
                        Some(jiff::Timestamp::from_second(metadata.mtime()).map_or_else(
                            |_| "(unreadable time)".to_owned(),
                            |when| when.to_string(),
                        )),
                    )
                };
            #[cfg(not(unix))]
            let (uid, mode, size, mtime) = (None, None, Some(metadata.len()), None);
            let owner = uid.map(|uid| owner_name(uid, path));
            FileFacts {
                role: role.to_owned(),
                path: path.to_path_buf(),
                owner,
                uid,
                mode,
                size,
                mtime,
                secret,
                problem: None,
            }
        }
        Err(error) => FileFacts {
            role: role.to_owned(),
            path: path.to_path_buf(),
            owner: None,
            uid: None,
            mode: None,
            size: None,
            mtime: None,
            secret,
            problem: Some(format!("{error}")),
        },
    }
}

/// The account a uid belongs to, as `ls` would print it.
///
/// Shelled out rather than linked against `getpwuid` so the report survives a
/// directory service that is slow or wedged: a timeout here costs a name, not the
/// whole run.
fn owner_name(uid: u32, path: &Path) -> String {
    let flag = if cfg!(target_os = "macos") {
        "-f"
    } else {
        "-c"
    };
    let format = if cfg!(target_os = "macos") {
        "%Su"
    } else {
        "%U"
    };
    run("stat", &[flag, format, &path.display().to_string()])
        .map(|name| name.trim().to_owned())
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("uid {uid}"))
}

/// The memory server's own log: the plist's stdout when it names one, else the
/// newest `*.log` in the log directory, else the path that was expected.
fn log_window(system: &discovery::DiscoveredSystem, log_dir: &Path, limit: usize) -> LogWindow {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(plist) = &system.plist
        && let Ok(body) = std::fs::read_to_string(plist)
        && let Some(node) = discovery::parse_plist(&body)
    {
        for key in ["StandardOutPath", "StandardErrorPath"] {
            if let Some(path) = node.get(key).and_then(discovery::Node::as_string) {
                candidates.push(PathBuf::from(path));
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(log_dir) {
        let mut found: Vec<(std::time::SystemTime, PathBuf)> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
            .filter_map(|path| {
                let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
                Some((modified, path))
            })
            .collect();
        found.sort_by_key(|(modified, _path)| std::cmp::Reverse(*modified));
        candidates.extend(found.into_iter().map(|(_, path)| path));
    }

    let expected = candidates
        .first()
        .cloned()
        .unwrap_or_else(|| log_dir.join("memory-mcp.log"));

    for path in &candidates {
        if let Ok(body) = std::fs::read_to_string(path) {
            let lines: Vec<String> = body
                .lines()
                .rev()
                .take(limit)
                .map(str::to_owned)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            return LogWindow {
                path: path.clone(),
                present: true,
                lines,
                errors: 0,
                warnings: 0,
                restarts: 0,
                problem: None,
            };
        }
    }

    let problem = std::fs::metadata(&expected)
        .err()
        .map(|error| format!("{error}"));
    LogWindow {
        path: expected,
        present: false,
        lines: Vec::new(),
        problem: Some(
            problem.unwrap_or_else(|| "the file exists but could not be read as text".to_owned()),
        ),
        ..LogWindow::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commands() -> BTreeMap<u32, String> {
        BTreeMap::from([
            (
                4242,
                "/usr/local/bin/ferrosa --config /n/ferrosa.toml".to_owned(),
            ),
            (
                900,
                "/Users/example/.ferrosa/bin/ferrosa-memory-mcp --config /m/f.toml".to_owned(),
            ),
        ])
    }

    #[test]
    fn ps_rows_become_a_pid_table_with_the_full_command_line() {
        let table = parse_ps(
            "  PID COMMAND\n  900 /Users/example/.ferrosa/bin/ferrosa-memory-mcp --config /m/f.toml\n4242 /usr/local/bin/ferrosa\n",
        );
        assert_eq!(
            table.get(&900).map(String::as_str),
            Some("/Users/example/.ferrosa/bin/ferrosa-memory-mcp --config /m/f.toml")
        );
        assert_eq!(
            table.get(&4242).map(String::as_str),
            Some("/usr/local/bin/ferrosa")
        );
    }

    #[test]
    fn lsof_field_output_becomes_listeners_with_the_untruncated_command() {
        // The real shape of `lsof -nP -iTCP -sTCP:LISTEN -Fpcn`: `p` starts a
        // process, `c` is its name cut at sixteen characters, `n` names a socket.
        let fields =
            "p4242\ncferrosa\nn127.0.0.1:9042\nn*:17000\np900\ncferrosa-memory-\nn127.0.0.1:8765\n";
        let listeners = parse_lsof_fields(fields, &commands());
        assert_eq!(listeners.len(), 3, "{listeners:?}");
        assert_eq!(listeners[0].port, 9042);
        assert_eq!(listeners[0].addr, "127.0.0.1");
        assert_eq!(
            listeners[0].command, "/usr/local/bin/ferrosa --config /n/ferrosa.toml",
            "the argv from ps, not the sixteen-character name lsof prints"
        );
        assert_eq!(listeners[1].addr, "0.0.0.0", "* is every address");
        let memory = listeners
            .iter()
            .find(|listener| listener.port == 8765)
            .expect("the memory listener");
        assert!(
            memory.command.contains("ferrosa-memory-mcp"),
            "attributed to the memory server: {}",
            memory.command
        );
    }

    #[test]
    fn ss_rows_become_listeners_and_skip_rows_without_a_pid() {
        let listing = "\
State  Recv-Q Send-Q Local Address:Port  Peer Address:Port Process
LISTEN 0      128    127.0.0.1:9042       0.0.0.0:*
LISTEN 0      128    [::1]:8765           [::]:*           users:((\"ferrosa-memory-mcp\",pid=900,fd=12))
";
        let listeners = parse_ss(listing, &commands());
        assert_eq!(listeners.len(), 1, "{listeners:?}");
        assert_eq!(listeners[0].port, 8765);
        assert_eq!(listeners[0].addr, "::1");
        assert_eq!(listeners[0].pid, 900);
    }

    #[test]
    fn a_loaded_launchd_job_reports_its_pid_and_exit_status() {
        let body = "{\n\t\"Label\" = \"com.ferrosa.memory\";\n\t\"LastExitStatus\" = 0;\n\t\"PID\" = 900;\n}\n";
        let job = parse_launchctl("com.ferrosa.memory", body);
        assert!(job.loaded);
        assert!(job.state.contains("900"), "{}", job.state);
        assert_eq!(job.last_exit, Some(0));
        // launchd does not report a restart count; None is the honest answer.
        assert_eq!(job.restarts, None);
    }

    #[test]
    fn an_unloaded_launchd_label_is_not_silently_ok() {
        let job = parse_launchctl("com.ferrosa.memory", "");
        assert!(!job.loaded);
        assert!(job.problem.is_some(), "the absence must be named");
    }

    #[test]
    fn a_systemd_unit_reports_its_restart_count() {
        let body = "ActiveState=active\nSubState=running\nLoadState=loaded\nExecMainStatus=1\nNRestarts=7\n";
        let job = parse_systemctl("ferrosa-memory.service", body);
        assert!(job.loaded);
        assert_eq!(job.state, "active/running");
        assert_eq!(job.last_exit, Some(1));
        assert_eq!(job.restarts, Some(7), "systemd does report this");
    }

    #[test]
    fn a_missing_systemd_unit_is_reported_as_not_found() {
        let job = parse_systemctl(
            "ferrosa-memory.service",
            "LoadState=not-found\nActiveState=inactive\nSubState=dead\n",
        );
        assert!(!job.loaded);
        assert!(job.problem.is_some());
    }

    // ── malformed input: a parser that guesses is worse than one that says so ──

    #[test]
    fn a_truncated_lsof_stream_yields_no_listener_rather_than_a_wrong_one() {
        // The `p` line carries the pid; without a numeric one there is nobody to
        // attribute a socket to, and the last parsed pid is stale.
        let listeners = parse_lsof_fields("pNotAPid\ncferrosa\nn127.0.0.1:9042\n", &commands());
        assert!(listeners.is_empty(), "{listeners:?}");
        // An `n` line before any `p` has no owner at all.
        let listeners = parse_lsof_fields("n127.0.0.1:9042\n", &commands());
        assert!(listeners.is_empty(), "{listeners:?}");
        // A socket line with no port must not become port 0.
        let listeners = parse_lsof_fields("p900\nn*:*\n", &commands());
        assert!(listeners.is_empty(), "{listeners:?}");
        // A blank line inside the stream is not a tag.
        let listeners = parse_lsof_fields("\np900\nn127.0.0.1:8765\n\n", &commands());
        assert_eq!(
            listeners.len(),
            1,
            "the one real socket survives: {listeners:?}"
        );
    }

    #[test]
    fn a_socket_whose_process_name_could_not_be_read_is_still_reported_as_unknown() {
        // `lsof -Fpcn` normally prints `c` between `p` and `n`; a `ps` that refused
        // and an `lsof` that omitted the name leave the command unknowable. The
        // socket is still real, and claiming otherwise hides a listener.
        let listeners = parse_lsof_fields("p900\nn127.0.0.1:8765\n", &BTreeMap::new());
        assert_eq!(listeners.len(), 1, "{listeners:?}");
        assert_eq!(listeners[0].port, 8765);
        assert_eq!(
            listeners[0].command, "(command not readable)",
            "not an empty command, and not the truncated `c` name"
        );
    }

    #[test]
    fn an_established_connection_and_a_header_row_are_not_listeners() {
        let listing = "\
State  Recv-Q Send-Q Local Address:Port  Peer Address:Port Process
ESTAB  0      0      127.0.0.1:8765       127.0.0.1:51000 users:((\"ferrosa-memory-mcp\",pid=900,fd=12))
LISTEN 0      128    127.0.0.1:9042       0.0.0.0:*
LISTEN 0      128    not-an-address       0.0.0.0:*    users:((\"ferrosa\",pid=4242,fd=3))
";
        let listeners = parse_ss(listing, &commands());
        assert!(
            listeners.is_empty(),
            "a connected socket is not serving, and a header is not a socket: {listeners:?}"
        );
    }

    #[test]
    fn a_launchctl_table_header_and_a_missing_label_are_not_a_loaded_job() {
        // Asking `launchctl list` without a label prints a table; this parser is
        // only ever given one label, and must not read a row as a job dictionary.
        let header = "PID\tStatus\tLabel\n900\t0\tcom.ferrosa.memory\n";
        let job = parse_launchctl("com.ferrosa.memory", header);
        assert!(!job.loaded, "a table row is not a job dictionary: {job:?}");
        assert!(
            job.problem
                .as_ref()
                .is_some_and(|problem| problem.contains("not loaded")),
            "and the absence is named: {job:?}"
        );
        // launchd's words for a label it does not know.
        let job = parse_launchctl(
            "com.ferrosa.memory",
            "Could not find service \"com.ferrosa.memory\" in domain for user gui: 501\n",
        );
        assert!(!job.loaded);
        assert_eq!(job.last_exit, None);
        assert_eq!(job.restarts, None);
    }

    #[test]
    fn a_launchd_job_that_exited_reports_the_code_and_not_a_pid() {
        let job = parse_launchctl("com.ferrosa.memory", "{\n\t\"LastExitStatus\" = 78;\n}\n");
        assert!(job.loaded);
        assert_eq!(job.last_exit, Some(78));
        assert!(job.state.contains("78"), "{}", job.state);
        // A job that has never run reports neither pid nor status.
        let job = parse_launchctl(
            "com.ferrosa.memory",
            "{\n\t\"Label\" = \"com.ferrosa.memory\";\n}\n",
        );
        assert!(job.loaded);
        assert!(job.state.contains("no pid or exit"), "{}", job.state);
    }

    #[test]
    fn a_systemd_unit_that_reports_nothing_useful_says_unknown_rather_than_clean() {
        let job = parse_systemctl("ferrosa-memory.service", "");
        assert_eq!(job.state, "(unknown)", "{}", job.state);
        assert_eq!(job.last_exit, None, "no status reported is not exit 0");
        assert_eq!(job.restarts, None);
        // A unit that is loaded but not running, with an unparseable status.
        let job = parse_systemctl(
            "ferrosa-memory.service",
            "LoadState=loaded\nActiveState=failed\nSubState=exit-code\nExecMainStatus=dumped core\n\
             NRestarts=many\n",
        );
        assert_eq!(job.state, "failed/exit-code");
        assert_eq!(job.last_exit, None, "`dumped core` is not 0");
        assert_eq!(job.restarts, None, "`many` is not 0");
        assert!(job.loaded);
    }

    #[test]
    fn an_empty_probe_output_yields_nothing_rather_than_a_wrong_row() {
        assert!(parse_ps("").is_empty());
        assert!(
            parse_ps("  PID COMMAND\n").is_empty(),
            "the header is not a process"
        );
        assert!(parse_lsof_fields("", &commands()).is_empty());
        assert!(parse_ss("", &commands()).is_empty());
    }

    // ── the probes ────────────────────────────────────────────────────────────

    #[test]
    fn a_probe_that_cannot_run_names_the_program_instead_of_returning_nothing() {
        let error = run("ferrosa-memory-no-such-probe", &[])
            .expect_err("a program that does not exist cannot be run");
        assert!(
            error.contains("could not run `ferrosa-memory-no-such-probe`"),
            "the reason names the program: {error}"
        );
        assert_eq!(run("printf", &["ok"]).as_deref(), Ok("ok"));
    }

    #[test]
    fn a_system_with_no_config_path_is_not_an_error() {
        assert_eq!(read_optional(None, "memory config"), (None, None));
    }

    #[test]
    fn the_memory_process_is_found_by_the_config_on_its_command_line() {
        let map = BTreeMap::from([
            (
                900,
                "/Users/example/.ferrosa/bin/ferrosa-memory-mcp --config \
                 /Users/example/.ferrosa/config/ferrosa-memory.toml"
                    .to_owned(),
            ),
            (
                901,
                "/Users/example/.ferrosa/bin/ferrosa-memory doctor".to_owned(),
            ),
            (
                4242,
                "/usr/local/bin/ferrosa --config /etc/ferrosa/ferrosa.toml".to_owned(),
            ),
        ]);
        let wanted = Path::new("/Users/example/.ferrosa/config/ferrosa-memory.toml");
        let (binary, pid, started, uptime) = running_process(&map, Some(wanted));
        assert_eq!(pid, Some(900), "the server, not another server's config");
        assert_eq!(
            binary.as_deref(),
            Some(Path::new("/Users/example/.ferrosa/bin/ferrosa-memory-mcp")),
            "argv[0] is the binary the operator has to replace"
        );
        // `ps` either answers or it does not; an unanswered uptime is None, never a guess.
        assert!(started.is_none() || started.as_deref().is_some_and(|value| !value.is_empty()));
        assert!(uptime.is_none() || uptime.as_deref().is_some_and(|value| !value.is_empty()));

        // No config named: the doctor's own process must not be mistaken for the server.
        let (_, pid, _, _) = running_process(&map, None);
        assert_eq!(pid, Some(900));

        // Nothing memory-shaped running at all.
        let only_node = BTreeMap::from([(4242, "/usr/local/bin/ferrosa".to_owned())]);
        let (binary, pid, started, uptime) = running_process(&only_node, None);
        assert!(binary.is_none() && pid.is_none() && started.is_none() && uptime.is_none());
    }

    #[test]
    fn a_launchd_label_is_the_job_that_is_reported_and_a_failure_to_ask_is_named() {
        let system = discovery::DiscoveredSystem {
            memory_config: None,
            node_config: None,
            peer_node_configs: Vec::new(),
            launchd_label: Some("com.ferrosa.memory".to_owned()),
            plist: Some(PathBuf::from("/Users/example/Library/LaunchAgents/x.plist")),
            sources: vec![discovery::FoundBy::Launchd],
        };
        let jobs = supervisor_jobs(&system);
        assert_eq!(jobs.len(), 1, "{jobs:?}");
        assert_eq!(jobs[0].name, "com.ferrosa.memory");
        assert_eq!(jobs[0].mechanism, "launchd");
        if !jobs[0].loaded {
            assert!(
                jobs[0].problem.is_some(),
                "a label that is not loaded says why rather than reading as running: {jobs:?}"
            );
        }
    }

    // ── the collector ────────────────────────────────────────────────────────

    const MEMORY_CONFIG: &str = r#"
[server]
transport = "http"
bind_addr = "127.0.0.1"
http_port = 8765
auth_file = "AUTH_FILE"

[ferrosa]
contact_points = ["127.0.0.1:19042"]
keyspace = "agent_memory"
"#;

    const NODE_CONFIG: &str = r#"
[cql]
bind = "127.0.0.1:19042"
auth_enabled = false
"#;

    fn installed(dir: &Path) -> discovery::DiscoveredSystem {
        let config = dir.join("config").join("ferrosa-memory.toml");
        let node = dir.join("config").join("ferrosa.toml");
        discovery::DiscoveredSystem {
            memory_config: Some(config),
            node_config: Some(node),
            peer_node_configs: Vec::new(),
            launchd_label: None,
            plist: None,
            sources: vec![discovery::FoundBy::InstallLayout],
        }
    }

    #[test]
    fn gather_reports_the_config_it_read_the_files_it_saw_and_the_log_tail_it_carried() {
        let home = tempfile::tempdir().expect("a throwaway install root");
        let dir = home.path();
        for name in ["config", "data", "logs"] {
            std::fs::create_dir_all(dir.join(name)).expect("install layout");
        }
        let auth = dir.join("config").join("http-auth.toml");
        std::fs::write(&auth, "[[principal]]\nusername = \"u\"\n").expect("auth file");
        std::fs::write(
            dir.join("config").join("ferrosa-memory.toml"),
            MEMORY_CONFIG.replace("AUTH_FILE", &auth.display().to_string()),
        )
        .expect("memory config");
        std::fs::write(dir.join("config").join("ferrosa.toml"), NODE_CONFIG).expect("node config");
        std::fs::write(dir.join("logs").join("memory-mcp.log"), "one\ntwo\nthree\n").expect("log");

        let system = installed(dir);
        let data = dir.join("data");
        let logs = dir.join("logs");
        let sources = gather(&Inputs {
            system: &system,
            install_root: dir,
            data_dir: &data,
            log_dir: &logs,
            uid: None,
            log_lines: 2,
            cql: None,
            supervisor: None,
        });

        assert_eq!(sources.config, system.memory_config);
        assert!(
            sources
                .config_text
                .as_deref()
                .is_some_and(|text| text.contains("http_port")),
            "the config that is in effect is the one that was read"
        );
        assert_eq!(sources.node_config, system.node_config);
        assert!(sources.node_config_text.is_some());
        assert_eq!(sources.config_problem, None);
        assert_eq!(sources.config_chosen_by, "install layout");
        assert_eq!(sources.version, env!("CARGO_PKG_VERSION"));
        assert!(!sources.host.is_empty(), "a paste has to say whose machine");
        assert!(!sources.user.is_empty());
        assert!(
            sources.collected_at.contains('T'),
            "{}",
            sources.collected_at
        );

        // Files: the config, the node config, the auth file the config names, and
        // the two directories -- the auth file marked as a credential.
        let roles: Vec<&str> = sources
            .files
            .iter()
            .map(|entry| entry.role.as_str())
            .collect();
        for expected in [
            "memory config",
            "node config",
            "http auth file",
            "data directory",
            "log directory",
        ] {
            assert!(roles.contains(&expected), "{expected} missing: {roles:?}");
        }
        let secret = sources
            .files
            .iter()
            .find(|entry| entry.role == "http auth file")
            .expect("the auth file row");
        assert!(secret.secret, "its contents are a credential");
        assert_eq!(secret.problem, None);
        assert_eq!(secret.path, auth);
        #[cfg(unix)]
        assert!(
            secret.mode.is_some() && secret.owner.is_some(),
            "{secret:?}"
        );

        // The log window carries the tail, and only the tail.
        assert!(sources.log.present);
        assert_eq!(sources.log.path, logs.join("memory-mcp.log"));
        assert_eq!(
            sources.log.lines,
            vec!["two".to_string(), "three".to_string()],
            "--log-lines 2 means the last two lines"
        );
    }

    #[test]
    fn gather_names_the_config_it_could_not_read_and_the_log_it_could_not_find() {
        let home = tempfile::tempdir().expect("a throwaway install root");
        let dir = home.path();
        // Neither file nor directory exists: the shape of a half-removed install.
        let system = installed(dir);
        let logs = dir.join("logs");
        let sources = gather(&Inputs {
            system: &system,
            install_root: dir,
            data_dir: dir,
            log_dir: &logs,
            uid: Some(501),
            log_lines: DEFAULT_LOG_LINES,
            cql: Some(Cql::Unreachable {
                detail: "Connection refused (os error 61) at 127.0.0.1:19042".to_owned(),
            }),
            // An empty answer, not `None`: whether this host has launchd or a
            // systemd unit is not what this test is about, and asking would make
            // its verdict the runner's business.
            supervisor: Some(&[]),
        });

        let problem = sources
            .config_problem
            .as_deref()
            .expect("a config that could not be read is a reason, not a blank");
        assert!(
            problem.contains("could not read memory config") && problem.contains("ferrosa-memory"),
            "the reason names the file: {problem}"
        );
        assert!(sources.config_text.is_none());
        assert!(sources.node_config_text.is_none());

        let row = sources
            .files
            .iter()
            .find(|entry| entry.role == "memory config")
            .expect("the row is still there, with its reason");
        assert!(row.problem.is_some(), "{row:?}");
        assert_eq!(row.mode, None);

        assert!(!sources.log.present);
        assert_eq!(
            sources.log.path,
            logs.join("memory-mcp.log"),
            "the path it looked for is the one it names"
        );
        assert!(sources.log.problem.is_some(), "{:?}", sources.log);
        assert!(sources.log.lines.is_empty());

        assert_eq!(
            sources.cql,
            Some(Cql::Unreachable {
                detail: "Connection refused (os error 61) at 127.0.0.1:19042".to_owned()
            }),
            "the probe's verdict is carried, not re-derived"
        );
        assert_eq!(sources.uid, Some(501));
        assert_eq!(sources.log_dir.as_deref(), Some(logs.as_path()));
        assert_eq!(sources.data_dir.as_deref(), Some(dir));
        assert_eq!(sources.install_root.as_deref(), Some(dir));
    }

    #[test]
    fn no_supervisor_is_exactly_a_supervisor_that_named_no_job() {
        let home = tempfile::tempdir().expect("a throwaway install root");
        let dir = home.path();
        let system = installed(dir);
        let logs = dir.join("logs");
        let gather_with = |supervisor| {
            gather(&Inputs {
                system: &system,
                install_root: dir,
                data_dir: dir,
                log_dir: &logs,
                uid: None,
                log_lines: DEFAULT_LOG_LINES,
                cql: None,
                supervisor: Some(supervisor),
            })
        };

        let nothing = gather_with(&[]);
        assert!(
            nothing.no_supervisor,
            "a supervisor that named no job is no supervisor"
        );
        assert!(nothing.jobs.is_empty());

        let job = Job {
            name: "ferrosa-memory.service".to_owned(),
            mechanism: "systemd".to_owned(),
            loaded: true,
            state: "running".to_owned(),
            last_exit: Some(0),
            restarts: Some(1),
            problem: None,
        };
        let supervised = gather_with(std::slice::from_ref(&job));
        assert!(!supervised.no_supervisor, "a named job is a supervisor");
        assert_eq!(
            supervised.jobs,
            vec![job],
            "the job is carried as the supervisor reported it"
        );
    }

    #[test]
    fn the_newest_log_in_the_directory_is_the_one_the_report_carries() {
        let home = tempfile::tempdir().expect("a throwaway install root");
        let logs = home.path().join("logs");
        std::fs::create_dir_all(&logs).expect("log dir");
        let old = logs.join("old.log");
        std::fs::write(&old, "stale\n").expect("old log");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let newest = logs.join("memory-mcp.log");
        std::fs::write(&newest, "fresh one\nfresh two\n").expect("new log");
        // Not a log: the report must not carry it however new it is.
        std::fs::write(logs.join("notes.txt"), "irrelevant\n").expect("notes");

        let system = discovery::DiscoveredSystem {
            memory_config: None,
            node_config: None,
            peer_node_configs: Vec::new(),
            launchd_label: None,
            plist: None,
            sources: vec![discovery::FoundBy::Process],
        };
        let window = log_window(&system, &logs, DEFAULT_LOG_LINES);
        assert_eq!(window.path, newest, "the newest *.log, not the first entry");
        assert!(window.present);
        assert_eq!(
            window.lines,
            vec!["fresh one".to_string(), "fresh two".to_string()]
        );
    }

    #[test]
    fn a_file_that_cannot_be_stat_ed_keeps_its_row_and_carries_the_reason() {
        let home = tempfile::tempdir().expect("a throwaway install root");
        let absent = home.path().join("config").join("missing.toml");
        let facts = file_facts("memory config", &absent, false);
        assert_eq!(facts.role, "memory config");
        assert_eq!(facts.path, absent);
        assert_eq!(facts.mode, None);
        assert_eq!(facts.size, None);
        assert_eq!(facts.owner, None);
        assert!(
            facts
                .problem
                .as_deref()
                .is_some_and(|problem| problem.contains("No such file or directory")),
            "{facts:?}"
        );

        let present = home.path().join("present.toml");
        std::fs::write(&present, "key = \"value\"\n").expect("a file");
        let facts = file_facts("memory config", &present, false);
        assert_eq!(facts.problem, None);
        assert_eq!(facts.size, Some(14));
        assert!(facts.mtime.is_some());
        assert!(!facts.secret);
    }
}
