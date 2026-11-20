//! `fmem doctor` as a COMMAND: the exit code, the machine format, the filters.
//!
//! The per-fault fixtures live beside the diagnosis in `src/doctor.rs`, where they
//! can pin the host facts. What is checked here is what a script sees: an exit
//! code that distinguishes broken from unknown, a JSON body with one row per
//! link, `--harness` forwarded to the coordinator that owns detection, and that
//! running the doctor changes nothing on disk.
//!
//! Correctness: Correct when the command reports contract schema 1, and its exit
//! code is 0 nothing fails or is unknown / 1 a fail or cannot-tell remains / 2
//! the doctor could not run, inside the menu bar's 25 s probe deadline.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

/// The binary under test, run from a directory with no checkout around it.
///
/// `fmem harness setup` -- which `--fix all` runs -- looks for
/// `scripts/install-agent-hooks.py` beside its own binary and two directories
/// above it. From `target/debug/fmem` that is the real repository, so the real
/// installer ran against the test's home, wrote a hook env naming a server that
/// is not there, and the verdicts depended on where cargo put the target
/// directory. A hard link under `CARGO_TARGET_TMPDIR` is the same binary with
/// no installer in reach. It is a link, not a copy: copying a test binary races
/// with a parallel fork that inherits the write descriptor (ETXTBSY).
fn fmem() -> Command {
    static ISOLATED: std::sync::OnceLock<(tempfile::TempDir, PathBuf)> = std::sync::OnceLock::new();
    let (_, bin) = ISOLATED.get_or_init(|| {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .expect("a directory for the isolated binary");
        let bin = dir.path().join("fmem");
        std::fs::hard_link(env!("CARGO_BIN_EXE_fmem"), &bin)
            .expect("hard-link fmem beside no checkout");
        let above = dir
            .path()
            .join("..")
            .join("..")
            .join("scripts/install-agent-hooks.py");
        assert!(
            !above.exists() && !dir.path().join("scripts/install-agent-hooks.py").exists(),
            "the isolated fmem can still reach a hook installer"
        );
        // A new link can be assessed again on its first exec (warm_up says why);
        // pay that here so the timed runs below measure fmem, not the queue.
        let status = Command::new(&bin)
            .arg("--version")
            .output()
            .expect("warm up the isolated fmem")
            .status;
        assert!(status.success(), "fmem --version failed: {status}");
        (dir, bin)
    });
    Command::new(bin)
}

/// A home with one harness whose config file holds no entry.
struct Home {
    dir: tempfile::TempDir,
    /// Where the stand-in coordinator lives, outside the home under inspection.
    tools: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("a temporary home");
        std::fs::write(dir.path().join(".claude.json"), r#"{"mcpServers":{}}"#)
            .expect("a config with no entry");
        Self {
            dir,
            tools: tempfile::tempdir().expect("a temporary tools dir"),
        }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    /// Install a stand-in coordinator that prints `plan` and records its argv.
    ///
    /// Detection belongs to the real `ferrosa-coordinator`; this checks that the
    /// doctor asks it the right question and reads the answer it gives.
    fn coordinator(&self, plan: &Value) -> PathBuf {
        let bin = self.tools.path().join("bin");
        std::fs::create_dir_all(&bin).expect("bin");
        let plan_path = self.tools.path().join("plan.json");
        std::fs::write(&plan_path, plan.to_string()).expect("plan");
        let script = bin.join("ferrosa-coordinator");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n{WARM_UP_LINE}\nprintf '%s\\n' \"$@\" > '{}'\ncat '{}'\n",
                self.tools.path().join("argv.txt").display(),
                plan_path.display()
            ),
        )
        .expect("script");
        make_executable(&script);
        warm_up(&script);
        bin
    }

    /// A stand-in coordinator that never answers within `seconds`.
    fn hung_coordinator(&self, seconds: u32) -> PathBuf {
        let bin = self.tools.path().join("bin");
        std::fs::create_dir_all(&bin).expect("bin");
        let script = bin.join("ferrosa-coordinator");
        std::fs::write(
            &script,
            format!("#!/bin/sh\n{WARM_UP_LINE}\nexec sleep {seconds}\n"),
        )
        .expect("script");
        make_executable(&script);
        warm_up(&script);
        bin
    }

    /// An empty stand-in for `/`, outside the home.
    fn system_root(&self) -> PathBuf {
        let root = self.tools.path().join("system");
        std::fs::create_dir_all(&root).expect("system root");
        root
    }

    fn argv(&self) -> String {
        std::fs::read_to_string(self.tools.path().join("argv.txt")).unwrap_or_default()
    }
}

/// The stand-in's first line: `--warm-up` runs nothing and exits 0.
const WARM_UP_LINE: &str = "[ \"$1\" = --warm-up ] && exit 0";

/// Run a stand-in once before the doctor is timed against it.
///
/// macOS assesses an executable file the first time anything execs it, and the
/// assessments are served one at a time for the whole machine. Measured
/// 2026-11-19 with no other test running: one fresh script 0.1 s; twelve at once
/// (one per test here) a 1.2 s median; with 48 processes elsewhere making fresh
/// executables, as a machine full of cargo builds does, 6-12 s for one. Every
/// stand-in here is a new file, so the doctor's 8 s plan deadline was measuring
/// that queue, not the coordinator, and six tests failed with "did not answer
/// within 8 s" for a script that answers in 30 ms. Once assessed, a file execs
/// in milliseconds, so paying the cost here, untimed, leaves the deadline to
/// measure only what the stand-in does.
fn warm_up(script: &Path) {
    let status = Command::new(script)
        .arg("--warm-up")
        .status()
        .unwrap_or_else(|e| panic!("warm up {}: {e}", script.display()));
    assert!(
        status.success(),
        "warm-up of {} failed: {status}",
        script.display()
    );
}

fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let mut permissions = std::fs::metadata(path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).expect("chmod");
}

/// A plan for one harness whose memory entry the coordinator says is missing.
fn plan_without_entry() -> Value {
    serde_json::json!({
        "agents": [{
            "id": "claude-code",
            "display_name": "Claude Code",
            "services": {
                "ferrosa_memory": { "current": "off", "path": "~/.claude.json" },
                "hooks": { "current": "off", "path": "~/.claude/settings.json" },
                "skills": { "current": "off", "path": "~/.claude/skills" },
            },
        }]
    })
}

/// Run the doctor against this home, with the coordinator on PATH.
///
/// `--system-root` points `/Library` at an empty directory, so the host link
/// finds no services package and probes no real launchd from a test.
fn run(home: &Home, bin: &Path, args: &[&str]) -> std::process::Output {
    fmem()
        .args(["doctor", "--home"])
        .arg(home.root())
        .arg("--system-root")
        .arg(home.system_root())
        .args(args)
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin.display()),
        )
        .output()
        .expect("run fmem doctor")
}

#[test]
fn a_harness_with_no_entry_exits_1_and_names_the_config_link() {
    let home = Home::new();
    let bin = home.coordinator(&plan_without_entry());

    let output = run(&home, &bin, &[]);

    assert_eq!(output.status.code(), Some(1), "one broken link is exit 1");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("Claude Code (claude-code): BROKEN"), "{text}");
    assert!(text.contains("config"), "{text}");
    assert!(text.contains("no `ferrosa-memory` entry"), "{text}");
    assert!(
        text.contains("fmem harness setup --harness claude-code"),
        "the report must say how to fix it: {text}"
    );
    // The links after the break are present as unknown, one line each.
    assert_eq!(text.matches("not reached").count(), 5, "{text}");
}

#[test]
fn the_json_format_carries_every_link_with_its_verdict() {
    let home = Home::new();
    let bin = home.coordinator(&plan_without_entry());

    let output = run(&home, &bin, &["--format", "json"]);

    assert_eq!(output.status.code(), Some(1));
    let body: Value = serde_json::from_slice(&output.stdout).expect("the JSON format parses");
    assert_eq!(body["verdict"], "broken");
    let links = body["harnesses"][0]["links"]
        .as_array()
        .expect("one row per link");
    assert_eq!(links.len(), 7, "the whole chain is reported: {body}");
    assert_eq!(links[1]["link"], "config");
    assert_eq!(links[1]["verdict"], "broken");
    assert_eq!(
        links[2]["verdict"], "cannot-tell",
        "not reached is not broken"
    );
}

/// The desktop-onboarding contract (ferrosa-suite `specs/desktop-onboarding`):
/// schema 1, one finding per check with a stable dotted id, and a `fix` that
/// names its safety class. A missing entry is repaired by `fmem harness setup`,
/// which rewrites the harness's own config, so it is `consent`.
#[test]
fn the_json_format_is_contract_schema_1_with_a_consent_fix_for_a_missing_entry() {
    let home = Home::new();
    let bin = home.coordinator(&plan_without_entry());

    let output = run(&home, &bin, &["--format", "json"]);

    assert_eq!(output.status.code(), Some(1), "a failing finding is exit 1");
    let body: Value = serde_json::from_slice(&output.stdout).expect("the JSON format parses");
    assert_eq!(body["schema"], 1, "{body}");
    let findings = body["findings"].as_array().expect("findings");
    let config = findings
        .iter()
        .find(|f| f["id"] == "harness.claude-code.config")
        .unwrap_or_else(|| panic!("the config check is reported: {body}"));
    assert_eq!(config["link"], "config");
    assert_eq!(config["verdict"], "fail");
    assert!(config["summary"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(config["fix"]["safety"], "consent", "{config}");
    assert!(
        config["fix"]["command"]
            .as_str()
            .is_some_and(|c| c.contains("fmem harness setup --harness claude-code")),
        "{config}"
    );
    assert!(
        config.get("applied").is_none(),
        "nothing is applied without --fix: {config}"
    );
    // Not reached is not failed.
    let paths = findings
        .iter()
        .find(|f| f["id"] == "harness.claude-code.paths")
        .expect("the paths check is reported");
    assert_eq!(paths["verdict"], "cannot-tell");
    assert!(paths["fix"].is_null(), "{paths}");
}

#[test]
fn a_harness_flag_is_forwarded_to_the_coordinator_that_owns_detection() {
    let home = Home::new();
    let bin = home.coordinator(&plan_without_entry());

    let _ = run(
        &home,
        &bin,
        &["--harness", "claude-code", "--harness", "codex"],
    );

    let argv = home.argv();
    assert!(argv.contains("harness"), "{argv}");
    assert!(argv.contains("plan"), "{argv}");
    assert!(argv.contains("claude-code"), "{argv}");
    assert!(argv.contains("codex"), "{argv}");
    assert!(
        argv.contains(&home.root().display().to_string()),
        "the home is passed explicitly so both tools read one tree: {argv}"
    );
}

/// Unknown is not broken (the verdict says `cannot-tell`), and it is not an
/// all-clear either. Under the contract exit 2 means the doctor could not run
/// -- the menu bar reads it as "no report" -- so an unknown run is exit 1.
#[test]
fn a_missing_coordinator_is_cannot_tell_not_broken() {
    let home = Home::new();
    let empty = home.root().join("empty-bin");
    std::fs::create_dir_all(&empty).expect("empty bin");

    let output = fmem()
        .args(["doctor", "--home"])
        .arg(home.root())
        .arg("--system-root")
        .arg(home.system_root())
        .args(["--format", "json"])
        // System directories may contain a real coordinator on CI or an installed
        // host. This fixture requires absence, and needs no external commands.
        .env("PATH", &empty)
        .output()
        .expect("run fmem doctor");

    assert_eq!(
        output.status.code(),
        Some(1),
        "unknown is never exit 0, and 2 is for a doctor that could not run: {output:?}"
    );
    let body: Value = serde_json::from_slice(&output.stdout).expect("the JSON format parses");
    assert_eq!(
        body["verdict"], "cannot-tell",
        "unknown is not broken: {body}"
    );
    let plan = body["findings"]
        .as_array()
        .and_then(|f| f.iter().find(|f| f["id"] == "harness.plan"))
        .unwrap_or_else(|| panic!("the unreadable plan is a finding: {body}"));
    assert_eq!(plan["verdict"], "cannot-tell");
    assert!(
        body["note"]
            .as_str()
            .is_some_and(|note| note.contains("ferrosa-coordinator")),
        "the note must name what could not be read: {body}"
    );
}

/// The menu bar stops a probe at 25 s and then has no report to show. A
/// coordinator that hangs must cost a bounded wait and come back as an
/// unknown plan, with every other check still reported.
#[test]
fn a_coordinator_that_hangs_is_cannot_tell_inside_the_transport_deadline() {
    let home = Home::new();
    let bin = home.hung_coordinator(30);

    let started = std::time::Instant::now();
    let output = run(&home, &bin, &["--format", "json"]);
    let took = started.elapsed();

    assert!(
        took < std::time::Duration::from_secs(15),
        "the menu bar stops fmem at 25 s; this probe took {took:?}"
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let body: Value = serde_json::from_slice(&output.stdout).expect("the JSON format parses");
    let plan = body["findings"]
        .as_array()
        .and_then(|f| f.iter().find(|f| f["id"] == "harness.plan"))
        .unwrap_or_else(|| panic!("the unanswered plan is a finding: {body}"));
    assert_eq!(plan["verdict"], "cannot-tell");
    assert!(
        plan["detail"]
            .as_str()
            .is_some_and(|d| d.contains("did not answer within")),
        "{plan}"
    );
}

/// Exit 2 is the doctor itself not running, never 0 and never a diagnosis.
#[test]
fn a_home_that_does_not_exist_is_exit_2() {
    let home = Home::new();
    let missing = home.root().join("no-such-home");

    let output = fmem()
        .args(["doctor", "--format", "json", "--home"])
        .arg(&missing)
        // No coordinator reachable: the refusal must come before any planning.
        .env("PATH", home.root())
        .output()
        .expect("run fmem doctor");

    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no-such-home"),
        "the reason names the home: {output:?}"
    );
}

#[test]
fn an_unknown_fix_mode_is_exit_2() {
    let home = Home::new();
    let bin = home.coordinator(&plan_without_entry());

    let output = run(&home, &bin, &["--format", "json", "--fix", "everything"]);

    assert_eq!(output.status.code(), Some(2), "{output:?}");
}

/// Every host check is in the body even where none can be probed: a shell keys
/// on the id, and an absent services package is unknown, never ok.
#[test]
fn every_host_check_is_reported_and_none_reads_ok_without_the_services_package() {
    let home = Home::new();
    let bin = home.coordinator(&plan_without_entry());

    let output = run(&home, &bin, &["--format", "json"]);

    let body: Value = serde_json::from_slice(&output.stdout).expect("the JSON format parses");
    let host: Vec<&Value> = body["findings"]
        .as_array()
        .expect("findings")
        .iter()
        .filter(|f| f["link"] == "host")
        .collect();
    let ids: Vec<&str> = host.iter().filter_map(|f| f["id"].as_str()).collect();
    for id in [
        "host.agents.not_loaded",
        "host.menubar.not_running",
        "host.memory.not_serving",
        "host.listener.not_running",
        "host.listener.stale_binary",
        "host.listener.local_network_denied",
        "host.enrollment.memory_unregistered",
        "host.enrollment.revoked_leftover",
        "host.streamer.screen_recording",
    ] {
        assert!(ids.contains(&id), "{id} is missing: {body}");
    }
    for finding in host {
        assert_eq!(finding["verdict"], "cannot-tell", "{finding}");
    }
}

/// `--fix all` runs the consent fix: `fmem harness setup`. The stand-in
/// coordinator cannot make setup succeed, so the fix is reported as attempted
/// and failed, with the finding still failing -- never as fixed.
#[test]
fn fix_all_attempts_the_consent_fix_and_reports_it_honestly() {
    let home = Home::new();
    let bin = home.coordinator(&plan_without_entry());

    let output = run(&home, &bin, &["--format", "json", "--fix", "all"]);

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let body: Value = serde_json::from_slice(&output.stdout).expect("the JSON format parses");
    let config = body["findings"]
        .as_array()
        .and_then(|f| f.iter().find(|f| f["id"] == "harness.claude-code.config"))
        .unwrap_or_else(|| panic!("config check: {body}"));
    assert_eq!(config["verdict"], "fail", "{config}");
    assert_eq!(config["applied"]["ok"], false, "{config}");
    assert!(
        config["applied"]["detail"]
            .as_str()
            .is_some_and(|d| !d.is_empty()),
        "{config}"
    );
}

#[test]
fn fix_safe_leaves_a_consent_fix_alone() {
    let home = Home::new();
    let bin = home.coordinator(&plan_without_entry());
    let before = snapshot(home.root());

    let output = run(&home, &bin, &["--format", "json", "--fix", "safe"]);

    let body: Value = serde_json::from_slice(&output.stdout).expect("the JSON format parses");
    let config = body["findings"]
        .as_array()
        .and_then(|f| f.iter().find(|f| f["id"] == "harness.claude-code.config"))
        .unwrap_or_else(|| panic!("config check: {body}"));
    assert!(config.get("applied").is_none(), "{config}");
    assert_eq!(
        before,
        snapshot(home.root()),
        "nothing safe to do, nothing written"
    );
}

#[test]
fn nothing_in_the_home_is_written_by_a_diagnosis() {
    let home = Home::new();
    let bin = home.coordinator(&plan_without_entry());
    let before = snapshot(home.root());

    let _ = run(&home, &bin, &["--format", "json"]);

    assert_eq!(
        before,
        snapshot(home.root()),
        "the doctor must be read-only: no file created, rewritten or re-dated"
    );
}

/// Every path under `root` with its length and modification time.
fn snapshot(root: &Path) -> Vec<(PathBuf, u64, Option<std::time::SystemTime>)> {
    let mut entries = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            let path = entry.path();
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                stack.push(path);
                continue;
            }
            entries.push((path, metadata.len(), metadata.modified().ok()));
        }
    }
    entries.sort();
    entries
}
