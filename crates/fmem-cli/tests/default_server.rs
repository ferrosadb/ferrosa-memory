//! `fmem search|tools|call|share` use the default memory server (t_d8fc7421).
//!
//! What this pins: with no `--endpoint` and no `FERROSA_MEMORY_MCP_URL`, the
//! MCP commands go to `fmem config get default` — a local system's loopback port, an
//! enrollment's gateway `/mcp` with device signing, or a remote's URL — and an
//! explicit flag or the environment still wins. Every run says which server it
//! used, in one line on stderr. A default that names nothing this host knows
//! is refused, never replaced by port 43971.
//!
//! Correctness: Correct when the server a command reaches is the one its
//! stderr line names, and that is the override when one is given, else the
//! default.
//! Last revised: 2026-10-16
//! Last changed: Created.

mod support;

use support::{
    configure_system, devices_dir, enroll_with_gateway, fake_gateway, fmem, fmem_with_env,
    make_key, ok, refused, rpc_result, set_default_server, stderr, stub_requests,
};
use tempfile::TempDir;

const PORT: u16 = 43971;
const TENANT: &str = "5f0c6a1e-8a51-4c1b-9d0e-2f6f7f1d2a3b";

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
fn an_enrollment_default_goes_to_its_gateway_signed_with_the_tenant() {
    let home = TempDir::new().expect("home");
    configure_system(&home, PORT);
    let fingerprint = make_key(&home, PORT);
    let (gateway, log) = fake_gateway(&devices_dir(&home).join("43971.json"), |r| {
        (200, tools_result(&r.body))
    });
    let id = enroll_with_gateway(
        &home,
        PORT,
        &fingerprint,
        "https://console.ent.example",
        Some(&gateway),
    );
    set_default_server(&home, &id, Some(TENANT));

    let output = fmem(&home, &["tools"]);
    let shown = ok(&output);
    assert!(shown.contains("find"), "{shown}");
    let line = used_line(&output);
    assert!(
        line.contains(&id) && line.contains(&format!("{gateway}/mcp")),
        "{line}"
    );
    assert!(line.contains("default"), "{line}");
    assert!(line.contains(TENANT), "{line}");

    let log = log.lock().expect("log");
    assert!(!log.is_empty(), "nothing reached the gateway");
    for (request, verdict) in log.iter() {
        assert_eq!(verdict, &Ok(()), "{} {}", request.method, request.path);
        assert_eq!(request.header("fmem-tenant"), Some(TENANT));
    }
}

#[test]
fn a_local_default_goes_to_its_loopback_port() {
    let home = TempDir::new().expect("home");
    let (origin, seen) = mcp_stub();
    let port = port_of(&origin);
    configure_system(&home, port);
    set_default_server(&home, &format!("local:{port}"), None);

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
/// by the installer on every host and names the LOCAL server for the hooks. It
/// is not an operator's choice for this command, so it must not outrank
/// `fmem set default` — and a URL read from it must never be reported as the
/// environment variable. Seen live (2026-10-16): with the default set to the
/// ent enrollment, every `fmem search` went to 127.0.0.1:43971 "(from
/// FERROSA_MEMORY_MCP_URL)" although that variable was not set.
#[test]
fn the_hook_env_file_does_not_override_the_default_and_is_named_as_a_file() {
    let home = TempDir::new().expect("home");
    let (origin, seen) = mcp_stub();
    let port = port_of(&origin);
    configure_system(&home, port);
    set_default_server(&home, &format!("local:{port}"), None);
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
    set_default_server(&home, "local:1", None);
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
    set_default_server(&home, "local:1", None);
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

#[test]
fn a_default_this_host_does_not_know_is_refused_not_replaced() {
    let home = TempDir::new().expect("home");
    set_default_server(&home, "console.gone.example@43971", None);
    let error = refused(&fmem(&home, &["tools"]));
    assert!(error.contains("console.gone.example@43971"), "{error}");
    assert!(error.contains("fmem set default"), "{error}");
}

#[test]
fn a_tenant_that_is_not_a_uuid_is_refused_before_sending() {
    let home = TempDir::new().expect("home");
    configure_system(&home, PORT);
    let fingerprint = make_key(&home, PORT);
    let (gateway, log) = fake_gateway(&devices_dir(&home).join("43971.json"), |r| {
        (200, tools_result(&r.body))
    });
    let id = enroll_with_gateway(
        &home,
        PORT,
        &fingerprint,
        "https://console.ent.example",
        Some(&gateway),
    );
    set_default_server(&home, &id, Some("acme"));

    let error = refused(&fmem(&home, &["tools"]));
    assert!(error.contains("full tenant UUID"), "{error}");
    assert!(
        log.lock().expect("log").is_empty(),
        "a request was sent anyway"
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
