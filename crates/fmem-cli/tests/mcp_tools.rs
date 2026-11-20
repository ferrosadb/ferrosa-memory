//! `fmem tools` and `fmem call`: the generic route to every memory tool.
//!
//! ## Why generic rather than a subcommand per tool
//!
//! The server advertises its catalog and can add a tool without telling this CLI. A
//! hand-written subcommand per tool is a list that goes stale silently, and the
//! failure mode is an operator concluding a tool does not exist. So `tools` reads the
//! server's own catalog and `call` runs whatever it names.
//!
//! The argument parser is the part worth getting right: it is the only place the
//! operator's intent is turned into JSON, and a value silently coerced to a string is
//! how `limit=5` reaches the server as `"5"` and is rejected -- or worse, accepted as
//! something else.
//!
//! Correctness: Correct when the catalog is read whole, arguments carry the type the
//! operator wrote, a repeated name builds a list, and a refusal is reported as a
//! refusal rather than as an empty result.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;

use fmem_cli::mcp::{McpClient, parse_arguments, parse_env_file};

// ─── Arguments ──────────────────────────────────────────────────────────────────

#[test]
fn a_bare_value_is_a_string() {
    let arguments = parse_arguments(&["name=Ferrosa".to_owned()]).expect("valid");

    assert_eq!(arguments["name"], serde_json::json!("Ferrosa"));
}

/// `limit=5` is a string and most servers want a number, so the numeric form has to
/// exist. `:=` takes any JSON.
#[test]
fn a_colon_equals_value_is_json_not_a_string() {
    let arguments = parse_arguments(&["limit:=5".to_owned()]).expect("valid");

    assert_eq!(
        arguments["limit"],
        serde_json::json!(5),
        "a number must not arrive as the string \"5\""
    );
}

#[test]
fn a_json_value_can_be_a_bool_list_or_object() {
    let arguments = parse_arguments(&[
        "rerank:=false".to_owned(),
        "tags:=[\"a\",\"b\"]".to_owned(),
        "options:={\"deep\":true}".to_owned(),
    ])
    .expect("valid");

    assert_eq!(arguments["rerank"], serde_json::json!(false));
    assert_eq!(arguments["tags"], serde_json::json!(["a", "b"]));
    assert_eq!(arguments["options"], serde_json::json!({"deep": true}));
}

/// A repeated name is how an operator writes a list without JSON, which is the common
/// case: a tag list, a session filter.
#[test]
fn a_repeated_name_builds_a_list() {
    let arguments = parse_arguments(&["tag=a".to_owned(), "tag=b".to_owned(), "tag=c".to_owned()])
        .expect("valid");

    assert_eq!(
        arguments["tag"],
        serde_json::json!(["a", "b", "c"]),
        "repeating a name is how a list is written"
    );
}

#[test]
fn a_repeated_name_keeps_the_order_given() {
    let arguments = parse_arguments(&["id=z".to_owned(), "id=a".to_owned()]).expect("valid");

    assert_eq!(arguments["id"], serde_json::json!(["z", "a"]));
}

#[test]
fn a_typed_value_repeated_into_a_list_keeps_its_type() {
    let arguments = parse_arguments(&["n:=1".to_owned(), "n:=2".to_owned()]).expect("valid");

    assert_eq!(arguments["n"], serde_json::json!([1, 2]));
}

/// A value containing `=` is common -- a query with a filter, a base64 blob -- and must
/// not be truncated at the first separator.
#[test]
fn a_value_may_contain_equals_signs() {
    let arguments = parse_arguments(&["query=a=b=c".to_owned()]).expect("valid");

    assert_eq!(arguments["query"], serde_json::json!("a=b=c"));
}

#[test]
fn a_value_may_be_empty() {
    let arguments = parse_arguments(&["name=".to_owned()]).expect("valid");

    assert_eq!(arguments["name"], serde_json::json!(""));
}

#[test]
fn a_bare_word_argument_is_refused_with_the_shape_to_use() {
    let error = parse_arguments(&["justaword".to_owned()]).expect_err("no separator");

    assert!(error.contains("name=value"), "{error}");
}

#[test]
fn an_argument_with_no_name_is_refused() {
    assert!(parse_arguments(&["=value".to_owned()]).is_err());
    assert!(parse_arguments(&[":=5".to_owned()]).is_err());
}

#[test]
fn a_malformed_json_value_is_refused_not_stringified() {
    let error = parse_arguments(&["limit:=five".to_owned()]).expect_err("not JSON");

    assert!(
        error.contains("limit:=five"),
        "the error must quote what was written: {error}"
    );
}

#[test]
fn no_arguments_is_an_empty_object_not_null() {
    let arguments = parse_arguments(&[]).expect("valid");

    assert_eq!(
        arguments,
        serde_json::json!({}),
        "a no-argument tool must receive {{}}, not null"
    );
}

// ─── The environment file ────────────────────────────────────────────────────────

#[test]
fn the_env_file_parser_matches_the_hooks_convention() {
    let parsed = parse_env_file(
        "# a comment\nexport FERROSA_MEMORY_MCP_URL=http://127.0.0.1:43971/mcp\n\n\
         export FERROSA_MEMORY_MCP_USER='quoted user'\nFERROSA_MEMORY_MCP_PASSWORD=\"pw\"\n",
    );

    assert_eq!(
        parsed.get("FERROSA_MEMORY_MCP_URL").map(String::as_str),
        Some("http://127.0.0.1:43971/mcp")
    );
    assert_eq!(
        parsed.get("FERROSA_MEMORY_MCP_USER").map(String::as_str),
        Some("quoted user"),
        "single quotes are stripped too"
    );
    assert_eq!(
        parsed
            .get("FERROSA_MEMORY_MCP_PASSWORD")
            .map(String::as_str),
        Some("pw"),
        "a bare name=value is read as well as export"
    );
    assert_eq!(parsed.len(), 3, "only the three assignments: {parsed:?}");
}

// ─── The round trip ───────────────────────────────────────────────────────────────

/// A two-page catalog, to prove pagination is followed rather than the first page shown.
fn paged_catalog_server() -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for page in 0..2 {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buffer = [0u8; 8192];
            let read = stream.read(&mut buffer).unwrap_or(0);
            let _ = tx.send(String::from_utf8_lossy(&buffer[..read]).to_string());

            let body = if page == 0 {
                r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"find","description":"Find entities. Second sentence.","inputSchema":{"properties":{"name":{"type":"string"}}}}],"nextCursor":"page2"}}"#
            } else {
                r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"search","description":"Search memory.","inputSchema":{"properties":{"query":{"type":"string"},"limit":{"type":"integer"}}}}]}}"#
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    (format!("http://{addr}/mcp"), rx)
}

fn one_shot_server(response: &'static str) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buffer = [0u8; 16384];
        let read = stream.read(&mut buffer).unwrap_or(0);
        let _ = tx.send(String::from_utf8_lossy(&buffer[..read]).to_string());
        let body = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{response}",
            response.len()
        );
        let _ = stream.write_all(body.as_bytes());
        let _ = stream.flush();
    });
    (format!("http://{addr}/mcp"), rx)
}

fn client_for(url: &str) -> McpClient {
    McpClient::new(url.to_owned(), Some("Basic dXNlcjpwYXNz".to_owned()))
}

#[tokio::test]
async fn listing_tools_follows_the_pagination() {
    let (url, received) = paged_catalog_server();

    let tools = client_for(&url)
        .list_tools()
        .await
        .expect("the stub answered");

    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["find", "search"],
        "both pages must be read; a single page would silently hide tools"
    );
    // The second request must carry the cursor, or the same page is read twice.
    let first = received.recv().expect("first request");
    let second = received.recv().expect("second request");
    assert!(
        !first.contains("cursor"),
        "the first page has no cursor: {first}"
    );
    assert!(
        second.contains("page2"),
        "the second request must send the cursor from the first: {second}"
    );
}

#[test]
fn a_listed_tool_reports_the_arguments_it_takes() {
    let tool = fmem_cli::mcp::ToolInfo {
        name: "search".to_owned(),
        description: "Search memory. More words here.".to_owned(),
        input_schema: Some(serde_json::json!({
            "properties": { "query": {"type": "string"}, "limit": {"type": "integer"} }
        })),
    };

    let mut names = tool.argument_names();
    names.sort();
    assert_eq!(names, vec!["limit".to_owned(), "query".to_owned()]);
}

#[test]
fn a_tool_with_no_schema_reports_no_arguments_rather_than_panicking() {
    let tool = fmem_cli::mcp::ToolInfo {
        name: "noargs".to_owned(),
        description: String::new(),
        input_schema: None,
    };

    assert!(tool.argument_names().is_empty());
}

#[tokio::test]
async fn calling_a_tool_sends_the_name_and_arguments() {
    let (url, received) = one_shot_server(
        r#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"{\"ok\":true}"}]}}"#,
    );
    let client = client_for(&url);
    let arguments =
        parse_arguments(&["name=Ferrosa".to_owned(), "limit:=3".to_owned()]).expect("valid");

    let payload = client
        .call_tool("find", arguments)
        .await
        .expect("the stub answered");

    assert_eq!(payload, serde_json::json!({"ok": true}));
    let request = received.recv().expect("a request");
    assert!(
        request.contains("\"find\""),
        "the tool name must be sent: {request}"
    );
    assert!(request.contains("Ferrosa"), "{request}");
    assert!(
        request.contains("\"limit\":3"),
        "a typed argument must arrive as a number: {request}"
    );
}

/// A tool that reports failure still returns content. That is a refusal and must not be
/// printed as a result, or an operator reads an error message as an answer.
#[tokio::test]
async fn a_tool_that_reports_an_error_is_a_failure_not_a_result() {
    let (url, _rx) = one_shot_server(
        r#"{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"unknown entity type: widget"}]}}"#,
    );

    let error = client_for(&url)
        .call_tool("ingest", serde_json::json!({}))
        .await
        .expect_err("isError true is a refusal");

    let message = format!("{error}");
    assert!(
        message.contains("unknown entity type"),
        "the server's own explanation must survive: {message}"
    );
}

/// A JSON-RPC error is the server refusing the request -- an unknown tool, a bad
/// argument. Its message is the only thing that says which argument was wrong.
#[tokio::test]
async fn a_jsonrpc_error_is_reported_with_its_message() {
    let (url, _rx) = one_shot_server(
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"unknown fusion weight key: nope_weight"}}"#,
    );

    let error = client_for(&url)
        .call_tool("search", serde_json::json!({}))
        .await
        .expect_err("a JSON-RPC error is a failure");

    assert!(
        format!("{error}").contains("unknown fusion weight key"),
        "{error}"
    );
}

/// A tool that answers in prose is still answering. Discarding non-JSON text would
/// lose the answer entirely.
#[tokio::test]
async fn a_non_json_tool_answer_is_kept_as_text() {
    let (url, _rx) = one_shot_server(
        r#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"No results found."}]}}"#,
    );

    let payload = client_for(&url)
        .call_tool("search", serde_json::json!({}))
        .await
        .expect("a prose answer is an answer");

    assert_eq!(payload, serde_json::json!("No results found."));
}

#[tokio::test]
async fn a_401_on_a_tool_call_names_the_variables_to_fix() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buffer = [0u8; 4096];
        let _ = stream.read(&mut buffer);
        let _ = stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n");
    });

    let error = client_for(&format!("http://{addr}/mcp"))
        .call_tool("find", serde_json::json!({}))
        .await
        .expect_err("401 is a failure");

    assert!(
        format!("{error}").contains("FERROSA_MEMORY_MCP_USER"),
        "an auth failure must name what to set: {error}"
    );
}

// ─── The help is checked where the operator reads it ─────────────────────────────

/// Run the compiled CLI and return the help for `args`.
fn help_for(args: &[&str]) -> String {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_fmem"))
        .args(args)
        .output()
        .expect("run fmem");
    String::from_utf8_lossy(&output.stdout).to_string()
}

/// Both `-h` and `--help` must work. They were only checked at `--help` once, and `-h`
/// is what most people type.
#[test]
fn both_short_and_long_help_work() {
    for args in [
        vec!["--help"],
        vec!["-h"],
        vec!["search", "-h"],
        vec!["call", "--help"],
    ] {
        let help = help_for(&args);
        assert!(
            help.contains("Usage:"),
            "{args:?} produced no usage block: {help}"
        );
    }
}

/// Every command has to appear in the top-level help, or it may as well not exist.
#[test]
fn the_top_level_help_lists_every_command() {
    let help = help_for(&["--help"]);

    for command in [
        "login", "status", "devices", "logout", "list", "remote", "tools", "call", "search",
    ] {
        assert!(
            help.contains(command),
            "`{command}` is missing from the top-level help: {help}"
        );
    }
}

/// The help has to show how to use the command, not only what it is for.
#[test]
fn search_help_carries_worked_examples() {
    let help = help_for(&["search", "--help"]);

    assert!(help.contains("Examples:"), "no examples section: {help}");
    // The examples must be runnable: `fmem search <query>` with real flags.
    assert!(
        help.contains("fmem search \"backpressure\" --bm25"),
        "{help}"
    );
    assert!(help.contains("--weight document_bm25_weight=4.0"), "{help}");
}

#[test]
fn call_help_carries_worked_examples() {
    let help = help_for(&["call", "--help"]);

    assert!(help.contains("Examples:"), "no examples section: {help}");
    assert!(help.contains("fmem call find --arg query="), "{help}");
    assert!(
        help.contains("name:=<json>"),
        "the argument shapes must be spelled out: {help}"
    );
}

/// The weight names are not guessable, so there has to be a way to list them.
#[test]
fn the_weight_names_can_be_listed() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_fmem"))
        .args(["search", "x", "--help-weights"])
        .output()
        .expect("run fmem");
    let listing = String::from_utf8_lossy(&output.stdout).to_string();

    assert!(
        output.status.success(),
        "listing weights must succeed without a server: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    for name in [
        "document_bm25_weight",
        "entity_content_fts_weight",
        "datalog_frontier_weight",
    ] {
        assert!(
            listing.contains(name),
            "{name} missing from the listing: {listing}"
        );
    }
}

/// `--help` must not advertise an enrollment flag as if it applied to a memory
/// command. `--controller-events` and `--parent-host-id` are enrollment-only, and
/// listing them under `search` was misleading.
#[test]
fn search_help_does_not_offer_enrollment_only_flags() {
    let help = help_for(&["search", "--help"]);

    for flag in ["--controller-events", "--parent-host-id"] {
        assert!(
            !help.contains(flag),
            "{flag} is enrollment-only and must not appear under search: {help}"
        );
    }
    // The genuinely global ones stay: --system picks which memory system to talk to.
    assert!(help.contains("--system"), "{help}");
}

/// ...but they must still be offered where they do something.
#[test]
fn login_help_offers_the_enrollment_flags() {
    let help = help_for(&["login", "--help"]);

    assert!(help.contains("--controller-events"), "{help}");
    assert!(help.contains("--parent-host-id"), "{help}");
}

// ─── The help is organised by task, not by command tree ──────────────────────────

/// The top-level help is the only page most operators read. A flat command list makes
/// them work out for themselves which command does which job, and the jobs here are not
/// guessable from the names: nothing about `remote` says "connect to another server".
#[test]
fn the_top_level_help_is_organised_into_named_sections() {
    let help = help_for(&["--help"]);

    for section in ["SETUP", "SERVERS", "SEARCHING", "SHARING", "MEMORY"] {
        assert!(
            help.contains(section),
            "the help has no {section} section: {help}"
        );
    }
}

/// Each section has to actually show the commands for that job, not just a heading.
#[test]
fn each_section_shows_its_commands_with_an_example() {
    let help = help_for(&["--help"]);

    // setup: sign in and see what this host has
    for needle in ["fmem login", "fmem status"] {
        assert!(help.contains(needle), "setup is missing `{needle}`: {help}");
    }
    // servers: adding, listing and removing remotes
    for needle in ["fmem remote add", "fmem list", "fmem remote remove"] {
        assert!(
            help.contains(needle),
            "servers is missing `{needle}`: {help}"
        );
    }
    // searching and memory
    for needle in ["fmem search", "fmem tools", "fmem call"] {
        assert!(
            help.contains(needle),
            "searching is missing `{needle}`: {help}"
        );
    }
}

/// The help must not promise a command that does not exist. Sections describing
/// sharing and removal are exactly where that happens, because the obvious command name
/// (`fmem share ...`) reads as though it should work.
#[test]
fn the_help_does_not_offer_a_command_that_does_not_exist() {
    let help = help_for(&["--help"]);

    // Every `fmem <verb>` the help prints must be a real subcommand.
    let known = [
        "fmem login",
        "fmem auth",
        "fmem status",
        "fmem devices",
        "fmem logout",
        "fmem list",
        "fmem set",
        "fmem get",
        "fmem config",
        "fmem remote",
        "fmem tools",
        "fmem call",
        // `fmem doctor` is a LOCAL read-only diagnostic: it inspects the harness
        // files on this machine and calls no server tool, so it belongs in this
        // list for the same reason `fmem status` does -- it is a real subcommand,
        // not something the server advertises.
        "fmem doctor",
        "fmem inference",
        "fmem search",
        "fmem share",
        "fmem pack",
        // Local harness configuration, not a server tool: it writes the harness's
        // own config files on this machine, so it never appears in the MCP tool
        // listing the rest of this list is cross-checked against.
        "fmem harness",
        "fmem help",
    ];
    for line in help.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("fmem ") else {
            continue;
        };
        let invocation: String = rest
            .split_whitespace()
            .take(2 - usize::from(rest.split_whitespace().count() == 1))
            .collect::<Vec<_>>()
            .join(" ");
        let invocation = format!(
            "fmem {}",
            invocation.split_whitespace().next().unwrap_or("")
        );
        assert!(
            known.iter().any(|k| invocation.starts_with(k)),
            "the help shows `{trimmed}`, which is not a real subcommand"
        );
    }
}

/// Sharing a query result IS available, and the help must show it. An earlier version of
/// this test asserted the opposite, on the belief -- from reading an incomplete tool
/// listing -- that the server had no share-create tool. It does: `note_share_create`.
#[test]
fn the_sharing_section_shows_the_share_command() {
    let help = help_for(&["--help"]);

    let sharing = help
        .split("SHARING")
        .nth(1)
        .expect("there is a SHARING section");
    let sharing = sharing
        .split("\n\n\n")
        .next()
        .unwrap_or(sharing)
        .to_lowercase();

    assert!(
        sharing.contains("fmem share"),
        "the sharing section must show how to share a query result: {sharing}"
    );
    assert!(
        sharing.contains("--revoke"),
        "and how to take a share back: {sharing}"
    );
}
