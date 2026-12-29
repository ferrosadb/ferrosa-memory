//! Process-level tests: the server must fail loud, in one line, when its
//! config cannot be found, and must never fall back to a built-in default
//! server unless `--allow-default-config` was passed.

use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_ferrosa-memory-mcp");
const VALID_CONFIG: &str = "[ferrosa]\ncontact_points = [\"127.0.0.1:1\"]\n";

/// A command with an isolated cwd and HOME, so no stray config is discoverable.
fn isolated(home: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn run_to_exit(mut cmd: Command) -> Output {
    let mut child = cmd.spawn().expect("spawn ferrosa-memory-mcp");
    drop(child.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            return child.wait_with_output().expect("collect output");
        }
        assert!(
            Instant::now() < deadline,
            "process did not exit; it should have failed at startup"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn assert_one_line_failure(out: &Output) {
    let err = stderr_of(out);
    assert!(!out.status.success(), "must exit non-zero; stderr: {err}");
    assert!(!err.contains("panicked"), "must not panic: {err}");
    let lines = err
        .lines()
        .filter(|l| l.starts_with("ferrosa-memory-mcp: startup error:"))
        .count();
    assert_eq!(lines, 1, "exactly one startup error line expected: {err}");
}

/// Start the process and return it if it is still running after `settle`.
fn start_and_settle(mut cmd: Command, settle: Duration) -> Child {
    let mut child = cmd.spawn().expect("spawn ferrosa-memory-mcp");
    std::thread::sleep(settle);
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "process exited during startup"
    );
    child
}

fn kill_and_read_stderr(mut child: Child) -> String {
    child.kill().expect("kill child");
    let mut err = String::new();
    child
        .stderr
        .take()
        .expect("stderr piped")
        .read_to_string(&mut err)
        .expect("read stderr");
    child.wait().expect("reap child");
    err
}

#[test]
fn unknown_argument_is_rejected() {
    let home = tempfile::tempdir().unwrap();
    let mut cmd = isolated(home.path());
    cmd.arg("serve");
    let out = run_to_exit(cmd);
    assert_one_line_failure(&out);
    assert!(stderr_of(&out).contains("serve"), "{}", stderr_of(&out));
}

#[test]
fn missing_config_flag_file_is_a_startup_error_naming_the_path() {
    let home = tempfile::tempdir().unwrap();
    let gone = home.path().join("gone.toml");
    let mut cmd = isolated(home.path());
    cmd.arg("--config").arg(&gone);
    let out = run_to_exit(cmd);
    assert_one_line_failure(&out);
    assert!(stderr_of(&out).contains(&gone.display().to_string()));
}

#[test]
fn missing_config_flag_file_errors_even_with_allow_default_config() {
    let home = tempfile::tempdir().unwrap();
    let gone = home.path().join("gone.toml");
    let mut cmd = isolated(home.path());
    cmd.arg(format!("--config={}", gone.display()))
        .arg("--allow-default-config");
    let out = run_to_exit(cmd);
    assert_one_line_failure(&out);
}

#[test]
fn env_config_set_but_missing_is_a_startup_error() {
    let home = tempfile::tempdir().unwrap();
    let gone = home.path().join("gone.toml");
    let mut cmd = isolated(home.path());
    cmd.env("FERROSA_MEMORY_CONFIG", &gone);
    let out = run_to_exit(cmd);
    assert_one_line_failure(&out);
    let err = stderr_of(&out);
    assert!(err.contains("FERROSA_MEMORY_CONFIG"), "{err}");
    assert!(err.contains(&gone.display().to_string()), "{err}");
}

#[test]
fn no_config_anywhere_is_a_startup_error_listing_locations_and_no_default() {
    let home = tempfile::tempdir().unwrap();
    let out = run_to_exit(isolated(home.path()));
    assert_one_line_failure(&out);
    let err = stderr_of(&out);
    for needle in [
        "--config",
        "FERROSA_MEMORY_CONFIG",
        "ferrosa-memory.toml",
        "memory.toml",
    ] {
        assert!(err.contains(needle), "missing {needle}: {err}");
    }
    assert!(!err.contains("using defaults"), "{err}");
}

/// The installed launchd job passes no arguments and sets the env var.
#[test]
fn launchd_style_start_with_env_config_still_works() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("ferrosa-memory-launchd.toml");
    std::fs::write(&cfg, VALID_CONFIG).unwrap();
    let mut cmd = isolated(home.path());
    cmd.env("FERROSA_MEMORY_CONFIG", &cfg);
    let child = start_and_settle(cmd, Duration::from_millis(2000));
    let err = kill_and_read_stderr(child);
    assert!(!err.contains("startup error"), "{err}");
}

#[test]
fn config_flag_with_existing_file_starts() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("flag.toml");
    std::fs::write(&cfg, VALID_CONFIG).unwrap();
    let mut cmd = isolated(home.path());
    cmd.arg("--config").arg(&cfg);
    let child = start_and_settle(cmd, Duration::from_millis(2000));
    let err = kill_and_read_stderr(child);
    assert!(!err.contains("startup error"), "{err}");
}

/// Start a server on `cfg` from a folder of its own, as each agent session does,
/// wait until its log says it is serving, and return the tenant it named.
fn served_tenant(home: &Path, cfg: &Path) -> String {
    let project = tempfile::tempdir().unwrap();
    let mut cmd = isolated(home);
    cmd.current_dir(project.path())
        .arg("--debug")
        .arg("--config")
        .arg(cfg);
    let mut child = cmd.spawn().expect("spawn ferrosa-memory-mcp");
    let log = project.path().join("logs").join("memory-mcp.log");
    let deadline = Instant::now() + Duration::from_secs(30);
    let text = loop {
        // Absent until the server opens it.
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        if text.contains("serving on stdio") || Instant::now() >= deadline {
            break text;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    child.kill().expect("kill child");
    child.wait().expect("reap child");
    let line = text
        .lines()
        .find(|line| line.contains("serving on stdio"))
        .unwrap_or_else(|| panic!("never served: {text}"));
    line.split(|c: char| !(c.is_ascii_hexdigit() || c == '-'))
        .find(|word| word.len() == 36)
        .unwrap_or_else(|| panic!("no tenant in: {line}"))
        .to_owned()
}

/// Each agent session starts its own server. They must share one memory.
#[test]
fn every_start_with_the_same_config_serves_the_same_tenant() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("ferrosa-memory.toml");
    std::fs::write(&cfg, VALID_CONFIG).unwrap();
    let first = served_tenant(home.path(), &cfg);
    assert_eq!(served_tenant(home.path(), &cfg), first);
    let saved = std::fs::read_to_string(home.path().join("ferrosa-memory.tenant-id")).unwrap();
    assert_eq!(saved.trim(), first);
}

#[test]
fn a_damaged_saved_tenant_stops_the_start() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("ferrosa-memory.toml");
    std::fs::write(&cfg, VALID_CONFIG).unwrap();
    std::fs::write(home.path().join("ferrosa-memory.tenant-id"), "junk").unwrap();
    let mut cmd = isolated(home.path());
    cmd.arg("--config").arg(&cfg);
    let out = run_to_exit(cmd);
    assert_one_line_failure(&out);
    assert!(stderr_of(&out).contains("ferrosa-memory.tenant-id"));
}

/// Collect a running child's stderr on a thread, so a slow debug-binary start
/// under parallel tests cannot race the assertion.
fn collect_stderr(child: &mut Child) -> Arc<Mutex<Vec<u8>>> {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let mut pipe = child.stderr.take().expect("stderr piped");
    let writer = Arc::clone(&sink);
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => writer
                    .lock()
                    .expect("sink lock")
                    .extend_from_slice(&buf[..n]),
                Err(e) => panic!("reading child stderr failed: {e}"),
            }
        }
    });
    sink
}

fn wait_for_stderr(sink: &Arc<Mutex<Vec<u8>>>, needle: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let text = String::from_utf8_lossy(&sink.lock().expect("sink lock")).into_owned();
        if text.contains(needle) || Instant::now() >= deadline {
            return text;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn allow_default_config_starts_and_warns_loudly_with_the_reason() {
    let home = tempfile::tempdir().unwrap();
    let mut cmd = isolated(home.path());
    cmd.arg("--allow-default-config");
    let mut child = cmd.spawn().expect("spawn ferrosa-memory-mcp");
    let sink = collect_stderr(&mut child);
    let err = wait_for_stderr(&sink, "DEVELOPMENT ONLY");
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "exited: {err}"
    );
    child.kill().expect("kill child");
    child.wait().expect("reap child");
    assert!(err.contains("--allow-default-config"), "{err}");
    assert!(err.contains("localhost:19042"), "{err}");
    assert!(err.contains("no memory config found"), "{err}");
}

#[test]
fn readiness_names_pending_contract_even_with_a_listening_database_socket() {
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    // The port is really listening, but deliberately never speaks CQL. That
    // distinguishes process/socket liveness from the authenticated contract.
    let database = TcpListener::bind("127.0.0.1:0").unwrap();
    let database_port = database.local_addr().unwrap().port();
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = http.local_addr().unwrap();
    drop(http);
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("readiness.toml");
    let auth = home.path().join("auth.toml");
    std::fs::write(&auth, concat!(
        "[[principal]]\nusername = \"readiness-fixture\"\n",
        "password_sha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"\n",
        "tenant_id = \"11111111-1111-4111-8111-111111111111\"\n",
    )).unwrap();
    std::fs::write(&config, format!(
        "[server]\ntransport = \"http\"\nbind_addr = \"127.0.0.1\"\nhttp_port = {}\nauth_file = \"{}\"\n\
         [ferrosa]\ncontact_points = [\"127.0.0.1:{database_port}\"]\n\
         [judge]\nenabled = false\n[consolidation]\nenabled = false\n\
         [viz]\nenabled = false\n",
        address.port(), auth.display()
    )).unwrap();
    let parsed =
        ferrosa_memory_core::config::parse_config(&std::fs::read_to_string(&config).unwrap())
            .unwrap();
    ferrosa_memory_core::config::validate_shared_http_config(&parsed)
        .expect("fixture must meet actual HTTP startup requirements");
    ferrosa_memory_core::auth::FileAuthValidator::from_path(auth.to_str().unwrap())
        .expect("fixture auth must decode before process start");
    struct Process(Child);
    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let stderr = tempfile::tempfile().unwrap();
    let mut command = isolated(home.path());
    command
        .arg("--config")
        .arg(config)
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr.try_clone().unwrap()));
    let mut process = Process(command.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut stream = loop {
        if let Some(status) = process.0.try_wait().unwrap() {
            let mut diagnostic = String::new();
            use std::io::Seek;
            let mut copy = stderr.try_clone().unwrap();
            copy.rewind().unwrap();
            copy.take(16 * 1024)
                .read_to_string(&mut diagnostic)
                .unwrap();
            panic!("server must remain live during pending startup: {status}; {diagnostic}");
        }
        match TcpStream::connect_timeout(&address, Duration::from_secs(1)) {
            Ok(stream) => break stream,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            Err(error) => {
                panic!("HTTP startup did not answer within existing startup budget: {error}")
            }
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .write_all(b"GET /healthz/ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    stream
        .take(16 * 1024)
        .read_to_string(&mut response)
        .unwrap();
    assert!(
        response.starts_with("HTTP/1.1 503"),
        "pending dependency must be not-ready: {response}"
    );
    let body = response.split_once("\r\n\r\n").unwrap().1;
    let report: serde_json::Value = serde_json::from_str(body)
        .unwrap_or_else(|error| panic!("readiness must name its actual pending stages, not only a boolean/text: {error}; {body}"));
    assert_eq!(report["ready"], false);
    assert!(
        report["phase"]
            .as_str()
            .is_some_and(|phase| !phase.is_empty() && phase != "ready")
    );
    assert_eq!(report["checks"]["runtime_session"], false);
    assert!(
        report["checks"]["application_read"].is_null(),
        "unobserved is not a successful or failed read"
    );
    assert!(report["checks"]["registry_read"].is_null());
    assert!(report["phase_elapsed_ms"].is_u64());
}
