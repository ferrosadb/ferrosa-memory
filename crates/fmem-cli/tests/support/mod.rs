//! Shared fixtures for the tests that run the real `fmem` binary.
//!
//! Every test here uses a temporary `FERROSA_HOME` and, where a memory server is
//! needed, a loopback stub this module binds. Nothing reaches the network and
//! nothing touches the operator's real `~/.ferrosa`.
//!
//! Correctness: Correct when every fixture writes the exact on-disk shapes a
//! real install has, and every stub answers only on loopback.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use tempfile::TempDir;

/// Run `fmem` with a temporary root and none of the operator's own settings.
///
/// The MCP endpoint and credential variables are removed so a developer's shell
/// cannot change what a test observes.
pub fn fmem(home: &TempDir, args: &[&str]) -> Output {
    fmem_with_env(home, args, &[])
}

/// [`fmem`], with `env` set on top.
pub fn fmem_with_env(home: &TempDir, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fmem"));
    command
        .env("FERROSA_HOME", home.path())
        .env("HOME", home.path())
        .env_remove("FERROSA_MEMORY_MCP_URL")
        .env_remove("FERROSA_MEMORY_MCP_USER")
        .env_remove("FERROSA_MEMORY_MCP_PASSWORD")
        .env_remove("FERROSA_MEMORY_AUTH_HEADER");
    for (name, value) in env {
        command.env(name, value);
    }
    command.args(args).output().expect("run fmem CLI")
}

pub fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

/// Assert success, printing both streams when it is not.
pub fn ok(output: &Output) -> String {
    assert!(
        output.status.success(),
        "fmem failed\nstdout:\n{}\nstderr:\n{}",
        stdout(output),
        stderr(output)
    );
    stdout(output)
}

/// Assert failure, returning stderr.
pub fn refused(output: &Output) -> String {
    assert!(
        !output.status.success(),
        "fmem was expected to refuse\nstdout:\n{}\nstderr:\n{}",
        stdout(output),
        stderr(output)
    );
    stderr(output)
}

/// Configure a memory system on `port`, as the daemon's own config does.
pub fn configure_system(home: &TempDir, port: u16) {
    let config = home.path().join("config");
    std::fs::create_dir_all(&config).expect("config dir");
    std::fs::write(
        config.join(format!("memory-{port}.toml")),
        format!("[server]\ntransport = \"http\"\nhttp_port = {port}\n"),
    )
    .expect("write system config");
}

/// Every request a stub saw, as `METHOD PATH`, and each one's `User-Agent`
/// (empty when the request carried none).
#[derive(Clone, Default)]
pub struct Seen(Arc<Mutex<Vec<String>>>, Arc<Mutex<Vec<String>>>);

impl Seen {
    pub fn all(&self) -> Vec<String> {
        self.0.lock().expect("seen lock").clone()
    }

    /// The `User-Agent` of every request, in arrival order.
    pub fn user_agents(&self) -> Vec<String> {
        self.1.lock().expect("seen lock").clone()
    }

    pub fn count(&self, line: &str) -> usize {
        self.all()
            .iter()
            .filter(|seen| seen.as_str() == line)
            .count()
    }
}

/// One request a stub received, whole.
#[derive(Debug, Clone)]
pub struct StubRequest {
    pub method: String,
    pub path: String,
    /// Header names lowercased, values trimmed, in arrival order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl StubRequest {
    /// The first value of header `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// A loopback HTTP server answering with `route(request) -> (status, body)`.
pub fn stub_requests<F>(route: F) -> (String, Seen)
where
    F: Fn(&StubRequest) -> (u16, String) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let origin = format!("http://{}", listener.local_addr().expect("addr"));
    let seen = Seen::default();
    let record = seen.clone();
    std::thread::spawn(move || {
        // Bounded: no test here makes more than a handful of requests.
        for stream in listener.incoming().take(64) {
            let Ok(stream) = stream else { continue };
            serve(stream, &route, &record);
        }
    });
    (origin, seen)
}

fn serve<F>(mut stream: TcpStream, route: &F, seen: &Seen)
where
    F: Fn(&StubRequest) -> (u16, String),
{
    let mut raw = Vec::new();
    let mut buffer = [0u8; 4096];
    // Read the head, then exactly Content-Length bytes of body.
    let head_end = loop {
        let n = stream.read(&mut buffer).unwrap_or(0);
        if n == 0 {
            return;
        }
        raw.extend_from_slice(&buffer[..n]);
        if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
    let length = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    while raw.len() < head_end + length {
        let n = stream.read(&mut buffer).unwrap_or(0);
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buffer[..n]);
    }
    let mut parts = head.lines().next().unwrap_or_default().split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    seen.0
        .lock()
        .expect("seen lock")
        .push(format!("{method} {path}"));
    let user_agent = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("user-agent")
                .then(|| v.trim().to_string())
        })
        .unwrap_or_default();
    seen.1.lock().expect("seen lock").push(user_agent);
    let headers = head
        .lines()
        .skip(1)
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            Some((k.trim().to_ascii_lowercase(), v.trim().to_string()))
        })
        .collect();
    let body_end = raw.len().min(head_end + length);
    let request = StubRequest {
        method,
        path,
        headers,
        body: raw[head_end..body_end].to_vec(),
    };
    let (status, body) = route(&request);
    let response = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(response.as_bytes())
        .expect("write response");
}

/// A JSON-RPC `result` envelope answering request `body`'s id.
pub fn rpc_result(body: &[u8], result: serde_json::Value) -> String {
    let request: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": result}).to_string()
}

/// Write `config/servers.toml` with `server` as the default.
pub fn set_default_server(home: &TempDir, server: &str) {
    std::fs::create_dir_all(home.path().join("config")).expect("config dir");
    std::fs::write(
        home.path().join("config").join("servers.toml"),
        format!("schema_version = 2\n\n[default]\nserver = \"{server}\"\n"),
    )
    .expect("write servers.toml");
}
