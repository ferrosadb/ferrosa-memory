//! Native management CLI for local Ferrosa Memory installs.
//!
//! This binary owns user-facing install reconciliation (`setup`), health
//! inspection (`doctor`), and removal (`uninstall`). The serving path remains
//! `ferrosa-memory-mcp`.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use ferrosa_memory_core::config;
use ferrosa_memory_core::discovery;
use ferrosa_memory_core::doctor_bundle;
use ferrosa_memory_core::node_auth;
use ferrosa_memory_core::ports;
use ferrosa_memory_core::ports::PortProbe as _;
use ferrosa_memory_core::repair;

mod doctor_checks;
mod doctor_sources;
mod harness_scan;
mod native_setup_clients;
mod native_setup_plan;

use native_setup_clients::{
    ConfigScope, PreviewRequest, ToolProfile, preview_client_configs, supported_clients,
};
use native_setup_plan::{
    DEFAULT_CONTROL_PORT, DEFAULT_DATABASE_PORT, DataScope, InstallScope, NativeSetupOptions,
    NativeSetupPlan, plan_native_setup,
};

const MANAGED_PATH_BEGIN: &str = "# >>> ferrosa-memory >>>";
const MANAGED_PATH_END: &str = "# <<< ferrosa-memory <<<";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Setup,
    Doctor,
    Repair,
    Uninstall,
    ProvisionTenant,
    Help,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Cli {
    command: Command,
    yes: bool,
    dry_run: bool,
    system: bool,
    delete_data: bool,
    /// MCP config path for `provision-tenant`.
    config: Option<String>,
    /// HTTP auth file path for `provision-tenant`.
    auth_file: Option<String>,
    /// `repair --allow-destructive`: consent to actions that remove a capability.
    allow_destructive: bool,
    /// `doctor --json`: the same report, structured.
    json: bool,
    /// `doctor --log-lines N`: how much of the log to carry. Default 50.
    log_lines: usize,
}

fn main() -> anyhow::Result<()> {
    let cli = parse_args(std::env::args().skip(1));
    match cli.command {
        Command::Setup => setup(&cli),
        Command::Doctor => doctor(&cli),
        Command::Repair => repair(&cli),
        Command::Uninstall => uninstall(&cli),
        Command::ProvisionTenant => provision_tenant(&cli),
        Command::Help => {
            print_help();
            Ok(())
        }
    }
}

fn parse_args<I, S>(args: I) -> Cli
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut command = Command::Help;
    let mut yes = false;
    let mut dry_run = false;
    let mut system = false;
    let mut delete_data = false;
    let mut config = None;
    let mut auth_file = None;
    let mut allow_destructive = false;
    let mut json = false;
    let mut log_lines = doctor_sources::DEFAULT_LOG_LINES;

    let mut it = args.into_iter().map(Into::into);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "setup" => command = Command::Setup,
            "doctor" | "status" => command = Command::Doctor,
            "repair" => command = Command::Repair,
            "uninstall" => command = Command::Uninstall,
            "provision-tenant" => command = Command::ProvisionTenant,
            "-h" | "--help" | "help" => command = Command::Help,
            "-y" | "--yes" => yes = true,
            "--dry-run" => dry_run = true,
            "--system" => system = true,
            "--delete-data" => delete_data = true,
            "--allow-destructive" => allow_destructive = true,
            "--json" => json = true,
            "--config" => config = it.next(),
            "--auth-file" => auth_file = it.next(),
            "--log-lines" => {
                log_lines = it
                    .next()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(doctor_sources::DEFAULT_LOG_LINES);
            }
            _ => {
                eprintln!("unknown argument: {arg}");
                command = Command::Help;
            }
        }
    }

    Cli {
        command,
        yes,
        dry_run,
        system,
        delete_data,
        config,
        auth_file,
        allow_destructive,
        json,
        log_lines,
    }
}

fn print_help() {
    eprintln!(
        "ferrosa-memory\n\n\
         Usage:\n\
           ferrosa-memory setup [--system] [--dry-run] [--yes]\n\
           ferrosa-memory doctor [--json] [--log-lines N]\n\
           ferrosa-memory uninstall [--delete-data] [--dry-run] [--yes]\n\
           ferrosa-memory provision-tenant --config <path> [--auth-file <path>]\n"
    );
}

/// Provision a unique per-install tenant + credentials, idempotently.
///
/// Reads the MCP config (and auth file if present), resolves the tenant
/// (reusing an existing real one, else generating a fresh UUID), and writes it
/// consistently into the HTTP auth principals and `[viz].tenant_id`; stdio
/// configs also receive `[server].tenant_id`. HTTP mode deliberately removes
/// that legacy fallback because the authenticated principal is authoritative.
/// If the auth file is absent it generates one with random
/// per-install credentials. Emits `KEY=VALUE` lines on stdout for the
/// installer to thread into the hook env (the plaintext password is shown
/// once here and is otherwise unrecoverable).
fn provision_tenant(cli: &Cli) -> anyhow::Result<()> {
    use ferrosa_memory_core::{local_tenant, tenant_provision as tp};
    use uuid::Uuid;

    let config_path = cli
        .config
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("provision-tenant requires --config <path>"))?;
    let config_doc = fs::read_to_string(config_path)
        .map_err(|e| anyhow::anyhow!("reading config {config_path}: {e}"))?;

    let auth_path = cli.auth_file.as_deref();
    // Absent is the only "no auth file". Any other read failure is an error:
    // read as absent, it generated fresh credentials and wrote them over the
    // file it could not read.
    let existing_auth = match auth_path {
        None => None,
        Some(path) => match fs::read_to_string(path) {
            Ok(doc) => Some(doc),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => anyhow::bail!("reading auth file {path}: {error}"),
        },
    };
    // The first principal's tenant in an existing auth file is the authoritative
    // identity, then the config's [server], then the one a stdio server saved
    // beside the config. A template's placeholder is nobody's identity, so it
    // must not hide a real one further down: that would orphan its memories.
    let named = [
        existing_auth.as_deref().and_then(first_principal_tenant),
        section_value(&config_doc, "server", "tenant_id"),
    ];
    let existing = match named
        .into_iter()
        .flatten()
        .filter_map(|raw| Uuid::parse_str(&raw).ok())
        .find(|id| !tp::is_placeholder_tenant(*id))
    {
        Some(id) => Some(id),
        None => local_tenant::read_saved(&local_tenant::saved_path(Path::new(config_path)))?,
    };

    let tenant = tp::resolve_tenant(existing, Uuid::new_v4());

    // HTTP derives tenant identity only from the authenticated principal. An
    // old release may have left the now-invalid server fallback behind; repair
    // it during provisioning so setup is idempotent and self-healing.
    let is_http = section_value(&config_doc, "server", "transport")
        .is_some_and(|transport| transport.eq_ignore_ascii_case("http"));
    let mut new_config = if is_http {
        tp::remove_from_section(&config_doc, "server", "tenant_id")
    } else {
        tp::set_in_section(&config_doc, "server", "tenant_id", &tenant.to_string())
    };
    new_config = tp::set_in_section(&new_config, "viz", "tenant_id", &tenant.to_string());

    // Auth file: update existing principals, or generate fresh credentials.
    let mut generated: Vec<tp::GeneratedCredential> = Vec::new();
    if let Some(path) = auth_path {
        if let Some(doc) = existing_auth {
            let updated = tp::set_each_principal_tenant(&doc, &tenant.to_string());
            write_secret_if_changed(Path::new(path), &updated)?;
        } else {
            for username in ["ferrosa_admin", "ferrosa_user"] {
                generated.push(tp::GeneratedCredential {
                    username: username.to_string(),
                    // 128 bits of entropy from a v4 UUID; unique per install.
                    password: Uuid::new_v4().simple().to_string(),
                    tenant_id: tenant,
                });
            }
            write_owner_only(Path::new(path), &tp::render_auth_file(&generated))
                .map_err(|e| anyhow::anyhow!("writing auth file {path}: {e}"))?;
            // Point the config at the generated auth file.
            new_config = tp::set_in_section(&new_config, "server", "auth_file", path);
        }
    }

    write_secret_if_changed(Path::new(config_path), &new_config)?;

    // Machine-readable output for the installer.
    println!("FERROSA_MEMORY_TENANT_ID={tenant}");
    if let Some(user) = generated.iter().find(|c| c.username == "ferrosa_user") {
        println!("FERROSA_MEMORY_MCP_USER={}", user.username);
        println!("FERROSA_MEMORY_MCP_PASSWORD={}", user.password);
    }
    eprintln!("provisioned tenant {tenant} (idempotent: re-runs preserve it)");
    Ok(())
}

/// First `tenant_id` value under the first `[[principal]]` of an auth doc.
fn first_principal_tenant(doc: &str) -> Option<String> {
    let mut in_principal = false;
    for line in doc.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_principal = trimmed == "[[principal]]";
            continue;
        }
        if in_principal && let Some(v) = line_value(trimmed, "tenant_id") {
            return Some(v);
        }
    }
    None
}

/// Value of `key` inside `[section]` of a TOML doc (first occurrence).
fn section_value(doc: &str, section: &str, key: &str) -> Option<String> {
    let header = format!("[{section}]");
    let mut in_section = false;
    for line in doc.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_section = trimmed == header;
            continue;
        }
        if in_section && let Some(v) = line_value(trimmed, key) {
            return Some(v);
        }
    }
    None
}

/// Parse `key = "value"` (uncommented), returning the unquoted value.
fn line_value(trimmed: &str, key: &str) -> Option<String> {
    if trimmed.starts_with('#') {
        return None;
    }
    let rest = trimmed.strip_prefix(key)?.trim_start();
    let rest = rest.strip_prefix('=')?.trim();
    Some(rest.trim_matches('"').to_string())
}

fn setup(cli: &Cli) -> anyhow::Result<()> {
    let plan = setup_plan(cli)?;
    let paths = install_paths(&plan);
    let config = &plan.config_toml;

    println!("Ferrosa Memory setup plan\n");
    println!("Install root: {}", paths.root.display());
    println!("Binaries:     {}", paths.bin.display());
    println!("Config:       {}", paths.config_file.display());
    println!("Data:         {}", paths.data.display());
    println!("Logs:         {}", paths.logs.display());
    println!("Run state:    {}", paths.run.display());
    println!("Database:     127.0.0.1:{}", plan.database_port);
    println!("Control:      127.0.0.1:{}", plan.control_port);
    if plan.database_port != DEFAULT_DATABASE_PORT {
        println!(
            "Note: default database port {DEFAULT_DATABASE_PORT} is busy; planned {} instead.",
            plan.database_port
        );
    }
    if plan.control_port != DEFAULT_CONTROL_PORT {
        println!(
            "Note: default control port {DEFAULT_CONTROL_PORT} is busy; planned {} instead.",
            plan.control_port
        );
    }
    println!();
    println!("Managed config preview:\n");
    println!("{config}");
    println!("{}", path_block(&paths.bin));
    println!("MCP client preview snippets:\n");
    print_client_previews(&paths)?;

    if cli.dry_run {
        println!("Dry run only; no files changed.");
        return Ok(());
    }
    if !cli.yes && !confirm("Apply setup changes?")? {
        println!("No changes applied.");
        return Ok(());
    }

    ensure_layout(&paths)?;
    write_secret_if_changed(&paths.config_file, config)?;
    reconcile_shell_path(&paths.bin, cli.yes)?;
    println!();
    println!("Setup reconciled. Run `ferrosa-memory doctor` to verify the install.");
    println!(
        "Client snippets above are previews only. Client writers and hook reconciliation will be enabled in the next setup phase."
    );
    Ok(())
}

/// What one discovered system's live probe found.
enum Live {
    /// No memory config, so there is no keyspace or contact point to ask about.
    Unknowable(String),
    /// Something answered, with the tables it could read and the ones it was
    /// refused.
    Connected {
        username: String,
        contact_points: String,
        present: BTreeSet<String>,
        refusals: Vec<String>,
    },
    /// The connection itself was refused or impossible.
    Refused(String),
}

/// One system, as observed.
struct Probe {
    /// What to call it.
    label: String,
    /// Every way discovery found it.
    sources: Vec<discovery::FoundBy>,
    /// The plist, when a launchd job named it.
    plist: Option<PathBuf>,
    /// Its memory config.
    memory_config: Option<PathBuf>,
    /// The node config beside it.
    node_config: Option<PathBuf>,
    /// That config's posture.
    posture: Option<node_auth::CqlAuthPosture>,
    /// Its parsed memory config.
    config: Option<config::Config>,
    /// Why the memory config could not be read, when it could not.
    config_error: Option<String>,
    /// The live result.
    live: Live,
    /// Every configured port this system needs, and who holds it.
    ports: Vec<ports::PortObservation>,
    /// This account's launchd jobs, for the repair observation.
    jobs: Vec<ports::Job>,
}

impl Probe {
    /// Whether anything was observed to be wrong.
    fn broken(&self) -> bool {
        if self.config_error.is_some() {
            return true;
        }
        if self.posture == Some(node_auth::CqlAuthPosture::Enabled) {
            return true;
        }
        // A port held by something that does not speak CQL is its own broken link,
        // whether or not the connection probe also failed.
        if self.ports.iter().any(ports::PortObservation::collides) {
            return true;
        }
        match &self.live {
            Live::Connected {
                present, refusals, ..
            } => !doctor_checks::schema_findings(present).is_empty() || !refusals.is_empty(),
            Live::Refused(_) => true,
            Live::Unknowable(_) => false,
        }
    }

    /// Whether the report could not determine this system's state.
    fn unknowable(&self) -> bool {
        !self.broken()
            && (matches!(self.live, Live::Unknowable(_))
                || self.posture == Some(node_auth::CqlAuthPosture::Unknown))
    }
}

/// Enumerate the systems this host runs.
fn discover_systems(cli: &Cli) -> anyhow::Result<Vec<discovery::DiscoveredSystem>> {
    let home = home_dir()?;
    let mut inputs = discovery::ScanInputs::host(&home);
    if let Some(path) = &cli.config {
        inputs.explicit = Some(PathBuf::from(path));
    }
    Ok(discovery::discover(&inputs))
}

/// The path launchd reads jobs from, for the "where we looked" message.
fn launch_agents_dir() -> PathBuf {
    home_dir()
        .map(|home| home.join("Library").join("LaunchAgents"))
        .unwrap_or_else(|_| PathBuf::from("~/Library/LaunchAgents"))
}

/// Observe one discovered system: its files, its posture, and its cluster.
fn probe_system(
    system: &discovery::DiscoveredSystem,
    runtime: &mut tokio::runtime::Runtime,
) -> Probe {
    let mut probe = Probe {
        label: system.label(),
        sources: system.sources.clone(),
        plist: system.plist.clone(),
        memory_config: system.memory_config.clone(),
        node_config: system.node_config.clone(),
        posture: system
            .node_config
            .as_deref()
            .map(node_auth::cql_auth_posture),
        config: None,
        config_error: None,
        live: Live::Unknowable("no memory config was found for this system".to_owned()),
        ports: Vec::new(),
        jobs: Vec::new(),
    };

    // The ports come first, because a port held by something else is why the
    // connection probe below fails -- and it is the fact that turns "CQL
    // unreachable" into a name.
    let mut port_probe = ports::SystemProbe::new();
    probe.jobs = port_probe.jobs();
    // The root the system's binaries live under is the only thing that can make a
    // holder ours; with no root, nothing here may stop a process.
    let roots = repair::install_root_for(system)
        .map(ports::TrustedRoots::new)
        .unwrap_or_default();

    let Some(memory_config) = system.memory_config.clone() else {
        let specs = ports::specs_for(None, &system.node_configs());
        probe.ports = ports::observe(&specs, &mut port_probe, &roots);
        return probe;
    };
    let parsed = std::fs::read_to_string(&memory_config)
        .map_err(|error| format!("could not read {}: {error}", memory_config.display()))
        .and_then(|body| {
            config::parse_config(&body)
                .map_err(|error| format!("could not parse {}: {error}", memory_config.display()))
        });
    let parsed = match parsed {
        Ok(parsed) => parsed,
        Err(detail) => {
            probe.config_error = Some(detail.clone());
            probe.live = Live::Unknowable(detail);
            return probe;
        }
    };
    let specs = ports::specs_for(Some(&parsed), &system.node_configs());
    probe.ports = ports::observe(&specs, &mut port_probe, &roots);
    probe.live = probe_cluster(&parsed, runtime);
    probe.config = Some(parsed);
    probe
}

/// Say which port is held, by whom, when a port that should serve CQL does not.
///
/// This is the line that was missing: a node that cannot bind exits, CQL never
/// opens, and `/healthz/ready` stays 503 -- but the report said only that CQL was
/// unreachable, which is the symptom.
fn print_port_collisions(observed: &[ports::PortObservation], failures: &mut usize) {
    for line in port_collision_lines(observed) {
        print_check(false, &line);
        println!(
            "     A node that cannot bind this port exits, so CQL never opens and /healthz/ready"
        );
        println!(
            "     stays not ready. `ferrosa-memory repair` names the fix and what it costs; it will"
        );
        println!("     not stop a process that is not part of this install.");
        *failures += 1;
    }
}

/// The one line per port that is held by something which does not speak CQL.
///
/// Separated from the printing so the wording is testable: the whole point of this
/// change is that the line names the port and the owner.
#[must_use]
fn port_collision_lines(observed: &[ports::PortObservation]) -> Vec<String> {
    observed
        .iter()
        .filter(|port| port.collides())
        .filter_map(|port| {
            let occupant = port.occupant.as_ref()?;
            let owner = match occupant.pid {
                Some(pid) => format!("pid {pid} ({})", occupant.command),
                None => occupant.command.clone(),
            };
            Some(format!(
                "port {} ({}) accepts a connection but does not answer CQL: held by {owner}",
                port.spec.port,
                port.spec.role.label()
            ))
        })
        .collect()
}

/// Ask the system's cluster which of the required tables it can read.
fn probe_cluster(config: &config::Config, runtime: &mut tokio::runtime::Runtime) -> Live {
    match repair::probe_tables(config, runtime) {
        Ok(probe) => Live::Connected {
            username: probe.username,
            contact_points: probe.contact_points,
            present: probe.present,
            refusals: probe.refusals,
        },
        Err(message) => Live::Refused(message),
    }
}

/// The runtime report's inputs for one system.
///
/// Everything the report cannot know is left `None` with a reason attached, so a
/// missing `lsof`, an unreadable config or a launchd that will not answer costs
/// one line of the report rather than all of it.
fn bundle_sources(
    system: &discovery::DiscoveredSystem,
    paths: &InstallPaths,
    probe: &Probe,
    log_lines: usize,
    runtime: &mut tokio::runtime::Runtime,
) -> doctor_bundle::Sources {
    let cql = match (&probe.config, &probe.live) {
        // Reachable: ask the node what it is. The handshake is a second
        // connection, and it is worth one: protocol, cluster name and the
        // schema version are the facts a support thread asks for first.
        (Some(config), Live::Connected { .. }) => Some(doctor_sources::handshake(config, runtime)),
        (Some(_), Live::Refused(message)) => Some(doctor_bundle::Cql::Unreachable {
            detail: message.clone(),
        }),
        (None, Live::Unknowable(reason)) => Some(doctor_bundle::Cql::NotConfigured {
            detail: reason.clone(),
        }),
        (Some(_), Live::Unknowable(reason)) => Some(doctor_bundle::Cql::NotConfigured {
            detail: reason.clone(),
        }),
        (_, Live::Refused(reason)) => Some(doctor_bundle::Cql::NotConfigured {
            detail: reason.clone(),
        }),
        (_, Live::Connected { .. }) => Some(doctor_bundle::Cql::NotConfigured {
            detail: "no memory config was read, so there was no endpoint to dial".to_owned(),
        }),
    };

    doctor_sources::gather(&doctor_sources::Inputs {
        system,
        install_root: &paths.root,
        data_dir: &paths.data,
        log_dir: &paths.logs,
        uid: current_uid(),
        log_lines,
        cql,
        supervisor: None,
    })
}

/// This account's uid, when the OS will say. Used to compare a file's owner with
/// the account the service runs as, so a directory-service rename is not read as
/// an ownership fault.
fn current_uid() -> Option<u32> {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|text| text.trim().parse().ok())
}

/// Print sections 1-6 for one system.
fn print_bundle(
    system: &discovery::DiscoveredSystem,
    paths: &InstallPaths,
    probe: &Probe,
    log_lines: usize,
    runtime: &mut tokio::runtime::Runtime,
) -> doctor_bundle::Report {
    let sources = bundle_sources(system, paths, probe, log_lines, runtime);
    let report = doctor_bundle::build(&sources);
    print!("{}", report.render());
    report
}

/// Print one system, when the host runs more than one.
fn render_system(probe: &Probe) -> usize {
    let mut failures = 0usize;
    let found = probe
        .sources
        .iter()
        .map(|source| source.label())
        .collect::<Vec<_>>()
        .join(", ");
    println!("\n{}", probe.label);
    println!("     found by: {found}");
    if let Some(plist) = &probe.plist {
        println!("     launchd job: {}", plist.display());
    }
    match &probe.memory_config {
        Some(path) => println!("     memory config: {}", path.display()),
        None => println!("     memory config: (none: this job names only a node config)"),
    }
    if let Some(path) = &probe.node_config {
        println!("     node config:   {}", path.display());
    }

    // The posture, read from THIS system's node config.
    match (&probe.node_config, probe.posture) {
        (Some(path), Some(posture)) => match posture {
            node_auth::CqlAuthPosture::Enabled => {
                print_check(
                    false,
                    &format!(
                        "CQL auth is ENABLED in {} ([cql] auth_enabled = true)",
                        path.display()
                    ),
                );
                println!(
                    "     The memory server bootstraps its schema as `{}`, which has no CREATE",
                    probe
                        .config
                        .as_ref()
                        .map_or("ferrosa_user", |config| config.ferrosa.username.as_str())
                );
                println!("     on any keyspace, so the schema stays empty and clients are told");
                println!("     there is no memory system installed.");
                println!("     `ferrosa-memory repair` says what turning it off would cost.");
                failures += 1;
            }
            node_auth::CqlAuthPosture::Disabled => {
                print_check(
                    true,
                    &format!(
                        "CQL auth is disabled in {} ([cql] auth_enabled = false)",
                        path.display()
                    ),
                );
                // Off is safe but weak: any local process can read and write the
                // memory keyspace. Say what it costs and how to turn it on --
                // "disabled" with no path forward is how it stayed off for three
                // releases.
                println!(
                    "     note: any local process can read and write the memory keyspace. Strong"
                );
                println!("           mode turns auth on with per-install credentials:");
                println!(
                    "             python3 '/Library/Application Support/FerrosaAI/scripts/provision-cql-credentials.py' --config-dir ~/.ferrosa/config"
                );
                println!(
                    "             '/Library/Application Support/FerrosaAI/scripts/reconcile-node-auth.sh' {}",
                    path.display()
                );
                println!(
                    "           then restart the node and the memory service, and re-run this."
                );
            }
            node_auth::CqlAuthPosture::Absent => {
                println!(
                    "     note: {} does not state [cql] auth_enabled, so the node's default applies.",
                    path.display()
                );
                println!("           Configs written by 0.5.10 state it; 0.5.9's did not.");
            }
            node_auth::CqlAuthPosture::Unknown => {
                println!(
                    "     cannot tell: no [cql] auth posture in {} (the file has no [cql]                      section)",
                    path.display()
                );
            }
        },
        (None, _) => {
            println!("     note: no node config is known for this system, so its auth posture");
            println!("           cannot be read from here.");
        }
        (Some(path), None) => {
            print_check(
                false,
                &format!(
                    "could not read a [cql] auth posture from {}",
                    path.display()
                ),
            );
            failures += 1;
        }
    }

    match &probe.live {
        Live::Connected {
            username,
            contact_points,
            present,
            refusals,
        } => {
            print_check(
                true,
                &format!("CQL reachable as {username} at {contact_points}"),
            );
            for finding in doctor_checks::schema_findings(present) {
                print_check(false, &finding);
                failures += 1;
            }
            if !refusals.is_empty() {
                println!("     `ferrosa-memory repair` can grant what this role is missing.");
            }
            for refusal in refusals {
                print_check(false, &format!("privileges on {refusal}"));
                if let Some(remediation) = doctor_checks::access_remediation(refusal) {
                    println!("     {remediation}");
                }
                failures += 1;
            }
        }
        Live::Refused(message) => {
            print_check(false, &format!("CQL connect: {message}"));
            if let Some(remediation) = doctor_checks::access_remediation(message) {
                println!("     {remediation}");
            }
            failures += 1;
        }
        Live::Unknowable(reason) => {
            println!("     cannot tell: {reason}");
        }
    }
    print_port_collisions(&probe.ports, &mut failures);
    failures
}

fn doctor(cli: &Cli) -> anyhow::Result<()> {
    let plan = setup_plan(cli)?;
    let paths = install_paths(&plan);

    // WHICH systems does this host run? Every check below tests a FILE in one
    // install root. A host that runs three nodes from their own launchd jobs has
    // three systems, each with its own node config and its own answer to "is auth
    // on here". Diagnosing one guessed path is how doctor came to report on a
    // system the machine does not run.
    let systems = discover_systems(cli)?;

    // The runtime picture comes first because it is the part a person pastes into
    // a ticket, and because it degrades: an unreachable cluster, a missing config
    // and an absent launchd each cost a line, not the report.
    if cli.json {
        let mut runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let mut reports = Vec::new();
        for system in &systems {
            let probe = probe_system(system, &mut runtime);
            let sources = bundle_sources(system, &paths, &probe, cli.log_lines, &mut runtime);
            reports.push(doctor_bundle::build(&sources));
        }
        let problems: usize = reports.iter().map(|report| report.problems).sum();
        // An empty system list is a finding in its own right: a host that runs
        // nothing is not a clean host, it is a host where nothing was found.
        let problems = if systems.is_empty() {
            problems + 1
        } else {
            problems
        };
        let body = serde_json::json!({
            "command": "ferrosa-memory doctor",
            "systems": reports,
            "problems": problems,
            "looked_for": if systems.is_empty() {
                serde_json::Value::String(format!(
                    "--config, FERROSA_MEMORY_CONFIG, {}/ferrosa-memory*.toml, \
                     com.ferrosa*.plist under {}, and config paths in `ps`",
                    paths.config.display(),
                    launch_agents_dir().display()
                ))
            } else {
                serde_json::Value::Null
            },
        });
        println!("{}", serde_json::to_string_pretty(&body)?);
        if problems > 0 {
            anyhow::bail!("doctor found {problems} problem(s)");
        }
        return Ok(());
    }

    println!("Ferrosa Memory Doctor\n");
    check_path("install root", &paths.root);
    check_path("bin directory", &paths.bin);
    check_path("config directory", &paths.config);
    check_path("data directory", &paths.data);
    check_path("config file", &paths.config_file);
    check_path("MCP binary", &paths.mcp_binary);
    let path_ok = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|p| p == paths.bin))
        .unwrap_or(false);
    print_check(path_ok, &format!("{} is on PATH", paths.bin.display()));

    if systems.is_empty() {
        print_check(
            false,
            &format!(
                "no memory system found: looked for --config, FERROSA_MEMORY_CONFIG, \
                 {}/ferrosa-memory*.toml, com.ferrosa*.plist under {} and config paths in `ps`",
                paths.config.display(),
                launch_agents_dir().display()
            ),
        );
        println!("\n1 check failed");
        anyhow::bail!("doctor found problems");
    }

    let mut runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    // Probe each system ONCE, then print the paste-able picture before the
    // per-system verdicts: the picture is what a support thread needs, and it is
    // the part that still prints when a cluster is down.
    let probes: Vec<Probe> = systems
        .iter()
        .map(|system| probe_system(system, &mut runtime))
        .collect();
    for (system, probe) in systems.iter().zip(&probes) {
        print_bundle(system, &paths, probe, cli.log_lines, &mut runtime);
    }

    // One plain install, found where the installer writes it: the report an
    // operator already knows, unchanged. Anything else -- a labelled job, or
    // several systems -- gets the per-system report, because one paragraph cannot
    // describe three of them.
    let plain = systems.len() == 1
        && systems[0].found_by() == discovery::FoundBy::InstallLayout
        && systems[0].launchd_label.is_none();
    if plain {
        return doctor_single(&systems[0], &probes[0]);
    }

    println!("\n{} system(s) discovered on this host:", systems.len());
    for system in &systems {
        println!("  {} ({})", system.label(), system.found_by().label());
    }
    let mut failures = 0usize;
    let mut broken = 0usize;
    let mut unknowable = 0usize;
    for probe in &probes {
        failures += render_system(probe);
        if probe.broken() {
            broken += 1;
        } else if probe.unknowable() {
            unknowable += 1;
        }
    }
    println!();
    println!(
        "{} system(s): {} ok, {broken} with problems, {unknowable} could not be determined.",
        systems.len(),
        systems.len() - broken - unknowable
    );
    if failures > 0 {
        println!("\n{failures} check(s) failed");
        println!(
            "`ferrosa-memory repair` prints what would fix each one, and changes nothing \
             without --yes."
        );
        anyhow::bail!("doctor found {failures} problem(s)");
    }
    Ok(())
}

/// The one-system report, byte-for-byte what this command printed before a host
/// could run several. The probe is passed in because the runtime picture above
/// already made it; two CQL connections to the same cluster buy nothing.
fn doctor_single(system: &discovery::DiscoveredSystem, probe: &Probe) -> anyhow::Result<()> {
    let Some(config) = &probe.config else {
        let detail = probe
            .config_error
            .clone()
            .unwrap_or_else(|| "no memory config was found".to_owned());
        print_check(false, &format!("memory config: {detail}"));
        println!("\n1 check failed");
        anyhow::bail!("doctor found problems");
    };
    let node_config = probe
        .node_config
        .clone()
        .unwrap_or_else(|| system.memory_config.clone().unwrap_or_default());

    let mut failures = 0usize;
    match probe.posture {
        Some(node_auth::CqlAuthPosture::Enabled) => {
            print_check(
                false,
                &format!(
                    "CQL auth is ENABLED in {} ([cql] auth_enabled = true)",
                    node_config.display()
                ),
            );
            println!(
                "     The memory server bootstraps its schema as `{}`, which has no CREATE",
                config.ferrosa.username
            );
            println!("     on any keyspace. So the schema stays empty, /healthz/ready answers");
            println!("     503 forever, and clients are told there is no memory system installed.");
            failures += 1;
            if doctor_checks::confirm_cql_auth_fix(&node_config) {
                match node_auth::disable_cql_auth(&node_config) {
                    Ok(true) => {
                        println!(
                            "     auth_enabled = false written to {}",
                            node_config.display()
                        );
                        for label in ["com.ferrosa.ferrosa", "com.ferrosa.memory"] {
                            let _ = std::process::Command::new("sh")
                                .arg("-c")
                                .arg(format!("launchctl kickstart -k gui/$(id -u)/{label}"))
                                .status();
                        }
                        println!("     node and memory restarted; /healthz/ready needs ~90 s.");
                    }
                    Ok(false) => println!("     already disabled; nothing to write."),
                    Err(error) => println!("     could not write the config: {error}"),
                }
            }
        }
        Some(node_auth::CqlAuthPosture::Absent) => {
            println!(
                "     note: {} does not state [cql] auth_enabled, so the node's default applies.",
                node_config.display()
            );
            println!("           Configs written by 0.5.10 state it; 0.5.9's did not.");
        }
        Some(node_auth::CqlAuthPosture::Disabled) | Some(node_auth::CqlAuthPosture::Unknown) => {}
        None => {}
    }

    match &probe.live {
        Live::Connected {
            username,
            contact_points,
            present,
            refusals,
        } => {
            print_check(
                true,
                &format!("CQL reachable as {username} at {contact_points}"),
            );
            for finding in doctor_checks::schema_findings(present) {
                print_check(false, &finding);
                failures += 1;
            }
            for refusal in refusals {
                print_check(false, &format!("privileges on {refusal}"));
                if let Some(remediation) = doctor_checks::access_remediation(refusal) {
                    println!("     {remediation}");
                }
                failures += 1;
            }
        }
        Live::Refused(message) => {
            print_check(false, &format!("CQL connect: {message}"));
            if let Some(remediation) = doctor_checks::access_remediation(message) {
                println!("     {remediation}");
            }
            failures += 1;
        }
        Live::Unknowable(reason) => {
            print_check(false, &format!("CQL connect: {reason}"));
            failures += 1;
        }
    }
    print_port_collisions(&probe.ports, &mut failures);
    if failures > 0 {
        println!("\n{failures} check(s) failed");
        anyhow::bail!("doctor found {failures} problem(s)");
    }
    Ok(())
}

/// Build the repair observation for one probed system.
fn observation_for(probe: &Probe, system: &discovery::DiscoveredSystem) -> repair::Observation {
    let table_probe = match &probe.live {
        Live::Connected {
            username,
            contact_points,
            present,
            refusals,
        } => Some(Ok(repair::TableProbe {
            username: username.clone(),
            contact_points: contact_points.clone(),
            present: present.clone(),
            refusals: refusals.clone(),
        })),
        Live::Refused(message) => Some(Err(message.clone())),
        Live::Unknowable(_) => None,
    };
    repair::observe(
        system,
        probe.posture,
        probe.config.as_ref(),
        table_probe.as_ref(),
        probe.ports.clone(),
        probe.jobs.clone(),
    )
}

/// `ferrosa-memory repair`: print every finding with its risk class, and apply
/// what the consent allows.
fn repair(cli: &Cli) -> anyhow::Result<()> {
    let home = home_dir()?;
    let systems = discover_systems(cli)?;
    let mut host = repair::LiveHost::for_home(&home);
    let mut runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    println!("Ferrosa Memory repair\n");
    if systems.is_empty() {
        println!(
            "No memory system was found on this host, so there is nothing to repair. \
             `ferrosa-memory doctor` says where a system was looked for."
        );
        return Ok(());
    }
    println!("{} system(s) discovered:", systems.len());
    for system in &systems {
        println!("  {} ({})", system.label(), system.found_by().label());
    }

    let mut observations = Vec::new();
    for system in &systems {
        let probe = probe_system(system, &mut runtime);
        observations.push(observation_for(&probe, system));
    }
    let plan = repair::plan(&observations);
    println!("{}", repair::render(&plan));
    if plan.is_empty() {
        return Ok(());
    }

    let dry_run = cli.dry_run || !cli.yes;
    let consent = repair::Consent {
        yes: cli.yes,
        allow_destructive: cli.allow_destructive,
        dry_run,
    };
    if dry_run {
        println!(
            "Dry run: nothing was changed. Re-run with --yes to apply the additive and \
             interruptive fixes above."
        );
        if plan.has_destructive() {
            println!(
                "The destructive fix above additionally needs --allow-destructive, and says \
                 what it costs before it runs."
            );
        }
        std::io::stdout().flush()?;
        std::process::exit(1);
    }

    let mut log = String::new();
    println!("Applying:\n");
    let outcome = repair::apply(&mut host, &plan, &consent, &mut log);
    print!("{log}");
    println!(
        "\n{} applied, {} left unfixed ({} additive, {} interruptive, {} destructive in the plan).",
        outcome.applied(),
        outcome.unfixed(),
        plan.counts().additive,
        plan.counts().interruptive,
        plan.counts().destructive
    );
    if plan.has_destructive() && !cli.allow_destructive {
        println!(
            "A destructive finding was left alone: it needs --allow-destructive, which no \
             other flag implies."
        );
    }
    let code = outcome.exit_code();
    std::io::stdout().flush()?;
    std::process::exit(code);
}

fn uninstall(cli: &Cli) -> anyhow::Result<()> {
    let plan = setup_plan(cli)?;
    let paths = install_paths(&plan);
    println!("Ferrosa Memory uninstall plan\n");
    println!("Will remove managed binaries from {}", paths.bin.display());
    println!("Will preserve data at {}", paths.data.display());
    println!("Will preserve config at {}", paths.config.display());
    println!("Will preserve logs at {}", paths.logs.display());
    if cli.delete_data {
        println!("Will DELETE data at {}", paths.data.display());
    }

    if cli.dry_run {
        println!("Dry run only; no files changed.");
        return Ok(());
    }
    if !cli.yes && !confirm("Apply uninstall changes?")? {
        println!("No changes applied.");
        return Ok(());
    }

    for name in ["ferrosa-memory", "ferrosa-memory-mcp", "ferrosa"] {
        let path = paths.bin.join(name);
        if path.exists() {
            fs::remove_file(&path)?;
            println!("removed {}", path.display());
        }
    }
    if cli.delete_data {
        if !cli.yes && !confirm("Type yes to permanently delete Ferrosa Memory data")? {
            println!("Data preserved at {}", paths.data.display());
        } else if paths.data.exists() {
            fs::remove_dir_all(&paths.data)?;
            println!("deleted {}", paths.data.display());
        }
    } else {
        println!("Data preserved at {}", paths.data.display());
    }
    Ok(())
}

fn setup_plan(cli: &Cli) -> anyhow::Result<NativeSetupPlan> {
    let install_scope = if cli.system {
        InstallScope::System
    } else {
        InstallScope::User
    };
    let data_scope = if cli.system {
        DataScope::System
    } else {
        DataScope::User
    };
    plan_native_setup(NativeSetupOptions {
        install_scope,
        data_scope,
        ..NativeSetupOptions::default()
    })
    .map_err(Into::into)
}

#[derive(Debug, Clone)]
struct InstallPaths {
    root: PathBuf,
    bin: PathBuf,
    config: PathBuf,
    data: PathBuf,
    logs: PathBuf,
    run: PathBuf,
    config_file: PathBuf,
    mcp_binary: PathBuf,
}

fn install_paths(plan: &NativeSetupPlan) -> InstallPaths {
    let dirs = &plan.directories;
    InstallPaths {
        root: dirs.root.clone(),
        mcp_binary: dirs.bin.join("ferrosa-memory-mcp"),
        config_file: dirs.config.join("ferrosa-memory.toml"),
        bin: dirs.bin.clone(),
        config: dirs.config.clone(),
        data: dirs.data.clone(),
        logs: dirs.logs.clone(),
        run: dirs.run.clone(),
    }
}

fn print_client_previews(paths: &InstallPaths) -> anyhow::Result<()> {
    let request = PreviewRequest {
        install_root: &paths.root,
        config_path: &paths.config_file,
        binary_path: &paths.mcp_binary,
        scope: ConfigScope::Global,
        tool_profile: ToolProfile::Recommended,
    };
    for preview in preview_client_configs(supported_clients(), &request)? {
        println!("--- {} ({}) ---", preview.display_name, preview.client_id);
        println!("{}", preview.snippet.trim_end());
        println!("{}", preview.note);
        println!();
    }
    Ok(())
}

fn home_dir() -> anyhow::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("HOME is not set"))
}

fn ensure_layout(paths: &InstallPaths) -> anyhow::Result<()> {
    for dir in [
        &paths.bin,
        &paths.config,
        &paths.data,
        &paths.logs,
        &paths.run,
    ] {
        fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn write_if_changed(path: &Path, content: &str) -> anyhow::Result<()> {
    if path.exists() && fs::read_to_string(path)? == content {
        println!("unchanged {}", path.display());
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if path.exists() {
        let backup = timestamped_backup_path(path);
        fs::copy(path, &backup)?;
        println!("backup {}", backup.display());
    }
    fs::write(path, content)?;
    println!("wrote {}", path.display());
    Ok(())
}

/// [`write_if_changed`] for a file that holds a password or its hash: created
/// readable by its owner only, and an existing one made so.
fn write_secret_if_changed(path: &Path, content: &str) -> anyhow::Result<()> {
    if path.exists() {
        // Tightened BEFORE anything is written or backed up, so an install
        // whose file is still world-readable converges and its backup (a copy,
        // which keeps the source's mode) is owner-only too.
        restrict_to_owner(path)?;
        return write_if_changed(path, content);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    write_owner_only(path, content)?;
    println!("wrote {}", path.display());
    Ok(())
}

/// Make a credentials file readable and writable by its owner only, and say so
/// if others had access.
#[cfg(unix)]
fn restrict_to_owner(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let restrict = || -> io::Result<u32> {
        let mode = fs::metadata(path)?.permissions().mode() & 0o777;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(mode)
    };
    let mode = restrict()
        .map_err(|e| anyhow::anyhow!("restricting {} to its owner: {e}", path.display()))?;
    if mode & 0o077 != 0 {
        eprintln!(
            "{} was open to other users (mode {mode:o}); it holds credentials and is now \
             readable by its owner only (mode 600)",
            path.display()
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn restrict_to_owner(_path: &Path) -> anyhow::Result<()> {
    Ok(())
}

/// Create (or replace) a credentials file that is owner-only from its first
/// byte: created 0600 rather than written and tightened afterwards, which
/// would leave it readable in between.
#[cfg(unix)]
fn write_owner_only(path: &Path, content: &str) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    if path.exists() {
        // `mode` applies only when the file is created.
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(content.as_bytes())
}

#[cfg(not(unix))]
fn write_owner_only(path: &Path, content: &str) -> io::Result<()> {
    fs::write(path, content)
}

fn timestamped_backup_path(path: &Path) -> PathBuf {
    let suffix = jiff::Timestamp::now().strftime("%Y%m%d-%H%M%S").to_string();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("backup");
    path.with_file_name(format!("{file_name}.{suffix}.bak"))
}

fn reconcile_shell_path(bin: &Path, yes: bool) -> anyhow::Result<()> {
    let Some(shell_rc) = shell_rc_path()? else {
        println!(
            "No supported shell rc file found; add {} to PATH manually.",
            bin.display()
        );
        return Ok(());
    };
    let block = path_block(bin);
    let current = fs::read_to_string(&shell_rc).unwrap_or_default();
    let next = replace_managed_block(&current, &block);
    if current == next {
        println!("PATH already managed in {}", shell_rc.display());
        return Ok(());
    }
    println!("Will update shell PATH in {}", shell_rc.display());
    println!("{block}");
    if !yes && !confirm("Apply PATH change?")? {
        return Ok(());
    }
    write_if_changed(&shell_rc, &next)
}

fn shell_rc_path() -> anyhow::Result<Option<PathBuf>> {
    let home = home_dir()?;
    let shell = std::env::var("SHELL").unwrap_or_default();
    if shell.ends_with("zsh") {
        return Ok(Some(home.join(".zshrc")));
    }
    if shell.ends_with("bash") {
        return Ok(Some(home.join(".bashrc")));
    }
    Ok(None)
}

fn path_block(bin: &Path) -> String {
    format!(
        "{MANAGED_PATH_BEGIN}\nexport PATH=\"{}:$PATH\"\n{MANAGED_PATH_END}\n",
        bin.display()
    )
}

fn replace_managed_block(current: &str, block: &str) -> String {
    if let Some(start) = current.find(MANAGED_PATH_BEGIN)
        && let Some(end_rel) = current[start..].find(MANAGED_PATH_END)
    {
        let end = start + end_rel + MANAGED_PATH_END.len();
        let mut next = String::new();
        next.push_str(current[..start].trim_end());
        if !next.is_empty() {
            next.push_str("\n\n");
        }
        next.push_str(block.trim_end());
        let tail = current[end..].trim_start_matches(['\n', '\r']);
        if !tail.is_empty() {
            next.push_str("\n\n");
            next.push_str(tail);
        } else {
            next.push('\n');
        }
        return next;
    }
    let mut next = current.trim_end().to_string();
    if !next.is_empty() {
        next.push_str("\n\n");
    }
    next.push_str(block);
    next
}

fn check_path(label: &str, path: &Path) {
    print_check(path.exists(), &format!("{label}: {}", path.display()));
}

fn print_check(ok: bool, message: &str) {
    let mark = if ok { "✓" } else { "✗" };
    println!("{mark} {message}");
}

fn confirm(prompt: &str) -> anyhow::Result<bool> {
    eprint!("{prompt} [y/N] ");
    io::stderr().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    Ok(matches!(input.trim(), "y" | "Y" | "yes" | "YES" | "Yes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Doctor's port line names the port, the pid and the command -- that is the
    /// whole change. A port that answers CQL, and a port nothing holds, earn none.
    #[test]
    fn doctor_names_the_port_and_the_owner_of_a_collision() {
        fn held(port: u16, pid: u32, command: &str, cql_answers: bool) -> ports::PortObservation {
            ports::PortObservation {
                spec: ports::PortSpec::new(ports::PortRole::Cql, "127.0.0.1", port),
                occupant: Some(ports::Occupant {
                    pid: Some(pid),
                    command: command.to_owned(),
                    uid: Some(501),
                }),
                cql_answers,
                probed_cql: true,
                signalable: true,
            }
        }
        let observed = vec![
            // Held by something that is not ours and does not speak CQL.
            held(17000, 887, "/usr/local/bin/something-else --daemon", false),
            // A busy port doing its job: no line.
            held(17001, 4242, "/opt/ferrosa/bin/ferrosa-node", true),
            // A free port: no line.
            ports::PortObservation {
                spec: ports::PortSpec::new(ports::PortRole::Internode, "127.0.0.1", 17002),
                occupant: None,
                cql_answers: false,
                probed_cql: false,
                signalable: false,
            },
        ];
        let lines = port_collision_lines(&observed);
        assert_eq!(lines.len(), 1, "{lines:?}");
        for expected in [
            "port 17000",
            "CQL",
            "pid 887",
            "something-else",
            "does not answer CQL",
        ] {
            assert!(
                lines[0].contains(expected),
                "missing {expected:?}: {lines:?}"
            );
        }
    }

    #[test]
    fn parse_args_defaults_to_help() {
        let cli = parse_args(std::iter::empty::<&str>());
        assert_eq!(cli.command, Command::Help);
    }

    #[test]
    fn parse_provision_tenant_with_value_args() {
        let cli = parse_args([
            "provision-tenant",
            "--config",
            "/etc/ferrosa/ferrosa-memory.toml",
            "--auth-file",
            "/etc/ferrosa/http-auth.toml",
        ]);
        assert_eq!(cli.command, Command::ProvisionTenant);
        assert_eq!(
            cli.config.as_deref(),
            Some("/etc/ferrosa/ferrosa-memory.toml")
        );
        assert_eq!(
            cli.auth_file.as_deref(),
            Some("/etc/ferrosa/http-auth.toml")
        );
    }

    #[test]
    fn toml_value_readers_parse_sections_and_principals() {
        let config = "[server]\ntransport = \"http\"\ntenant_id = \"abc\"\n";
        assert_eq!(
            section_value(config, "server", "tenant_id").as_deref(),
            Some("abc")
        );
        assert_eq!(section_value(config, "server", "missing"), None);
        let auth = "[[principal]]\nusername = \"u\"\ntenant_id = \"t-1\"\n";
        assert_eq!(first_principal_tenant(auth).as_deref(), Some("t-1"));
        // Commented assignments are not read as values.
        assert_eq!(line_value("# tenant_id = \"x\"", "tenant_id"), None);
    }

    #[test]
    fn provision_tenant_repairs_http_config_without_server_tenant_fallback() {
        let directory = std::env::temp_dir().join(format!(
            "ferrosa-memory-provision-tenant-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&directory).unwrap();
        let config_path = directory.join("ferrosa-memory.toml");
        let auth_path = directory.join("http-auth.toml");
        fs::write(
            &config_path,
            "[server]\ntransport = \"http\"\nauth_file = \"http-auth.toml\"\ntenant_id = \"00000000-0000-0000-0000-000000000001\"\n\n[viz]\nenabled = true\n",
        )
        .unwrap();
        fs::write(
            &auth_path,
            "[[principal]]\nusername = \"ferrosa_user\"\npassword_sha256 = \"hash\"\ntenant_id = \"22222222-2222-2222-2222-222222222222\"\n",
        )
        .unwrap();
        let cli = Cli {
            command: Command::ProvisionTenant,
            yes: false,
            dry_run: false,
            system: false,
            delete_data: false,
            allow_destructive: false,
            json: false,
            log_lines: doctor_sources::DEFAULT_LOG_LINES,
            config: Some(config_path.display().to_string()),
            auth_file: Some(auth_path.display().to_string()),
        };

        provision_tenant(&cli).unwrap();

        let config = fs::read_to_string(&config_path).unwrap();
        let auth = fs::read_to_string(&auth_path).unwrap();
        assert_eq!(section_value(&config, "server", "tenant_id"), None);
        let tenant = first_principal_tenant(&auth).unwrap();
        assert!(
            !ferrosa_memory_core::tenant_provision::is_placeholder_tenant(
                uuid::Uuid::parse_str(&tenant).unwrap()
            )
        );
        assert_eq!(section_value(&config, "viz", "tenant_id"), Some(tenant));
        fs::remove_dir_all(directory).unwrap();
    }

    /// A provisioning run against a fresh temp dir with an HTTP config.
    #[cfg(unix)]
    fn provision_dir(auth: Option<(&str, u32)>) -> (PathBuf, PathBuf, Cli) {
        use std::os::unix::fs::PermissionsExt;
        let directory = std::env::temp_dir().join(format!(
            "ferrosa-memory-auth-mode-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&directory).unwrap();
        let config_path = directory.join("ferrosa-memory.toml");
        let auth_path = directory.join("http-auth.toml");
        fs::write(&config_path, "[server]\ntransport = \"http\"\n").unwrap();
        if let Some((content, mode)) = auth {
            fs::write(&auth_path, content).unwrap();
            fs::set_permissions(&auth_path, fs::Permissions::from_mode(mode)).unwrap();
        }
        let cli = Cli {
            command: Command::ProvisionTenant,
            yes: false,
            dry_run: false,
            system: false,
            delete_data: false,
            allow_destructive: false,
            json: false,
            log_lines: doctor_sources::DEFAULT_LOG_LINES,
            config: Some(config_path.display().to_string()),
            auth_file: Some(auth_path.display().to_string()),
        };
        (directory, auth_path, cli)
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// The auth file holds credential hashes for the local
    /// memory server, and was created 0644 (world-readable) under the usual
    /// umask.
    #[cfg(unix)]
    #[test]
    fn provision_tenant_creates_the_auth_file_owner_only() {
        let (directory, auth_path, cli) = provision_dir(None);
        provision_tenant(&cli).unwrap();
        assert_eq!(mode_of(&auth_path), 0o600);
        fs::remove_dir_all(directory).unwrap();
    }

    /// An install made before this fix converges on the next provisioning
    /// run, and a backup of the auth file is owner-only too.
    #[cfg(unix)]
    #[test]
    fn provision_tenant_tightens_an_existing_world_readable_auth_file() {
        let (directory, auth_path, cli) = provision_dir(Some((
            "[[principal]]\nusername = \"ferrosa_user\"\npassword_sha256 = \"hash\"\ntenant_id = \"00000000-0000-0000-0000-000000000001\"\n",
            0o644,
        )));
        provision_tenant(&cli).unwrap();
        for entry in fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            if name.starts_with("http-auth.toml") {
                assert_eq!(mode_of(&path), 0o600, "{name} must be owner-only");
            }
        }
        assert!(auth_path.exists());
        fs::remove_dir_all(directory).unwrap();
    }

    /// The config holds the database password. Provisioning rewrites it, and
    /// a second run, which has nothing to write, closes it as well.
    #[cfg(unix)]
    #[test]
    fn provision_tenant_keeps_the_config_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let (directory, _, cli) = provision_dir(None);
        let config = PathBuf::from(cli.config.clone().unwrap());
        for run in ["rewritten", "unchanged"] {
            fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
            provision_tenant(&cli).unwrap();
            assert_eq!(mode_of(&config), 0o600, "{run}");
        }
        fs::remove_dir_all(directory).unwrap();
    }

    /// An auth file that exists but cannot be read is an error. It used to
    /// read as "absent" (`.ok()`), so provisioning generated fresh
    /// credentials and wrote them over the existing file.
    #[cfg(unix)]
    #[test]
    fn provision_tenant_refuses_an_auth_file_it_cannot_read() {
        let original = "[[principal]]\nusername = \"ferrosa_user\"\npassword_sha256 = \"hash\"\ntenant_id = \"22222222-2222-2222-2222-222222222222\"\n";
        // Write-only: the read fails and a write would succeed, which is the
        // case where the old code overwrote it.
        let (directory, auth_path, cli) = provision_dir(Some((original, 0o200)));
        let error = provision_tenant(&cli).expect_err("an unreadable auth file is an error");
        assert!(error.to_string().contains("http-auth.toml"), "{error}");
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&auth_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(
            fs::read_to_string(&auth_path).unwrap(),
            original,
            "existing credentials must not be overwritten"
        );
        fs::remove_dir_all(directory).unwrap();
    }

    /// Moving a stdio install to HTTP with the shipped auth template keeps the
    /// tenant its memories are stored under, though the template names others.
    #[cfg(unix)]
    #[test]
    fn provision_tenant_keeps_the_tenant_a_stdio_server_saved() {
        let tenant = "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
        let template = "[[principal]]\nusername = \"ferrosa_user\"\npassword_sha256 = \"hash\"\ntenant_id = \"22222222-2222-2222-2222-222222222222\"\n";
        for auth in [None, Some((template, 0o600))] {
            let (directory, auth_path, cli) = provision_dir(auth);
            let saved = directory.join("ferrosa-memory.tenant-id");
            fs::write(&saved, format!("{tenant}\n")).unwrap();
            provision_tenant(&cli).unwrap();
            let doc = fs::read_to_string(&auth_path).unwrap();
            assert_eq!(first_principal_tenant(&doc).as_deref(), Some(tenant));

            fs::remove_file(&auth_path).unwrap();
            fs::write(&saved, "damaged").unwrap();
            provision_tenant(&cli).expect_err("a damaged id is not a reason for a new one");
            fs::remove_dir_all(directory).unwrap();
        }
    }

    /// Without --auth-file there is no auth file to read or create: a stdio
    /// install keeps the tenant its config already names, in [server] and
    /// [viz], and no credentials are generated.
    #[test]
    fn provision_tenant_without_an_auth_file_keeps_the_configured_tenant_and_writes_no_credentials()
    {
        let directory = std::env::temp_dir().join(format!(
            "ferrosa-memory-no-auth-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&directory).unwrap();
        let config_path = directory.join("ferrosa-memory.toml");
        let tenant = "33333333-3333-3333-3333-333333333333";
        fs::write(
            &config_path,
            format!("[server]\ntransport = \"stdio\"\ntenant_id = \"{tenant}\"\n"),
        )
        .unwrap();
        let cli = Cli {
            command: Command::ProvisionTenant,
            yes: false,
            dry_run: false,
            system: false,
            delete_data: false,
            allow_destructive: false,
            json: false,
            log_lines: doctor_sources::DEFAULT_LOG_LINES,
            config: Some(config_path.display().to_string()),
            auth_file: None,
        };

        provision_tenant(&cli).unwrap();

        let config = fs::read_to_string(&config_path).unwrap();
        assert_eq!(
            section_value(&config, "server", "tenant_id").as_deref(),
            Some(tenant)
        );
        assert_eq!(
            section_value(&config, "viz", "tenant_id").as_deref(),
            Some(tenant)
        );
        assert_eq!(section_value(&config, "server", "auth_file"), None);
        let names: Vec<String> = fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().all(|name| !name.contains("auth")),
            "no auth file may be created: {names:?}"
        );
        fs::remove_dir_all(directory).unwrap();
    }

    /// The config holds the database password. One that is open to other users
    /// is restricted, with its backup, even when its content stays the same.
    #[cfg(unix)]
    #[test]
    fn the_config_is_owner_only_when_written_rewritten_and_unchanged() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config/ferrosa-memory.toml");
        write_secret_if_changed(&path, "first\n").unwrap();
        assert_eq!(mode_of(&path), 0o600);

        for content in ["first\n", "second\n"] {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            write_secret_if_changed(&path, content).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
            for entry in fs::read_dir(path.parent().unwrap()).unwrap() {
                let file = entry.unwrap().path();
                assert_eq!(mode_of(&file), 0o600, "{}", file.display());
            }
        }
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 2);
    }

    /// Replacing an existing credentials file leaves it owner-only even when
    /// it was shared: `mode` on open applies only to a file being created,
    /// so the existing file is tightened first.
    #[cfg(unix)]
    #[test]
    fn write_owner_only_tightens_an_existing_shared_file_and_replaces_its_content() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!(
            "ferrosa-memory-owner-only-{}.toml",
            uuid::Uuid::new_v4()
        ));
        fs::write(&path, "old credentials, longer than the new ones\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        write_owner_only(&path, "new\n").unwrap();

        assert_eq!(mode_of(&path), 0o600);
        assert_eq!(fs::read_to_string(&path).unwrap(), "new\n");
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn parse_setup_flags() {
        let cli = parse_args(["setup", "--system", "--yes", "--dry-run"]);
        assert_eq!(cli.command, Command::Setup);
        assert!(cli.system);
        assert!(cli.yes);
        assert!(cli.dry_run);
    }

    #[test]
    fn replace_managed_block_is_idempotent() {
        let block = path_block(Path::new("/tmp/fmem/bin"));
        let once = replace_managed_block("export A=1\n", &block);
        let twice = replace_managed_block(&once, &block);
        assert_eq!(once, twice);
        assert!(once.contains("/tmp/fmem/bin"));
    }

    #[test]
    fn setup_plan_uses_native_defaults() {
        let cli = parse_args(["setup", "--yes"]);
        let plan = setup_plan(&cli).expect("setup plan");
        assert_eq!(plan.install_scope, InstallScope::User);
        assert_eq!(plan.data_scope, DataScope::User);
        assert_eq!(plan.directories.root, home_dir().unwrap().join(".ferrosa"));
        assert!(plan.config_toml.contains("[server]"));
    }
}
