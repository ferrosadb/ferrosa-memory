//! `fmem harness setup` as a command, against a temporary installation and home.

#![cfg(unix)]

mod installed;

use installed::{Installed, text};

fn with_both_agents() -> Installed {
    let installed = Installed::new();
    std::fs::create_dir(installed.home().join(".codex")).unwrap();
    std::fs::write(installed.home().join(".claude.json"), "{}").unwrap();
    installed
}

#[test]
fn setup_connects_every_agent_and_the_doctor_then_passes() {
    let installed = with_both_agents();
    let output = installed.fmem(&["harness", "setup", "--yes"]);
    assert!(output.status.success(), "{}", text(&output));
    for file in [".claude.json", ".codex/config.toml"] {
        let config = std::fs::read_to_string(installed.home().join(file)).unwrap();
        assert!(
            config.contains(installed.server().to_str().unwrap()),
            "{config}"
        );
        assert!(
            config.contains(installed.config().to_str().unwrap()),
            "{config}"
        );
    }
    let doctor = installed.fmem(&["doctor"]);
    assert!(doctor.status.success(), "{}", text(&doctor));
}

#[test]
fn a_second_run_changes_nothing() {
    let installed = with_both_agents();
    installed.fmem(&["harness", "setup", "--yes"]);
    let read = |file: &str| std::fs::read_to_string(installed.home().join(file)).unwrap();
    let before = (read(".claude.json"), read(".codex/config.toml"));
    let listed = || std::fs::read_dir(installed.home()).unwrap().count();
    let count = listed();
    // No --yes: there is nothing to ask about.
    let again = installed.fmem(&["harness", "setup"]);
    assert!(again.status.success(), "{}", text(&again));
    assert!(text(&again).contains("nothing to change"));
    assert_eq!((read(".claude.json"), read(".codex/config.toml")), before);
    assert_eq!(listed(), count);
}

#[test]
fn without_consent_the_plan_is_shown_and_nothing_is_written() {
    let installed = with_both_agents();
    let output = installed.fmem(&["harness", "setup"]);
    assert!(!output.status.success());
    let shown = text(&output);
    assert!(shown.contains(".codex/config.toml"), "{shown}");
    assert!(shown.contains("--yes"), "{shown}");
    let claude = std::fs::read_to_string(installed.home().join(".claude.json")).unwrap();
    assert_eq!(claude, "{}");
    assert!(!installed.home().join(".codex/config.toml").exists());
}

/// A shared server is a choice this command must not undo.
#[test]
fn an_agent_already_using_a_server_is_left_alone() {
    let installed = Installed::new();
    let theirs = r#"{"mcpServers":{"ferrosa-memory":{"url":"https://memory.example/mcp"}}}"#;
    let file = installed.home().join(".claude.json");
    std::fs::write(&file, theirs).unwrap();
    let output = installed.fmem(&["harness", "setup", "--yes"]);
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), theirs);
}

#[test]
fn an_entry_whose_program_is_gone_is_repaired() {
    let installed = Installed::new();
    let file = installed.home().join(".claude.json");
    let stale = r#"{"mcpServers":{"ferrosa-memory":{"command":"/gone/ferrosa-memory-mcp"}}}"#;
    std::fs::write(&file, stale).unwrap();
    let output = installed.fmem(&["harness", "setup", "--yes"]);
    assert!(output.status.success(), "{}", text(&output));
    let config = std::fs::read_to_string(&file).unwrap();
    assert!(!config.contains("/gone/"), "{config}");
}

#[test]
fn a_file_that_does_not_parse_fails_and_the_other_agent_is_still_connected() {
    let installed = with_both_agents();
    std::fs::write(installed.home().join(".claude.json"), "{").unwrap();
    let output = installed.fmem(&["harness", "setup", "--yes"]);
    assert!(!output.status.success());
    assert!(
        text(&output).contains("not valid JSON"),
        "{}",
        text(&output)
    );
    let claude = std::fs::read_to_string(installed.home().join(".claude.json")).unwrap();
    assert_eq!(claude, "{");
    assert!(installed.home().join(".codex/config.toml").exists());
}

#[test]
fn a_missing_server_is_named_and_nothing_is_written() {
    let installed = with_both_agents();
    std::fs::remove_file(installed.server()).unwrap();
    let output = installed.fmem(&["harness", "setup", "--yes"]);
    assert!(!output.status.success());
    assert!(text(&output).contains("ferrosa-memory-mcp is not installed"));
    assert!(!installed.home().join(".codex/config.toml").exists());
}
