//! `ferrosa-memory doctor` as a COMMAND: does one paste diagnose the install?
//!
//! Each test stands up a fake `$HOME` with the two config files an install has,
//! runs the binary against it, and reads what an operator would read. Nothing
//! here needs a node, a cluster or a launchd domain: the failure these guard is
//! exactly the one where those things are missing or wrong.
//!
//! Correctness: Correct when the report prints in both formats for a broken
//! install, names the ports it disagrees about, and never carries a credential.

use std::path::{Path, PathBuf};
use std::process::Command;

const TEST_USER: &str = "fmem-doctor-test";

const MEMORY_CONFIG: &str = r#"
[server]
transport = "http"
bind_addr = "127.0.0.1"
http_port = 8765
auth_file = "AUTH_FILE_PLACEHOLDER"

[ferrosa]
contact_points = ["127.0.0.1:19042"]
keyspace = "agent_memory"
username = "ferrosa_user"
password = "correct-horse-battery-staple"

[viz]
enabled = true
port = 8766
"#;

const NODE_CONFIG: &str = r#"
[cql]
bind = "127.0.0.1:9042"
auth_enabled = false

[internode]
bind = "127.0.0.1:17000"

[graph]
enabled = true
bind = "127.0.0.1:7474"
bolt_port = 7687

[sparql]
enabled = true
bind = "127.0.0.1:8080"

[postgres]
bind = "127.0.0.1:5432"
"#;

/// A throwaway `$HOME` with an install layout, or without one.
fn fixture(home: &Path, with_config: bool) {
    let config_dir = home.join(".ferrosa").join("config");
    std::fs::create_dir_all(&config_dir).expect("fixture dirs");
    if !with_config {
        return;
    }
    let auth = config_dir.join("http-auth.toml");
    std::fs::write(&auth, "[[principal]]\nusername = \"u\"\n").expect("auth file");
    std::fs::write(
        config_dir.join("ferrosa-memory.toml"),
        MEMORY_CONFIG.replace("AUTH_FILE_PLACEHOLDER", &auth.display().to_string()),
    )
    .expect("memory config");
    std::fs::write(config_dir.join("ferrosa.toml"), NODE_CONFIG).expect("node config");
}

fn home(name: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("fmem-doctor-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).expect("home");
    home
}

/// Run the doctor against `home`, returning (stdout, exit code).
fn doctor(home: &Path, args: &[&str]) -> (String, i32) {
    let output = Command::new(env!("CARGO_BIN_EXE_ferrosa-memory"))
        .arg("doctor")
        .args(args)
        .env("HOME", home)
        .env("USER", TEST_USER)
        .env_remove("LOGNAME")
        // A developer's own environment must not decide what this test sees.
        .env_remove("FERROSA_MEMORY_CONFIG")
        .env_remove("FERROSA_CONFIG")
        .output()
        .expect("run ferrosa-memory doctor");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        output.status.code().unwrap_or(-1),
    )
}

/// The same, on a host where no OS probe can run.
///
/// `ps` is how discovery finds a system from a command line, so a PATH with no
/// `ps` in it is the only way to reproduce a machine that runs nothing. It also
/// exercises the degradation the report promises: no `ps`, no `lsof`, no `stat`.
fn doctor_without_probes(home: &Path, args: &[&str]) -> (String, i32) {
    let empty = home.join("empty-bin");
    std::fs::create_dir_all(&empty).expect("empty bin");
    let output = Command::new(env!("CARGO_BIN_EXE_ferrosa-memory"))
        .arg("doctor")
        .args(args)
        .env("HOME", home)
        .env("USER", TEST_USER)
        .env_remove("LOGNAME")
        .env("PATH", &empty)
        .env_remove("FERROSA_MEMORY_CONFIG")
        .env_remove("FERROSA_CONFIG")
        .output()
        .expect("run ferrosa-memory doctor");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        output.status.code().unwrap_or(-1),
    )
}

#[test]
fn the_report_names_the_ports_the_two_configs_disagree_about() {
    // The customer's afternoon in one line: her node served CQL on the engine
    // default 9042 and her memory config dialled 19042. Neither file said so;
    // comparing them does.
    let home = home("disagreement");
    fixture(&home, true);
    let (stdout, _) = doctor(&home, &[]);
    assert!(stdout.contains("DISAGREEMENT"), "{stdout}");
    assert!(
        stdout.contains("19042") && stdout.contains("9042"),
        "the line must name both ports:\n{stdout}"
    );
}

#[test]
fn the_report_carries_every_section() {
    let home = home("sections");
    fixture(&home, true);
    let (stdout, _) = doctor(&home, &[]);
    for section in [
        "identity and versions",
        "resolved configuration",
        "runtime: what is configured vs what is running",
        "service supervision",
        "files and permissions",
        "recent history",
    ] {
        assert!(stdout.contains(section), "{section} missing:\n{stdout}");
    }
    // The header that makes a paste self-contained.
    assert!(stdout.contains("host:"), "{stdout}");
    assert!(stdout.contains("user:"), "{stdout}");
    assert!(stdout.contains("collected:"), "{stdout}");
}

#[test]
fn the_json_parses_and_has_the_same_sections() {
    let home = home("json");
    fixture(&home, true);
    let (stdout, _) = doctor(&home, &["--json"]);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|error| panic!("not JSON: {error}\n{stdout}"));
    let systems = parsed["systems"].as_array().expect("a systems array");
    assert!(
        !systems.is_empty(),
        "the fixture system was not found: {stdout}"
    );
    for section in [
        "identity",
        "configuration",
        "runtime",
        "supervision",
        "files",
        "history",
    ] {
        assert!(
            systems[0]["sections"].get(section).is_some(),
            "{section} missing from {:#}",
            systems[0]["sections"]
        );
    }
    assert_eq!(systems[0]["header"]["user"], TEST_USER);
}

#[test]
fn a_password_in_the_config_never_appears_in_either_format() {
    let home = home("secret");
    fixture(&home, true);
    let (text, _) = doctor(&home, &[]);
    let (json, _) = doctor(&home, &["--json"]);
    for (label, output) in [("text", &text), ("json", &json)] {
        assert!(
            !output.contains("correct-horse-battery-staple"),
            "the password reached the {label} output:\n{output}"
        );
    }
    // Presence and length instead, so a truncated credential is still visible.
    assert!(text.contains("ferrosa.password"), "{text}");
    assert!(text.contains("set ("), "{text}");
}

#[test]
fn a_host_with_no_config_still_prints_and_names_what_it_looked_for() {
    let home = home("empty");
    fixture(&home, false);
    // Without probes: `ps` finds any memory system running on the machine that
    // runs the test, whatever $HOME says, and then this host is not empty.
    let (stdout, code) = doctor_without_probes(&home, &[]);
    assert_eq!(code, 1, "no system is a failure, not a clean run");
    assert!(
        stdout.contains("no memory system found") || stdout.contains("no supervisor"),
        "the report still prints:\n{stdout}"
    );
    assert!(
        stdout.contains(&home.join(".ferrosa").join("config").display().to_string()),
        "the path it looked in is named:\n{stdout}"
    );
}

#[test]
fn json_with_no_systems_is_still_valid_json() {
    let home = home("empty-json");
    fixture(&home, false);
    let (stdout, code) = doctor_without_probes(&home, &["--json"]);
    assert_eq!(code, 1);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|error| panic!("not JSON: {error}\n{stdout}"));
    assert!(parsed["looked_for"].is_string(), "{stdout}");
}
