//! `plugin/ferrosa-memory` ships with the binaries it launches
//! (ferrosa-suite `specs/harness-plugins/decisions.md` D11-D14). These tests are
//! what keep it from drifting from them.
//!
//! - Its memory skills are byte copies of `skills/<name>`. `skills/` stays the
//!   source because `fmem doctor` reads it and a checkout is where skills are
//!   copied from; the plugin needs real files because a harness installs the plugin
//!   directory alone. A copy that differs fails here, so it cannot drift.
//! - Both manifests carry the workspace version (`.semver-bump.toml` bumps all
//!   three together).
//! - Skill bodies name no harness-specific root: Agent Plugins clients do not
//!   substitute `${CLAUDE_PLUGIN_ROOT}`.
//! - The launchers fail loud and bounded (`scripts/plugins/test-launchers.sh`).
//! - `plugin/ferrosa-memory-remote` is the same plugin with its MCP server reached
//!   over HTTP. Claude Code cannot make an MCP entry depend on an option, so local
//!   and remote are two plugins; everything they share is byte-identical here, and
//!   only [`REMOTE_ONLY`] may differ.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The skills the plugin ships that `skills/` is the source of.
const MIRRORED_SKILLS: &[&str] = &[
    "consolidate-wrapup",
    "memory-session-start",
    "set-foresight",
];

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn plugin() -> PathBuf {
    repo().join("plugin/ferrosa-memory")
}

fn remote() -> PathBuf {
    repo().join("plugin/ferrosa-memory-remote")
}

/// Both variants, by directory.
fn variants() -> [PathBuf; 2] {
    [plugin(), remote()]
}

/// The remote variant's own files; every other file it has is the local one's.
const REMOTE_ONLY: &[&str] = &[
    ".claude-plugin/plugin.json",
    ".mcp.json",
    "plugin.json",
    "libexec/plugin.sh",
];

/// The local variant's files the remote one must not carry: it runs no server.
const LOCAL_ONLY: &[&str] = &[
    ".claude-plugin/plugin.json",
    ".mcp.json",
    "plugin.json",
    "mcp.json",
    "libexec/plugin.sh",
    "bin/ferrosa-memory-mcp-launch",
];

/// Every regular file under `dir`, keyed by its path relative to `dir`.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in
            std::fs::read_dir(&next).unwrap_or_else(|e| panic!("read {}: {e}", next.display()))
        {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let body =
                    std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
                let relative = path.strip_prefix(dir).expect("under dir").to_path_buf();
                out.insert(relative, body);
            }
        }
    }
    out
}

fn json(relative: &str) -> serde_json::Value {
    json_in(&plugin(), relative)
}

fn json_in(root: &Path, relative: &str) -> serde_json::Value {
    let path = root.join(relative);
    let body =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&body).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

#[test]
fn the_plugin_skills_are_byte_copies_of_skills() {
    for skill in MIRRORED_SKILLS {
        let source = files(&repo().join("skills").join(skill));
        let copy = files(&plugin().join("skills").join(skill));
        assert!(!source.is_empty(), "skills/{skill} is empty");
        let source_names: Vec<_> = source.keys().collect();
        let copy_names: Vec<_> = copy.keys().collect();
        assert_eq!(
            copy_names, source_names,
            "plugin/ferrosa-memory/skills/{skill} has different files from skills/{skill}; \
             copy skills/{skill} over it"
        );
        for (name, body) in &source {
            assert!(
                copy[name] == *body,
                "plugin/ferrosa-memory/skills/{skill}/{} differs from skills/{skill}/{}; \
                 edit skills/ and copy it over",
                name.display(),
                name.display()
            );
        }
    }
}

#[test]
fn every_manifest_carries_the_workspace_version() {
    for root in variants() {
        for manifest in [".claude-plugin/plugin.json", "plugin.json"] {
            assert_eq!(
                json_in(&root, manifest)["version"].as_str(),
                Some(env!("CARGO_PKG_VERSION")),
                "{}/{manifest}",
                root.display()
            );
        }
    }
}

#[test]
fn skill_bodies_name_no_harness_specific_root() {
    for root in variants() {
        let skills = files(&root.join("skills"));
        assert!(
            skills.len() > MIRRORED_SKILLS.len(),
            "the setup skill is missing"
        );
        for (name, body) in skills {
            let text = String::from_utf8_lossy(&body);
            assert!(
                !text.contains("CLAUDE_PLUGIN_ROOT") && !text.contains("${PLUGIN_ROOT}"),
                "{}/skills/{} names a harness-specific root",
                root.display(),
                name.display()
            );
        }
    }
}

#[test]
fn the_remote_variant_shares_every_file_but_its_own() {
    let local = files(&plugin());
    let remote_files = files(&remote());
    for (name, body) in &remote_files {
        let shown = name.display();
        if REMOTE_ONLY.iter().any(|own| Path::new(own) == name) {
            continue;
        }
        let Some(original) = local.get(name) else {
            panic!("ferrosa-memory-remote/{shown} has no counterpart in ferrosa-memory");
        };
        assert!(
            original == body,
            "ferrosa-memory-remote/{shown} differs from ferrosa-memory/{shown}; \
             edit plugin/ferrosa-memory and copy it over"
        );
    }
    for name in local.keys() {
        if LOCAL_ONLY.iter().any(|own| Path::new(own) == name) {
            continue;
        }
        assert!(
            remote_files.contains_key(name),
            "ferrosa-memory-remote is missing {}; copy it from ferrosa-memory",
            name.display()
        );
    }
}

#[test]
fn the_remote_mcp_entry_is_http_from_required_options() {
    let manifest = json_in(&remote(), ".claude-plugin/plugin.json");
    let options = manifest["userConfig"].as_object().expect("userConfig");
    for key in ["server_url", "authorization"] {
        assert_eq!(
            options[key]["required"], true,
            "{key} must be required: an unset one is an MCP entry that cannot connect"
        );
    }
    assert_eq!(options["authorization"]["sensitive"], true);
    let server = &json_in(&remote(), ".mcp.json")["mcpServers"]["ferrosa-memory"];
    assert_eq!(server["type"], "http");
    assert_eq!(server["url"], "${user_config.server_url}");
    assert_eq!(
        server["headers"]["Authorization"],
        "${user_config.authorization}"
    );
    let variant = std::fs::read_to_string(remote().join("libexec/plugin.sh")).expect("plugin.sh");
    assert!(variant.contains("\nPLUGIN_VARIANT=remote\n"), "{variant}");
    assert!(
        !remote().join("mcp.json").exists(),
        "Agent Plugins mcp.json cannot carry a per-user URL"
    );
}

#[test]
fn the_portable_mcp_entry_uses_a_plugin_relative_command() {
    // Agent Plugins 1.0.0 section 7.2.1: one executable token, a bare name or `./...`,
    // and no placeholder expansion in `command`.
    let mcp = json("mcp.json");
    let servers = mcp["mcpServers"].as_object().expect("mcpServers");
    assert!(!servers.is_empty());
    for (name, server) in servers {
        let command = server["command"].as_str().expect("command");
        assert!(command.starts_with("./"), "{name}: {command}");
        assert!(!command.contains("${"), "{name}: {command}");
        assert!(
            plugin().join(command).is_file(),
            "{name}: {command} is not in the plugin"
        );
    }
}

#[test]
fn every_bin_and_hook_command_exists_and_is_executable() {
    use std::os::unix::fs::PermissionsExt as _;
    for root in variants() {
        for entry in std::fs::read_dir(root.join("bin")).expect("bin/") {
            let path = entry.expect("bin entry").path();
            let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
            assert!(mode & 0o111 != 0, "{} is not executable", path.display());
        }
        let hooks = json_in(&root, "hooks/hooks.json");
        for (event, matchers) in hooks["hooks"].as_object().expect("hooks") {
            for matcher in matchers.as_array().expect("matcher list") {
                for hook in matcher["hooks"].as_array().expect("hook list") {
                    let command = hook["command"].as_str().expect("command");
                    let relative = command
                        .strip_prefix("${CLAUDE_PLUGIN_ROOT}/")
                        .unwrap_or_else(|| panic!("{event}: {command} is not a plugin path"));
                    assert!(root.join(relative).is_file(), "{event}: {command}");
                }
            }
        }
    }
}

#[test]
fn the_launchers_fail_loud_and_bounded() {
    let script = repo().join("scripts/plugins/test-launchers.sh");
    let output = std::process::Command::new("/bin/sh")
        .arg(&script)
        .output()
        .unwrap_or_else(|e| panic!("run {}: {e}", script.display()));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{} failed:\n{stdout}\n{}",
        script.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("failed 0"), "{stdout}");
}
