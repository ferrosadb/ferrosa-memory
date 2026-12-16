//! Module: `fmem harness setup` -- the terminal walkthrough that takes a machine
//! from "an agent harness is installed" to "that harness has Ferrosa Memory".
//!
//! ## Why this exists
//!
//! Configuring a harness was reachable only through the desktop app, and the app
//! crashed on a 207 KB plan, so a new user's configuration was never written.
//! `ferrosa-coordinator harness plan|apply` fixed the missing ENTRY POINT for the
//! MCP servers, and `scripts/install-agent-hooks.py` already wired the lifecycle
//! hooks. Neither one walks a person through the job, and each covers half of it:
//! a machine where only one of them ran is exactly the state that user was left
//! in, and nothing he could run would say so.
//!
//! ## An orchestrator, deliberately
//!
//! This module decides NOTHING about what a harness needs or where it keeps it.
//! Detection, the plan and the write belong to the coordinator (`harness
//! plan|apply`, the same engine the app drives); the hook wiring belongs to the
//! hook installer. What lives here is the walk: show, ask, delegate, then re-read
//! and say what happened. A second planner, or a second copy of the hook wiring,
//! is the drift this area keeps producing, so there is none.
//!
//! ## What it can and cannot promise
//!
//! The verdict at the end covers the three services this command installs: the
//! `ferrosa-memory` and `forge` MCP servers (the coordinator) and the lifecycle
//! hooks (the hook installer). The memory SKILL bundle is reported from the same
//! plan, but it is installed by copying `skills/` out of a ferrosa-memory
//! checkout, and this command names that rather than claiming to have placed it: a setup that reports success for
//! something it never wrote is how the last machine ended up broken.
//!
//! Nothing here needs the coordinator daemon or the app. The hook installer reads
//! `FERROSA_MEMORY_MCP_URL` and the credential variables from the environment, so
//! a memory endpoint that is not the default is passed by exporting them rather
//! than by a flag here.
//!
//! Correctness: Correct when nothing is written before confirmation, every write
//! is made by the tool that owns it, and the final verdict comes from re-reading
//! the harness configuration rather than from a command having exited 0.
//! Last revised: 2026-10-19
//! Last changed: Created.

use std::collections::BTreeMap;
use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context as _, Result, anyhow, bail};
use serde::Deserialize;

/// The binary that owns harness detection, planning and writing.
const COORDINATOR: &str = "ferrosa-coordinator";

/// The hook installer, relative to the directory the binary sits in (a release
/// tarball) or to the checkout root (two levels up from `target/<profile>`).
const HOOK_INSTALLER: &str = "scripts/install-agent-hooks.py";

/// What the hook installer is run with. It is a script, not a binary.
const PYTHON: &str = "python3";

/// Where a product install puts its binaries.
const BIN_DIR: &str = ".ferrosa/bin";

/// What places the memory skill bundle, run from a ferrosa-memory checkout:
/// named, not run. The destination follows it.
const SKILLS_COPY: &str = "cp -R skills/*";

/// The coordinator's harness id for a harness whose name the hook installer
/// spells differently.
///
/// A missing row means the installer has no hook surface for that harness, which
/// the plan already reports as `unsupported`; it is NOT a second list of
/// harnesses, and detection stays entirely the coordinator's.
const HOOK_INSTALLER_NAMES: &[(&str, &str)] = &[
    ("claude-code", "claude"),
    ("codex", "codex"),
    ("goose", "goose"),
    ("hermes", "hermes"),
];

/// The four services a harness can have, in the order the plan reports them, with
/// the name an operator knows each by.
const SERVICES: [(&str, &str); 4] = [
    ("ferrosa_memory", "ferrosa-memory"),
    ("forge", "forge"),
    ("hooks", "hooks"),
    ("skills", "skills"),
];

/// What `fmem harness setup` was asked to do.
#[derive(Debug, Default)]
pub struct Setup {
    /// Harness ids to configure; empty means every harness detected here.
    pub harnesses: Vec<String>,
    /// The home to configure; `None` means this account's own.
    pub home: Option<PathBuf>,
    /// Do not ask; perform the configuration.
    pub assume_yes: bool,
    /// The coordinator to ask. `None` means find it: on `PATH`, else where a
    /// product install puts it. An old coordinator without `harness` is the
    /// failure this is most often pointed at.
    pub coordinator: Option<PathBuf>,
    /// The hook installer to run; `None` means find it beside the binary.
    pub hooks_installer: Option<PathBuf>,
}

/// Walk the harnesses under this home to a working memory configuration.
///
/// Prints the plan, asks, delegates the writes, then re-reads what is on disk.
/// Returns an error — and so a non-zero exit — when a requested harness is not
/// fully configured, because a setup that cannot say whether it worked is the
/// failure this command exists to end.
pub fn setup(options: &Setup) -> Result<()> {
    let home = home_dir(options.home.as_deref())?;
    let coordinator = find_coordinator(&home, options.coordinator.as_deref())?;

    let plan = plan(&coordinator, &home, &options.harnesses)?;
    if plan.agents.is_empty() {
        println!("No agent harness is installed under {}.", home.display());
        println!(
            "Install one (Claude Code, Codex, OpenCode, Goose, Hermes, DeepSeek), then run this again."
        );
        return Ok(());
    }

    println!("Harness setup for {}", home.display());
    println!();
    print!("{}", render_preview(&plan));
    println!();

    let pending = Pending::of(&plan);
    if !pending.anything() {
        println!("Already configured: nothing to write.");
        return verify(&coordinator, &home, &options.harnesses);
    }

    if !options.assume_yes {
        println!("Nothing has been written yet.");
        confirm(&home)?;
    }

    apply_mcp(&coordinator, &home, &options.harnesses)?;

    // Only after the coordinator has written: the two halves are independent, but
    // a machine that gets the servers and no hooks is the half-configured state
    // this command exists to avoid, so the hooks are never the part skipped by an
    // early error.
    if !pending.hooks.is_empty() {
        let installer = find_hook_installer(options.hooks_installer.as_deref())?;
        install_hooks(&installer, &home, &pending.hooks)?;
    }

    verify(&coordinator, &home, &options.harnesses)
}

/// The home to configure: `--home` when given, else this account's own.
///
/// Never guessed. The coordinator resolves an omitted `--home` from its own
/// `HOME`, and both tools are pointed at the value resolved here so they cannot
/// configure two different trees in one run.
fn home_dir(override_dir: Option<&Path>) -> Result<PathBuf> {
    if let Some(dir) = override_dir {
        return Ok(dir.to_path_buf());
    }
    let home = std::env::var("HOME")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            anyhow!("cannot tell whose harnesses to configure: HOME is unset. Name the home with --home <dir>.")
        })?;
    Ok(PathBuf::from(home))
}

/// The coordinator: `--coordinator` when given, else on `PATH`, else where the
/// product installs it.
///
/// A missing binary is named, with both places that were looked in, because the
/// alternative is what this command is replacing -- a silent no-op that reads as
/// success.
fn find_coordinator(home: &Path, explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        if !path.is_file() {
            bail!(
                "--coordinator {} is not a file. Name the {COORDINATOR} binary, or omit the \
                 flag to look on PATH and at {}.",
                path.display(),
                home.join(BIN_DIR).join(COORDINATOR).display()
            );
        }
        return Ok(path.to_path_buf());
    }
    if let Some(found) = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .and_then(|dirs| {
            dirs.into_iter()
                .map(|dir| dir.join(COORDINATOR))
                .find(|candidate| candidate.is_file())
        })
    {
        return Ok(found);
    }
    let installed = home.join(BIN_DIR).join(COORDINATOR);
    if installed.is_file() {
        return Ok(installed);
    }
    bail!(
        "{COORDINATOR} is not installed: looked on PATH and at {}. Install the Ferrosa \
         coordinator (it ships with the desktop app and the CLI installers) or put \
         {COORDINATOR} on PATH, then run this again. Nothing was written.",
        installed.display()
    )
}

/// The hook installer: the `--hooks-installer` flag, else beside the binary.
///
/// Two shapes are searched because the same source tree is both: a release
/// tarball has `fmem` and `scripts/` as siblings, while a cargo build puts the
/// binary at `target/<profile>/fmem`, two levels below the checkout root.
fn find_hook_installer(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        if !path.is_file() {
            bail!(
                "--hooks-installer {} is not a file. Point it at {HOOK_INSTALLER}.",
                path.display()
            );
        }
        return Ok(path.to_path_buf());
    }
    let exe = std::env::current_exe().context("locating the fmem binary")?;
    let dir = exe
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", exe.display()))?;
    let candidates = [
        dir.join(HOOK_INSTALLER),
        dir.join("..").join("..").join(HOOK_INSTALLER),
    ];
    for candidate in &candidates {
        if candidate.is_file() {
            return Ok(candidate.clone());
        }
    }
    bail!(
        "cannot find {HOOK_INSTALLER}: looked beside {} and two directories above it. \
         Pass --hooks-installer <path> to name it. The harnesses' MCP servers were \
         written, but no hooks were registered.",
        exe.display()
    )
}

/// What the coordinator's plan reports for these harnesses. Read-only.
fn plan(coordinator: &Path, home: &Path, harnesses: &[String]) -> Result<Plan> {
    let output = run_coordinator(coordinator, home, harnesses, "plan", &["--format", "json"])?;
    let body = String::from_utf8(output.stdout).context("the plan was not UTF-8")?;
    // A machine with no harness detected is an answer, not a malformed plan: the
    // coordinator says so on stderr and prints nothing at all.
    if body.trim().is_empty() {
        return Ok(Plan::default());
    }
    serde_json::from_str(&body)
        .with_context(|| format!("`{COORDINATOR} harness plan --format json` did not print a plan"))
}

/// Run `ferrosa-coordinator harness <verb>` and insist that it succeeded.
fn run_coordinator(
    coordinator: &Path,
    home: &Path,
    harnesses: &[String],
    verb: &str,
    rest: &[&str],
) -> Result<Output> {
    let mut command = Command::new(coordinator);
    command.arg("harness").arg(verb);
    for harness in harnesses {
        command.arg("--harness").arg(harness);
    }
    // Always explicit: this command resolved the home, and both tools must act
    // on the same tree rather than each resolving `HOME` for itself.
    command.arg("--home").arg(home);
    command.args(rest);
    // ETXTBSY, bounded. On Linux a fork in another thread can inherit the write
    // fd of a binary that was just written, and exec of it then fails with
    // "Text file busy" even though the writer closed it long ago. That is a race
    // in the process table, not in this command, so the only correct response is
    // to try again once the inherited fd is gone -- and to give up quickly if it
    // is a real permission or format problem.
    let mut attempts = 0;
    let output = loop {
        match command.output() {
            Ok(output) => break output,
            Err(error) if error.raw_os_error() == Some(26) && attempts < 20 => {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("running {} harness {verb}", coordinator.display()));
            }
        }
    };
    if !output.status.success() {
        let said = what_it_said(&output);
        bail!(
            "`{COORDINATOR} harness {verb}` failed ({}): {said}",
            output.status
        );
    }
    Ok(output)
}

/// The coordinator's own words about a failure, from whichever stream it used.
///
/// A version of the coordinator without `harness` prints its usage on stdout and
/// exits non-zero, so reading stderr alone would report an empty reason.
fn what_it_said(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let text = if stderr.is_empty() {
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    } else {
        stderr
    };
    if text.is_empty() {
        "(it said nothing)".to_string()
    } else {
        text
    }
}

/// Write the MCP servers, through the coordinator's own apply.
///
/// `--yes` is always passed: the confirmation for this run has already happened
/// here, and a delegated apply that stopped to prompt would ask twice and read
/// EOF as consent when there is no terminal.
fn apply_mcp(coordinator: &Path, home: &Path, harnesses: &[String]) -> Result<()> {
    let output = run_coordinator(coordinator, home, harnesses, "apply", &["--yes"])?;
    print!("{}", String::from_utf8_lossy(&output.stdout));
    println!();
    println!("MCP servers written by {COORDINATOR}.");
    Ok(())
}

/// Register the lifecycle hooks, through the installer that owns them.
///
/// One invocation per harness: the installer's `--harness` takes a single value,
/// and passing every harness at once (`all`) would configure machines' harnesses
/// nobody selected.
fn install_hooks(installer: &Path, home: &Path, targets: &[HookTarget]) -> Result<()> {
    for target in targets {
        let status = Command::new(PYTHON)
            .arg(installer)
            .arg("--harness")
            .arg(&target.installer_name)
            .arg("--home")
            .arg(home)
            .status()
            .with_context(|| {
                format!(
                    "running `{PYTHON} {}` for the {} hooks; is {PYTHON} installed?",
                    installer.display(),
                    target.id
                )
            })?;
        if !status.success() {
            bail!(
                "{HOOK_INSTALLER} could not register the {} hooks ({status}). The MCP servers \
                 were written; the hooks were not, so this harness is not fully configured.",
                target.id
            );
        }
    }
    Ok(())
}

/// Re-read the harness configuration and report, per harness, what is there now.
///
/// This is a second `plan`, not a reprint of the first: it is the only thing that
/// distinguishes "the coordinator exited 0" from "the servers are in the file".
fn verify(coordinator: &Path, home: &Path, harnesses: &[String]) -> Result<()> {
    let plan = plan(coordinator, home, harnesses)?;
    println!();
    println!("Verification (re-read from disk):");
    println!();

    let mut incomplete: Vec<String> = Vec::new();
    let mut skills_absent: Vec<String> = Vec::new();
    for agent in &plan.agents {
        let statuses: Vec<(&str, bool, String)> = SERVICES
            .iter()
            .map(|(key, label)| {
                let service = agent.services.get(*key);
                let configured = service.is_some_and(|s| s.current == "on");
                (*label, configured, describe_verified(key, service))
            })
            .collect();
        // Skills are reported, never gated: copying them from a checkout is
        // the reader's step, and claiming otherwise here would be a success
        // this command did not produce.
        let configured = statuses.iter().filter(|(label, ..)| *label != "skills");
        let okay = configured.clone().all(|(_, configured, _)| *configured);
        if !okay {
            incomplete.push(agent.id.clone());
        }
        if statuses
            .iter()
            .any(|(label, configured, _)| *label == "skills" && !*configured)
        {
            skills_absent.push(agent.id.clone());
        }
        println!(
            "{} ({}): {}",
            agent.display(),
            agent.id,
            if okay { "configured" } else { "NOT CONFIGURED" }
        );
        for (label, _, description) in &statuses {
            println!("  {label:<15}  {description}");
        }
    }
    println!();

    if !skills_absent.is_empty() {
        println!(
            "skills: not installed for {}. This command does not install them; from a \
             ferrosa-memory checkout, run:",
            skills_absent.join(", ")
        );
        println!("  {SKILLS_COPY} <that harness's skill directory>/");
        println!();
    }
    if !incomplete.is_empty() {
        bail!(
            "these harnesses are still not configured: {}. See the verdict above; \
             `{COORDINATOR} harness plan` shows what is missing and why.",
            incomplete.join(", ")
        );
    }
    println!("Done: every requested harness is configured.");
    Ok(())
}

/// The work a plan implies, in the terms this command can act on.
struct Pending {
    /// Files the coordinator will change or create.
    files: usize,
    /// Harnesses whose hooks are off and that the installer knows how to wire.
    hooks: Vec<HookTarget>,
}

impl Pending {
    fn of(plan: &Plan) -> Self {
        let files = plan
            .agents
            .iter()
            .flat_map(|agent| &agent.files)
            .filter(|file| matches!(file.status.as_str(), "will_change" | "will_create"))
            .count();
        let hooks = plan
            .agents
            .iter()
            .filter(|agent| {
                agent
                    .services
                    .get("hooks")
                    .is_some_and(|service| service.current == "off")
            })
            .filter_map(|agent| {
                HOOK_INSTALLER_NAMES
                    .iter()
                    .find(|(id, _)| *id == agent.id)
                    .map(|(_, name)| HookTarget {
                        id: agent.id.clone(),
                        installer_name: (*name).to_string(),
                    })
            })
            .collect();
        Self { files, hooks }
    }

    fn anything(&self) -> bool {
        self.files > 0 || !self.hooks.is_empty()
    }
}

/// One harness the hook installer has to be run for, in both vocabularies.
struct HookTarget {
    /// The coordinator's id, for messages.
    id: String,
    /// The hook installer's name for the same harness.
    installer_name: String,
}

/// What this run would do, per harness, before it does any of it.
///
/// Reads the plan's `current` presence rather than its `planned` one: the plan is
/// derived with hooks and skills left as they are, so `planned` cannot say what
/// the hook installer is about to do.
fn render_preview(plan: &Plan) -> String {
    let mut out = String::new();
    for agent in &plan.agents {
        out.push_str(&format!(
            "{} ({})  {}\n",
            agent.display(),
            agent.id,
            agent.status.replace('_', " ")
        ));
        if !agent.reason.is_empty() {
            out.push_str(&format!("  {}\n", agent.reason));
        }
        if let Some(remedy) = &agent.remedy {
            out.push_str(&format!("  remedy: {remedy}\n"));
        }
        for (key, label) in SERVICES {
            let service = agent.services.get(key);
            out.push_str(&format!(
                "  {label:<15}  {}\n",
                describe_preview(key, agent, service)
            ));
        }
        for file in &agent.files {
            match file.status.as_str() {
                "will_change" => out.push_str(&format!("  will change  {}\n", file.path)),
                "will_create" => out.push_str(&format!("  will create  {}\n", file.path)),
                _ => {}
            }
        }
        out.push('\n');
    }
    out
}

/// One service, as the plan found it and as this run will leave it.
fn describe_preview(key: &str, agent: &AgentPlan, service: Option<&ServiceState>) -> String {
    let Some(service) = service else {
        return "not reported for this harness".to_string();
    };
    let path = service.path.as_deref().unwrap_or("its config file");
    match (key, service.current.as_str()) {
        ("skills", "on") => format!("configured ({path})"),
        ("skills", _) => {
            format!("not configured — from a ferrosa-memory checkout, run `{SKILLS_COPY} {path}/`")
        }
        ("hooks", "on") => format!("configured ({path})"),
        ("hooks", _) => match HOOK_INSTALLER_NAMES.iter().find(|(id, _)| *id == agent.id) {
            Some(_) => format!("not configured — will be registered by {HOOK_INSTALLER} ({path})"),
            None => "not configured — no hook installer for this harness".to_string(),
        },
        (_, "on") => format!("configured ({path})"),
        (_, "off") => format!("not configured — will be added ({path})"),
        (_, "unsupported") => "not applicable to this harness".to_string(),
        (_, other) => format!("{other} ({path})"),
    }
}

/// One service, as it is now, after everything ran.
fn describe_verified(key: &str, service: Option<&ServiceState>) -> String {
    let Some(service) = service else {
        return "not reported".to_string();
    };
    let path = service.path.as_deref().unwrap_or("its config file");
    match (key, service.current.as_str()) {
        (_, "on") => "configured".to_string(),
        ("skills", _) => format!("not configured ({path})"),
        (_, "unsupported") => "not applicable to this harness".to_string(),
        ("hooks", _) => format!("not configured ({path})"),
        (_, other) => format!("{other} ({path})"),
    }
}

/// Ask before writing, and refuse to read EOF as consent.
fn confirm(home: &Path) -> Result<()> {
    if !std::io::stdin().is_terminal() {
        bail!(
            "no --yes was given and stdin is not a terminal; nothing was written. \
             Re-run with --yes to apply the plan above."
        );
    }
    eprint!("write these files under {}? [y/N] ", home.display());
    std::io::stderr()
        .flush()
        .context("writing the confirmation prompt")?;
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .context("reading the answer")?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        bail!("aborted; nothing was written")
    }
}

/// The coordinator's plan contract, as far as this command reads it.
///
/// Only the fields it acts on are named; the rest of `ferrosa.harness-plan/1` is
/// ignored, so an additive change on the coordinator's side does not break the
/// walkthrough.
#[derive(Debug, Default, Deserialize)]
struct Plan {
    #[serde(default)]
    agents: Vec<AgentPlan>,
}

#[derive(Debug, Deserialize)]
struct AgentPlan {
    id: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    remedy: Option<String>,
    #[serde(default)]
    services: BTreeMap<String, ServiceState>,
    #[serde(default)]
    files: Vec<FilePlan>,
}

impl AgentPlan {
    /// What to call this harness on screen, falling back to its id.
    fn display(&self) -> &str {
        if self.display_name.is_empty() {
            &self.id
        } else {
            &self.display_name
        }
    }
}

#[derive(Debug, Deserialize)]
struct ServiceState {
    #[serde(default)]
    current: String,
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FilePlan {
    #[serde(default)]
    path: String,
    #[serde(default)]
    status: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(json: serde_json::Value) -> Plan {
        serde_json::from_value(json).expect("a plan this command can read")
    }

    fn agent(id: &str, hooks: &str, files: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "display_name": id,
            "status": "will_change",
            "reason": "",
            "services": {
                "ferrosa_memory": { "current": "off", "path": "~/.claude.json" },
                "forge": { "current": "off", "path": "~/.claude.json" },
                "hooks": { "current": hooks, "path": "~/.claude/settings.json" },
                "skills": { "current": "on", "path": "~/.claude/skills" },
            },
            "files": files,
        })
    }

    #[test]
    fn pending_counts_the_files_the_coordinator_will_write() {
        let plan = plan(serde_json::json!({ "agents": [agent(
            "claude-code",
            "off",
            serde_json::json!([
                { "path": "~/.claude.json", "status": "will_create" },
                { "path": "~/.claude/settings.json", "status": "will_change" },
                { "path": "~/.ferrosa/config/ferrosa-memory-stdio.toml", "status": "unchanged" },
            ]),
        )] }));
        let pending = Pending::of(&plan);
        assert_eq!(pending.files, 2);
        assert_eq!(pending.hooks.len(), 1);
        assert!(pending.anything());
    }

    #[test]
    fn a_harness_whose_hooks_are_already_on_is_not_handed_to_the_installer() {
        // Re-running the installer rewrites its wrappers; a second run has no
        // reason to touch them, and "already configured" must mean it did not.
        let plan = plan(serde_json::json!({ "agents": [agent(
            "claude-code",
            "on",
            serde_json::json!([]),
        )] }));
        let pending = Pending::of(&plan);
        assert!(pending.hooks.is_empty());
        assert!(!pending.anything());
    }

    #[test]
    fn a_harness_with_no_hook_installer_is_not_promised_one() {
        // OpenCode has no row in the installer's vocabulary. The preview must not
        // say its hooks "will be registered" by a tool that cannot.
        let plan = plan(serde_json::json!({ "agents": [agent(
            "opencode",
            "off",
            serde_json::json!([]),
        )] }));
        let agent = plan.agents.first().expect("one agent");
        let line = describe_preview("hooks", agent, agent.services.get("hooks"));
        assert!(line.contains("no hook installer"), "{line}");
        assert!(
            !Pending::of(&plan).anything(),
            "the installer would be run for nobody"
        );
    }

    #[test]
    fn an_unsupported_service_reads_as_not_applicable_rather_than_missing() {
        let plan = plan(serde_json::json!({ "agents": [serde_json::json!({
            "id": "goose",
            "display_name": "Goose",
            "services": { "hooks": { "current": "unsupported", "path": null } },
            "files": [],
        })] }));
        let agent = plan.agents.first().expect("one agent");
        assert_eq!(
            describe_verified("hooks", agent.services.get("hooks")),
            "not applicable to this harness"
        );
        assert_eq!(describe_verified("forge", None), "not reported");
    }

    // The walk itself, driven in-process.
    //
    // `tests/harness_setup.rs` drives the built binary end to end, but the
    // coverage pass runs `--lib --bins` only, so none of that execution is
    // measured and the module read as 30% while being thoroughly tested. A
    // stand-in coordinator here keeps the same paths under measurement, and
    // keeps them honest: every assertion is about what the walk does with a
    // plan, not about a library call in isolation.

    fn make_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt as _;
        let mut perms = std::fs::metadata(path).expect("metadata").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).expect("chmod");
    }

    /// A coordinator that serves `before` from `plan`, and swaps to `after` when
    /// `apply` runs -- so the verifying re-read sees the difference the real one
    /// would produce.
    fn fake_coordinator(home: &Path, before: &str, after: &str) -> PathBuf {
        let bin = home.join(".ferrosa").join("bin");
        std::fs::create_dir_all(&bin).expect("bin dir");
        let state = home.join("coordinator-state");
        std::fs::create_dir_all(&state).expect("state dir");
        std::fs::write(state.join("plan.json"), before).expect("before");
        std::fs::write(state.join("after.json"), after).expect("after");
        let script = bin.join("ferrosa-coordinator");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nSTATE={state}\nverb=\nfor a in \"$@\"; do\n  case \"$a\" in plan|apply) verb=\"$a\";; esac\ndone\ncase \"$verb\" in\n  plan) cat \"$STATE/plan.json\" ;;\n  apply) cp \"$STATE/after.json\" \"$STATE/plan.json\"; echo wrote-the-servers ;;\nesac\n",
                state = state.display()
            ),
        )
        .expect("the stand-in coordinator");
        make_executable(&script);
        script
    }

    fn fake_hook_installer(home: &Path, body: &str) -> PathBuf {
        let path = home.join("install-agent-hooks.py");
        std::fs::write(&path, body).expect("the stand-in installer");
        path
    }

    fn sh(script: &str) -> Output {
        Command::new("sh")
            .arg("-c")
            .arg(script)
            .output()
            .expect("sh runs")
    }

    const BEFORE: &str = r#"{"agents":[{"id":"claude-code","display_name":"Claude Code","status":"will_change","reason":"no memory server","remedy":"run the setup","services":{"ferrosa_memory":{"current":"off","path":"~/.claude.json"},"forge":{"current":"off","path":"~/.claude.json"},"hooks":{"current":"off","path":"~/.claude/settings.json"},"skills":{"current":"on","path":"~/.claude/skills"}},"files":[{"path":"~/.claude.json","status":"will_change"},{"path":"~/.ferrosa/config/harness.toml","status":"will_create"},{"path":"~/.ferrosa/config/unchanged.toml","status":"unchanged"}]}]}"#;

    const AFTER: &str = r#"{"agents":[{"id":"claude-code","display_name":"Claude Code","status":"configured","services":{"ferrosa_memory":{"current":"on","path":"~/.claude.json"},"forge":{"current":"on","path":"~/.claude.json"},"hooks":{"current":"on","path":"~/.claude/settings.json"},"skills":{"current":"on","path":"~/.claude/skills"}},"files":[]}]}"#;

    fn setup_in(home: &Path, hooks_installer: Option<PathBuf>) -> Setup {
        Setup {
            harnesses: Vec::new(),
            home: Some(home.to_path_buf()),
            assume_yes: true,
            // Named explicitly: `find_coordinator` prefers PATH, and a machine
            // with a real coordinator there would have the walk talk to it
            // instead of this home's stand-in.
            coordinator: Some(
                home.join(".ferrosa")
                    .join("bin")
                    .join("ferrosa-coordinator"),
            ),
            hooks_installer,
        }
    }

    #[test]
    fn a_run_writes_the_servers_registers_the_hooks_and_verifies_from_disk() {
        let home = tempfile::TempDir::new().expect("home");
        fake_coordinator(home.path(), BEFORE, AFTER);
        let marker = home.path().join("hooks-ran");
        let installer = fake_hook_installer(
            home.path(),
            &format!(
                "import pathlib, sys\npathlib.Path({path:?}).write_text(' '.join(sys.argv[1:]))\n",
                path = marker.display().to_string()
            ),
        );
        setup(&setup_in(home.path(), Some(installer))).expect("the walk finishes");

        // The apply happened: the stand-in swapped its plan to the after-state,
        // and verification read that one rather than the preview it printed.
        let state = std::fs::read_to_string(home.path().join("coordinator-state/plan.json"))
            .expect("the state file");
        assert_eq!(state, AFTER);

        // One invocation per harness, in the installer's vocabulary rather than
        // the coordinator's id.
        let recorded = std::fs::read_to_string(&marker).expect("the installer ran");
        assert!(recorded.contains("--harness claude"), "{recorded}");
        assert!(!recorded.contains("claude-code"), "{recorded}");
        assert!(recorded.contains("--home"), "{recorded}");
    }

    #[test]
    fn a_machine_with_no_harness_says_so_instead_of_writing_anything() {
        // The coordinator prints nothing at all when nothing is detected. That is
        // an answer, not a malformed plan.
        let home = tempfile::TempDir::new().expect("home");
        fake_coordinator(home.path(), "", "");
        setup(&setup_in(home.path(), None)).expect("no harness is an answer");
    }

    #[test]
    fn a_machine_that_is_already_configured_writes_nothing_and_still_verifies() {
        let home = tempfile::TempDir::new().expect("home");
        fake_coordinator(home.path(), AFTER, AFTER);
        // No installer is found or needed: nothing is pending, so nothing is run.
        setup(&setup_in(home.path(), None)).expect("already configured");
    }

    #[test]
    fn a_verification_that_still_finds_a_service_off_fails_the_run() {
        // The apply was a no-op, so the re-read finds what it found before. A
        // command that exits 0 here would be reporting success for nothing.
        let home = tempfile::TempDir::new().expect("home");
        fake_coordinator(home.path(), BEFORE, BEFORE);
        let installer = fake_hook_installer(home.path(), "import sys\nsys.exit(0)\n");
        let error = setup(&setup_in(home.path(), Some(installer)))
            .expect_err("the harness is still not configured");
        assert!(
            format!("{error}").contains("still not configured"),
            "{error}"
        );
        assert!(format!("{error}").contains("claude-code"), "{error}");
    }

    #[test]
    fn the_preview_names_the_harness_reason_remedy_and_both_kinds_of_file() {
        let plan: Plan = serde_json::from_str(BEFORE).expect("a plan this command can read");
        let text = render_preview(&plan);
        assert!(
            text.contains("Claude Code (claude-code)  will change"),
            "{text}"
        );
        assert!(text.contains("no memory server"), "{text}");
        assert!(text.contains("remedy: run the setup"), "{text}");
        assert!(text.contains("will change  ~/.claude.json"), "{text}");
        assert!(
            text.contains("will create  ~/.ferrosa/config/harness.toml"),
            "{text}"
        );
        // A file the plan leaves alone is not announced as work.
        assert!(!text.contains("unchanged.toml"), "{text}");
    }

    #[test]
    fn the_preview_says_what_will_happen_to_each_service() {
        let plan = plan(serde_json::json!({ "agents": [agent(
            "claude-code",
            "off",
            serde_json::json!([]),
        )] }));
        let claude = plan.agents.first().expect("one agent");
        let added = describe_preview(
            "ferrosa_memory",
            claude,
            claude.services.get("ferrosa_memory"),
        );
        assert!(added.contains("will be added"), "{added}");
        let hooks = describe_preview("hooks", claude, claude.services.get("hooks"));
        assert!(hooks.contains("will be registered"), "{hooks}");
        let skills = describe_preview("skills", claude, claude.services.get("skills"));
        assert!(skills.starts_with("configured"), "{skills}");
        assert_eq!(
            describe_preview("forge", claude, None),
            "not reported for this harness"
        );
    }

    #[test]
    fn a_service_of_an_unknown_state_is_reported_in_its_own_words() {
        // Not "configured" and not "missing": say what the plan said.
        let plan = plan(serde_json::json!({ "agents": [serde_json::json!({
            "id": "goose",
            "services": { "forge": { "current": "degraded", "path": null } },
            "files": [],
        })] }));
        let goose = plan.agents.first().expect("one agent");
        assert_eq!(
            describe_preview("forge", goose, goose.services.get("forge")),
            "degraded (its config file)"
        );
        assert_eq!(
            describe_verified("forge", goose.services.get("forge")),
            "degraded (its config file)"
        );
        assert_eq!(
            describe_verified(
                "forge",
                Some(&ServiceState {
                    current: "on".to_string(),
                    path: None,
                })
            ),
            "configured"
        );
        assert_eq!(
            describe_preview("hooks", goose, None),
            "not reported for this harness"
        );
    }

    #[test]
    fn a_coordinator_that_fails_is_quoted_rather_than_summarised() {
        let home = tempfile::TempDir::new().expect("home");
        let bin = home.path().join(".ferrosa").join("bin");
        std::fs::create_dir_all(&bin).expect("bin dir");
        let script = bin.join("ferrosa-coordinator");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'unrecognised subcommand: harness' >&2\nexit 3\n",
        )
        .expect("the failing coordinator");
        make_executable(&script);
        let error = super::plan(&script, home.path(), &[]).expect_err("it failed");
        let text = format!("{error}");
        assert!(text.contains("unrecognised subcommand: harness"), "{text}");
    }

    #[test]
    fn a_failure_that_prints_only_usage_on_stdout_is_still_quoted() {
        // A coordinator older than `harness` prints its usage on stdout and exits
        // non-zero; reading stderr alone would report an empty reason.
        assert_eq!(
            what_it_said(&sh("printf 'usage: fmem <cmd>'; exit 1")),
            "usage: fmem <cmd>"
        );
        assert_eq!(what_it_said(&sh("printf 'boom' >&2; exit 5")), "boom");
        assert_eq!(what_it_said(&sh("exit 4")), "(it said nothing)");
    }

    #[test]
    fn an_explicit_hook_installer_that_is_not_a_file_is_refused_before_anything_runs() {
        let home = tempfile::TempDir::new().expect("home");
        let missing = home.path().join("not-here.py");
        let error = find_hook_installer(Some(&missing)).expect_err("not a file");
        assert!(format!("{error}").contains("is not a file"), "{error}");
    }

    #[test]
    fn an_explicit_coordinator_that_is_not_a_file_is_named_with_where_else_to_look() {
        // The flag exists so a machine whose PATH coordinator predates `harness`
        // can point at a good one. Pointing it at nothing must say so rather
        // than fall back silently to the one on PATH.
        let home = tempfile::TempDir::new().expect("home");
        let missing = home.path().join("nope");
        let error = find_coordinator(home.path(), Some(&missing)).expect_err("not a file");
        let text = format!("{error}");
        assert!(text.contains("is not a file"), "{text}");
        assert!(text.contains(".ferrosa/bin"), "{text}");
    }

    #[test]
    fn a_hook_installer_that_fails_says_which_half_was_written() {
        let home = tempfile::TempDir::new().expect("home");
        let installer = fake_hook_installer(home.path(), "import sys\nsys.exit(1)\n");
        let targets = vec![HookTarget {
            id: "claude-code".to_string(),
            installer_name: "claude".to_string(),
        }];
        let error = install_hooks(&installer, home.path(), &targets).expect_err("it failed");
        let text = format!("{error}");
        assert!(text.contains("MCP servers"), "{text}");
        assert!(text.contains("hooks were not"), "{text}");
    }

    #[test]
    fn an_explicit_home_is_used_as_given() {
        let home = tempfile::TempDir::new().expect("home");
        assert_eq!(
            home_dir(Some(home.path())).expect("an explicit home"),
            home.path().to_path_buf()
        );
    }
}
