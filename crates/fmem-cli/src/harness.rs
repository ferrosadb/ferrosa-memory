//! Module: `fmem harness setup`, which connects this machine's coding agents to
//! the memory server installed beside `fmem`.
//!
//! It shows what it will change, asks, adds one `ferrosa-memory` entry per agent,
//! and reads each file back. An agent whose entry already reaches a server is left
//! alone, whatever that server is: it may be a shared one on purpose. Hooks and
//! skills are not installed here and are not claimed to be.
//!
//! Correctness: Correct when nothing is written before the answer is yes, a second
//! run changes nothing, and success is reported only for entries read back from
//! disk.

use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};

use crate::agents::{self, Agent, Entry, Launch, Target};

/// What `fmem harness setup` was asked to do.
#[derive(Debug, Default)]
pub struct Setup {
    /// Agents to connect; empty means every one used under the home.
    pub harnesses: Vec<String>,
    /// The home to configure; `None` means this account's own.
    pub home: Option<PathBuf>,
    /// Do not ask.
    pub assume_yes: bool,
}

/// What one agent needs.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    /// Already reaches a server; leave it.
    Keep(String),
    /// Write an entry, for this reason.
    Write(String),
    /// Its file cannot be read, so it cannot be changed safely.
    Blocked(String),
}

/// Connect the agents under this home to memory.
///
/// # Errors
///
/// No server or config is installed, the answer was not yes, or an agent could
/// not be connected.
pub fn setup(options: &Setup) -> Result<()> {
    let home = home_dir(options.home.as_deref())?;
    let selected = agents::select(&home, &options.harnesses).map_err(|why| anyhow!(why))?;
    if selected.is_empty() {
        let known: Vec<&str> = agents::AGENTS.iter().map(|agent| agent.name).collect();
        println!(
            "Neither {} is used under {}. Name one with --harness to set it up anyway.",
            known.join(" nor "),
            home.display()
        );
        return Ok(());
    }
    let launch = Launch::installed().map_err(|why| anyhow!(why))?;
    let plans: Vec<(&Agent, Plan)> = selected
        .into_iter()
        .map(|agent| (agent, plan(agent, &home)))
        .collect();
    print!("{}", preview(&plans, &home, &launch));

    let to_write = plans.iter().filter(|(_, p)| matches!(p, Plan::Write(_)));
    if to_write.clone().next().is_some() && !options.assume_yes {
        confirm()?;
    }
    let mut failed: Vec<String> = Vec::new();
    for (agent, plan) in &plans {
        let result = match plan {
            Plan::Keep(_) => continue,
            Plan::Blocked(why) => Err(why.clone()),
            Plan::Write(_) => connect(agent, &home, &launch),
        };
        match result {
            Ok(done) => println!("{}: {done}", agent.name),
            Err(why) => failed.push(format!("{}: {why}", agent.name)),
        }
    }
    if !failed.is_empty() {
        bail!("not connected: {}", failed.join("; "));
    }
    println!("Restart the agent, then run `fmem doctor` to check that memory answers.");
    Ok(())
}

/// What `agent` needs. The user-wide entry is what setup writes, so that is the
/// one it reads: the home itself stands in for the folder.
fn plan(agent: &Agent, home: &Path) -> Plan {
    match agent.entry(home, home) {
        Entry::Missing { .. } => Plan::Write("no memory entry yet".to_owned()),
        Entry::Unreadable { file, why } => Plan::Blocked(format!("{}: {why}", file.display())),
        Entry::Found {
            target: Target::Call(url),
            ..
        } => Plan::Keep(format!("already uses {url}")),
        Entry::Found {
            target: Target::Start(launch),
            ..
        } => match crate::doctor::program_problem(&launch.program) {
            None => Plan::Keep(format!("already starts {}", launch.program.display())),
            Some(problem) => Plan::Write(problem),
        },
    }
}

/// What this run would do, before it does any of it.
fn preview(plans: &[(&Agent, Plan)], home: &Path, launch: &Launch) -> String {
    let mut out = String::new();
    for (agent, plan) in plans {
        let line = match plan {
            Plan::Keep(why) => format!("{why}; nothing to change"),
            Plan::Blocked(why) => format!("cannot be changed: {why}"),
            Plan::Write(why) => {
                format!(
                    "{why}; will add it to {}",
                    agent.config_file(home).display()
                )
            }
        };
        out.push_str(&format!("{}: {line}\n", agent.name));
    }
    if plans.iter().any(|(_, plan)| matches!(plan, Plan::Write(_))) {
        out.push_str(&format!(
            "\nThe entry starts {}\n",
            launch.program.display()
        ));
        for (key, value) in &launch.env {
            out.push_str(&format!("  with {key}={value}\n"));
        }
        out.push('\n');
    }
    out
}

/// Write the entry, then read it back from disk.
fn connect(agent: &Agent, home: &Path, launch: &Launch) -> Result<String, String> {
    let copy = agent.connect(home, launch)?;
    match agent.entry(home, home) {
        Entry::Found {
            file,
            target: Target::Start(written),
        } if written == *launch => Ok(match copy {
            None => format!("connected in {}", file.display()),
            Some(copy) => format!(
                "connected in {} (the previous file is {})",
                file.display(),
                copy.display()
            ),
        }),
        other => Err(format!("the entry did not read back as written: {other:?}")),
    }
}

/// `--home` when given, else this account's own. Never guessed.
fn home_dir(explicit: Option<&Path>) -> Result<PathBuf> {
    crate::doctor::resolve_home(explicit).map_err(|why| anyhow!(why))
}

/// Ask before writing, and refuse to read end-of-input as consent.
fn confirm() -> Result<()> {
    if !std::io::stdin().is_terminal() {
        bail!("nothing was written: there is no terminal to ask on. Add --yes to go ahead");
    }
    eprint!("Go ahead? [y/N] ");
    std::io::stderr().flush().context("writing the question")?;
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .context("reading the answer")?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        return Ok(());
    }
    bail!("nothing was written")
}
