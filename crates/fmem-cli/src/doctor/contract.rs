//! Module: the desktop-onboarding contract for `fmem doctor` (schema 1).
//!
//! ## What this is for
//!
//! The Mac app and the menu bar do not read the per-harness chain; they read a
//! flat list of CHECKS, each with a stable dotted id, a verdict, and the one
//! fix that would make it pass (ferrosa-suite `specs/desktop-onboarding/README.md`,
//! "The doctor contract"). This module turns the chain's reports and the host
//! link's findings into that list, decides the overall verdict and exit code,
//! and runs the eligible fixes.
//!
//! ## Rules it keeps
//!
//! - One finding per check, always emitted, so a shell can key on the id
//!   whether it passed or not. Harness checks are `harness.<harness-id>.<link>`.
//! - `cannot-tell` is never folded into `ok`, and is never exit 0: a check
//!   nobody probed is not a check that passed.
//! - Exit `0` only when nothing fails and nothing is unknown, `1` otherwise.
//!   Exit `2` is reserved for "the doctor itself could not run" and is decided
//!   by the caller, which is the only place that can see that.
//! - A fix is attempted only when its finding FAILS and its safety class is
//!   allowed by the mode. Everything attempted is reported in `applied`, and a
//!   fix whose re-probe still fails is `applied.ok = false` with the re-probe's
//!   own words, never a success.
//! - The same step is never run twice in one run: the memory server's restart
//!   is the fix for both a harness's `process` link and `host.memory`.
//!
//! Correctness: Correct when every finding's verdict is the probe's, the exit
//! code is 0 only for an all-ok-or-warn run, and every attempted step is listed
//! with its real outcome after a re-probe.
//! Last revised: 2026-11-06
//! Last changed: Created for the schema-1 contract and `--fix safe|all`.

use std::path::{Path, PathBuf};

use serde::Serialize;

use super::{Agent, Link, Plan, Report, Verdict};

/// The contract version this module writes.
pub const SCHEMA: u32 = 1;

/// The launchd label of the memory daemon, as the installer names it
/// (ferrosa-installer `crates/fmem-menubar/src/services.rs`, `ServiceId::Memory`).
pub const MEMORY_LABEL: &str = "com.ferrosa.memory";

/// One check's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Check {
    /// Observed working.
    Ok,
    /// Observed, worth saying, not failing.
    Warn,
    /// Observed failing.
    Fail,
    /// Not observed either way.
    CannotTell,
}

impl Check {
    /// The word an operator sees.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "FAIL",
            Self::CannotTell => "cannot tell",
        }
    }
}

impl From<Verdict> for Check {
    fn from(verdict: Verdict) -> Self {
        match verdict {
            Verdict::Ok => Self::Ok,
            Verdict::Broken => Self::Fail,
            Verdict::CannotTell => Self::CannotTell,
        }
    }
}

/// The whole run's verdict.
///
/// `broken` is any failing check, as the pre-contract body's `verdict` meant;
/// readers that predate schema 1 keep reading it the same way. Which failures
/// block the host connection is the onboarding machine's call (contract, "The
/// onboarding machine"), made per finding id, not from this word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Overall {
    /// Every check ok.
    Ok,
    /// Nothing fails, but something warns.
    Degraded,
    /// Something fails.
    Broken,
    /// Nothing fails, but something could not be determined.
    CannotTell,
}

/// Who may apply a fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Safety {
    /// Idempotent and restores an intended state: `--fix safe` runs it.
    Safe,
    /// Changes identity, rewrites a user's config, or deletes: `--fix all` only.
    Consent,
    /// Only the operator can do it; `describe` says where.
    Manual,
}

/// Which fixes `--fix` may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixMode {
    /// Only `safe` fixes.
    Safe,
    /// `safe` and `consent` fixes.
    All,
}

impl FixMode {
    /// Whether a fix of this safety class runs in this mode.
    #[must_use]
    pub const fn allows(self, safety: Safety) -> bool {
        matches!(
            (self, safety),
            (Self::Safe | Self::All, Safety::Safe) | (Self::All, Safety::Consent)
        )
    }
}

/// One concrete operation a fix performs, executed through [`super::Host::apply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// `launchctl bootstrap gui/<uid> <plist>`: load a job launchd does not have.
    Bootstrap {
        /// The plist to load.
        plist: PathBuf,
    },
    /// `launchctl kickstart [-k] gui/<uid>/<label>`: start (or restart) a loaded job.
    Kickstart {
        /// The job.
        label: String,
        /// `-k`: kill a running instance first.
        restart: bool,
    },
    /// `<ferrosa-menubar> --install-agents`: the installer's own convergent
    /// rewrite of every launch agent, the step its postinstall runs.
    InstallAgents {
        /// The menu bar binary.
        menubar: PathBuf,
    },
    /// Copy each missing bundled skill from `source` into `dir`. Never
    /// overwrites a skill already there.
    InstallSkills {
        /// Where the services package put the skill bundle.
        source: PathBuf,
        /// The harness's skills directory.
        dir: PathBuf,
    },
    /// `fmem harness setup --harness <id> --home <home> --yes`.
    HarnessSetup {
        /// The coordinator's harness id.
        harness: String,
        /// The home it is set up under.
        home: PathBuf,
    },
    /// Forget one local enrollment record (what `fmem logout` does).
    ForgetEnrollment {
        /// The memory system's MCP port.
        port: u16,
        /// The record file.
        record: PathBuf,
    },
    /// Delete a device key whose device the gateway no longer accepts.
    RemoveKey {
        /// The key file.
        key: PathBuf,
    },
}

impl Step {
    /// The command line a terminal user could run instead.
    #[must_use]
    pub fn command(&self, uid: u32, fmem: &str) -> String {
        match self {
            Self::Bootstrap { plist } => {
                format!("launchctl bootstrap gui/{uid} {}", quote(plist))
            }
            Self::Kickstart { label, restart } => {
                let flag = if *restart { " -k" } else { "" };
                format!("launchctl kickstart{flag} gui/{uid}/{label}")
            }
            Self::InstallAgents { menubar } => format!("{} --install-agents", quote(menubar)),
            Self::InstallSkills { source, dir } => {
                // -n: like the step, never overwrite a skill already there.
                format!("cp -Rn {}/ {}/", quote(source), quote(dir))
            }
            Self::HarnessSetup { harness, home } => format!(
                "{fmem} harness setup --harness {harness} --home {} --yes",
                quote(home)
            ),
            Self::ForgetEnrollment { record, .. } => format!("rm {}", quote(record)),
            Self::RemoveKey { key } => format!("rm {}", quote(key)),
        }
    }
}

/// A path as a shell word.
fn quote(path: &Path) -> String {
    let text = path.display().to_string();
    if text.contains([' ', '\'', '"', '$']) {
        format!("'{}'", text.replace('\'', r"'\''"))
    } else {
        text
    }
}

/// What would make a finding pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Fix {
    /// Who may apply it.
    pub safety: Safety,
    /// Imperative, user-facing: "Restart the control listener".
    pub describe: String,
    /// What `--fix` runs, for the log and a terminal user. `None` for manual.
    pub command: Option<String>,
    /// The steps `--fix` runs, in order. Empty for manual.
    #[serde(skip)]
    pub steps: Vec<Step>,
}

impl Fix {
    /// A fix `--fix` can run.
    #[must_use]
    pub fn runnable(
        safety: Safety,
        describe: impl Into<String>,
        steps: Vec<Step>,
        uid: u32,
    ) -> Self {
        let fmem = fmem_command();
        let command = steps
            .iter()
            .map(|step| step.command(uid, &fmem))
            .collect::<Vec<_>>()
            .join(" && ");
        Self {
            safety,
            describe: describe.into(),
            command: Some(command),
            steps,
        }
    }

    /// A fix only the operator can do.
    #[must_use]
    pub fn manual(describe: impl Into<String>) -> Self {
        Self {
            safety: Safety::Manual,
            describe: describe.into(),
            command: None,
            steps: Vec::new(),
        }
    }
}

/// How this binary is named in a printed command.
fn fmem_command() -> String {
    "fmem".to_owned()
}

/// What happened when `--fix` tried a finding's fix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Applied {
    /// The steps ran AND the re-probe passes.
    pub ok: bool,
    /// What happened, in words.
    pub detail: String,
}

/// One check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    /// Stable, dotted.
    pub id: String,
    /// Which link of the chain, or `host`.
    pub link: Link,
    /// What came of it.
    pub verdict: Check,
    /// One line for a list.
    pub summary: String,
    /// What was observed, with the evidence.
    pub detail: String,
    /// What would make it pass, or `null` when there is nothing to do.
    pub fix: Option<Fix>,
    /// Present only when this run attempted the fix.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied: Option<Applied>,
}

impl Finding {
    /// A host-link finding.
    #[must_use]
    pub fn host(
        id: &str,
        verdict: Check,
        summary: impl Into<String>,
        detail: impl Into<String>,
        fix: Option<Fix>,
    ) -> Self {
        Self {
            id: id.to_owned(),
            link: Link::Host,
            verdict,
            summary: summary.into(),
            detail: detail.into(),
            fix,
            applied: None,
        }
    }
}

/// The whole run's verdict.
#[must_use]
pub fn overall(findings: &[Finding]) -> Overall {
    if findings.iter().any(|f| f.verdict == Check::Fail) {
        return Overall::Broken;
    }
    if findings.iter().any(|f| f.verdict == Check::Warn) {
        return Overall::Degraded;
    }
    if findings.iter().any(|f| f.verdict == Check::CannotTell) {
        return Overall::CannotTell;
    }
    Overall::Ok
}

/// The exit code for a run that produced a report: `0` nothing failing and
/// nothing unknown, `1` otherwise.
#[must_use]
pub fn exit_code(findings: &[Finding]) -> i32 {
    let remaining = findings
        .iter()
        .any(|f| matches!(f.verdict, Check::Fail | Check::CannotTell));
    i32::from(remaining)
}

// ─── The chain's reports, as checks ──────────────────────────────────────────

/// What the harness mapping needs to know about the host to pick a fix.
#[derive(Debug, Clone)]
pub struct FixContext {
    /// The home under inspection.
    pub home: PathBuf,
    /// For printed `launchctl` commands.
    pub uid: u32,
    /// `~/Library/LaunchAgents/com.ferrosa.memory.plist`, when it exists: the
    /// memory server is then a launchd job `--fix` can restart.
    pub memory_plist: Option<PathBuf>,
    /// The services package's skill bundle, when it exists.
    pub skills_source: Option<PathBuf>,
}

/// One finding per harness per link.
#[must_use]
pub fn harness_findings(plan: &Plan, reports: &[Report], context: &FixContext) -> Vec<Finding> {
    let mut out = Vec::new();
    for report in reports {
        let agent = plan.agents.iter().find(|agent| agent.id == report.id);
        for link in &report.links {
            let verdict = Check::from(link.verdict);
            let fix = (verdict == Check::Fail)
                .then(|| harness_fix(link.link, &report.id, agent, context));
            out.push(Finding {
                id: format!("harness.{}.{}", report.id, link.link.label()),
                link: link.link,
                verdict,
                summary: format!(
                    "{}: {} {}",
                    report.display,
                    link.link.label(),
                    verdict.label()
                ),
                detail: link.detail.clone(),
                fix,
                applied: None,
            });
        }
    }
    out
}

/// The fix for a broken harness link: today's printed remedy, as a fix object.
fn harness_fix(link: Link, harness: &str, agent: Option<&Agent>, context: &FixContext) -> Fix {
    let setup = || {
        Fix::runnable(
            Safety::Consent,
            format!("Rewrite {harness}'s memory configuration with `fmem harness setup`"),
            vec![Step::HarnessSetup {
                harness: harness.to_owned(),
                home: context.home.clone(),
            }],
            context.uid,
        )
    };
    match link {
        Link::Config | Link::Hooks => setup(),
        Link::Paths => Fix::manual(
            "Reinstall the Ferrosa memory binary, then run `fmem harness setup` for this harness",
        ),
        Link::Skills => skills_fix(harness, agent, context),
        Link::Versions => Fix::manual(
            "Upgrade the older of the memory server and the installed build so both agree",
        ),
        Link::Server => memory_fix(context, false, "Start the memory server"),
        Link::Process => memory_fix(
            context,
            true,
            "Restart the memory server so it runs the new build",
        ),
        Link::Host => Fix::manual("See the host finding"),
    }
}

/// Restart (or start) the memory daemon, when it is a launchd job here.
fn memory_fix(context: &FixContext, restart: bool, describe: &str) -> Fix {
    if context.memory_plist.is_none() {
        return Fix::manual(format!(
            "{describe}: it is not a Ferrosa launch agent on this machine, so restart it however it was started"
        ));
    }
    Fix::runnable(
        Safety::Safe,
        describe,
        vec![Step::Kickstart {
            label: MEMORY_LABEL.to_owned(),
            restart,
        }],
        context.uid,
    )
}

/// Install the missing skills from the services package's bundle.
fn skills_fix(harness: &str, agent: Option<&Agent>, context: &FixContext) -> Fix {
    let dir = agent.and_then(|agent| super::skills_dir(agent, &context.home));
    match (dir, &context.skills_source) {
        (Some(dir), Some(source)) => Fix::runnable(
            Safety::Safe,
            format!("Install the missing Ferrosa skills for {harness}"),
            vec![Step::InstallSkills {
                source: source.clone(),
                dir,
            }],
            context.uid,
        ),
        (Some(dir), None) => Fix::manual(format!(
            "Install the Ferrosa skills into {}: this machine has no services-package skill \
             bundle to copy from, so run `docs/install-memory.sh --skills-dir {}` from a \
             ferrosa-memory checkout",
            dir.display(),
            dir.display()
        )),
        (None, _) => Fix::manual(format!(
            "Install the Ferrosa skills for {harness}: the plan names no skills directory"
        )),
    }
}

// ─── Running the fixes ───────────────────────────────────────────────────────

/// The steps this run attempted, with their outcomes, so a step shared by two
/// findings runs once.
#[derive(Debug, Default)]
pub struct Attempts {
    done: Vec<(Step, Result<String, String>)>,
}

impl Attempts {
    /// Run every eligible failing finding's steps through `apply`, once each.
    ///
    /// Returns, per finding id, what its steps did.
    pub fn run(
        &mut self,
        findings: &[Finding],
        mode: FixMode,
        mut apply: impl FnMut(&Step) -> Result<String, String>,
    ) -> Vec<(String, Result<String, String>)> {
        let mut per_finding = Vec::new();
        for finding in findings {
            let Some(fix) = finding.fix.as_ref() else {
                continue;
            };
            if finding.verdict != Check::Fail || !mode.allows(fix.safety) || fix.steps.is_empty() {
                continue;
            }
            per_finding.push((finding.id.clone(), self.run_steps(&fix.steps, &mut apply)));
        }
        per_finding
    }

    /// Run steps in order, stopping at the first that fails.
    fn run_steps(
        &mut self,
        steps: &[Step],
        apply: &mut impl FnMut(&Step) -> Result<String, String>,
    ) -> Result<String, String> {
        let mut said = Vec::new();
        for step in steps {
            let outcome = match self.done.iter().find(|(done, _)| done == step) {
                Some((_, outcome)) => outcome.clone(),
                None => {
                    let outcome = apply(step);
                    self.done.push((step.clone(), outcome.clone()));
                    outcome
                }
            };
            // The first failing step stops the fix: later steps assume it ran.
            said.push(outcome?);
        }
        Ok(said.join("; "))
    }
}

/// Attach what was attempted to the re-probed findings.
///
/// A step that succeeded but left its finding failing is NOT a success: the
/// re-probe's own detail is what the operator needs to see.
pub fn attach_applied(after: &mut [Finding], attempted: Vec<(String, Result<String, String>)>) {
    for (id, outcome) in attempted {
        let Some(finding) = after.iter_mut().find(|f| f.id == id) else {
            continue;
        };
        finding.applied = Some(match outcome {
            Err(error) => Applied {
                ok: false,
                detail: error,
            },
            Ok(text) if finding.verdict == Check::Fail => Applied {
                ok: false,
                detail: format!(
                    "{text}; but the re-probe still finds it failing: {}",
                    finding.detail
                ),
            },
            Ok(text) => Applied {
                ok: true,
                detail: text,
            },
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(id: &str, verdict: Check, fix: Option<Fix>) -> Finding {
        Finding::host(id, verdict, "s", "d", fix)
    }

    fn kickstart() -> Fix {
        Fix::runnable(
            Safety::Safe,
            "Restart",
            vec![Step::Kickstart {
                label: MEMORY_LABEL.to_owned(),
                restart: true,
            }],
            501,
        )
    }

    #[test]
    fn the_overall_verdict_is_broken_on_any_failure_and_degraded_on_a_warning() {
        let failing = finding("harness.x.skills", Check::Fail, None);
        let unknown = finding("host.streamer.screen_recording", Check::CannotTell, None);
        let warn = finding("host.streamer.screen_recording", Check::Warn, None);
        assert_eq!(overall(std::slice::from_ref(&failing)), Overall::Broken);
        assert_eq!(overall(&[warn.clone(), unknown.clone()]), Overall::Degraded);
        assert_eq!(overall(&[warn, failing]), Overall::Broken);
        assert_eq!(overall(std::slice::from_ref(&unknown)), Overall::CannotTell);
        assert_eq!(overall(&[]), Overall::Ok);
    }

    #[test]
    fn unknown_is_never_exit_0_and_warn_is() {
        assert_eq!(exit_code(&[finding("a", Check::Ok, None)]), 0);
        assert_eq!(exit_code(&[finding("a", Check::Warn, None)]), 0);
        assert_eq!(exit_code(&[finding("a", Check::CannotTell, None)]), 1);
        assert_eq!(exit_code(&[finding("a", Check::Fail, None)]), 1);
    }

    #[test]
    fn a_shared_step_runs_once_and_consent_waits_for_all() {
        let consent = Fix::runnable(
            Safety::Consent,
            "Setup",
            vec![Step::HarnessSetup {
                harness: "claude-code".to_owned(),
                home: PathBuf::from("/h"),
            }],
            501,
        );
        let findings = vec![
            finding("host.memory.not_serving", Check::Fail, Some(kickstart())),
            finding("harness.x.process", Check::Fail, Some(kickstart())),
            finding("harness.x.config", Check::Fail, Some(consent)),
            finding("host.ok", Check::Ok, Some(kickstart())),
        ];
        let mut ran = Vec::new();
        let attempted = Attempts::default().run(&findings, FixMode::Safe, |step| {
            ran.push(step.clone());
            Ok("done".to_owned())
        });
        assert_eq!(ran.len(), 1, "one restart for two findings: {ran:?}");
        assert_eq!(attempted.len(), 2, "both findings report it");
        assert!(
            attempted.iter().all(|(id, _)| id != "harness.x.config"),
            "consent waits for --fix all"
        );
    }

    #[test]
    fn a_step_that_ran_but_left_the_finding_failing_is_not_ok() {
        let mut after = vec![finding(
            "host.memory.not_serving",
            Check::Fail,
            Some(kickstart()),
        )];
        after[0].detail = "still refused".to_owned();
        attach_applied(
            &mut after,
            vec![(
                "host.memory.not_serving".to_owned(),
                Ok("kickstarted".to_owned()),
            )],
        );
        let applied = after[0].applied.as_ref().expect("applied");
        assert!(!applied.ok);
        assert!(
            applied.detail.contains("still refused"),
            "{}",
            applied.detail
        );
    }

    #[test]
    fn the_printed_command_names_the_real_launchctl_target() {
        let fix = kickstart();
        assert_eq!(
            fix.command.as_deref(),
            Some("launchctl kickstart -k gui/501/com.ferrosa.memory")
        );
        let manual = Fix::manual("Open System Settings");
        assert!(manual.command.is_none());
        let json = serde_json::to_value(&manual).expect("serializes");
        assert!(json["command"].is_null(), "{json}");
        assert!(
            json.get("steps").is_none(),
            "steps are not part of the contract"
        );
    }
}
