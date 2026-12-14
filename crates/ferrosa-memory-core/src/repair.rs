//! `repair` -- turning what `doctor` found into actions a person consents to.
//!
//! ## Why the class of an action is the design
//!
//! A repair command that applies "whatever is wrong" is a command that can take
//! away the only access control on a database because a readiness check was
//! unhappy. So every action carries a class, and the class decides what consent
//! it needs:
//!
//! | class          | consent                                   | examples                                                     |
//! |----------------|-------------------------------------------|--------------------------------------------------------------|
//! | `additive`     | `--yes`                                   | create a missing table; grant a missing privilege            |
//! | `interruptive` | `--yes`, after naming the job and its cost| restart a launchd job; stop a stale duplicate holding a port |
//! | `destructive`  | `--allow-destructive`, after the cost      | disable CQL auth; rewrite a value someone chose by hand      |
//!
//! The classes are not a severity scale to be collapsed: additive actions only
//! add capability or schema objects and are safe to repeat; interruptive ones
//! drop in-flight sessions; destructive ones remove something that exists. A
//! destructive action is NEVER executed under `--yes`, and the finding stays in
//! the report as `requires --allow-destructive: <reason>` so a partial repair is
//! visible rather than silent.
//!
//! ## Idempotence
//!
//! Every action is written to be safe to run twice: migrations are
//! `IF NOT EXISTS`, `GRANT` is a union, the posture writer returns `false` when
//! the file already says what we want, and `launchctl kickstart -k` restarts a
//! job regardless of its current state.
//!
//! ## Ports, and the one thing no flag changes
//!
//! A node that cannot bind its CQL port exits, so CQL never opens and the memory
//! daemon logs a readiness-probe failure for hours. The cause is one port held by
//! another process, and [`crate::ports`] names it. Which of the three classes that
//! becomes is decided by one question: is the holder a process this install may
//! stop?
//!
//! - Ours, and nothing supervises it: a duplicate left by an earlier start. That
//!   is interruptive, `--yes` stops it, and the report says what stopped.
//! - Ours, and a launchd job supervises it: reported, not stopped. Killing it only
//!   makes launchd start it again, so the fix is a config change.
//! - Not ours: reported with its pid, command and port, and never stopped. That is
//!   not a consent setting. `--allow-destructive` widens which findings may run, it
//!   never widens whose process may be killed, and [`stop_is_ours`] is checked
//!   before the stop and again by the host on the live command line.
//!
//! ## What it refuses
//!
//! A repair with no safe path prints why and does nothing: a grant plan with no
//! admin credentials, a migration with no `migrate` binary, a node config that
//! cannot be parsed. Refusing is a result, not a failure -- half-applying is the
//! failure.
//!
//! Correctness: Correct when no action outside its class's consent is executed,
//! when a report accounts for every finding as applied, skipped or refused, and
//! when no secret value is printed.
//! Last revised: 2026-10-22
//! Last changed: A node's own non-CQL listeners are not collisions; `entity_store`
//! replaces the `entities` table no DDL creates; auth on is a finding only when it
//! blocks the memory role.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::node_auth::{CqlAuthPosture, disable_cql_auth};

/// How long a stale listener gets to exit on SIGTERM before it is killed.
///
/// Long enough for a node to close its listeners and finish the write it was in the
/// middle of, short enough that a repair does not look hung.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// The tables the serving path needs before it can answer anything.
///
/// A bootstrap that stopped partway -- interrupted, or refused outright on a node
/// whose CQL auth the memory role cannot satisfy -- leaves a memory system whose
/// install root, binaries, config and HTTP port all look healthy. Every one of
/// those is a FILE; none of them is a table. That is the shape `doctor` missed,
/// and it is why `repair` runs the migrations rather than restarting anything.
pub const REQUIRED_TABLES: &[&str] = &[
    "entity_store",
    "entity_types",
    "context_segments",
    "memo_cache",
    "consolidation_requests",
    "feedback_outcomes",
];

/// How much an action changes, and therefore what consent it needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RiskClass {
    /// Adds schema objects or capability. Safe under `--yes`, safe to repeat.
    Additive,
    /// Restarts a service. Drops in-flight sessions on it. Needs `--yes`.
    Interruptive,
    /// Removes an existing capability or overwrites a hand-made decision.
    /// Never executed without `--allow-destructive`.
    Destructive,
}

impl RiskClass {
    /// The word in the report.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Additive => "additive",
            Self::Interruptive => "interruptive",
            Self::Destructive => "destructive",
        }
    }

    /// Whether `--yes` alone is enough.
    #[must_use]
    pub const fn runs_under_yes(self) -> bool {
        matches!(self, Self::Additive | Self::Interruptive)
    }
}

/// The change an action makes, in a form the engine can execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Create the missing tables by running the existing migrations for this
    /// system's keyspace.
    CreateSchema {
        /// The system's memory config; the migration runner reads the keyspace,
        /// contact points and admin credentials from it.
        memory_config: PathBuf,
    },
    /// Grant the runtime role the privileges it is missing.
    GrantPrivileges {
        /// The system's memory config, for the contact points.
        memory_config: PathBuf,
        /// The role that lacks them.
        role: String,
        /// `GRANT <permission> ON <resource> TO <role>` statements, already
        /// rendered. Applied as the admin role when auth is on.
        statements: Vec<String>,
    },
    /// Write the posture the installer intends into a node config. Additive when
    /// the file does not state it, destructive when it states the opposite.
    WriteAuthPosture {
        /// The node config to reconcile.
        node_config: PathBuf,
        /// What it says now, which decides the class.
        from: CqlAuthPosture,
    },
    /// Restart a launchd job so it reads the config or environment it is
    /// supposed to run.
    RestartJob {
        /// The job's label, exactly as `launchctl list` shows it.
        label: String,
    },
    /// Stop a process from this install root that is holding a port the
    /// supervised job needs.
    ///
    /// Only ever built for a pid whose command line is under `install_root` and
    /// which no launchd job supervises -- see [`stop_is_ours`]. The root travels
    /// with the action so the host can repeat the check at kill time.
    StopStaleListener {
        /// The pid holding the port.
        pid: u32,
        /// Its command line, as the plan printed it.
        command: String,
        /// The port it holds.
        port: u16,
        /// The install root the command line must be under.
        install_root: PathBuf,
    },
    /// A listener this command will not stop, whatever the flags say: the change
    /// belongs to the installer, which moves the config block to a free port.
    RelocateBlock {
        /// The port it holds.
        port: u16,
        /// Its pid, when the platform would name it.
        pid: Option<u32>,
        /// Its command line.
        command: String,
    },
}

impl Action {
    /// The command a person could run instead, which is what the dry run prints.
    #[must_use]
    pub fn command(&self) -> String {
        match self {
            Self::CreateSchema { memory_config } => format!(
                "run the migrations for the keyspace in {} (`repair --yes` does this in \
                 process)",
                memory_config.display()
            ),
            Self::GrantPrivileges { statements, .. } => statements.join("; "),
            Self::WriteAuthPosture { node_config, .. } => format!(
                "set `[cql] auth_enabled = false` in {}",
                node_config.display()
            ),
            Self::RestartJob { label } => format!("launchctl kickstart -k gui/$(id -u)/{label}"),
            Self::StopStaleListener { pid, port, .. } => {
                format!("kill {pid} (the duplicate holding port {port})")
            }
            Self::RelocateBlock { port, pid, .. } => match pid {
                Some(pid) => format!(
                    "move the config block that binds port {port} to a free port (its owner is \
                     pid {pid}); this command will not stop a process it did not start"
                ),
                None => format!(
                    "move the config block that binds port {port} to a free port; this command \
                     will not stop a process it could not identify"
                ),
            },
        }
    }

    /// The system this action belongs to.
    #[must_use]
    pub fn system(&self) -> Option<&Path> {
        match self {
            Self::CreateSchema { memory_config } | Self::GrantPrivileges { memory_config, .. } => {
                Some(memory_config)
            }
            Self::WriteAuthPosture { node_config, .. } => Some(node_config),
            Self::RestartJob { .. }
            | Self::StopStaleListener { .. }
            | Self::RelocateBlock { .. } => None,
        }
    }
}

/// One finding, and what would fix it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// The system, as the report names it (a launchd label or a config path).
    pub system: String,
    /// What is wrong, in the operator's terms.
    pub what: String,
    /// How much the fix changes.
    pub class: RiskClass,
    /// The fix.
    pub action: Action,
    /// For a destructive action: what it costs, printed before it runs.
    pub cost: Option<String>,
    /// For a destructive action: how to put it back.
    pub undo: Option<String>,
    /// Why this finding cannot be fixed here. Refused, not applied.
    pub blocked: Option<String>,
}

impl Finding {
    /// A finding that can be fixed.
    #[must_use]
    pub fn new(
        system: impl Into<String>,
        what: impl Into<String>,
        class: RiskClass,
        action: Action,
    ) -> Self {
        Self {
            system: system.into(),
            what: what.into(),
            class,
            action,
            cost: None,
            undo: None,
            blocked: None,
        }
    }

    /// A finding this command will not touch, and why.
    #[must_use]
    pub fn refused(
        system: impl Into<String>,
        what: impl Into<String>,
        class: RiskClass,
        action: Action,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            blocked: Some(reason.into()),
            ..Self::new(system, what, class, action)
        }
    }

    /// Attach what a destructive action costs and how to undo it.
    #[must_use]
    pub fn with_cost(mut self, cost: impl Into<String>, undo: impl Into<String>) -> Self {
        self.cost = Some(cost.into());
        self.undo = Some(undo.into());
        self
    }
}

/// Everything repair would do, in report order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// The findings, grouped by system in discovery order.
    pub findings: Vec<Finding>,
}

impl Plan {
    /// How many of each class, for the summary line that shows blast radius.
    ///
    /// Blocked findings are counted: a person deciding whether to consent needs
    /// to see that three problems exist even if this command can only fix one.
    #[must_use]
    pub fn counts(&self) -> Counts {
        let mut counts = Counts::default();
        for finding in &self.findings {
            match finding.class {
                RiskClass::Additive => counts.additive += 1,
                RiskClass::Interruptive => counts.interruptive += 1,
                RiskClass::Destructive => counts.destructive += 1,
            }
            if finding.blocked.is_some() {
                counts.refused += 1;
            }
        }
        counts
    }

    /// Whether there is anything to do.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.findings.is_empty()
    }

    /// The one-line blast radius, printed before any consent is asked for.
    #[must_use]
    pub fn summary(&self) -> String {
        let counts = self.counts();
        let mut line = format!(
            "{} additive, {} interruptive, {} destructive",
            counts.additive, counts.interruptive, counts.destructive
        );
        if counts.refused > 0 {
            line.push_str(&format!(
                " ({} cannot be fixed by this command)",
                counts.refused
            ));
        }
        line
    }

    /// Whether any finding is destructive, which is what decides if the report
    /// has to mention `--allow-destructive` at all.
    #[must_use]
    pub fn has_destructive(&self) -> bool {
        self.findings
            .iter()
            .any(|finding| finding.class == RiskClass::Destructive)
    }
}

/// The counts in a [`Plan`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// Additive findings.
    pub additive: usize,
    /// Interruptive findings.
    pub interruptive: usize,
    /// Destructive findings.
    pub destructive: usize,
    /// Findings no consent can fix here.
    pub refused: usize,
}

/// What the caller consented to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Consent {
    /// Apply additive and interruptive findings.
    pub yes: bool,
    /// Apply destructive findings too.
    pub allow_destructive: bool,
    /// Do not execute anything, whatever the other flags say.
    pub dry_run: bool,
}

/// What one finding came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Disposition {
    /// Executed. The string says what changed.
    Applied(String),
    /// Not executed because it needs `--allow-destructive`.
    SkippedDestructive,
    /// Not executed because this command cannot fix it. The string says why.
    Refused(String),
    /// Nothing to do: the action found the world already correct.
    Unchanged(String),
    /// Dry run: printed, not executed.
    Described,
}

/// What happened to a whole plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    /// One entry per finding, in plan order.
    pub dispositions: Vec<Disposition>,
}

impl Outcome {
    /// Findings actually changed.
    #[must_use]
    pub fn applied(&self) -> usize {
        self.dispositions
            .iter()
            .filter(|d| matches!(d, Disposition::Applied(_)))
            .count()
    }

    /// Findings left unfixed for any reason, including a dry run.
    #[must_use]
    pub fn unfixed(&self) -> usize {
        self.dispositions
            .iter()
            .filter(|d| !matches!(d, Disposition::Applied(_) | Disposition::Unchanged(_)))
            .count()
    }

    /// The exit code this outcome implies.
    ///
    /// `0` when everything was fixed or nothing needed fixing, `1` when
    /// something remains. A destructive finding skipped for want of
    /// `--allow-destructive` leaves something unfixed, so it is non-zero unless
    /// at least one other finding WAS fixed -- in which case the report already
    /// names what remains and the caller has the truth in front of them.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        if self.applied() > 0 {
            return 0;
        }
        if self.dispositions.is_empty() {
            return 0;
        }
        let settled = self
            .dispositions
            .iter()
            .all(|d| matches!(d, Disposition::Unchanged(_)));
        i32::from(!settled)
    }
}

/// The effects repair needs, so a fixture can stand in for a cluster.
///
/// Only the machine and the database are here. Everything the decision depends
/// on is in the [`Plan`], so the tests exercise the consent rules with no
/// cluster and no launchd.
pub trait RepairHost {
    /// Run the migrations for one system's keyspace. Returns what changed.
    fn create_schema(&mut self, memory_config: &Path) -> Result<String, String>;

    /// Apply grant statements as the admin role. Returns what changed.
    fn grant_privileges(
        &mut self,
        memory_config: &Path,
        role: &str,
        statements: &[String],
    ) -> Result<String, String>;

    /// Write `[cql] auth_enabled = false` into a node config. Returns what
    /// changed, or that it already said that.
    fn write_auth_posture(&mut self, node_config: &Path) -> Result<String, String>;

    /// Restart a launchd job. Returns what changed.
    fn restart_job(&mut self, label: &str) -> Result<String, String>;

    /// Stop a process this install owns, holding a port this system needs.
    ///
    /// `under` is the install root the pid's command line must be under. The host
    /// must re-read that command line and refuse when it is not: the plan is a
    /// snapshot, and the pid could have been reused since. Returns what stopped.
    fn stop_process(&mut self, pid: u32, under: &Path) -> Result<String, String>;
}

/// Print the plan, every finding with its class, and the summary line.
///
/// `--allow-destructive` appears only when a destructive finding exists, so a
/// healthy host is never told about a flag it must not use.
#[must_use]
pub fn render(plan: &Plan) -> String {
    let mut out = String::new();
    if plan.is_empty() {
        out.push_str("Nothing to repair: every check passed.\n");
        return out;
    }

    let mut last_system: Option<&str> = None;
    for finding in &plan.findings {
        if last_system != Some(finding.system.as_str()) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("{}:\n", finding.system));
            last_system = Some(finding.system.as_str());
        }
        out.push_str(&format!("  [{}] {}\n", finding.class.label(), finding.what));
        out.push_str(&format!("      fix: {}\n", finding.action.command()));
        if let Some(reason) = &finding.blocked {
            out.push_str(&format!("      cannot be fixed here: {reason}\n"));
        }
        if finding.class != RiskClass::Additive {
            if let Some(cost) = &finding.cost {
                out.push_str(&format!("      cost: {cost}\n"));
            }
            if let Some(undo) = &finding.undo {
                out.push_str(&format!("      undo: {undo}\n"));
            }
        }
        if finding.class == RiskClass::Destructive && finding.blocked.is_none() {
            out.push_str(&format!(
                "      requires --allow-destructive: {}\n",
                finding
                    .cost
                    .as_deref()
                    .unwrap_or("it removes something that exists")
            ));
        }
    }
    out.push('\n');
    out.push_str(&plan.summary());
    out.push('\n');
    out
}

/// Execute what the consent allows, printing each action and what it changed.
///
/// The log goes into `out` rather than stdout so the tests can read it.
pub fn apply(
    host: &mut dyn RepairHost,
    plan: &Plan,
    consent: &Consent,
    out: &mut String,
) -> Outcome {
    let mut outcome = Outcome::default();
    // A pid that holds two ports this system needs is one finding per port and
    // one stop: the second report says it was already stopped.
    let mut stopped: Vec<u32> = Vec::new();
    for finding in &plan.findings {
        let disposition = apply_one(host, finding, consent, out, &mut stopped);
        out.push_str(&format!(
            "  {}: {}\n      {}\n",
            finding.system,
            finding.class.label(),
            describe(&disposition)
        ));
        outcome.dispositions.push(disposition);
    }
    outcome
}

fn apply_one(
    host: &mut dyn RepairHost,
    finding: &Finding,
    consent: &Consent,
    out: &mut String,
    stopped: &mut Vec<u32>,
) -> Disposition {
    if let Some(reason) = &finding.blocked {
        return Disposition::Refused(reason.clone());
    }
    if consent.dry_run {
        return Disposition::Described;
    }
    if !consent.yes {
        return Disposition::Described;
    }
    if finding.class == RiskClass::Destructive && !consent.allow_destructive {
        return Disposition::SkippedDestructive;
    }
    // The invariant, checked with no reference to consent: a pid whose command
    // line is not under the install root is never stopped, with `--yes`, with
    // `--allow-destructive`, or with any flag added later. This is the second
    // check -- the plan refuses to build such an action at all, and the host
    // repeats it on the live command line -- because a kill is not undoable.
    if matches!(finding.action, Action::StopStaleListener { .. }) && !stop_is_ours(&finding.action)
    {
        return Disposition::Refused(format!(
            "refusing to stop pid: {}",
            match &finding.action {
                Action::StopStaleListener {
                    pid,
                    command,
                    install_root,
                    ..
                } => format!(
                    "pid {pid} ({command}) is not under {}, so it is not a process this command \
                     may stop, whatever the flags say",
                    install_root.display()
                ),
                _ => "the process is not under this install root".to_owned(),
            }
        ));
    }
    if let Action::StopStaleListener { pid, .. } = &finding.action
        && stopped.contains(pid)
    {
        return Disposition::Unchanged(format!(
            "pid {pid} was already stopped for another port this system needs"
        ));
    }
    if finding.class == RiskClass::Destructive {
        // Printed before the change, not after: the point of a destructive
        // warning is to arrive before the thing it warns about.
        out.push_str(&format!(
            "\n!! destructive: {}\n   changes: {}\n   cost: {}\n   undo: {}\n",
            finding.what,
            finding.action.command(),
            finding.cost.as_deref().unwrap_or("not stated"),
            finding.undo.as_deref().unwrap_or("not stated"),
        ));
    }

    let result = match &finding.action {
        Action::CreateSchema { memory_config } => host.create_schema(memory_config),
        Action::GrantPrivileges {
            memory_config,
            role,
            statements,
        } => host.grant_privileges(memory_config, role, statements),
        Action::WriteAuthPosture { node_config, .. } => host.write_auth_posture(node_config),
        Action::RestartJob { label } => host.restart_job(label),
        Action::StopStaleListener {
            pid, install_root, ..
        } => host.stop_process(*pid, install_root),
        // Never executed here by design: a block this install does not own is
        // moved by the installer, not killed by a repair command.
        Action::RelocateBlock { .. } => Err(
            "this finding is not carried out by this command: the installer moves the block"
                .to_owned(),
        ),
    };
    if result.is_ok()
        && let Action::StopStaleListener { pid, .. } = &finding.action
    {
        stopped.push(*pid);
    }
    match result {
        Ok(changed) => Disposition::Applied(changed),
        Err(reason) => Disposition::Refused(reason),
    }
}

/// One line for a disposition.
#[must_use]
pub fn describe(disposition: &Disposition) -> String {
    match disposition {
        Disposition::Applied(changed) => format!("changed: {changed}"),
        Disposition::Unchanged(note) => format!("nothing to do: {note}"),
        Disposition::SkippedDestructive => "requires --allow-destructive: left unfixed".to_owned(),
        Disposition::Refused(reason) => format!("refused: {reason}"),
        Disposition::Described => "would run the fix above (dry run)".to_owned(),
    }
}

// ─── Building a plan from what doctor observed ──────────────────────────────

/// What one discovered system's probe found. Pure data: no cluster needed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observation {
    /// The system, as the report names it.
    pub label: String,
    /// Its memory config, when it has one.
    pub memory_config: Option<PathBuf>,
    /// The node config doctor read its posture from.
    pub node_config: Option<PathBuf>,
    /// That config's posture.
    pub posture: Option<CqlAuthPosture>,
    /// Required tables the live probe could not read.
    pub missing_tables: Vec<String>,
    /// `GRANT …` statements the runtime role is missing.
    pub missing_grants: Vec<String>,
    /// The runtime role that lacks them.
    pub runtime_role: String,
    /// Whether admin credentials are configured, for DDL and grants.
    pub admin_configured: bool,
    /// The launchd label this system runs under, if any.
    pub launchd_label: Option<String>,
    /// The node config the job's environment names, when it names a different
    /// one from the file the memory config sits beside.
    pub env_node_config: Option<PathBuf>,
    /// The install root this system's binaries live under, when one is known.
    ///
    /// It is the only thing that can make a process ours: without it a listener
    /// is reported and left alone.
    pub install_root: Option<PathBuf>,
    /// Every configured port this system needs, as probed.
    pub ports: Vec<crate::ports::PortObservation>,
    /// This account's launchd jobs, so a holder can be told from a supervised one.
    pub jobs: Vec<crate::ports::Job>,
    /// Whether the probe saw auth stop the memory role: a refused read, or a
    /// login the node rejected. `auth_enabled = true` alone is not evidence --
    /// it is the installer's default, with credentials it provisioned.
    pub auth_blocks: bool,
}

impl Observation {
    /// Whether the job's environment points at a different node config than the
    /// one this system's files imply.
    #[must_use]
    pub fn env_disagrees(&self) -> bool {
        match (&self.env_node_config, &self.node_config) {
            (Some(env), Some(config)) => resolved(env) != resolved(config),
            // A job that names a node config where the memory config has none
            // beside it is not a disagreement: it is the only source.
            _ => false,
        }
    }
}

fn resolved(path: &Path) -> String {
    std::fs::canonicalize(path).map_or_else(
        |_| path.display().to_string(),
        |real| real.display().to_string(),
    )
}

/// How a report names the process holding a port.
fn describe_owner(occupant: &crate::ports::Occupant) -> String {
    match occupant.pid {
        Some(pid) => format!("pid {pid} ({})", occupant.command),
        None => format!("an unnamed process ({})", occupant.command),
    }
}

/// Whether a planned stop is one this command may carry out.
///
/// The single rule: a pid may be stopped only when its command line is under the
/// install root the plan names. No flag changes that -- `--allow-destructive`
/// widens which *findings* may run, never whose process may be killed -- and the
/// host checks it again on the live command line at kill time, because the plan is
/// a snapshot and a pid can be reused.
#[must_use]
pub fn stop_is_ours(action: &Action) -> bool {
    match action {
        Action::StopStaleListener {
            command,
            install_root,
            ..
        } => crate::ports::command_under(command, install_root),
        _ => true,
    }
}

/// Findings for the ports this system needs.
///
/// A port that accepts connections and does not answer CQL is the shape of the
/// failure this exists for: the node exits on `address in use`, CQL never opens,
/// and the memory daemon logs a readiness probe failure for hours. Naming the
/// port and its owner turns that into one actionable line.
///
/// The classification is the consent model, applied to processes:
///
/// - ours and supervised by launchd: left alone, because stopping it only makes
///   launchd start it again -- two of our own jobs are on one port;
/// - ours and supervised by nothing: a stale duplicate, interruptive to stop;
/// - not ours: never stopped here, whatever the flags. The report says so.
#[must_use]
pub fn port_findings(observation: &Observation) -> Vec<Finding> {
    let label = observation.label.clone();
    let mut findings = Vec::new();
    // The processes serving this system's CQL. A node binds more than its CQL
    // port -- internode, admin, HTTP -- and none of those speak CQL, so a
    // listener held by one of these pids is that node's own, not a collision.
    let serving: Vec<u32> = observation
        .ports
        .iter()
        .filter(|port| port.cql_answers)
        .filter_map(|port| port.occupant.as_ref().and_then(|occupant| occupant.pid))
        .collect();
    for port in &observation.ports {
        let Some(occupant) = &port.occupant else {
            continue;
        };
        // Something answers CQL on this port: that is the port working, not a
        // collision.
        if port.cql_answers {
            continue;
        }
        if port.spec.role != crate::ports::PortRole::Cql
            && occupant.pid.is_some_and(|pid| serving.contains(&pid))
        {
            continue;
        }
        let number = port.spec.port;
        let role = port.spec.role.label();
        // What the connect established, and what it did not. A holder this install
        // did not start is never sent a CQL frame, so the report says it holds the
        // port rather than that it refused to speak CQL: the connect is the whole
        // claim, and overstating it is how a report stops being trusted.
        let what = if port.probed_cql {
            format!(
                "port {number} ({role}) accepts a connection but does not answer CQL: it is held \
                 by {}, so this system's node cannot bind it and CQL never opens",
                describe_owner(occupant)
            )
        } else {
            format!(
                "port {number} ({role}) is held by {}, which is not part of this install, so this \
                 system's node cannot bind it and CQL never opens. Nothing this command did not \
                 start is asked to speak CQL, so the report claims the port, not the protocol",
                describe_owner(occupant)
            )
        };

        let Some(pid) = occupant.pid else {
            findings.push(Finding::refused(
                label.clone(),
                what,
                RiskClass::Interruptive,
                Action::RelocateBlock {
                    port: number,
                    pid: None,
                    command: occupant.command.clone(),
                },
                "the platform would not name the process holding this port, so nothing here could \
                 be stopped safely. The installer must move the config block that binds this port, \
                 or the process must be found and stopped by hand",
            ));
            continue;
        };

        let Some(root) = observation.install_root.as_ref() else {
            findings.push(Finding::refused(
                label.clone(),
                what,
                RiskClass::Interruptive,
                Action::RelocateBlock {
                    port: number,
                    pid: Some(pid),
                    command: occupant.command.clone(),
                },
                "no install root is known for this system, so no process can be shown to belong to \
                 this install and nothing here may stop one. The installer must move the config \
                 block that binds this port",
            ));
            continue;
        };

        if !crate::ports::command_under(&occupant.command, root) {
            findings.push(Finding::refused(
                label.clone(),
                what,
                RiskClass::Interruptive,
                Action::RelocateBlock {
                    port: number,
                    pid: Some(pid),
                    command: occupant.command.clone(),
                },
                format!(
                    "pid {pid} ({}) is not part of this install ({}), so stopping it is out of \
                     scope: --yes does not do it, and --allow-destructive does not make it \
                     possible. The installer must relocate the config block that binds port \
                     {number}, or that process's owner must stop it",
                    occupant.command,
                    root.display()
                ),
            ));
            continue;
        }

        // Ours. A supervised holder is not a duplicate: launchd would only start
        // it again, so the collision is between two of our own jobs.
        if let Some(job) = observation.jobs.iter().find(|job| job.pid == Some(pid)) {
            findings.push(Finding::refused(
                label.clone(),
                what,
                RiskClass::Interruptive,
                Action::RelocateBlock {
                    port: number,
                    pid: Some(pid),
                    command: occupant.command.clone(),
                },
                format!(
                    "pid {pid} is supervised by launchd job {}, so stopping it would only make \
                     launchd start it again. Two processes of this install want port {number}; \
                     one of them needs a different one, and that is a config change the installer \
                     makes",
                    job.label
                ),
            ));
            continue;
        }

        // Ours. A holder that runs as another account -- root, most often -- is
        // still ours to stop in principle and not ours to signal in practice: the
        // kernel answers EPERM, and no flag changes an account. Saying so now is
        // better than attempting a kill and reporting the refusal as a surprise.
        if !port.signalable {
            findings.push(Finding::refused(
                label.clone(),
                what,
                RiskClass::Interruptive,
                Action::RelocateBlock {
                    port: number,
                    pid: Some(pid),
                    command: occupant.command.clone(),
                },
                format!(
                    "pid {pid} ({}) belongs to this install but runs as uid {}, which is not this \
                     command's account, so this command cannot signal it: the kernel refuses with \
                     EPERM, and retrying does not change that. Stop it as that account, or have \
                     the installer move the config block that binds port {number}",
                    occupant.command,
                    occupant
                        .uid
                        .map_or_else(|| "unknown".to_owned(), |uid| uid.to_string())
                ),
            ));
            continue;
        }

        // Ours and supervised by nothing: a duplicate left behind by an earlier
        // start, holding the port the job needs.
        findings.push(
            Finding::new(
                label.clone(),
                what,
                RiskClass::Interruptive,
                Action::StopStaleListener {
                    pid,
                    command: occupant.command.clone(),
                    port: number,
                    install_root: root.clone(),
                },
            )
            .with_cost(
                format!(
                    "stopping pid {pid} ends every session that process is serving; the port \
                     {number} becomes free for the job this system runs"
                ),
                "start that process again by hand if it was meant to be running".to_owned(),
            ),
        );

        // And if this system's own job is loaded but not running, it is the one
        // that has to come back and take the port.
        if let Some(job_label) = &observation.launchd_label
            && let Some(job) = observation.jobs.iter().find(|job| &job.label == job_label)
            && job.pid.is_none()
        {
            findings.push(
                Finding::new(
                    label.clone(),
                    format!(
                        "launchd job {job_label} is loaded and not running, so nothing is left to \
                         bind port {number} once the duplicate is stopped"
                    ),
                    RiskClass::Interruptive,
                    Action::RestartJob {
                        label: job_label.clone(),
                    },
                )
                .with_cost(
                    format!(
                        "restarting {job_label} drops every in-flight session on it; clients \
                         reconnect, open requests fail"
                    ),
                    "nothing to undo: the job comes back with the same configuration",
                ),
            );
        }
    }
    findings
}

/// Build the plan for one observation.
#[must_use]
pub fn plan_system(observation: &Observation) -> Vec<Finding> {
    let mut findings = port_findings(observation);
    let label = observation.label.clone();

    // 1. Missing tables: additive, via the migrations that already own them.
    if !observation.missing_tables.is_empty() {
        let what = format!(
            "schema bootstrap incomplete: {} of {} required tables absent ({})",
            observation.missing_tables.len(),
            REQUIRED_TABLES.len(),
            observation.missing_tables.join(", ")
        );
        let Some(memory_config) = observation.memory_config.clone() else {
            findings.push(Finding::refused(
                label.clone(),
                what,
                RiskClass::Additive,
                Action::CreateSchema {
                    memory_config: PathBuf::from("(unknown)"),
                },
                "this system has no memory config, so there is no keyspace to migrate",
            ));
            return findings;
        };
        let action = Action::CreateSchema { memory_config };
        if observation.posture == Some(CqlAuthPosture::Enabled) && !observation.admin_configured {
            // DDL as the runtime role is exactly what the node refuses. Running
            // it anyway would fail or, worse, half-apply.
            findings.push(Finding::refused(
                label.clone(),
                what,
                RiskClass::Additive,
                action,
                "the node enforces CQL auth and this config has no [ferrosa] \
                 admin_username / admin_password, so creating tables would be refused",
            ));
        } else {
            findings.push(Finding::new(
                label.clone(),
                what,
                RiskClass::Additive,
                action,
            ));
        }
    }

    // 2. Refused privileges: additive, if there is an admin to grant with.
    if !observation.missing_grants.is_empty() {
        let what = format!(
            "{} missing privilege(s) for the runtime role `{}`: {}",
            observation.missing_grants.len(),
            observation.runtime_role,
            observation.missing_grants.join("; ")
        );
        let memory_config = observation
            .memory_config
            .clone()
            .unwrap_or_else(|| PathBuf::from("(unknown)"));
        let action = Action::GrantPrivileges {
            memory_config,
            role: observation.runtime_role.clone(),
            statements: observation.missing_grants.clone(),
        };
        if observation.posture == Some(CqlAuthPosture::Enabled) && !observation.admin_configured {
            findings.push(Finding::refused(
                label.clone(),
                what,
                RiskClass::Additive,
                action,
                "granting needs an admin session and this config has no \
                 [ferrosa] admin_username / admin_password; run the GRANTs above as an \
                 administrator, or configure the admin role",
            ));
        } else {
            findings.push(Finding::new(
                label.clone(),
                what,
                RiskClass::Additive,
                action,
            ));
        }
    }

    // 3. The posture itself.
    if let (Some(node_config), Some(posture)) = (&observation.node_config, observation.posture) {
        match posture {
            // `auth_enabled = true` with provisioned credentials is how every
            // default install ships, so it is a finding only when the probe saw
            // auth stop the memory role.
            CqlAuthPosture::Enabled if !observation.auth_blocks => {}
            // Auth that blocks the memory role. Writing `false` over a
            // hand-chosen `true` removes the access control on the whole node,
            // so it is destructive and is never applied by --yes.
            CqlAuthPosture::Enabled => findings.push(
                Finding::new(
                    label.clone(),
                    format!(
                        "CQL auth is enabled in {} ([cql] auth_enabled = true), so the memory \
                         role cannot create or read its own schema",
                        node_config.display()
                    ),
                    RiskClass::Destructive,
                    Action::WriteAuthPosture {
                        node_config: node_config.clone(),
                        from: posture,
                    },
                )
                .with_cost(
                    "with auth off, any local process can read and write every keyspace on \
                     this node, including the memory keyspace",
                    "set `[cql] auth_enabled = true` again and restart the node; existing \
                     roles and credentials are untouched",
                ),
            ),
            // Not stated at all: inserting the key states the intended posture
            // and removes nobody's capability, so it is additive.
            CqlAuthPosture::Absent => findings.push(Finding::new(
                label.clone(),
                format!(
                    "{} does not state [cql] auth_enabled, so the node's compiled default \
                     applies",
                    node_config.display()
                ),
                RiskClass::Additive,
                Action::WriteAuthPosture {
                    node_config: node_config.clone(),
                    from: posture,
                },
            )),
            CqlAuthPosture::Disabled | CqlAuthPosture::Unknown => {}
        }
    }

    // 4. A job whose environment names a different node config than the files do.
    if observation.env_disagrees()
        && let (Some(env), Some(config)) = (&observation.env_node_config, &observation.node_config)
    {
        let what = format!(
            "this system's job runs with FERROSA_CONFIG={}, but its memory config sits beside \
             {}; the job is reading a different node config than the one checked here",
            env.display(),
            config.display()
        );
        let Some(job_label) = observation.launchd_label.clone() else {
            findings.push(Finding::refused(
                label.clone(),
                what,
                RiskClass::Interruptive,
                Action::RestartJob {
                    label: "(no launchd job)".to_owned(),
                },
                "no launchd job is known for this system, so there is nothing to restart; \
                 restart the process by hand",
            ));
            return findings;
        };
        findings.push(
            Finding::new(
                label.clone(),
                what,
                RiskClass::Interruptive,
                Action::RestartJob {
                    label: job_label.clone(),
                },
            )
            .with_cost(
                format!(
                    "restarting {job_label} drops every in-flight session on it; clients \
                     reconnect, open requests fail"
                ),
                "nothing to undo: the job comes back with the same configuration",
            ),
        );
    }

    findings
}

/// The `GRANT …` statements that give `role` what it is missing on `keyspace`.
///
/// The required set is the shipped roles DDL, so a new grant in
/// `ddl/100_roles.cql` is repaired without this function knowing about it. Only
/// the keyspace-level grant and the tables that were actually refused are
/// included: a plan that grants everything looks like it did more than it did.
#[must_use]
pub fn grant_statements(keyspace: &str, role: &str, refused_tables: &[String]) -> Vec<String> {
    let ddl = crate::migration::qualify_ddl(crate::migration::ROLES_DDL, keyspace);
    let keyspace_resource = format!("keyspace {keyspace}");
    crate::migration::required_runtime_grants(&ddl)
        .into_iter()
        .filter(|grant| {
            grant.resource == keyspace_resource
                || matches_table_resource(&grant.resource, keyspace, refused_tables)
        })
        .map(|grant| {
            format!(
                "GRANT {} ON {} TO {role}",
                grant.permission,
                cql_target(&grant.resource)
            )
        })
        .collect()
}

fn matches_table_resource(resource: &str, keyspace: &str, tables: &[String]) -> bool {
    tables.iter().any(|table| {
        resource == format!("table {keyspace}.{table}")
            // A grant on the keyspace covers every table in it.
            || resource == format!("keyspace {keyspace}")
    })
}

/// A `system_auth.role_permissions` resource string as the CQL target a `GRANT`
/// statement takes.
#[must_use]
pub fn cql_target(resource: &str) -> String {
    if let Some(keyspace) = resource.strip_prefix("keyspace ") {
        return format!("KEYSPACE {keyspace}");
    }
    if let Some(table) = resource.strip_prefix("table ") {
        return table.to_owned();
    }
    resource.to_owned()
}

/// Build the plan for every observed system.
#[must_use]
pub fn plan(observations: &[Observation]) -> Plan {
    Plan {
        findings: observations.iter().flat_map(plan_system).collect(),
    }
}

/// Group findings by system, in the order the systems were discovered.
#[must_use]
pub fn systems_in(plan: &Plan) -> Vec<(&str, usize)> {
    let mut order: Vec<(&str, usize)> = Vec::new();
    let mut index: BTreeMap<&str, usize> = BTreeMap::new();
    for finding in &plan.findings {
        match index.get(finding.system.as_str()) {
            Some(at) => order[*at].1 += 1,
            None => {
                index.insert(finding.system.as_str(), order.len());
                order.push((finding.system.as_str(), 1));
            }
        }
    }
    order
}

/// Reconcile a node config to the posture the installer intends.
///
/// Exposed for the live host, and kept here so the file it writes and the file
/// the plan read are the same parser's opinion.
///
/// # Errors
///
/// The config cannot be read or written.
pub fn write_intended_posture(node_config: &Path) -> Result<String, String> {
    match disable_cql_auth(node_config) {
        Ok(true) => Ok(format!(
            "[cql] auth_enabled = false written to {}",
            node_config.display()
        )),
        Ok(false) => Ok(format!(
            "{} already states [cql] auth_enabled = false",
            node_config.display()
        )),
        Err(error) => Err(format!(
            "could not write {}: {error}",
            node_config.display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A host that records what it was asked to do and never touches anything.
    #[derive(Default)]
    struct FixtureHost {
        calls: RefCell<Vec<String>>,
        /// Every pid it was asked to stop, so a test can prove which ones were.
        killed: RefCell<Vec<u32>>,
    }

    impl RepairHost for FixtureHost {
        fn create_schema(&mut self, memory_config: &Path) -> Result<String, String> {
            self.calls
                .borrow_mut()
                .push(format!("schema:{}", memory_config.display()));
            Ok(format!("migrations applied to {}", memory_config.display()))
        }

        fn grant_privileges(
            &mut self,
            memory_config: &Path,
            role: &str,
            statements: &[String],
        ) -> Result<String, String> {
            self.calls.borrow_mut().push(format!(
                "grant:{}:{}:{}",
                memory_config.display(),
                role,
                statements.len()
            ));
            Ok(format!("{} grant(s) to {role}", statements.len()))
        }

        fn write_auth_posture(&mut self, node_config: &Path) -> Result<String, String> {
            self.calls
                .borrow_mut()
                .push(format!("posture:{}", node_config.display()));
            Ok(format!("wrote {}", node_config.display()))
        }

        fn restart_job(&mut self, label: &str) -> Result<String, String> {
            self.calls.borrow_mut().push(format!("restart:{label}"));
            Ok(format!("{label} restarted"))
        }

        fn stop_process(&mut self, pid: u32, under: &Path) -> Result<String, String> {
            self.calls
                .borrow_mut()
                .push(format!("stop:{pid}:{}", under.display()));
            self.killed.borrow_mut().push(pid);
            Ok(format!("stopped pid {pid}"))
        }
    }

    fn healthy() -> Observation {
        Observation {
            label: "com.ferrosa.memory".to_owned(),
            memory_config: Some(PathBuf::from("/h/.ferrosa/config/ferrosa-memory.toml")),
            node_config: Some(PathBuf::from("/h/.ferrosa/config/ferrosa.toml")),
            posture: Some(CqlAuthPosture::Disabled),
            missing_tables: Vec::new(),
            missing_grants: Vec::new(),
            runtime_role: "ferrosa_user".to_owned(),
            admin_configured: true,
            launchd_label: Some("com.ferrosa.memory".to_owned()),
            env_node_config: Some(PathBuf::from("/h/.ferrosa/config/ferrosa.toml")),
            install_root: Some(PathBuf::from("/h/.ferrosa")),
            ports: Vec::new(),
            jobs: Vec::new(),
            auth_blocks: false,
        }
    }

    fn with_tables(mut observation: Observation) -> Observation {
        observation.missing_tables = vec!["entities".to_owned()];
        observation
    }

    fn with_grants(mut observation: Observation) -> Observation {
        observation.missing_grants =
            vec!["GRANT SELECT ON agent_memory.entities TO ferrosa_user".to_owned()];
        observation
    }

    /// Auth on, and the probe shows it blocking the memory role.
    fn with_auth_on(mut observation: Observation) -> Observation {
        observation.posture = Some(CqlAuthPosture::Enabled);
        observation.auth_blocks = true;
        observation
    }

    /// The installer's own posture on every default install: auth on, with the
    /// credentials it provisioned, and the memory role reading every table.
    /// Proposing to disable auth there offered to remove a working access
    /// control because a file said `true`.
    #[test]
    fn auth_that_blocks_nothing_is_not_a_finding() {
        let mut observation = healthy();
        observation.posture = Some(CqlAuthPosture::Enabled);
        let plan = plan(&[observation]);
        assert!(plan.is_empty(), "{plan:?}");
    }

    const YES: Consent = Consent {
        yes: true,
        allow_destructive: false,
        dry_run: false,
    };

    // ── a healthy host is a no-op, and nothing runs without consent ──────

    #[test]
    fn a_healthy_fixture_yields_an_empty_plan_and_runs_nothing() {
        let plan = plan(&[healthy()]);
        assert!(plan.is_empty(), "{plan:?}");
        assert_eq!(plan.summary(), "0 additive, 0 interruptive, 0 destructive");
        assert!(render(&plan).contains("Nothing to repair"));

        let mut host = FixtureHost::default();
        let mut log = String::new();
        let outcome = apply(&mut host, &plan, &YES, &mut log);
        assert!(host.calls.borrow().is_empty(), "nothing may run: {log}");
        assert_eq!(outcome.exit_code(), 0);
    }

    #[test]
    fn nothing_runs_without_yes() {
        let plan = plan(&[with_tables(healthy())]);
        let mut host = FixtureHost::default();
        let mut log = String::new();
        let outcome = apply(&mut host, &plan, &Consent::default(), &mut log);
        assert!(
            host.calls.borrow().is_empty(),
            "no flag means no execution: {log}"
        );
        assert_eq!(outcome.applied(), 0);
        assert!(log.contains("dry run"), "{log}");
    }

    // ── classes and consent ──────────────────────────────────────────────

    #[test]
    fn a_missing_table_is_additive_and_applies_under_yes() {
        let plan = plan(&[with_tables(healthy())]);
        assert_eq!(plan.counts().additive, 1);
        assert!(!plan.has_destructive());

        let mut host = FixtureHost::default();
        let mut log = String::new();
        let outcome = apply(&mut host, &plan, &YES, &mut log);
        assert_eq!(outcome.applied(), 1, "{log}");
        assert_eq!(host.calls.borrow().len(), 1);
        assert!(host.calls.borrow()[0].starts_with("schema:"), "{log}");
    }

    #[test]
    fn a_restart_is_interruptive_and_names_the_job_and_its_session_cost() {
        let mut observation = healthy();
        observation.env_node_config = Some(PathBuf::from("/h/other/ferrosa.toml"));
        let plan = plan(&[observation]);
        assert_eq!(plan.counts().interruptive, 1, "{plan:?}");
        let rendered = render(&plan);
        assert!(rendered.contains("com.ferrosa.memory"), "{rendered}");
        assert!(rendered.contains("in-flight"), "{rendered}");
        assert!(
            !rendered.contains("--allow-destructive"),
            "an interruptive action is not destructive: {rendered}"
        );

        let mut host = FixtureHost::default();
        let mut log = String::new();
        apply(&mut host, &plan, &YES, &mut log);
        assert_eq!(host.calls.borrow()[0], "restart:com.ferrosa.memory");
    }

    /// Ben's rule: `--yes` applies additive + interruptive only, and a
    /// destructive finding is REPORTED as skipped rather than silently dropped.
    #[test]
    fn yes_does_not_execute_a_destructive_action_and_reports_it_skipped() {
        let plan = plan(&[with_auth_on(healthy())]);
        assert_eq!(plan.counts().destructive, 1);
        let mut host = FixtureHost::default();
        let mut log = String::new();
        let outcome = apply(&mut host, &plan, &YES, &mut log);

        assert!(
            host.calls.borrow().is_empty(),
            "auth must not be disabled under --yes: {log}"
        );
        assert_eq!(outcome.dispositions[0], Disposition::SkippedDestructive);
        assert!(
            log.contains("requires --allow-destructive"),
            "the skip must be visible: {log}"
        );
        assert_eq!(outcome.exit_code(), 1, "nothing was fixed");
    }

    #[test]
    fn allow_destructive_executes_it_and_prints_the_cost_first() {
        let plan = plan(&[with_auth_on(healthy())]);
        let mut host = FixtureHost::default();
        let mut log = String::new();
        let outcome = apply(
            &mut host,
            &plan,
            &Consent {
                yes: true,
                allow_destructive: true,
                dry_run: false,
            },
            &mut log,
        );

        assert_eq!(outcome.applied(), 1, "{log}");
        assert_eq!(
            host.calls.borrow()[0],
            "posture:/h/.ferrosa/config/ferrosa.toml"
        );
        // The warning arrives before the change it warns about.
        let warning = log.find("!! destructive").expect("a warning");
        let cost = log.find("cost:").expect("the cost");
        let applied = log.find("changed:").expect("the change");
        assert!(warning < applied, "{log}");
        assert!(cost < applied, "{log}");
        assert!(
            log.contains("any local process can read"),
            "the cost must say what is lost: {log}"
        );
        assert_eq!(outcome.exit_code(), 0);
    }

    #[test]
    fn a_destructive_skip_is_non_zero_only_when_nothing_else_was_fixed() {
        // One additive plus one destructive: the additive half is fixed, so the
        // run reports success and names what remains.
        let plan = plan(&[with_tables(with_auth_on(healthy()))]);
        assert_eq!(plan.summary(), "1 additive, 0 interruptive, 1 destructive");
        let mut host = FixtureHost::default();
        let mut log = String::new();
        let outcome = apply(&mut host, &plan, &YES, &mut log);
        assert_eq!(outcome.applied(), 1);
        assert_eq!(outcome.unfixed(), 1);
        assert_eq!(outcome.exit_code(), 0, "{log}");
    }

    #[test]
    fn the_summary_counts_match_the_findings() {
        let mut second = with_auth_on(healthy());
        second.label = "com.ferrosa.memory-2".to_owned();
        let plan = plan(&[with_tables(with_grants(healthy())), second]);
        assert_eq!(
            plan.summary(),
            "2 additive, 0 interruptive, 1 destructive",
            "{plan:?}"
        );
        assert_eq!(systems_in(&plan).len(), 2);
    }

    /// The real host's shape: a free CQL port and an incomplete schema are two
    /// findings, and neither hides the other.
    #[test]
    fn a_free_port_and_an_incomplete_schema_both_appear() {
        let mut observation = healthy();
        observation.missing_tables = vec!["entities".to_owned()];
        observation.ports = vec![observed(19042, PortRole::Cql, None, false, false)];
        let plan = plan(&[observation]);
        assert_eq!(plan.counts().additive, 1, "{plan:?}");
        assert_eq!(plan.counts().interruptive, 0, "{plan:?}");
        let rendered = render(&plan);
        assert!(rendered.contains("entities"), "{rendered}");
    }

    /// A port held by a process of ours that runs as another account: the report
    /// says why nothing here can act on it, instead of trying and failing silently.
    #[test]
    fn a_port_owned_by_another_account_is_unactionable_with_the_reason() {
        let mut observation = healthy();
        observation.ports = vec![observed(
            17000,
            PortRole::Cql,
            Some(Occupant {
                pid: Some(12),
                command: "/h/.ferrosa/bin/ferrosa-node --config /h/.ferrosa/config/node1.toml"
                    .to_owned(),
                uid: Some(0),
            }),
            false,
            false,
        )];
        let plan = plan(&[observation]);
        assert_eq!(plan.counts().interruptive, 1, "{plan:?}");
        assert_eq!(plan.counts().refused, 1, "{plan:?}");
        let reason = plan.findings[0]
            .blocked
            .as_deref()
            .unwrap_or_else(|| panic!("an unactionable finding must say why: {plan:?}"));
        assert!(reason.contains("uid 0"), "{reason}");
        assert!(reason.contains("cannot signal"), "{reason}");

        let mut host = FixtureHost::default();
        let mut log = String::new();
        apply(
            &mut host,
            &plan,
            &Consent {
                yes: true,
                allow_destructive: true,
                dry_run: false,
            },
            &mut log,
        );
        assert!(host.killed.borrow().is_empty(), "{log}");
        assert!(log.contains("refused"), "{log}");
    }

    /// Three ports wrong at once: three findings, each naming its own port.
    #[test]
    fn several_ports_wrong_at_once_are_all_reported() {
        let mut observation = healthy();
        observation.ports = vec![
            observed(17000, PortRole::Cql, Some(our_node(11)), false, true),
            observed(17001, PortRole::Internode, Some(our_node(12)), false, true),
            observed(17002, PortRole::Admin, Some(foreign()), false, false),
        ];
        observation.jobs = vec![Job::running("com.ferrosa.memory", 57725)];
        let plan = plan(&[observation]);
        let rendered = render(&plan);
        for port in ["17000", "17001", "17002"] {
            assert!(rendered.contains(port), "port {port} vanished: {rendered}");
        }
        assert_eq!(plan.counts().interruptive, 3, "{plan:?}");
        assert_eq!(plan.counts().refused, 1, "{plan:?}");

        let mut host = FixtureHost::default();
        let mut log = String::new();
        apply(&mut host, &plan, &YES, &mut log);
        assert_eq!(
            host.killed.borrow().as_slice(),
            &[11, 12],
            "both of our own duplicates stop, the foreign one does not: {log}"
        );
    }

    /// The negative control for the flag's visibility: a host with only additive
    /// findings must never be told about `--allow-destructive`.
    #[test]
    fn an_additive_only_fixture_never_mentions_allow_destructive() {
        let plan = plan(&[with_tables(with_grants(healthy()))]);
        let rendered = render(&plan);
        // The summary still names the class count -- that is the blast radius --
        // but no finding requires the flag and the report never asks for it.
        assert_eq!(
            plan.summary(),
            "2 additive, 0 interruptive, 0 destructive",
            "{rendered}"
        );
        assert!(
            !rendered.contains("requires --allow-destructive"),
            "{rendered}"
        );

        let mut host = FixtureHost::default();
        let mut log = String::new();
        apply(&mut host, &plan, &YES, &mut log);
        assert!(!log.contains("--allow-destructive"), "{log}");
        assert!(!log.contains("!! destructive"), "{log}");
    }

    // ── refusals instead of half-applied repairs ─────────────────────────

    #[test]
    fn a_grant_with_no_admin_credentials_refuses_instead_of_half_applying() {
        let mut observation = with_grants(with_auth_on(healthy()));
        observation.admin_configured = false;
        let plan = plan(&[observation]);

        let finding = &plan.findings[0];
        assert_eq!(finding.class, RiskClass::Additive);
        assert!(finding.blocked.is_some(), "{finding:?}");
        assert!(
            finding
                .blocked
                .as_deref()
                .is_some_and(|reason| reason.contains("admin_username")),
            "the refusal must name what is missing: {finding:?}"
        );

        let mut host = FixtureHost::default();
        let mut log = String::new();
        let outcome = apply(&mut host, &plan, &YES, &mut log);
        assert!(host.calls.borrow().is_empty(), "{log}");
        assert!(matches!(outcome.dispositions[0], Disposition::Refused(_)));
        assert_eq!(plan.counts().refused, 1);
        assert!(plan.summary().contains("cannot be fixed"), "{log}");
    }

    #[test]
    fn a_schema_repair_on_an_auth_enabled_node_without_admin_refuses() {
        let mut observation = with_tables(with_auth_on(healthy()));
        observation.admin_configured = false;
        let plan = plan(&[observation]);
        assert!(plan.findings[0].blocked.is_some(), "{plan:?}");
    }

    #[test]
    fn an_absent_posture_is_additive_because_it_states_nothing_away() {
        let mut observation = healthy();
        observation.posture = Some(CqlAuthPosture::Absent);
        let plan = plan(&[observation]);
        assert_eq!(plan.counts().additive, 1, "{plan:?}");
        assert!(!plan.has_destructive());

        let mut host = FixtureHost::default();
        let mut log = String::new();
        apply(&mut host, &plan, &YES, &mut log);
        assert_eq!(host.calls.borrow().len(), 1, "{log}");
    }

    #[test]
    fn a_disabled_posture_is_not_a_finding() {
        let plan = plan(&[healthy()]);
        assert!(plan.is_empty(), "{plan:?}");
    }

    // ── port collisions: the cause, named ────────────────────────────────

    use crate::ports::{Job, Occupant, PortObservation, PortRole, PortSpec};

    const OUR_NODE: &str =
        "/h/.ferrosa/bin/ferrosa-node --config /h/.ferrosa/config/ferrosa-node1.toml";

    fn our_node(pid: u32) -> Occupant {
        Occupant {
            pid: Some(pid),
            command: OUR_NODE.to_owned(),
            uid: Some(501),
        }
    }

    fn foreign() -> Occupant {
        Occupant {
            pid: Some(887),
            command: "/usr/local/bin/something-else --daemon".to_owned(),
            uid: Some(501),
        }
    }

    /// One observed port, with the two answers a fixture has to state: was the
    /// handshake attempted, and may this account signal the holder.
    fn observed(
        port: u16,
        role: PortRole,
        occupant: Option<Occupant>,
        cql_answers: bool,
        signalable: bool,
    ) -> PortObservation {
        PortObservation {
            spec: PortSpec::new(role, "127.0.0.1", port),
            probed_cql: occupant.is_some(),
            occupant,
            cql_answers,
            signalable,
        }
    }

    fn port(port: u16, occupant: Option<Occupant>, cql_answers: bool) -> PortObservation {
        PortObservation {
            spec: PortSpec::new(PortRole::Cql, "127.0.0.1", port),
            probed_cql: occupant.is_some(),
            occupant,
            cql_answers,
            signalable: true,
        }
    }

    fn holding(occupant: Occupant) -> Observation {
        let mut observation = healthy();
        observation.ports = vec![port(17000, Some(occupant), false)];
        observation
    }

    #[test]
    fn a_free_port_is_not_a_finding() {
        let mut observation = healthy();
        observation.ports = vec![port(17000, None, false)];
        let plan = plan(&[observation]);
        assert!(plan.is_empty(), "{plan:?}");
        assert!(render(&plan).contains("Nothing to repair"));
    }

    #[test]
    fn a_port_that_answers_cql_is_a_working_port_not_a_collision() {
        let mut observation = healthy();
        observation.ports = vec![port(17000, Some(our_node(4242)), true)];
        let plan = plan(&[observation]);
        assert!(plan.is_empty(), "{plan:?}");
    }

    /// The shape from the customer's host: our own duplicate, left behind by an
    /// earlier start, holding the port the launchd job needs. `--yes` stops it, and
    /// the report says which pid it stopped.
    #[test]
    fn our_own_unsupervised_process_is_interruptive_and_is_stopped_under_yes() {
        let mut observation = holding(our_node(4242));
        observation.jobs = vec![Job::not_running("com.ferrosa.memory")];
        let plan = plan(&[observation]);

        // One stop, one kickstart: the duplicate goes, then the job comes back.
        assert_eq!(plan.counts().interruptive, 2, "{plan:?}");
        assert_eq!(plan.counts().refused, 0, "{plan:?}");
        let rendered = render(&plan);
        for expected in ["17000", "CQL", "pid 4242", "ferrosa-node", "cost:"] {
            assert!(
                rendered.contains(expected),
                "missing {expected:?}: {rendered}"
            );
        }
        assert!(rendered.contains("kill 4242"), "{rendered}");

        let mut host = FixtureHost::default();
        let mut log = String::new();
        let outcome = apply(&mut host, &plan, &YES, &mut log);
        assert_eq!(host.killed.borrow().as_slice(), &[4242], "{log}");
        assert!(
            host.calls.borrow()[0].starts_with("stop:4242:"),
            "the stop comes first: {log}"
        );
        assert_eq!(
            host.calls.borrow()[1],
            "restart:com.ferrosa.memory",
            "{log}"
        );
        assert!(
            log.contains("stopped pid 4242"),
            "what was stopped is reported: {log}"
        );
        assert_eq!(outcome.applied(), 2, "{log}");
    }

    /// A process that is not ours is reported with its pid, command and port, and
    /// is never stopped -- not with `--yes`, and not with `--allow-destructive`.
    #[test]
    fn a_foreign_process_is_reported_and_never_stopped() {
        let plan = plan(&[with_tables(holding(foreign()))]);
        assert_eq!(plan.counts().interruptive, 1, "{plan:?}");
        assert_eq!(plan.counts().refused, 1, "{plan:?}");
        assert_eq!(plan.counts().additive, 1, "{plan:?}");

        let rendered = render(&plan);
        for expected in [
            "17000",
            "CQL",
            "pid 887",
            "/usr/local/bin/something-else",
            "not part of this install",
            "out of scope",
            "--allow-destructive does not make it possible",
            "relocate the config block",
        ] {
            assert!(
                rendered.contains(expected),
                "missing {expected:?}: {rendered}"
            );
        }
        assert!(
            !rendered.contains("requires --allow-destructive"),
            "an out-of-scope process is not a --allow-destructive finding: {rendered}"
        );

        // --yes: the foreign process is left alone and the missing table is
        // still created, so one unrepairable finding does not stop the rest.
        let mut host = FixtureHost::default();
        let mut log = String::new();
        let outcome = apply(&mut host, &plan, &YES, &mut log);
        assert!(
            host.killed.borrow().is_empty(),
            "--yes must not kill: {log}"
        );
        assert_eq!(
            outcome.dispositions[0],
            Disposition::Refused(plan.findings[0].blocked.clone().expect("a reason"))
        );
        assert_eq!(
            outcome.applied(),
            1,
            "the additive finding still applies: {log}"
        );
        assert!(host.calls.borrow()[0].starts_with("schema:"), "{log}");
        assert_eq!(outcome.exit_code(), 0, "{log}");

        // And the flag that widens destructive findings widens nothing here.
        let mut host = FixtureHost::default();
        let mut log = String::new();
        let outcome = apply(
            &mut host,
            &plan,
            &Consent {
                yes: true,
                allow_destructive: true,
                dry_run: false,
            },
            &mut log,
        );
        assert!(
            host.killed.borrow().is_empty(),
            "--allow-destructive must not make killing a foreign process possible: {log}"
        );
        assert!(matches!(outcome.dispositions[0], Disposition::Refused(_)));
    }

    /// The invariant, stated as a test without a planner that would ever build it:
    /// a stop whose command line is outside the install root is refused, whatever
    /// the consent says.
    #[test]
    fn no_consent_stops_a_pid_whose_command_line_is_outside_the_install_root() {
        let plan = Plan {
            findings: vec![Finding::new(
                "com.ferrosa.memory",
                "port 17000 (CQL) is held by pid 887 (/usr/local/bin/something-else)",
                RiskClass::Interruptive,
                Action::StopStaleListener {
                    pid: 887,
                    command: "/usr/local/bin/something-else --daemon".to_owned(),
                    port: 17000,
                    install_root: PathBuf::from("/h/.ferrosa"),
                },
            )],
        };
        for consent in [
            YES,
            Consent {
                yes: true,
                allow_destructive: true,
                dry_run: false,
            },
        ] {
            let mut host = FixtureHost::default();
            let mut log = String::new();
            let outcome = apply(&mut host, &plan, &consent, &mut log);
            assert!(host.killed.borrow().is_empty(), "{consent:?}: {log}");
            assert!(matches!(outcome.dispositions[0], Disposition::Refused(_)));
            assert!(log.contains("refusing to stop pid"), "{log}");
            assert_eq!(outcome.exit_code(), 1, "{log}");
        }
    }

    /// Two of our own jobs on one port is not a stale duplicate: launchd would
    /// restart the holder, so the report says the config has to change.
    #[test]
    fn a_supervised_holder_is_reported_and_not_killed() {
        let mut observation = holding(our_node(4242));
        observation.jobs = vec![Job::running("com.ferrosa.node1", 4242)];
        let plan = plan(&[observation]);
        assert_eq!(plan.counts().refused, 1, "{plan:?}");
        assert!(
            plan.findings[0].blocked.as_deref().is_some_and(
                |reason| reason.contains("supervised by launchd job com.ferrosa.node1")
            ),
            "{plan:?}"
        );

        let mut host = FixtureHost::default();
        let mut log = String::new();
        apply(&mut host, &plan, &YES, &mut log);
        assert!(host.killed.borrow().is_empty(), "{log}");
    }

    /// The port finding and the schema finding coexist: the port explains why CQL
    /// is unreachable, and the absent table is what else is wrong.
    #[test]
    fn a_port_collision_and_a_missing_table_are_both_in_the_report() {
        let mut observation = with_tables(holding(foreign()));
        observation.missing_tables = vec!["entities".to_owned()];
        let plan = plan(&[observation]);
        let rendered = render(&plan);
        assert!(rendered.contains("port 17000"), "{rendered}");
        assert!(rendered.contains("entities"), "{rendered}");
        assert_eq!(
            plan.summary(),
            "1 additive, 1 interruptive, 0 destructive (1 cannot be fixed by this command)"
        );
    }

    /// No secret may be printed: the plan names roles and statements, never a
    /// password or a contact-point credential.
    #[test]
    fn the_plan_never_carries_a_password() {
        let plan = plan(&[with_tables(with_grants(healthy()))]);
        let rendered = render(&plan);
        assert!(!rendered.contains("password"), "{rendered}");
    }

    /// A node binds more than its CQL port, and its internode listener never
    /// speaks CQL. Every default install has one process on 9042 and 17000; the
    /// dev Mac's node1 holds 19042 and 17000. Calling that a collision told a
    /// healthy cluster that "two processes of this install want port 17000".
    #[test]
    fn a_nodes_own_internode_port_is_not_a_collision() {
        let mut observation = healthy();
        observation.jobs = vec![Job::running("com.ferrosa.node1", 4242)];
        observation.ports = vec![
            observed(19042, PortRole::Cql, Some(our_node(4242)), true, true),
            observed(
                17000,
                PortRole::Internode,
                Some(our_node(4242)),
                false,
                true,
            ),
        ];
        let plan = plan(&[observation]);
        assert!(plan.is_empty(), "{plan:?}");
    }

    /// The control: the internode port held by a DIFFERENT process of this
    /// install, while the node serves CQL, is still the collision it always was.
    #[test]
    fn an_internode_port_held_by_another_process_is_still_a_collision() {
        let mut observation = healthy();
        observation.ports = vec![
            observed(19042, PortRole::Cql, Some(our_node(4242)), true, true),
            observed(
                17000,
                PortRole::Internode,
                Some(our_node(5151)),
                false,
                true,
            ),
        ];
        let plan = plan(&[observation]);
        assert_eq!(plan.counts().interruptive, 1, "{plan:?}");
        assert!(render(&plan).contains("pid 5151"), "{}", render(&plan));
    }

    /// Each required table must be one a shipped migration creates. `entities`
    /// was listed and no DDL ever created it -- entities live in
    /// `entity_store` -- so every install, a fresh one included, was told its
    /// schema bootstrap was incomplete, and `--yes` could never clear it.
    #[test]
    fn every_required_table_is_one_the_shipped_ddl_creates() {
        let ddl_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ddl");
        let mut created = std::collections::BTreeSet::new();
        for entry in std::fs::read_dir(&ddl_dir).expect("the ddl directory") {
            let path = entry.expect("a ddl entry").path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("cql") {
                continue;
            }
            let body = std::fs::read_to_string(&path).expect("a ddl file");
            let words: Vec<&str> = body.split_whitespace().collect();
            for window in words.windows(6) {
                if window[..5]
                    .iter()
                    .map(|word| word.to_ascii_uppercase())
                    .eq(["CREATE", "TABLE", "IF", "NOT", "EXISTS"])
                {
                    let name = window[5].trim_end_matches('(');
                    let table = name.rsplit('.').next().unwrap_or(name);
                    created.insert(table.to_owned());
                }
            }
        }
        assert!(
            created.len() > 20,
            "the DDL scan found too little: {created:?}"
        );
        for table in REQUIRED_TABLES {
            assert!(
                created.contains(*table),
                "required table {table} is created by no file in {}",
                ddl_dir.display()
            );
        }
    }

    /// The live host, on a real process it did not have to fake: the root check is
    /// repeated against the command line as it is now, and a process under the root
    /// is stopped with SIGTERM.
    ///
    /// This is the end of the path a fixture cannot reach -- `ps`, the re-read
    /// command line, `kill` and the bounded wait -- exercised on a child this test
    /// started, so no process on the machine is at risk.
    #[cfg(unix)]
    #[test]
    fn the_live_host_repeats_the_root_check_and_stops_a_process_under_it() {
        let root = tempfile::tempdir().expect("an install root");
        let binary = root.path().join("ferrosa-node");
        // A symlink, not a copy: macOS kills a copied system binary on exec (code
        // signature), while a symlink runs it and keeps this path as argv[0], which
        // is what `ps` then reports and what the root check reads.
        //
        // The target is /bin/sh, not /bin/sleep: a multi-call coreutils (uutils, the
        // default on newer Ubuntu, as on GitHub's hosted runners) dispatches on
        // argv[0], so `ferrosa-node` -> sleep exits at once as an unknown utility. A
        // shell ignores its argv[0]. The loop keeps the shell itself alive (no
        // `exec`), and leaves at most a one-second `sleep` behind once it is stopped.
        std::os::unix::fs::symlink("/bin/sh", &binary).expect("a binary under that root");
        let mut child = std::process::Command::new(&binary)
            .args(["-c", "while :; do sleep 1; done"])
            .spawn()
            .expect("spawn a process under the root");
        let pid = child.id();
        // Let exec finish, so `ps` reads the binary this test named, not its parent.
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            crate::ports::is_running(pid),
            "the fixture process has to be running for this test to mean anything"
        );

        // A root this process is not under: refused, and the process is untouched.
        let elsewhere = tempfile::tempdir().expect("another root");
        let mut host = LiveHost;
        let refused = host.stop_process(pid, elsewhere.path());
        let reason = refused.expect_err("a process outside the root must be refused");
        assert!(reason.contains("refusing to stop pid"), "{reason}");
        assert!(
            crate::ports::is_running(pid),
            "a refusal must not have signalled anything"
        );

        // Its own root: stopped, and reported as such.
        let stopped = host.stop_process(pid, root.path()).expect("the stop");
        assert!(stopped.contains(&format!("pid {pid}")), "{stopped}");
        assert!(
            stopped.contains("SIGTERM"),
            "the report says how it ended: {stopped}"
        );
        let _status = child.wait();
        assert!(!crate::ports::is_running(pid), "pid {pid} must be gone");
    }
}

// ─── Probing a system ───────────────────────────────────────────────────────

/// What a live probe of one system's cluster found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableProbe {
    /// The role the memory server connects as.
    pub username: String,
    /// Where it connected.
    pub contact_points: String,
    /// Required tables it could read.
    pub present: std::collections::BTreeSet<String>,
    /// Tables it was REFUSED, with the engine's message. A refusal is a
    /// privilege problem; an absent table is a bootstrap problem.
    pub refusals: Vec<String>,
}

/// Ask a system's cluster which of the required tables the runtime role can read.
///
/// # Errors
///
/// The connection itself failed.
#[allow(deprecated)]
pub fn probe_tables(
    config: &crate::config::Config,
    runtime: &mut tokio::runtime::Runtime,
) -> Result<TableProbe, String> {
    let keyspace = &config.ferrosa.keyspace;
    let session = runtime
        .block_on(crate::cql_storage::connect_session(
            &config.ferrosa,
            &config.ferrosa.username,
            &config.ferrosa.password,
        ))
        .map_err(|error| format!("{error:#}"))?;
    let mut present = std::collections::BTreeSet::new();
    let mut refusals: Vec<String> = Vec::new();
    for table in REQUIRED_TABLES {
        let statement = format!("SELECT * FROM {keyspace}.{table} LIMIT 1");
        match runtime.block_on(session.query_unpaged(statement.as_str(), ())) {
            Ok(_) => {
                present.insert((*table).to_string());
            }
            Err(error) => {
                let message = format!("{error:#}");
                // Absent is not the same as refused: a missing table is a
                // bootstrap that did not finish, a refusal is a role that may
                // not read. They have different repairs.
                let absent = message.contains("not found")
                    || message.contains("does not exist")
                    || message.contains("may not yet be visible");
                if !absent {
                    refusals.push(format!("{table}: {message}"));
                }
            }
        }
    }
    Ok(TableProbe {
        username: config.ferrosa.username.clone(),
        contact_points: config.ferrosa.contact_points.join(", "),
        present,
        refusals,
    })
}

/// The observation for one probed system.
///
/// Everything about the system that the plan needs is on the discovered entry --
/// its paths, its label, and the node config its launchd job's environment names.
/// Only the probe result is passed separately, because it is the part that needed
/// a cluster.
#[must_use]
pub fn observe(
    system: &crate::discovery::DiscoveredSystem,
    posture: Option<CqlAuthPosture>,
    config: Option<&crate::config::Config>,
    probe: Option<&Result<TableProbe, String>>,
    ports: Vec<crate::ports::PortObservation>,
    jobs: Vec<crate::ports::Job>,
) -> Observation {
    let keyspace = config.map_or_else(String::new, |config| config.ferrosa.keyspace.clone());
    let role = config.map_or_else(
        || "ferrosa_user".to_owned(),
        |config| config.ferrosa.username.clone(),
    );
    let (missing_tables, missing_grants) = match probe {
        Some(Ok(probe)) => {
            let missing = REQUIRED_TABLES
                .iter()
                .filter(|table| !probe.present.contains(**table))
                .map(|table| (*table).to_string())
                .collect();
            let refused: Vec<String> = probe
                .refusals
                .iter()
                .filter_map(|refusal| refusal.split(':').next().map(str::to_owned))
                .collect();
            let grants = if probe.refusals.is_empty() {
                Vec::new()
            } else {
                grant_statements(&keyspace, &role, &refused)
            };
            (missing, grants)
        }
        _ => (Vec::new(), Vec::new()),
    };
    Observation {
        label: system.label(),
        memory_config: system.memory_config.clone(),
        node_config: system.node_config.clone(),
        posture,
        missing_tables,
        missing_grants,
        runtime_role: role,
        admin_configured: config.is_some_and(|config| {
            config.ferrosa.admin_username.is_some() && config.ferrosa.admin_password.is_some()
        }),
        launchd_label: system.launchd_label.clone(),
        env_node_config: env_node_config(system),
        install_root: install_root_for(system),
        ports,
        jobs,
        auth_blocks: match probe {
            Some(Ok(probe)) => !probe.refusals.is_empty(),
            Some(Err(error)) => is_auth_rejection(error),
            None => false,
        },
    }
}

/// Whether a connect failure is the node refusing the login, rather than the
/// node being unreachable.
fn is_auth_rejection(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    ["authenticat", "bad credentials", "unauthorized", "password"]
        .iter()
        .any(|marker| error.contains(marker))
}

/// The install root a system's binaries live under.
///
/// Read from the paths discovery found rather than assumed: the memory config sits
/// at `<root>/config/<name>.toml`, so the root is two levels up from it. A system
/// found only through a launchd job whose program is elsewhere yields `None`, and a
/// plan with no root stops nothing.
#[must_use]
pub fn install_root_for(system: &crate::discovery::DiscoveredSystem) -> Option<PathBuf> {
    let config = system
        .memory_config
        .as_ref()
        .or(system.node_config.as_ref())?;
    let parent = config.parent()?;
    if parent.file_name()? != "config" {
        return None;
    }
    parent.parent().map(Path::to_path_buf)
}

/// The node config the system's launchd job names in its own environment.
///
/// Read from the plist: a process's environment is not readable from here, and a
/// guess would be worse than "cannot tell".
fn env_node_config(system: &crate::discovery::DiscoveredSystem) -> Option<PathBuf> {
    let plist = system.plist.as_deref()?;
    let body = std::fs::read_to_string(plist).ok()?;
    crate::discovery::parse_plist_job(&body, plist)?.node_config
}

// ─── The real machine ───────────────────────────────────────────────────────

/// The [`RepairHost`] that actually changes things.
///
/// It holds no secrets: each action names the memory config it repairs, and the
/// credentials for that system are read from that config at the moment of
/// applying. That is deliberate -- a plan is printed, and a plan must be safe to
/// print.
#[derive(Debug, Default, Clone, Copy)]
pub struct LiveHost;

impl LiveHost {
    /// A host for the install under `home`.
    ///
    /// Nothing is resolved here: the migration runner is the library's own, so
    /// there is no external binary to find and no version skew between the repair
    /// and the build that wrote the DDL.
    #[must_use]
    pub const fn for_home(_home: &Path) -> Self {
        Self
    }
}

/// The system's memory config, parsed.
fn load_system(memory_config: &Path) -> Result<crate::config::Config, String> {
    let body = std::fs::read_to_string(memory_config)
        .map_err(|error| format!("could not read {}: {error}", memory_config.display()))?;
    crate::config::parse_config(&body)
        .map_err(|error| format!("could not parse {}: {error}", memory_config.display()))
}

/// The credentials to run DDL with: the admin pair when configured, else the
/// runtime pair (an auth-disabled node needs no admin).
///
/// Half an admin pair is a config mistake, not permission to guess.
fn ddl_credentials(config: &crate::config::Config) -> Result<(String, String), String> {
    match (
        config.ferrosa.admin_username.as_deref(),
        config.ferrosa.admin_password.as_deref(),
    ) {
        (Some(user), Some(password)) => Ok((user.to_owned(), password.to_owned())),
        (None, None) => Ok((
            config.ferrosa.username.clone(),
            config.ferrosa.password.clone(),
        )),
        _ => Err(
            "this config sets only one of [ferrosa] admin_username / admin_password, so there \
             is no admin session to run DDL with"
                .to_owned(),
        ),
    }
}

impl RepairHost for LiveHost {
    fn create_schema(&mut self, memory_config: &Path) -> Result<String, String> {
        let config = load_system(memory_config)?;
        let keyspace = config.ferrosa.keyspace.clone();
        let (user, password) = ddl_credentials(&config)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("could not start a runtime: {error}"))?;
        runtime.block_on(async {
            let session = crate::cql_storage::connect_session(&config.ferrosa, &user, &password)
                .await
                .map_err(|error| format!("could not connect as {user}: {error:#}"))?;
            // The library's own migration runner: it creates what is missing and
            // refuses to record a baseline the schema does not support, which is
            // the honesty a repair needs.
            match crate::migration::run_migrations(session.as_ref(), &keyspace).await {
                Ok(0) => Ok(format!("{keyspace} was already up to date")),
                Ok(applied) => Ok(format!("{applied} migration(s) applied to {keyspace}")),
                Err(error) => Err(format!("the migrations refused: {error}")),
            }
        })
    }

    fn grant_privileges(
        &mut self,
        memory_config: &Path,
        role: &str,
        statements: &[String],
    ) -> Result<String, String> {
        let config = load_system(memory_config)?;
        let (user, password) = ddl_credentials(&config)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("could not start a runtime: {error}"))?;
        runtime.block_on(async {
            let session = crate::cql_storage::connect_session(&config.ferrosa, &user, &password)
                .await
                .map_err(|error| {
                    format!("could not connect as {user} to grant to {role}: {error:#}")
                })?;
            for statement in statements {
                #[allow(deprecated)]
                session
                    .query_unpaged(statement.as_str(), ())
                    .await
                    .map_err(|error| format!("{statement}: {error:#}"))?;
            }
            Ok::<_, String>("".to_owned())
        })?;
        Ok(format!(
            "{} grant(s) to {role} in {}",
            statements.len(),
            config.ferrosa.keyspace
        ))
    }

    fn write_auth_posture(&mut self, node_config: &Path) -> Result<String, String> {
        write_intended_posture(node_config)
    }

    fn restart_job(&mut self, label: &str) -> Result<String, String> {
        let uid = std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty());
        let Some(uid) = uid else {
            return Err(
                "could not determine this account's uid, so launchctl has no target".to_owned(),
            );
        };
        let domain = format!("gui/{uid}/{label}");
        let output = std::process::Command::new("launchctl")
            .args(["kickstart", "-k", &domain])
            .output()
            .map_err(|error| format!("could not run launchctl: {error}"))?;
        if !output.status.success() {
            let said = String::from_utf8_lossy(&output.stderr);
            let first = said
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("it said nothing");
            return Err(format!("launchctl kickstart {domain} failed: {first}"));
        }
        Ok(format!("{label} restarted"))
    }

    fn stop_process(&mut self, pid: u32, under: &Path) -> Result<String, String> {
        // Re-read the command line now, not from the plan: a pid can be reused
        // between printing a plan and consenting to it, and the rule is about a
        // command line, not a number.
        let Some(command) = crate::ports::command_line(pid) else {
            return Err(format!(
                "pid {pid} is not running any more, or its command line could not be read, so \
                 nothing was stopped"
            ));
        };
        if !crate::ports::command_under(&command, under) {
            return Err(format!(
                "refusing to stop pid {pid}: it now runs `{command}`, which is not under {}, so \
                 it is not a process this install may stop",
                under.display()
            ));
        }
        // The pid was ours a moment ago and its binary is under the install root.
        // SIGTERM first, so a duplicate closes its listeners and finishes what it
        // was writing; SIGKILL only if it ignores the signal. A refusal from the
        // kernel -- EPERM, because the holder is another account's process -- comes
        // back as a sentence, not as a failure to retry.
        let signal = crate::ports::terminate(pid, STOP_GRACE)
            .map_err(|reason| format!("pid {pid} ({command}) was not stopped: {reason}"))?;
        Ok(format!("stopped pid {pid} ({command}): {}", signal.label()))
    }
}
