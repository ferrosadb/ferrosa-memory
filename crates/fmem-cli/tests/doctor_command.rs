//! `fmem doctor` as a command, on installations that work and ones that do not.

#![cfg(unix)]

mod installed;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};

use installed::{Installed, text};
use serde_json::{Value, json};

/// Run the doctor and return its exit code and JSON report.
fn doctor(installed: &Installed, args: &[&str]) -> (i32, Value) {
    let mut all = vec!["doctor", "--format", "json"];
    all.extend(args);
    let output = installed.fmem(&all);
    let report = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("no report ({error}): {}", text(&output)));
    (output.status.code().unwrap(), report)
}

fn link<'a>(report: &'a Value, agent: &str, link: &str) -> &'a Value {
    let agents = report["harnesses"].as_array().unwrap();
    let links = agents.iter().find(|a| a["id"] == agent).unwrap()["links"].as_array();
    links
        .unwrap()
        .iter()
        .find(|l| l["link"] == link)
        .unwrap_or_else(|| panic!("no {link} link for {agent}: {report}"))
}

fn connect_claude(installed: &Installed, entry: &Value) {
    let config = json!({"mcpServers": {"ferrosa-memory": entry}});
    std::fs::write(installed.home().join(".claude.json"), config.to_string()).unwrap();
}

/// The README's steps and nothing else: no hooks, no skills, no other product.
#[test]
fn an_install_connected_as_the_readme_says_passes() {
    let installed = Installed::new();
    connect_claude(
        &installed,
        &json!({"command": installed.server(), "env": {"FERROSA_MEMORY_CONFIG": installed.config()}}),
    );
    let (code, report) = doctor(&installed, &[]);
    assert_eq!((code, &report["verdict"]), (0, &json!("ok")), "{report}");
    assert_eq!(link(&report, "claude-code", "server")["verdict"], "ok");
    assert_eq!(link(&report, "claude-code", "versions")["verdict"], "ok");
    assert_eq!(link(&report, "claude-code", "hooks")["verdict"], "note");
    let shown = text(&installed.fmem(&["doctor"]));
    assert!(shown.contains("Memory is working."), "{shown}");
}

#[test]
fn with_no_agent_the_installed_server_is_checked() {
    let installed = Installed::new();
    let (code, report) = doctor(&installed, &[]);
    assert_eq!(code, 0, "{report}");
    assert_eq!(link(&report, "server", "server")["verdict"], "ok");
    assert!(report["note"].as_str().unwrap().contains("Claude Code"));
    std::fs::remove_file(installed.config()).unwrap();
    let (code, report) = doctor(&installed, &[]);
    assert_eq!(code, 1, "{report}");
    let program = link(&report, "server", "program");
    let detail = program["detail"].as_str().unwrap();
    assert!(detail.contains("no memory config found"), "{detail}");
}

#[test]
fn a_server_still_connecting_to_its_database_is_waited_for() {
    let installed = Installed::new();
    std::fs::write(installed.config(), "connecting\n").unwrap();
    let (code, report) = doctor(&installed, &[]);
    assert_eq!(code, 0, "{report}");
}

/// The Codex entry the installer used to print, which could not start.
#[test]
fn a_server_that_exits_at_startup_is_broken_and_quoted() {
    let installed = Installed::new();
    connect_claude(&installed, &json!({"command": installed.server()}));
    let (code, report) = doctor(&installed, &[]);
    assert_eq!(code, 1, "{report}");
    let server = link(&report, "claude-code", "server");
    assert_eq!(server["verdict"], "broken");
    let detail = server["detail"].as_str().unwrap();
    assert!(detail.contains("no memory config found"), "{detail}");
}

#[test]
fn an_entry_that_starts_a_missing_program_names_it() {
    let installed = Installed::new();
    connect_claude(&installed, &json!({"command": "/gone/ferrosa-memory-mcp"}));
    let (code, report) = doctor(&installed, &[]);
    assert_eq!(code, 1, "{report}");
    let program = link(&report, "claude-code", "program");
    assert_eq!(program["verdict"], "broken");
    assert!(program["detail"].as_str().unwrap().contains("/gone/"));
}

/// Having both agents and using memory with one is a working setup.
#[test]
fn an_unconnected_agent_fails_only_when_none_is_connected_or_it_was_named() {
    let installed = Installed::new();
    std::fs::create_dir(installed.home().join(".codex")).unwrap();
    let (code, report) = doctor(&installed, &[]);
    assert_eq!(code, 1, "{report}");
    let config = link(&report, "codex", "config");
    assert_eq!(config["verdict"], "broken");
    let detail = config["detail"].as_str().unwrap();
    assert!(
        detail.contains("fmem harness setup --harness codex"),
        "{detail}"
    );

    connect_claude(
        &installed,
        &json!({"command": installed.server(), "env": {"FERROSA_MEMORY_CONFIG": installed.config()}}),
    );
    let (code, report) = doctor(&installed, &[]);
    assert_eq!(code, 0, "{report}");
    assert_eq!(link(&report, "codex", "config")["verdict"], "note");
    let (code, report) = doctor(&installed, &["--harness", "codex"]);
    assert_eq!(code, 1, "{report}");
}

#[test]
fn a_config_that_does_not_parse_is_unknown_and_not_a_pass() {
    let installed = Installed::new();
    std::fs::write(installed.home().join(".claude.json"), "{").unwrap();
    let (code, report) = doctor(&installed, &[]);
    assert_eq!((code, &report["verdict"]), (1, &json!("cannot-tell")));
}

#[test]
fn a_doctor_that_cannot_run_exits_2() {
    let installed = Installed::new();
    for args in [
        &["doctor", "--home", "/no/such/home"][..],
        &["doctor", "--harness", "emacs"],
        &["doctor", "--format", "yaml"],
    ] {
        let output = installed.fmem(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {}", text(&output));
    }
}

/// Serve one canned status and body per path until the test ends.
fn serve(replies: Vec<(&'static str, &'static str, String)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut first, mut length) = (String::new(), 0);
            reader.read_line(&mut first).unwrap();
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if let Some(value) = header.to_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                if header.trim().is_empty() {
                    break;
                }
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            let path = first.split(' ').nth(1).unwrap_or_default();
            let (status, body) = replies
                .iter()
                .find(|(at, ..)| *at == path)
                .map_or(("404 Not Found", ""), |(_, status, body)| (*status, body));
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    url
}

#[test]
fn a_running_server_is_judged_by_whether_its_database_is_ready() {
    const OK: &str = "200 OK";
    let hello = json!({"jsonrpc": "2.0", "id": 1, "result": {"serverInfo": {"version": "0.0.1"}}});
    let up = || ("/mcp", OK, hello.to_string());
    let cases = [
        (vec![up(), ("/healthz/ready", OK, String::new())], "ok", ""),
        (
            vec![
                up(),
                (
                    "/healthz/ready",
                    "503 Service Unavailable",
                    json!({"phase": "schema"}).to_string(),
                ),
            ],
            "broken",
            "schema",
        ),
        (
            vec![("/mcp", "401 Unauthorized", String::new())],
            "ok",
            "credentials",
        ),
        (vec![], "broken", "404"),
    ];
    for (replies, verdict, says) in cases {
        let installed = Installed::new();
        connect_claude(&installed, &json!({"url": serve(replies)}));
        let (_, report) = doctor(&installed, &[]);
        let server = link(&report, "claude-code", "server");
        assert_eq!(server["verdict"], verdict, "{report}");
        assert!(
            server["detail"].as_str().unwrap().contains(says),
            "{server}"
        );
    }
    let installed = Installed::new();
    connect_claude(&installed, &json!({"url": "http://127.0.0.1:1/mcp"}));
    let (code, report) = doctor(&installed, &[]);
    assert_eq!(code, 1);
    let server = link(&report, "claude-code", "server");
    assert!(
        server["detail"]
            .as_str()
            .unwrap()
            .contains("nothing answers")
    );
}

#[test]
fn a_diagnosis_writes_nothing() {
    let installed = Installed::new();
    std::fs::create_dir(installed.home().join(".codex")).unwrap();
    connect_claude(
        &installed,
        &json!({"command": installed.server(), "env": {"FERROSA_MEMORY_CONFIG": installed.config()}}),
    );
    let before = files(&installed.path(""));
    let (code, _) = doctor(&installed, &[]);
    assert_eq!(code, 0);
    assert_eq!(files(&installed.path("")), before);
}

fn files(root: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
    let mut found = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let metadata = entry.metadata().unwrap();
            if metadata.is_dir() {
                dirs.push(entry.path());
            }
            found.push((entry.path(), metadata.len(), metadata.modified().unwrap()));
        }
    }
    found.sort();
    found
}
