//! `fmem search|get|tools|call|tune` and the hooks use the default memory server.
//!
//! What this pins: with no `--endpoint` and no `FERROSA_MEMORY_MCP_URL`, the
//! MCP commands go to `fmem config get default` — a local system's loopback port
//! or a remote's URL — and an explicit flag or the environment still wins. Every
//! run says which server it used, in one line on stderr. A default that names
//! nothing this host knows is refused, never replaced by port 43971.
//!
//! Correctness: Correct when the server a command reaches is the one its
//! stderr line names, and that is the override when one is given, else the
//! default.

mod support;

use support::{
    configure_system, fmem, fmem_with_env, ok, refused, rpc_result, set_default_server, stderr,
    stub_requests,
};
use tempfile::TempDir;

fn tools_result(body: &[u8]) -> String {
    rpc_result(
        body,
        serde_json::json!({"tools": [{"name": "find", "description": "Find.", "inputSchema": {}}]}),
    )
}

/// A plain MCP server on loopback, answering `tools/list`.
fn mcp_stub() -> (String, support::Seen) {
    stub_requests(|r| (200, tools_result(&r.body)))
}

fn port_of(origin: &str) -> u16 {
    origin
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .expect("port")
}

fn used_line(output: &std::process::Output) -> String {
    stderr(output)
        .lines()
        .find(|l| l.starts_with("fmem: memory server "))
        .unwrap_or_else(|| panic!("no 'memory server' line in:\n{}", stderr(output)))
        .to_string()
}

#[test]
fn a_local_default_goes_to_its_loopback_port() {
    let home = TempDir::new().expect("home");
    let (origin, seen) = mcp_stub();
    let port = port_of(&origin);
    configure_system(&home, port);
    set_default_server(&home, &format!("local:{port}"));

    let output = fmem(&home, &["tools"]);
    ok(&output);
    assert_eq!(seen.count("POST /mcp"), 1, "{:?}", seen.all());
    let line = used_line(&output);
    assert!(line.contains(&format!("local:{port}")), "{line}");
}

#[test]
fn a_remote_default_goes_to_its_url() {
    let home = TempDir::new().expect("home");
    let (origin, seen) = mcp_stub();
    let url = format!("{origin}/mcp");
    let id = format!("remote:127.0.0.1:{}/mcp", port_of(&origin));
    std::fs::create_dir_all(home.path().join("config")).expect("config");
    std::fs::write(
        home.path().join("config").join("servers.toml"),
        format!(
            "schema_version = 2\n\n[default]\nserver = \"{id}\"\n\n[[remotes]]\nid = \"{id}\"\nurl = \"{url}\"\n"
        ),
    )
    .expect("registry");

    let output = fmem(&home, &["tools"]);
    ok(&output);
    assert_eq!(seen.count("POST /mcp"), 1, "{:?}", seen.all());
    assert!(used_line(&output).contains(&id));
}

/// The agent-hook env file (`~/.config/ferrosa-memory/hooks/env`) is written
/// when the hooks are installed and names the LOCAL server for them. It is not
/// an operator's choice for this command, so it must not outrank `fmem set
/// default` — and a URL read from it must never be reported as the environment
/// variable, or an operator looks for a variable that is not set.
#[test]
fn the_hook_env_file_does_not_override_the_default_and_is_named_as_a_file() {
    let home = TempDir::new().expect("home");
    let (origin, seen) = mcp_stub();
    let port = port_of(&origin);
    configure_system(&home, port);
    set_default_server(&home, &format!("local:{port}"));
    let hooks = home.path().join(".config/ferrosa-memory/hooks");
    std::fs::create_dir_all(&hooks).expect("hooks dir");
    std::fs::write(
        hooks.join("env"),
        "FERROSA_MEMORY_MCP_URL=http://127.0.0.1:1/mcp\n",
    )
    .expect("hook env");

    let output = fmem(&home, &["tools"]);
    ok(&output);
    assert_eq!(
        seen.count("POST /mcp"),
        1,
        "the default was not used: {:?}",
        seen.all()
    );
    let line = used_line(&output);
    assert!(line.contains(&format!("local:{port}")), "{line}");
    assert!(!line.contains("from FERROSA_MEMORY_MCP_URL"), "{line}");
}

/// With no default set, the hook env file's URL is used — and said to come
/// from that file, not from the environment.
#[test]
fn with_no_default_the_hook_env_file_url_is_used_and_named_as_a_file() {
    let home = TempDir::new().expect("home");
    let (origin, seen) = mcp_stub();
    let hooks = home.path().join(".config/ferrosa-memory/hooks");
    std::fs::create_dir_all(&hooks).expect("hooks dir");
    std::fs::write(
        hooks.join("env"),
        format!("FERROSA_MEMORY_MCP_URL={origin}/mcp\n"),
    )
    .expect("hook env");

    let output = fmem(&home, &["tools"]);
    ok(&output);
    assert_eq!(seen.count("POST /mcp"), 1, "{:?}", seen.all());
    let line = used_line(&output);
    assert!(line.contains("hooks/env"), "{line}");
    assert!(!line.contains("from FERROSA_MEMORY_MCP_URL)"), "{line}");
}

#[test]
fn an_explicit_endpoint_and_the_environment_override_the_default() {
    let home = TempDir::new().expect("home");
    set_default_server(&home, "local:1");
    configure_system(&home, 1);

    let (flagged, flagged_seen) = mcp_stub();
    let output = fmem(&home, &["tools", "--endpoint", &format!("{flagged}/mcp")]);
    ok(&output);
    assert_eq!(flagged_seen.count("POST /mcp"), 1);
    assert!(
        used_line(&output).contains("--endpoint"),
        "{}",
        stderr(&output)
    );

    let (env, env_seen) = mcp_stub();
    let output = fmem_with_env(
        &home,
        &["tools"],
        &[("FERROSA_MEMORY_MCP_URL", &format!("{env}/mcp"))],
    );
    ok(&output);
    assert_eq!(env_seen.count("POST /mcp"), 1);
    assert!(used_line(&output).contains("FERROSA_MEMORY_MCP_URL"));
}

#[test]
fn an_explicit_system_overrides_the_default() {
    let home = TempDir::new().expect("home");
    let (origin, seen) = mcp_stub();
    let port = port_of(&origin);
    set_default_server(&home, "local:1");
    configure_system(&home, 1);

    let output = fmem(&home, &["--system", &port.to_string(), "tools"]);
    ok(&output);
    assert_eq!(seen.count("POST /mcp"), 1);
    assert!(
        used_line(&output).contains("--system"),
        "{}",
        stderr(&output)
    );
}

/// Every command that reads memory, and a hook, reach a remote once it is added
/// and made the default.
#[test]
fn search_get_and_hooks_reach_an_added_remote() {
    let home = TempDir::new().expect("home");
    let (origin, seen) = stub_requests(|r| {
        let call: serde_json::Value = serde_json::from_slice(&r.body).expect("json-rpc");
        let payload = match call["params"]["name"].as_str() {
            Some("get") => serde_json::json!({
                "item_kind": "entity",
                "id": ITEM,
                "item": {"entity_name": "backpressure", "context_snippet": "queues"},
            }),
            _ => serde_json::json!({"count": 0, "results": []}),
        };
        let content = serde_json::json!({
            "content": [{"type": "text", "text": payload.to_string()}]
        });
        (200, rpc_result(&r.body, content))
    });
    ok(&fmem(
        &home,
        &["remote", "add", &format!("{origin}/mcp"), "--name", "gpu"],
    ));
    assert!(seen.all().is_empty(), "adding a remote contacts nothing");
    ok(&fmem(&home, &["set", "default", "gpu"]));

    let hook = ["hook", "session-start", "--harness", "claude-code"];
    for args in [&["search", "backpressure"][..], &["get", ITEM], &hook] {
        let before = seen.count("POST /mcp");
        let output = fmem_with_input(
            &home,
            args,
            r#"{"session_id": "s-1", "cwd": "/w", "hook_event_name": "SessionStart"}"#,
        );
        ok(&output);
        assert!(used_line(&output).contains("(gpu)"), "{}", stderr(&output));
        assert!(
            seen.count("POST /mcp") > before,
            "{args:?} did not reach the remote: {}",
            stderr(&output)
        );
    }
}

/// An item id `fmem get` accepts.
const ITEM: &str = "9da2e2bd-cb01-51a3-96f3-32a06f03f048";

/// Run `fmem` with `input` on its standard input, as a harness runs a hook.
fn fmem_with_input(home: &TempDir, args: &[&str], input: &str) -> std::process::Output {
    use std::io::Write as _;
    use std::process::Stdio;
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_fmem"))
        .env("FERROSA_HOME", home.path())
        .env("HOME", home.path())
        .env_remove("FERROSA_MEMORY_MCP_URL")
        .env_remove("FERROSA_MEMORY_MCP_AUTH_HEADER")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run fmem");
    let mut stdin = child.stdin.take().expect("stdin");
    // A command that reads no input may exit first, which closes the pipe.
    if let Err(error) = stdin.write_all(input.as_bytes()) {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe, "{error}");
    }
    drop(stdin);
    child.wait_with_output().expect("wait for fmem")
}

/// A default saved by another version of fmem, of a kind this one does not have.
const FOREIGN_DEFAULT: &str = "memory.gone.example@43971";

#[test]
fn a_default_this_host_does_not_know_is_refused_not_replaced() {
    let home = TempDir::new().expect("home");
    configure_system(&home, 1);
    set_default_server(&home, FOREIGN_DEFAULT);
    for args in [
        &["tools"][..],
        &["search", "x"],
        &["get", ITEM],
        &["config", "get", "default"],
    ] {
        let error = refused(&fmem(&home, args));
        assert!(error.contains(FOREIGN_DEFAULT), "{args:?}: {error}");
        assert!(error.contains("fmem set default"), "{args:?}: {error}");
        assert!(
            error.contains("Known servers: local:1"),
            "{args:?}: {error}"
        );
        assert!(!error.contains("fmem: memory server "), "{args:?}: {error}");
    }

    // Choosing a known server repairs it.
    ok(&fmem(&home, &["set", "default", "local:1"]));
    assert!(ok(&fmem(&home, &["config", "get", "default"])).contains("local:1"));
}

/// A hook must not fail its harness, but it must say why it reached nothing.
#[test]
fn a_hook_with_an_unknown_default_names_it_and_still_exits_cleanly() {
    let home = TempDir::new().expect("home");
    set_default_server(&home, FOREIGN_DEFAULT);
    let output = fmem_with_input(
        &home,
        &["hook", "turn-end", "--harness", "claude-code"],
        r#"{"session_id": "s-1", "cwd": "/w", "last_assistant_message": "done"}"#,
    );
    ok(&output);
    let said = stderr(&output);
    assert!(said.contains(FOREIGN_DEFAULT), "{said}");
    assert!(said.contains("fmem set default"), "{said}");
}

/// Older versions stored a tenant beside the default. The file still loads, the
/// setting is named, and the server is still the one chosen.
#[test]
fn a_tenant_saved_with_the_default_is_ignored_out_loud() {
    let home = TempDir::new().expect("home");
    let (origin, seen) = stub_requests(|r| {
        assert_eq!(r.header("fmem-tenant"), None, "the retired tenant was sent");
        (200, tools_result(&r.body))
    });
    let port = port_of(&origin);
    configure_system(&home, port);
    set_default_server(&home, &format!("local:{port}"));
    let registry = home.path().join("config").join("servers.toml");
    let saved = std::fs::read_to_string(&registry).expect("registry");
    std::fs::write(&registry, saved + "tenant = \"acme\"\n").expect("add the old key");

    let output = fmem(&home, &["tools"]);
    ok(&output);
    assert_eq!(seen.count("POST /mcp"), 1, "{:?}", seen.all());
    let said = stderr(&output);
    assert!(
        said.contains("WARNING") && said.contains("tenant = \"acme\""),
        "{said}"
    );
}

#[test]
fn with_no_default_the_local_port_is_used_and_said() {
    let home = TempDir::new().expect("home");
    let (origin, seen) = mcp_stub();
    let port = port_of(&origin);
    let output = fmem(&home, &["--system", &port.to_string(), "tools"]);
    ok(&output);
    assert_eq!(seen.count("POST /mcp"), 1);
    let output = fmem(&home, &["tools", "--endpoint", "http://127.0.0.1:9/mcp"]);
    assert!(used_line(&output).contains("127.0.0.1:9"));
}
