//! `fmem repair` -- doctor's findings, with the fix and its risk class.
//!
//! ## Why this is a separate command from `doctor`
//!
//! `fmem doctor` answers "why is memory not reaching my harness" by walking the
//! harness chain and writing nothing, so it can be run twice to confirm itself.
//! Fixing what it finds is a different act with different consent: creating a
//! table is not the same decision as turning off the access control on a
//! database. So the repair is its own command, and every action carries the class
//! of change it makes.
//!
//! ## The classes
//!
//! - **additive** -- create a missing table, grant a missing privilege. Runs
//!   under `--yes`, safe to repeat.
//! - **interruptive** -- restart a launchd job to pick up a config or env change, or
//!   stop a duplicate from this install root that is holding a port the job needs.
//!   Runs under `--yes`, after naming the job (or the pid) and what it costs. A
//!   listener that is not part of this install is reported and never stopped, with
//!   or without `--allow-destructive`.
//! - **destructive** -- disable CQL auth, or overwrite a value someone chose by
//!   hand. NEVER runs under `--yes`: it needs `--allow-destructive`, and prints
//!   what it costs and how to undo it before it acts.
//!
//! With no flags it prints every finding, its class, the command that fixes it and
//! the blast radius (`N additive, M interruptive, K destructive`), and changes
//! nothing.
//!
//! ## Which systems it looks at
//!
//! The same discovery `fmem status` and `ferrosa-memory doctor` use: the install
//! layout, launchd jobs, and config paths named by running processes, deduplicated
//! by resolved path. There is no second list of systems.
//!
//! Correctness: Correct when nothing outside its class's consent is executed, when
//! a finding it cannot fix says why, and when the exit code is non-zero unless
//! everything it found was fixed or nothing needed fixing.
//! Last revised: 2026-10-22
//! Last changed: A non-CQL listener is listed as held, not as failing to answer CQL.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Result;
use ferrosa_memory_core::discovery::{self, DiscoveredSystem, FoundBy, ScanInputs};
use ferrosa_memory_core::node_auth::cql_auth_posture;
use ferrosa_memory_core::ports;
use ferrosa_memory_core::repair::{self, Consent, LiveHost, Observation};
use ferrosa_memory_core::{config, discovery::Node};

/// What `fmem repair` was asked for.
#[derive(Debug, Default)]
pub struct Options {
    /// The home whose systems to repair; `None` means this account's own.
    pub home: Option<PathBuf>,
    /// A memory config named on the command line, ahead of discovery.
    pub config: Option<PathBuf>,
    /// Apply additive and interruptive findings.
    pub yes: bool,
    /// Apply destructive findings too.
    pub allow_destructive: bool,
    /// Print the plan even when `--yes` was given.
    pub dry_run: bool,
}

/// Print every finding with its class, then apply what the consent allows.
///
/// Returns the exit code rather than exiting, so a caller (and the tests) can see
/// it.
///
/// # Errors
///
/// `HOME` is unset with no `--home`.
pub fn run(options: &Options) -> Result<i32> {
    let home = match &options.home {
        Some(dir) => dir.clone(),
        None => std::env::var("HOME")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "cannot tell which systems to repair: HOME is unset. Name the home with \
                     --home <dir>."
                )
            })?,
    };

    let systems = systems_from(&scan_inputs(&home, options.config.as_deref()));
    let mut host = LiveHost::for_home(&home);

    println!("Memory repair for {}", home.display());
    if systems.is_empty() {
        println!();
        println!(
            "No memory system was found on this host, so there is nothing to repair. \
             `fmem doctor` and `ferrosa-memory doctor` say where a system was looked for."
        );
        return Ok(0);
    }
    println!();
    println!("{} system(s) discovered:", systems.len());
    for system in &systems {
        println!("  {} ({})", system.label(), system.found_by().label());
    }

    let mut runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut port_probe = ports::SystemProbe::new();
    let mut observations = Vec::new();
    for system in &systems {
        observations.push(observe(system, &mut runtime, &mut port_probe));
    }

    println!("\nPorts these systems need:");
    let mut checked = 0usize;
    for observation in &observations {
        for port in &observation.ports {
            println!(
                "  {}: {} port {}: {}",
                observation.label,
                port.spec.role.label(),
                port.spec.port,
                describe_port(port)
            );
            checked += 1;
        }
    }
    if checked == 0 {
        println!("  (no configured port could be read from these systems)");
    }
    let plan = repair::plan(&observations);
    println!("{}", repair::render(&plan));
    if plan.is_empty() {
        return Ok(0);
    }

    let dry_run = options.dry_run || !options.yes;
    if dry_run {
        println!(
            "Dry run: nothing was changed. Re-run with --yes to apply the additive and \
             interruptive fixes above."
        );
        if plan.has_destructive() {
            println!(
                "The destructive fix above additionally needs --allow-destructive, and says what \
                 it costs before it runs."
            );
        }
        std::io::stdout().flush()?;
        return Ok(1);
    }

    let consent = Consent {
        yes: options.yes,
        allow_destructive: options.allow_destructive,
        dry_run,
    };
    println!("Applying:\n");
    let mut log = String::new();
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
    if plan.has_destructive() && !options.allow_destructive {
        println!(
            "A destructive finding was left alone: it needs --allow-destructive, which no other \
             flag implies."
        );
    }
    std::io::stdout().flush()?;
    Ok(outcome.exit_code())
}

/// Observe one discovered system: its ports, its config, its posture and its
/// cluster.
///
/// The ports are probed first because a port held by something that does not speak
/// CQL is why the cluster probe below fails. `probe` is the one thing here that
/// touches the machine beyond reading files, and it is a [`ports::PortProbe`] so a
/// test can put a table in its place.
fn observe(
    system: &DiscoveredSystem,
    runtime: &mut tokio::runtime::Runtime,
    probe: &mut dyn ports::PortProbe,
) -> Observation {
    let posture = system.node_config.as_deref().map(cql_auth_posture);
    // Read once for every system on this host; the probe caches the table.
    let jobs = probe.jobs();
    // The root the system's binaries live under is the only thing that can make a
    // holder ours. With no root, nothing is ours and no process is stopped.
    let roots = repair::install_root_for(system)
        .map(ports::TrustedRoots::new)
        .unwrap_or_default();
    let Some(memory_config) = system.memory_config.clone() else {
        let specs = ports::specs_for(None, &system.node_configs());
        let observed = ports::observe(&specs, probe, &roots);
        return repair::observe(system, posture, None, None, observed, jobs);
    };
    let parsed = std::fs::read_to_string(&memory_config)
        .ok()
        .and_then(|body| config::parse_config(&body).ok());
    let observed = ports::observe(
        &ports::specs_for(parsed.as_ref(), &system.node_configs()),
        probe,
        &roots,
    );
    let tables = parsed
        .as_ref()
        .map(|config| repair::probe_tables(config, runtime));
    repair::observe(
        system,
        posture,
        parsed.as_ref(),
        tables.as_ref(),
        observed,
        jobs,
    )
}

/// One line per port checked, so a dry run shows the probe ran and what it found.
fn describe_port(port: &ports::PortObservation) -> String {
    match (&port.occupant, port.cql_answers) {
        (None, _) => "nothing listening".to_owned(),
        // Internode, admin and HTTP listeners never speak CQL; saying so of
        // them reads as a fault on every healthy node.
        (Some(occupant), false) if port.spec.role != ports::PortRole::Cql => format!(
            "held by {}",
            match occupant.pid {
                Some(pid) => format!("pid {pid} ({})", occupant.command),
                None => occupant.command.clone(),
            }
        ),
        (Some(occupant), true) => format!(
            "{} answers CQL",
            match occupant.pid {
                Some(pid) => format!("pid {pid} ({})", occupant.command),
                None => occupant.command.clone(),
            }
        ),
        (Some(occupant), false) => format!(
            "held by {}, which does not answer CQL",
            match occupant.pid {
                Some(pid) => format!("pid {pid} ({})", occupant.command),
                None => occupant.command.clone(),
            }
        ),
    }
}

/// The systems this host runs, for a caller that wants the list without probing.
#[must_use]
pub fn systems(home: &Path, explicit: Option<&Path>) -> Vec<DiscoveredSystem> {
    systems_from(&scan_inputs(home, explicit))
}

/// The scan this command runs: the host's own sources, plus `--config` ahead of
/// them.
#[must_use]
fn scan_inputs(home: &Path, explicit: Option<&Path>) -> ScanInputs {
    let mut inputs = ScanInputs::host(home);
    if let Some(explicit) = explicit {
        inputs.explicit = Some(explicit.to_path_buf());
    }
    inputs
}

/// Enumerate from given inputs.
///
/// Separate from [`systems`] so a test can pass fixture plists and an empty `ps`
/// listing: the real process table belongs to whoever runs the tests, and a test
/// that reads it is a test about their machine.
#[must_use]
fn systems_from(inputs: &ScanInputs) -> Vec<DiscoveredSystem> {
    discovery::discover(inputs)
}

/// Where each system was found, for a caller printing them.
#[must_use]
pub fn describe_systems(systems: &[DiscoveredSystem]) -> Vec<(String, FoundBy)> {
    systems
        .iter()
        .map(|system| (system.label(), system.found_by()))
        .collect()
}

/// Unused re-export guard: `Node` is part of the plist contract the plists here
/// are parsed with, so it is named rather than hidden behind `discovery::`.
#[allow(dead_code)]
fn _plist_node_is_public(_node: Node) {}

#[cfg(test)]
mod tests {
    use super::*;

    /// A port table with nothing in it: this test is about the config, not the
    /// machine.
    struct NoPorts;

    impl ports::PortProbe for NoPorts {
        fn occupant(&mut self, _port: u16) -> Option<ports::Occupant> {
            None
        }

        fn cql_answers(&mut self, _port: u16) -> bool {
            false
        }

        fn jobs(&mut self) -> Vec<ports::Job> {
            Vec::new()
        }

        fn account_uid(&mut self) -> Option<u32> {
            None
        }
    }

    /// A fixture home, with every OS probe switched off except its own two
    /// directories.
    fn fixture() -> (tempfile::TempDir, ScanInputs) {
        let home = tempfile::tempdir().expect("home");
        let inputs = ScanInputs::fixture(home.path());
        (home, inputs)
    }

    /// The discovery the CLI uses is the core's: a fixture home with one install
    /// and no plists yields exactly one system, which is the plain-install case.
    #[test]
    fn a_fixture_home_yields_one_system() {
        let (home, inputs) = fixture();
        let dir = home.path().join(".ferrosa").join("config");
        std::fs::create_dir_all(&dir).expect("config dir");
        std::fs::write(
            dir.join("ferrosa-memory.toml"),
            "[ferrosa]\ncontact_points = [\"127.0.0.1:9042\"]\n",
        )
        .expect("config");
        let systems = systems_from(&inputs);
        assert_eq!(systems.len(), 1);
        assert_eq!(systems[0].found_by(), FoundBy::InstallLayout);
        assert_eq!(
            describe_systems(&systems),
            vec![("ferrosa-memory.toml".to_owned(), FoundBy::InstallLayout)]
        );
    }

    /// A home with nothing installed is not an error: there is simply nothing to
    /// repair, and saying so is the answer.
    #[test]
    fn an_empty_home_has_no_systems() {
        let (_home, inputs) = fixture();
        assert!(systems_from(&inputs).is_empty());
    }

    /// A dry run changes nothing, whatever the fixture looks like.
    #[test]
    fn a_dry_run_needs_no_flags_and_writes_nothing() {
        let home = tempfile::tempdir().expect("home");
        let dir = home.path().join(".ferrosa").join("config");
        std::fs::create_dir_all(&dir).expect("config dir");
        let node = dir.join("ferrosa.toml");
        std::fs::write(&node, "[cql]\nauth_enabled = true\n").expect("node config");
        std::fs::write(
            dir.join("ferrosa-memory.toml"),
            "[ferrosa]\ncontact_points = [\"127.0.0.1:1\"]\nkeyspace = \"agent_memory\"\nusername = \"u\"\npassword = \"p\"\n",
        )
        .expect("memory config");
        let before = std::fs::read_to_string(&node).expect("read");

        let systems = systems_from(&ScanInputs::fixture(home.path()));
        assert_eq!(systems.len(), 1, "{systems:?}");
        let mut runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let mut observation = observe(&systems[0], &mut runtime, &mut NoPorts);
        // The node at 127.0.0.1:1 cannot answer, so the probe saw nothing; state
        // what a live probe would have seen -- auth refusing the memory role.
        observation.auth_blocks = true;
        let plan = repair::plan(&[observation]);
        // Auth is on in the node config and blocks the role, so there is a
        // destructive finding and nothing that `--yes` alone may touch.
        assert_eq!(plan.counts().destructive, 1, "{plan:?}");
        let mut log = String::new();
        let mut host = repair::LiveHost::for_home(home.path());
        let outcome = repair::apply(
            &mut host,
            &plan,
            &Consent {
                yes: false,
                allow_destructive: false,
                dry_run: true,
            },
            &mut log,
        );
        assert_eq!(outcome.applied(), 0, "{log}");
        assert_eq!(
            std::fs::read_to_string(&node).expect("read"),
            before,
            "a dry run must not touch the node config"
        );
    }
}
