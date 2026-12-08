//! Shared fixtures for the server-registry and multi-console tests.
//!
//! Every test here runs the real `fmem` binary against a temporary
//! `FERROSA_HOME` and, where a console or gateway is needed, against a loopback
//! stub this module binds. Nothing reaches the network and nothing touches the
//! operator's real `~/.ferrosa`.
//!
//! Correctness: Correct when every fixture writes the exact on-disk shapes a
//! real install has, and every stub answers only on loopback.
//! Last revised: 2026-10-15
//! Last changed: Created for multi-console enrollment and the server registry.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use tempfile::TempDir;

/// Run `fmem` with a temporary root and none of the operator's own settings.
///
/// The console and gateway variables are removed so a developer's shell
/// cannot change what a test observes.
pub fn fmem(home: &TempDir, args: &[&str]) -> Output {
    fmem_with_env(home, args, &[])
}

/// [`fmem`], with `env` set on top. The MCP endpoint and credential variables
/// are cleared first, so only what a test sets is seen.
pub fn fmem_with_env(home: &TempDir, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fmem"));
    command
        .env("FERROSA_HOME", home.path())
        .env("HOME", home.path())
        .env_remove("FMEM_CONSOLE_URL")
        .env_remove("FMEM_GATEWAY_URL")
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

pub fn devices_dir(home: &TempDir) -> PathBuf {
    home.path().join("config").join("devices")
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

/// Give `port` a device key, returning its fingerprint.
pub fn make_key(home: &TempDir, port: u16) -> String {
    let dir = devices_dir(home);
    std::fs::create_dir_all(&dir).expect("devices dir");
    let identity = ferrosa_memory_core::device_key::keygen(&dir.join(format!("{port}.json")))
        .expect("generate a device key");
    identity.public_identity().public_key_fingerprint.0
}

/// A v1 enrollment record, byte-for-byte the shape fmem 0.30 writes.
pub fn v1_record(contract: &str, port: u16, fingerprint: &str, console: &str) -> String {
    format!(
        "{{\n  \"contract\": \"{contract}\",\n  \"system_port\": {port},\n  \
         \"device_id\": \"{}\",\n  \"fingerprint\": \"{fingerprint}\",\n  \
         \"kind\": \"memory\",\n  \"label\": \"studio:{port}\",\n  \
         \"email\": \"ben@example.test\",\n  \"console_url\": \"{console}\"\n}}",
        uuid::Uuid::new_v4()
    )
}

/// Write a v1 record at `config/devices/<file>`, returning its path.
pub fn write_record(home: &TempDir, file: &str, body: &str) -> PathBuf {
    let path = devices_dir(home).join(file);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(&path, body).expect("write record");
    path
}

pub fn read_json(path: &Path) -> serde_json::Value {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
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

/// A loopback HTTP server answering with `route(method, path) -> (status, body)`.
pub fn stub<F>(route: F) -> (String, Seen)
where
    F: Fn(&str, &str) -> (u16, String) + Send + 'static,
{
    stub_requests(move |request: &StubRequest| route(&request.method, &request.path))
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

/// A loopback HTTP server whose route sees the headers and body too.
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

/// A console that approves every grant at once, binding `fingerprint`.
///
/// `gateway` is what it reports as `memory_gateway_url` on the approved poll;
/// `None` models today's console, which reports none. It does not serve
/// `GET /v1/device-auth/config` (404), like a console older than that route.
pub fn fake_console(fingerprint: &str, gateway: Option<&str>) -> (String, Seen) {
    fake_console_with_config(fingerprint, gateway, None)
}

/// [`fake_console`], also serving `GET /v1/device-auth/config` with
/// `{"memory_gateway_url": config}` when `config` is given (404 otherwise).
pub fn fake_console_with_config(
    fingerprint: &str,
    gateway: Option<&str>,
    config: Option<&str>,
) -> (String, Seen) {
    let fingerprint = fingerprint.to_string();
    let gateway = gateway.map(str::to_string);
    let config = config.map(str::to_string);
    let device_id = uuid::Uuid::new_v4().to_string();
    stub(move |method, path| match (method, path) {
        ("POST", "/v1/device-auth/start") => (
            200,
            serde_json::json!({
                "device_code": "secret-device-code",
                "user_code": "ABCD-EFGH",
                "verification_uri": "http://console.invalid/d",
                "verification_uri_complete": "http://console.invalid/d/ABCD-EFGH",
                "expires_in": 30,
                "interval": 1,
            })
            .to_string(),
        ),
        ("POST", "/v1/device-auth/poll") => {
            let mut body = serde_json::json!({
                "status": "approved",
                "device_id": device_id,
                "fingerprint": fingerprint,
                "email": "ben@example.test",
            });
            if let Some(gateway) = &gateway {
                body["memory_gateway_url"] = serde_json::Value::String(gateway.clone());
            }
            (200, body.to_string())
        }
        ("GET", "/v1/device-auth/config") => match &config {
            Some(url) => (
                200,
                serde_json::json!({ "memory_gateway_url": url }).to_string(),
            ),
            None => (404, "{\"error\":\"not found\"}".to_string()),
        },
        _ => (404, "{\"error\":\"not found\"}".to_string()),
    })
}

/// What a [`fake_gateway`] saw: each request, and whether its device
/// signature verified (`Err` carries why not).
pub type GatewayLog = Arc<Mutex<Vec<(StubRequest, Result<(), String>)>>>;

/// A memory gateway that authenticates like the real one's v1 device path:
/// the four `X-Device-*` headers, the signature over method, path and body
/// hash, a 120 s window, and a nonce used once. An unverified request is
/// answered `401 device_authentication_failed`, as the gateway does; a
/// verified one gets `answer(request)`.
///
/// `key` is the device key file whose public half the gateway "registered".
pub fn fake_gateway<F>(key: &Path, answer: F) -> (String, GatewayLog)
where
    F: Fn(&StubRequest) -> (u16, String) + Send + 'static,
{
    let public = ferrosa_memory_core::device_key::load_identity(key)
        .expect("load the registered device key")
        .public_identity();
    let log: GatewayLog = Arc::default();
    let record = Arc::clone(&log);
    let nonces = Mutex::new(std::collections::HashSet::new());
    let (origin, _seen) = stub_requests(move |request| {
        let verdict = verify_device(&public, request, &nonces);
        record
            .lock()
            .expect("gateway log")
            .push((request.clone(), verdict.clone()));
        match verdict {
            Ok(()) => answer(request),
            Err(_) => (
                401,
                "{\"error\":\"device_authentication_failed\"}".to_string(),
            ),
        }
    });
    (origin, log)
}

fn verify_device(
    public: &ferrosa_memory_core::remote_identity::InstancePublicIdentity,
    request: &StubRequest,
    nonces: &Mutex<std::collections::HashSet<String>>,
) -> Result<(), String> {
    let header = |name: &str| {
        request
            .header(name)
            .map(str::to_string)
            .ok_or_else(|| format!("missing {name}"))
    };
    let signed = ferrosa_memory_core::device_request::SignedHeaders {
        fingerprint: header("X-Device-Fingerprint")?,
        timestamp: header("X-Device-Timestamp")?,
        nonce: header("X-Device-Nonce")?,
        signature: header("X-Device-Signature")?,
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;
    ferrosa_memory_core::device_request::verify_request(
        public,
        &request.method,
        &request.path,
        &request.body,
        &signed,
        now,
    )
    .map_err(|e| e.to_string())?;
    if !nonces.lock().expect("nonces").insert(signed.nonce.clone()) {
        return Err("nonce replayed".to_string());
    }
    Ok(())
}

/// A JSON-RPC `result` envelope answering request `body`'s id.
pub fn rpc_result(body: &[u8], result: serde_json::Value) -> String {
    let request: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": result}).to_string()
}

/// Record an enrollment of `port` with `console`, whose gateway is `gateway`,
/// as the system's primary record. Returns its server id.
pub fn enroll_with_gateway(
    home: &TempDir,
    port: u16,
    fingerprint: &str,
    console: &str,
    gateway: Option<&str>,
) -> String {
    let mut record: serde_json::Value = serde_json::from_str(&v1_record(
        "ferrosa-memory.enrollment.v1",
        port,
        fingerprint,
        console,
    ))
    .expect("record json");
    if let Some(gateway) = gateway {
        record["gateway_url"] = serde_json::Value::String(gateway.to_string());
        record["gateway_source"] = serde_json::Value::String("console".to_string());
    }
    write_record(
        home,
        &format!("{port}.enrollment.json"),
        &record.to_string(),
    );
    format!(
        "{}@{port}",
        console
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/')
    )
}

/// Write `config/servers.toml` with `default` (and an optional tenant).
pub fn set_default_server(home: &TempDir, default: &str, tenant: Option<&str>) {
    let tenant = tenant
        .map(|t| format!("tenant = \"{t}\"\n"))
        .unwrap_or_default();
    std::fs::create_dir_all(home.path().join("config")).expect("config dir");
    std::fs::write(
        home.path().join("config").join("servers.toml"),
        format!("schema_version = 2\n\n[default]\nserver = \"{default}\"\n{tenant}"),
    )
    .expect("write servers.toml");
}

/// The `host:port` an origin like `http://127.0.0.1:5555` is named by in ids.
pub fn host_of(origin: &str) -> String {
    origin.trim_start_matches("http://").to_string()
}
