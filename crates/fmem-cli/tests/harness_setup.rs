//! `fmem harness setup` walks a machine's harnesses to a working memory setup.
//!
//! What this pins: the walkthrough SHOWS what it would write before it writes
//! anything and writes nothing at all until it is confirmed; `--yes` performs
//! the configuration by running the two tools that own it — `ferrosa-coordinator
//! harness plan|apply` for the MCP servers and `install-agent-hooks.py` for the
//! hooks — and then re-reads the harness configuration to say whether it worked;
//! a missing coordinator is named rather than panicked on; and a second run says
//! "already configured" instead of writing again.
//!
//! Every run is hermetic: a temporary `HOME`/`FERROSA_HOME`, and a stand-in
//! coordinator on a temporary `PATH`. Nothing here reaches the network and
//! nothing touches the operator's own harness configuration.
//!
//! Correctness: Correct when the only writes a run can make are the delegated
//! ones, and the printed verdict comes from re-reading disk, not from having
//! run a command.
//! Last revised: 2026-10-19
//! Last changed: Created.

mod support;

use std::path::{Path, PathBuf};
use std::process::Output;

use support::{fmem_with_env, ok, refused, stdout};
use tempfile::TempDir;

/// A stand-in for `ferrosa-coordinator harness plan|apply`.
///
/// Records every invocation, and derives its answer from marker files the same
/// way the real one derives it from disk: the MCP servers are only reported `on`
/// after an `apply`, and the hooks only after the hook installer has run. That
/// is what makes the verification step in these tests a real read of state
/// rather than a reprint of the previous answer.
const FAKE_COORDINATOR: &str = r#"#!/usr/bin/env python3
"""A stand-in for `ferrosa-coordinator harness plan|apply`."""
import json
import os
import sys

state = os.environ["FAKE_COORDINATOR_STATE"]

def seen(name):
    return os.path.exists(os.path.join(state, name))

def touch(name):
    with open(os.path.join(state, name), "w") as handle:
        handle.write("")

with open(os.path.join(state, "coordinator.log"), "a") as log:
    log.write(" ".join(sys.argv[1:]) + "\n")

args = sys.argv[1:]
if args[:1] != ["harness"] or len(args) < 2 or args[1] not in ("plan", "apply"):
    sys.stderr.write("fake coordinator: unexpected argv %r\n" % (args,))
    sys.exit(64)
verb = args[1]

if verb == "apply":
    touch("applied")
    print("harness apply plan-1: applied")
    sys.exit(0)

requested = [args[i + 1] for i, a in enumerate(args) if a == "--harness"]
ids = requested or ["claude-code"]
servers = "on" if seen("applied") else "off"
hooks = "on" if seen("hooks") else "off"
skills = os.environ.get("FAKE_SKILLS", "on")

def service(current, path):
    return {
        "current": current,
        "planned": current,
        "status": "unchanged",
        "reason_code": "already_current" if current == "on" else "not_configured",
        "path": path,
    }

agents = []
for harness in ids:
    agents.append({
        "id": harness,
        "display_name": "Claude Code" if harness == "claude-code" else harness,
        "detection": {"state": "installed"},
        "status": "will_change" if servers == "off" else "unchanged",
        "reason_code": "missing_servers" if servers == "off" else "already_current",
        "reason": "the ferrosa-memory and forge MCP servers are absent"
        if servers == "off"
        else "everything wanted is already there",
        "services": {
            "ferrosa_memory": service(servers, "~/.claude.json"),
            "forge": service(servers, "~/.claude.json"),
            "hooks": service(hooks, "~/.claude/settings.json"),
            "skills": service(skills, "~/.claude/skills"),
        },
        "files": [{
            "path": "~/.claude.json",
            "role": "mcp",
            "services": ["ferrosa_memory", "forge"],
            "format": "json",
            "action": "create" if servers == "off" else "none",
            "status": "will_create" if servers == "off" else "unchanged",
            "reason_code": "missing_servers" if servers == "off" else "already_current",
            "reason": "the servers are absent" if servers == "off" else "already there",
            "base_revision": "absent" if servers == "off" else "sha256:00",
        }],
    })

plan = {
    "contract": "ferrosa.harness-plan/1",
    "schema_version": 1,
    "kind": "harness_plan",
    "plan_id": "plan-1",
    "created_at": "2026-10-19T00:00:00Z",
    "expires_at": "2026-10-19T00:10:00Z",
    "revision": "sha256:abc",
    "target": {"os_user": "test", "home": "~", "engine_version": "test"},
    "endpoint": {"kind": "local_memory", "credential_mode": "stdio_local"},
    "desired": {},
    "agents": agents,
    "summary": {
        "will_change": 1 if servers == "off" else 0,
        "will_create": 1 if servers == "off" else 0,
        "unchanged": 0 if servers == "off" else 1,
        "blocked": 0,
    },
    "audit": {"requested_by_device": "test", "capabilities": []},
}
print(json.dumps(plan))
"#;

/// A stand-in for `scripts/install-agent-hooks.py`: records its arguments and
/// leaves the marker the fake coordinator reads as "hooks are registered".
const FAKE_HOOK_INSTALLER: &str = r#"#!/usr/bin/env python3
"""A stand-in for `scripts/install-agent-hooks.py`."""
import os
import sys

state = os.environ["FAKE_COORDINATOR_STATE"]
with open(os.path.join(state, "installer.log"), "a") as log:
    log.write(" ".join(sys.argv[1:]) + "\n")
with open(os.path.join(state, "hooks"), "w") as marker:
    marker.write("")
print("[install-agent-hooks] fake: hooks registered")
"#;

struct Fixture {
    home: TempDir,
    state: TempDir,
    bin: TempDir,
    installer: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = TempDir::new().expect("home");
        let state = TempDir::new().expect("state");
        let bin = TempDir::new().expect("bin");
        let installer = bin.path().join("install-agent-hooks.py");
        write_executable(&bin.path().join("ferrosa-coordinator"), FAKE_COORDINATOR);
        write_executable(&installer, FAKE_HOOK_INSTALLER);
        Self {
            home,
            state,
            bin,
            installer,
        }
    }

    /// `PATH` with the stand-in coordinator first, so a real one installed on
    /// this machine cannot answer for it.
    fn path(&self) -> String {
        join_paths(self.bin.path())
    }

    fn env(&self) -> Vec<(&str, String)> {
        vec![
            ("FAKE_COORDINATOR_STATE", display(self.state.path())),
            ("PATH", self.path()),
        ]
    }

    fn run(&self, args: &[&str]) -> Output {
        // Bound first: the borrowed view below outlives this statement, and an
        // inline `self.env().iter()` would drop the values it points at.
        let env = self.env();
        let owned: Vec<(&str, &str)> = env
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        fmem_with_env(&self.home, args, &owned)
    }

    fn log(&self, name: &str) -> String {
        std::fs::read_to_string(self.state.path().join(name)).unwrap_or_default()
    }

    fn exists(&self, name: &str) -> bool {
        self.state.path().join(name).exists()
    }
}

fn display(path: &Path) -> String {
    assert!(path.is_absolute(), "fixture paths must be absolute");
    path.to_string_lossy().to_string()
}

fn write_executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(path, body).expect("write fixture");
    let mut mode = std::fs::metadata(path)
        .expect("fixture metadata")
        .permissions();
    mode.set_mode(0o755);
    std::fs::set_permissions(path, mode).expect("chmod fixture");
}

fn join_paths(first: &Path) -> String {
    let mut entries = vec![first.to_path_buf()];
    if let Some(inherited) = std::env::var_os("PATH") {
        entries.extend(std::env::split_paths(&inherited));
    }
    std::env::join_paths(entries)
        .expect("PATH is joinable")
        .to_string_lossy()
        .to_string()
}

/// Only the part of the run that re-read the configuration, so a verdict cannot be
/// satisfied by the preview printed before anything was written.
fn verification(printed: &str) -> &str {
    printed
        .split_once("Verification")
        .map(|(_, tail)| tail)
        .unwrap_or_else(|| panic!("no verification section in:\n{printed}"))
}

/// The line that names `service`, so an assertion reads the per-harness verdict
/// rather than merely finding the word somewhere on the screen.
fn line_naming<'a>(printed: &'a str, service: &str) -> &'a str {
    printed
        .lines()
        .find(|line| line.trim_start().starts_with(service))
        .unwrap_or_else(|| panic!("no {service} line in:\n{printed}"))
}

#[test]
fn a_harness_with_no_config_is_previewed_and_writes_nothing_until_confirmed() {
    let fixture = Fixture::new();

    let output = fixture.run(&["harness", "setup"]);
    let printed = stdout(&output);

    // What would be configured, for each of the four services, named the way an
    // operator knows them.
    assert!(printed.contains("Claude Code"), "{printed}");
    for service in ["ferrosa-memory", "forge", "skills", "hooks"] {
        let line = line_naming(&printed, service);
        assert!(
            line.contains("will be added")
                || line.contains("will be registered")
                || line.contains("configured"),
            "{service} line says nothing about what will happen: {line}"
        );
    }
    assert!(
        printed.contains("Nothing has been written"),
        "the preview must say no write has happened yet:\n{printed}"
    );

    // Refused, because a run that cannot ask must not read EOF as consent.
    let problem = refused(&output);
    assert!(problem.contains("--yes"), "{problem}");
    assert!(problem.contains("nothing was written"), "{problem}");

    // Nothing was written, anywhere: no apply, no hooks, no installer run.
    assert!(!fixture.exists("applied"), "apply ran before confirmation");
    assert!(
        !fixture.exists("hooks"),
        "hooks were registered before confirmation"
    );
    assert!(
        !fixture.exists("installer.log"),
        "the hook installer ran before confirmation"
    );
    let asked = fixture.log("coordinator.log");
    assert_eq!(
        asked.lines().count(),
        1,
        "expected one read-only plan:\n{asked}"
    );
    assert!(asked.starts_with("harness plan"), "{asked}");
}

#[test]
fn yes_on_a_temp_home_configures_every_service_and_says_so() {
    let fixture = Fixture::new();
    let home = display(fixture.home.path());
    let installer = display(&fixture.installer);

    let output = fixture.run(&[
        "harness",
        "setup",
        "--yes",
        "--harness",
        "claude-code",
        "--home",
        &home,
        "--hooks-installer",
        &installer,
    ]);
    let printed = ok(&output);

    // The two owners were each asked, and each was asked in its own vocabulary:
    // the coordinator by harness id, the hook installer by its own name for the
    // same harness, both pointed at the same home.
    let asked = fixture.log("coordinator.log");
    let calls: Vec<&str> = asked.lines().collect();
    assert_eq!(
        calls.len(),
        3,
        "plan, apply, then a verifying plan:\n{asked}"
    );
    assert!(calls[0].starts_with("harness plan"), "{asked}");
    assert!(calls[1].starts_with("harness apply"), "{asked}");
    assert!(
        calls[1].contains("--yes"),
        "apply must not stop to prompt:\n{asked}"
    );
    assert!(calls[1].contains("--harness claude-code"), "{asked}");
    assert!(calls[1].contains(&format!("--home {home}")), "{asked}");
    assert!(calls[2].starts_with("harness plan"), "{asked}");

    let hooks = fixture.log("installer.log");
    assert!(hooks.contains("--harness claude"), "{hooks}");
    assert!(hooks.contains(&format!("--home {home}")), "{hooks}");

    // Verification re-read the state and reported every service, per harness.
    let verdicts = verification(&printed);
    let verdict = verdicts
        .lines()
        .find(|line| line.contains("Claude Code (claude-code)"))
        .unwrap_or_else(|| panic!("no verdict line for the harness:\n{printed}"));
    assert!(verdict.contains(": configured"), "{verdict}");
    for service in ["ferrosa-memory", "forge", "skills", "hooks"] {
        let line = line_naming(verdicts, service);
        assert!(
            line.trim_end().ends_with("configured"),
            "{service} was not reported configured: {line}"
        );
    }
}

#[test]
fn a_missing_coordinator_binary_is_named_and_the_command_exits_non_zero() {
    let fixture = Fixture::new();
    // An empty PATH: no coordinator here, and none in this home's .ferrosa/bin.
    let empty = TempDir::new().expect("empty bin");

    let owned = [
        ("FAKE_COORDINATOR_STATE", display(fixture.state.path())),
        ("PATH", display(empty.path())),
    ];
    let borrowed: Vec<(&str, &str)> = owned
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
    let output = fmem_with_env(&fixture.home, &["harness", "setup", "--yes"], &borrowed);

    let problem = refused(&output);
    assert!(
        problem.contains("ferrosa-coordinator"),
        "the missing binary must be named:\n{problem}"
    );
    assert!(
        problem.contains(".ferrosa/bin") && problem.contains("PATH"),
        "the message must say where it looked:\n{problem}"
    );
    assert!(
        !problem.contains("panicked"),
        "a missing tool is an error, not a panic:\n{problem}"
    );
    assert!(
        !fixture.exists("applied"),
        "nothing should have been applied"
    );
}

#[test]
fn a_second_run_reports_already_configured_without_writing_again() {
    let fixture = Fixture::new();
    let home = display(fixture.home.path());
    let installer = display(&fixture.installer);
    let args = [
        "harness",
        "setup",
        "--yes",
        "--home",
        &home,
        "--hooks-installer",
        &installer,
    ];

    ok(&fixture.run(&args));

    let output = fixture.run(&args);
    let printed = ok(&output);
    assert!(
        printed.contains("Already configured: nothing to write."),
        "a second run must say it has nothing to do:\n{printed}"
    );

    let asked = fixture.log("coordinator.log");
    let applies = asked
        .lines()
        .filter(|line| line.starts_with("harness apply"))
        .count();
    assert_eq!(
        applies, 1,
        "a second apply would rewrite the config:\n{asked}"
    );
    let installs = fixture.log("installer.log").lines().count();
    assert_eq!(installs, 1, "the hook installer ran again:\n{asked}");
}

#[test]
fn an_absent_skill_bundle_is_reported_with_the_command_that_installs_it() {
    let fixture = Fixture::new();
    let owned = {
        let mut env = fixture.env();
        env.push(("FAKE_SKILLS", "off".to_string()));
        env
    };
    let borrowed: Vec<(&str, &str)> = owned
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
    let installer = display(&fixture.installer);

    let output = fmem_with_env(
        &fixture.home,
        &["harness", "setup", "--yes", "--hooks-installer", &installer],
        &borrowed,
    );
    let printed = ok(&output);

    // This command does not install skills; it must say so plainly and name the
    // installer that does, rather than leaving a gap the reader has to notice.
    let line = line_naming(&printed, "skills");
    assert!(
        line.contains("not configured"),
        "an absent skill bundle must not read as configured: {line}"
    );
    assert!(
        line.contains("install-memory.sh"),
        "the skills line must name the command that installs them: {line}"
    );
}
