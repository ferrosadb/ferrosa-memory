//! HTTP+SSE transport for remote MCP clients.
//!
//! Provides an HTTP server that accepts MCP JSON-RPC requests via POST
//! and streams responses. Supports HTTP Basic auth for tenant identification.
//!
//! Last revised: 2026-10-20
//! Last changed: Added persistent search review and reserved relevant skills.
//!
//! ## Endpoints
//!
//! - `POST /mcp` — JSON-RPC request/response and Streamable HTTP subscription streams
//! - `GET /metrics` — Prometheus metrics scrape
//! - `GET /version` — `{"version": "<semver>", "git_sha": "<sha>" | null}` (no auth)
//! - `GET /health` — plain-text `ok` (no auth)
//! - `GET /healthz/live` — Liveness check
//! - `GET /healthz/ready` — Readiness check
//! - `GET /viz` — Memory graph visualizer HTML (served on viz port)
//! - `GET /viz/ws` — WebSocket for live graph events (served on viz port)
//! - `GET /subscribe/anomalies` — SSE stream of anomaly alerts (served on viz port)
//!
//! ## Security
//!
//! - TLS required in production (configurable)
//! - HTTP Basic auth extracts tenant_id
//! - Connection limit per source IP (FMEA F30)
//! - Idle connection timeout

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use base64::Engine as _;
use futures_util::SinkExt;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use uuid::Uuid;

use crate::auth;
use crate::dispatch;
use crate::metrics::MemoryMetrics;
use crate::storage::Storage;
use crate::types::TenantContext;
use crate::viz::{self, EventBus, VizEdge, VizEvent};

/// Static HTML for the visualization dashboard.
const VIZ_HTML: &str = include_str!("../assets/viz.html");
/// Static HTML for the authenticated operator workbench.
const WORKBENCH_HTML: &str = include_str!("../assets/workbench.html");

#[derive(Clone, Debug)]
pub struct ShellRouteConfig {
    pub workbench_scheme: String,
    pub workbench_port: u16,
    pub viz_scheme: String,
    pub viz_port: u16,
}

impl Default for ShellRouteConfig {
    fn default() -> Self {
        Self {
            workbench_scheme: "https".into(),
            workbench_port: 18765,
            viz_scheme: "http".into(),
            viz_port: 18766,
        }
    }
}

fn render_shell_html(template: &str, routes: &ShellRouteConfig) -> String {
    template
        .replace("@@FMEM_VIZ_SCHEME@@", &routes.viz_scheme)
        .replace("@@FMEM_VIZ_PORT@@", &routes.viz_port.to_string())
        .replace("@@FMEM_WORKBENCH_SCHEME@@", &routes.workbench_scheme)
        .replace(
            "@@FMEM_WORKBENCH_PORT@@",
            &routes.workbench_port.to_string(),
        )
}

fn render_workbench_html(routes: &ShellRouteConfig) -> String {
    render_shell_html(WORKBENCH_HTML, routes)
}

fn render_viz_html(routes: &ShellRouteConfig) -> String {
    render_shell_html(VIZ_HTML, routes)
}

fn origin_for_host(scheme: &str, host: &str, port: u16) -> String {
    format!("{scheme}://{host}:{port}")
}

/// Optional sanitized readiness snapshot provider.
pub type ReadinessReporter = dyn Fn() -> crate::readiness::ReadinessReport + Send + Sync;

/// Credential validator: takes (username, password), returns tenant_id if valid.
pub type CredentialValidator = dyn Fn(&str, &str) -> Option<uuid::Uuid> + Send + Sync;

/// Answers `/healthz/ready`: `Ok(())` when ready, otherwise the unmet
/// condition. The 503 body names it, so "not ready" for hours is diagnosable
/// without the daemon's log (t_8056ef46).
pub type ReadinessChecker = dyn Fn() -> Result<(), String> + Send + Sync;

struct ConnectionContext<'a> {
    readiness_reporter: Option<&'a ReadinessReporter>,
    metrics: &'a MemoryMetrics,
    credential_validator: &'a CredentialValidator,
    readiness_checker: &'a ReadinessChecker,
    shell_routes: &'a ShellRouteConfig,
    session: &'a dispatch::SessionState,
    request_budget: std::time::Duration,
}

/// Per-IP connection rate limiter.
///
/// Tracks connection counts per source IP within a rolling one-minute window.
/// When an IP exceeds its budget, subsequent connections are rejected until the
/// window resets.
///
/// A budget of `None` means unlimited, and is handled before any bookkeeping:
/// an unlimited IP never gets an entry in the map, so the default loopback
/// configuration accumulates no state for a client it is not policing.
///
/// A budget of `Some(0)` blocks the address outright. That is how an operator
/// bans a caller: give it a zero override and every connection is refused
/// while other addresses are unaffected.
pub struct RateLimiter {
    limits: Mutex<HashMap<IpAddr, (usize, Instant)>>,
    max_per_minute: Option<usize>,
    /// Per-IP budgets that override the default, so one server can serve
    /// several rate tiers and block individual addresses.
    overrides: HashMap<IpAddr, Option<usize>>,
}

impl RateLimiter {
    /// Create a rate limiter allowing `max_per_minute` connections per IP:
    /// `None` is unlimited, `Some(0)` blocks every connection.
    pub fn new(max_per_minute: Option<usize>) -> Self {
        Self::with_overrides(max_per_minute, HashMap::new())
    }

    /// Create a rate limiter with per-IP overrides on top of a default.
    pub fn with_overrides(
        max_per_minute: Option<usize>,
        overrides: HashMap<IpAddr, Option<usize>>,
    ) -> Self {
        Self {
            limits: Mutex::new(HashMap::new()),
            max_per_minute,
            overrides,
        }
    }

    /// The budget applying to `ip`: its own tier, else the default.
    fn limit_for(&self, ip: IpAddr) -> Option<usize> {
        self.overrides
            .get(&ip)
            .copied()
            .unwrap_or(self.max_per_minute)
    }

    /// Check whether a connection from `ip` should be allowed.
    ///
    /// Returns `true` if the connection is within the rate limit, `false` if
    /// the IP has exceeded it. Automatically resets the counter when the
    /// one-minute window expires.
    pub fn check(&self, ip: IpAddr) -> bool {
        let Some(limit) = self.limit_for(ip) else {
            return true;
        };

        let mut limits = self.limits.lock().expect("rate limiter lock poisoned");
        let now = Instant::now();
        let entry = limits.entry(ip).or_insert((0, now));

        // Reset window if more than 60 seconds have elapsed
        if now.duration_since(entry.1).as_secs() >= 60 {
            entry.0 = 0;
            entry.1 = now;
        }

        entry.0 += 1;
        entry.0 <= limit
    }
}

/// Load a TLS acceptor from PEM certificate and key files.
///
/// Reads the certificate chain and private key, then constructs a
/// Upper bound on a single TLS handshake. The accept loop is sequential
/// (Storage trait futures aren't Send-bounded — see `serve_http`'s doc),
/// so an unbounded `acceptor.accept(...)` makes one stalled client a
/// denial of service for every subsequent client. 10s is generous for
/// any legitimate TLS handshake on loopback / LAN and tight enough to
/// recover from rogue or half-closed connections within one retry of a
/// typical client.
const TLS_ACCEPT_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

/// Upper bound on request bytes read from the socket. 8 MiB is well
/// above any real MCP payload and well below anything that would
/// pressure RAM on a per-connection basis under spawned tasks.
const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
const VIZ_DERIVED_FACT_CHUNK_SIZE: usize = 128;
const VIZ_STREAM_IDLE_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// Default test request budget matching the production config default.
#[cfg(test)]
const DEFAULT_REQUEST_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

/// Run a future that yields `std::io::Result<T>` under a timeout budget.
/// Factored out so the timeout contract can be unit-tested without
/// constructing a real TLS stack: pass in `std::future::pending()` and
/// assert the timeout branch fires. Used by the TLS accept path to keep
/// the sequential accept loop from wedging on a stalled handshake.
async fn run_with_budget<F, T>(
    op: &'static str,
    fut: F,
    budget: std::time::Duration,
) -> anyhow::Result<T>
where
    F: std::future::Future<Output = std::io::Result<T>>,
{
    match tokio::time::timeout(budget, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(anyhow::anyhow!("{op} error: {e}")),
        Err(_) => Err(anyhow::anyhow!("{op} timed out after {budget:?}")),
    }
}

/// Whether a rate-limited connection should be answered with a plaintext
/// HTTP 429.
///
/// Only for plaintext HTTP. Under TLS the peer is still negotiating the
/// handshake and expects a TLS ServerHello; writing plaintext HTTP to the raw
/// socket corrupts the handshake and hangs the client. Such connections are
/// dropped instead.
fn rate_limited_should_send_plaintext_429(tls_enabled: bool) -> bool {
    !tls_enabled
}

// POSIX `accept(2)` errno values — identical on macOS and Linux.
const EBADF: i32 = 9; // listener fd is not valid
const EINVAL: i32 = 22; // listener is not listening / bad argument
const ENFILE: i32 = 23; // system-wide fd table full
const EMFILE: i32 = 24; // per-process fd table full

/// Whether an `accept()` error should terminate the accept loop.
///
/// Only a broken *listener* fd (`EBADF`/`EINVAL`) is fatal. Every other error
/// is per-connection or transient (peer aborted before accept, fd/buffer
/// pressure, `EINTR`) and must not stop the server from accepting future
/// connections.
fn is_fatal_accept_error(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(EBADF) | Some(EINVAL))
}

/// File-descriptor exhaustion (`EMFILE`/`ENFILE`): keep accepting, but back off
/// briefly so the loop doesn't spin while descriptors are freed.
fn is_fd_exhaustion(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(EMFILE) | Some(ENFILE))
}

async fn accept_tls_with_budget<IO>(
    acceptor: &tokio_rustls::TlsAcceptor,
    stream: IO,
    budget: std::time::Duration,
) -> anyhow::Result<tokio_rustls::server::TlsStream<IO>>
where
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    run_with_budget("tls handshake", acceptor.accept(stream), budget).await
}

/// `tokio_rustls::TlsAcceptor` suitable for wrapping TCP streams.
fn load_tls_acceptor(cert_path: &str, key_path: &str) -> anyhow::Result<tokio_rustls::TlsAcceptor> {
    use std::fs::File;
    use std::io::BufReader;
    use tokio_rustls::rustls;
    use tokio_rustls::rustls::pki_types::pem::{self, PemObject};

    // reqwest and tokio-rustls can pull rustls into the same test/runtime
    // graph with multiple crypto-provider features enabled. Pick one
    // process-wide provider deterministically before constructing TLS configs.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let cert_file = File::open(cert_path)
        .map_err(|e| anyhow::anyhow!("failed to open cert file {cert_path}: {e}"))?;
    let mut cert_reader = BufReader::new(cert_file);
    let certs: Vec<rustls::pki_types::CertificateDer<'static>> =
        rustls::pki_types::CertificateDer::pem_reader_iter(&mut cert_reader)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| anyhow::anyhow!("failed to parse certificates: {e}"))?;

    if certs.is_empty() {
        return Err(anyhow::anyhow!("no certificates found in {cert_path}"));
    }

    let key_file = File::open(key_path)
        .map_err(|e| anyhow::anyhow!("failed to open key file {key_path}: {e}"))?;
    let mut key_reader = BufReader::new(key_file);
    let key =
        rustls::pki_types::PrivateKeyDer::from_pem_reader(&mut key_reader).map_err(
            |e| match e {
                pem::Error::NoItemsFound => anyhow::anyhow!("no private key found in {key_path}"),
                e => anyhow::anyhow!("failed to parse private key: {e}"),
            },
        )?;

    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| anyhow::anyhow!("TLS config error: {e}"))?;

    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

/// HTTP server configuration.
pub struct HttpConfig {
    pub bind_addr: String,
    pub port: u16,
    pub request_budget: std::time::Duration,
    pub require_tls: bool,
    pub cert_path: Option<String>,
    pub key_path: Option<String>,
    pub readiness_checker: Arc<ReadinessChecker>,
    pub shell_routes: ShellRouteConfig,
    pub session: Arc<dispatch::SessionState>,
    /// Connections allowed per minute per client IP before HTTP 429. `None`
    /// is unlimited (the default for a loopback bind); `Some(0)` blocks.
    pub rate_limit_per_minute: Option<usize>,
    /// Per-IP budgets overriding `rate_limit_per_minute`, for rate tiers and
    /// for blocking individual addresses.
    pub rate_limit_overrides: HashMap<IpAddr, Option<usize>>,
}

/// Public query surfaces available to the authenticated operator workbench.
///
/// CQL and SPARQL should forward to the public Ferrosa interfaces. Datalog
/// remains ferrosa-memory-owned and is handled locally.
#[allow(clippy::manual_async_fn)]
pub trait OperatorQuerySurface: Send + Sync {
    fn cql_query_passthrough(
        &self,
        ctx: &TenantContext,
        query: &str,
        limit: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Value>> + Send;

    fn sparql_query_passthrough(
        &self,
        ctx: &TenantContext,
        query: &str,
        limit: usize,
    ) -> impl std::future::Future<Output = anyhow::Result<Value>> + Send;
}

/// Run the HTTP transport server.
///
/// Each accepted TCP connection is handed to a `tokio::spawn`ed task
/// that performs the TLS handshake (if configured) and runs the
/// request under the configured request budget. The accept loop itself does no
/// per-request work — it only rate-limits and hands off — so a
/// stalled handshake, slow storage call, or multi-packet client never
/// blocks other clients.
///
/// All connections are rate-limited to 50 per IP per minute (FMEA F30).
pub async fn serve_http<S: Storage + OperatorQuerySurface + 'static>(
    config: HttpConfig,
    storage: Arc<S>,
    metrics: Arc<MemoryMetrics>,
    credential_validator: Arc<CredentialValidator>,
) -> anyhow::Result<()> {
    serve_http_with_readiness_report(config, storage, metrics, credential_validator, None).await
}

/// Serve HTTP with an optional structured readiness snapshot. Existing callers
/// retain the readiness callback and text responses through `serve_http`.
pub async fn serve_http_with_readiness_report<S: Storage + OperatorQuerySurface + 'static>(
    config: HttpConfig,
    storage: Arc<S>,
    metrics: Arc<MemoryMetrics>,
    credential_validator: Arc<CredentialValidator>,
    readiness_reporter: Option<Arc<ReadinessReporter>>,
) -> anyhow::Result<()> {
    let tls_acceptor = if config.require_tls {
        let cert = config.cert_path.as_deref().ok_or_else(|| {
            anyhow::anyhow!("require_tls is true but cert_path is not configured")
        })?;
        let key = config
            .key_path
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("require_tls is true but key_path is not configured"))?;
        let acceptor = load_tls_acceptor(cert, key)?;
        tracing::info!("TLS enabled with cert={cert} key={key}");
        Some(acceptor)
    } else {
        None
    };

    let rate_limiter = Arc::new(RateLimiter::with_overrides(
        config.rate_limit_per_minute,
        config.rate_limit_overrides.clone(),
    ));
    let readiness = config.readiness_checker.clone();
    let shell_routes = config.shell_routes.clone();
    let session = Arc::clone(&config.session);
    let request_budget = config.request_budget;
    let addr = format!("{}:{}", config.bind_addr, config.port);
    let listener = TcpListener::bind(&addr).await?;
    let protocol = if tls_acceptor.is_some() {
        "HTTPS"
    } else {
        "HTTP"
    };
    tracing::info!("{protocol} server listening on {addr}");

    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(e) => {
                // A per-connection accept() error must NEVER tear down the
                // server. `serve_http` is the process's main future, so
                // returning here stops serving every future client while the
                // process stays alive with a bound-but-unserviced listener —
                // new connections then pile in the kernel backlog, completing
                // the TCP handshake but never being accepted (observed as a
                // hung TLS handshake with the box at 0% CPU). Only a broken
                // listener fd is fatal; otherwise log, back off on fd
                // exhaustion so we don't spin, and keep accepting.
                if is_fatal_accept_error(&e) {
                    return Err(anyhow::anyhow!("listener accept failed fatally: {e}"));
                }
                tracing::warn!(error = %e, os = ?e.raw_os_error(), "accept error; continuing");
                if is_fd_exhaustion(&e) {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                continue;
            }
        };

        if !rate_limiter.check(peer.ip()) {
            if rate_limited_should_send_plaintext_429(tls_acceptor.is_some()) {
                tracing::warn!("rate limit exceeded for {peer}, sending 429");
                // A bare `drop(stream)` leaves any request bytes the
                // client has already written sitting in the recv buffer,
                // which on macOS (and Linux with SO_LINGER defaults)
                // makes close() emit RST instead of FIN — Python's
                // http.client surfaces that as `ConnectionResetError`.
                // Spawn a short task that drains the request, writes a
                // proper 429, and half-closes before drop so the peer
                // sees a normal EOF.
                tokio::spawn(async move {
                    let mut stream = stream;
                    write_rate_limit_response(&mut stream).await;
                });
            } else {
                // Under TLS the client is mid-handshake, waiting for a
                // ServerHello. Writing a *plaintext* HTTP 429 to the raw socket
                // injects non-TLS bytes into that handshake, so the client never
                // sees a valid ServerHello and hangs until its own connect
                // timeout (observed as a `tls=0.000s` stall). A rate-limited TLS
                // peer should instead see a clean connection close.
                tracing::warn!("rate limit exceeded for {peer} (TLS); dropping connection");
                drop(stream);
            }
            continue;
        }

        let storage = Arc::clone(&storage);
        let metrics = Arc::clone(&metrics);
        let validator = Arc::clone(&credential_validator);
        let readiness = readiness.clone();
        let readiness_reporter = readiness_reporter.clone();
        let acceptor = tls_acceptor.clone();
        let shell_routes = shell_routes.clone();
        let session = Arc::clone(&session);
        let request_budget = request_budget.clamp(
            std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(300),
        );

        tokio::spawn(async move {
            let outcome = match acceptor {
                Some(acc) => match accept_tls_with_budget(&acc, stream, TLS_ACCEPT_BUDGET).await {
                    Ok(mut tls) => {
                        serve_one_connection_with_session(
                            &mut tls,
                            storage.as_ref(),
                            ConnectionContext {
                                metrics: &metrics,
                                credential_validator: validator.as_ref(),
                                readiness_checker: readiness.as_ref(),
                                readiness_reporter: readiness_reporter.as_deref(),
                                shell_routes: &shell_routes,
                                session: session.as_ref(),
                                request_budget,
                            },
                        )
                        .await
                    }
                    Err(e) => {
                        tracing::warn!("TLS handshake failed from {peer}: {e}");
                        return;
                    }
                },
                None => {
                    let mut stream = stream;
                    serve_one_connection_with_session(
                        &mut stream,
                        storage.as_ref(),
                        ConnectionContext {
                            metrics: &metrics,
                            credential_validator: validator.as_ref(),
                            readiness_checker: readiness.as_ref(),
                            readiness_reporter: readiness_reporter.as_deref(),
                            shell_routes: &shell_routes,
                            session: session.as_ref(),
                            request_budget,
                        },
                    )
                    .await
                }
            };
            if let Err(e) = outcome {
                tracing::warn!("connection from {peer} error: {e}");
            }
        });
    }
}

/// Write a 429 response and drain the client's pending bytes before
/// dropping the socket. Bounded work — if the client is misbehaving
/// we still return within a second or so. The point is that the
/// peer sees FIN, not RST.
async fn write_rate_limit_response(stream: &mut tokio::net::TcpStream) {
    let body = "rate limit exceeded";
    let response = format!(
        "HTTP/1.1 429 Too Many Requests\r\n\
         Content-Type: text/plain\r\n\
         Retry-After: 60\r\n\
         Connection: close\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );

    // Best-effort write. If the peer already went away, the error
    // is harmless — we were about to drop anyway.
    let write = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        stream.write_all(response.as_bytes()),
    )
    .await;
    if let Ok(Err(e)) = write {
        tracing::debug!(error = %e, "rate-limit 429 write failed");
        return;
    }

    // Half-close the write side so the client sees EOF cleanly. If
    // the client has more bytes queued (e.g. a POST body still
    // arriving), drain the recv buffer until the peer FINs or the
    // short drain window elapses — otherwise close() would RST.
    let _ = stream.shutdown().await;
    let mut sink = [0u8; 4096];
    let _ = tokio::time::timeout(std::time::Duration::from_millis(100), async {
        loop {
            match stream.read(&mut sink).await {
                Ok(0) | Err(_) => break,
                Ok(_) => continue,
            }
        }
    })
    .await;
}

/// Run one request under `request_budget`. On timeout, emit HTTP 504
/// so the client can distinguish "server took too long" from TLS or
/// transport-level failures. Any error reading/writing the stream is
/// propagated to the caller for logging.
#[cfg(test)]
async fn serve_one_connection<S, T>(
    stream: &mut T,
    storage: &S,
    metrics: &MemoryMetrics,
    credential_validator: &CredentialValidator,
    readiness_checker: &ReadinessChecker,
    shell_routes: &ShellRouteConfig,
) -> anyhow::Result<()>
where
    S: Storage + OperatorQuerySurface,
    T: AsyncReadExt + AsyncWriteExt + Unpin,
{
    let session = dispatch::SessionState::default();
    serve_one_connection_with_session(
        stream,
        storage,
        ConnectionContext {
            metrics,
            credential_validator,
            readiness_checker,
            readiness_reporter: None,
            shell_routes,
            session: &session,
            request_budget: DEFAULT_REQUEST_BUDGET,
        },
    )
    .await
}

async fn serve_one_connection_with_session<S, T>(
    stream: &mut T,
    storage: &S,
    connection: ConnectionContext<'_>,
) -> anyhow::Result<()>
where
    S: Storage + OperatorQuerySurface,
    T: AsyncReadExt + AsyncWriteExt + Unpin,
{
    loop {
        let handler = handle_connection_rw(stream, storage, &connection);
        let keep_alive = handler.await?;
        if !keep_alive {
            break;
        }
    }

    // Graceful close: half-close the write side so TLS sends
    // `close_notify` and plain TCP sends FIN.
    let _ = stream.shutdown().await;
    Ok(())
}

/// Handle a single HTTP connection over any async read/write stream.
///
/// Reads the HTTP request, extracts auth, dispatches MCP, returns response.
/// Works with both plain TCP and TLS-wrapped streams.
async fn handle_connection_rw<
    S: Storage + OperatorQuerySurface,
    T: AsyncReadExt + AsyncWriteExt + Unpin,
>(
    stream: &mut T,
    storage: &S,
    connection: &ConnectionContext<'_>,
) -> anyhow::Result<bool> {
    let request_budget = connection.request_budget;
    let request =
        match tokio::time::timeout(request_budget, read_http_request(stream, MAX_REQUEST_BYTES))
            .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                let msg = e.to_string();
                if msg.contains("connection closed before request headers complete") {
                    return Ok(false);
                }
                tracing::debug!(error = %e, "http: incomplete or malformed request");
                return Ok(false);
            }
            Err(_) => {
                let body = format!("request exceeded {request_budget:?}");
                let resp = text_response("504 Gateway Timeout", &body);
                let _ = stream.write_all(resp.as_bytes()).await;
                return Err(anyhow::anyhow!("request exceeded {request_budget:?}"));
            }
        };

    // Parse HTTP request line and headers
    let (method, path, headers, body) = parse_http_request(&request)?;
    let close_requested = headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("connection") && v.eq_ignore_ascii_case("close"));

    if let Some(keep_alive) = handle_mcp_subscription_stream_if_requested(
        stream,
        method,
        path,
        &headers,
        body,
        connection.credential_validator,
        connection.session,
    )
    .await?
    {
        return Ok(keep_alive);
    }

    #[cfg(feature = "long-running-operation-fixture")]
    if let Some(keep_alive) = handle_long_running_operation_fixture_stream_if_requested(
        stream,
        method,
        path,
        &headers,
        body,
        connection.credential_validator,
    )
    .await?
    {
        return Ok(keep_alive);
    }

    if method == "GET"
        && path == "/healthz/ready"
        && let Some(reporter) = connection.readiness_reporter
    {
        let report = reporter();
        let status = if report.ready {
            "200 OK"
        } else {
            "503 Service Unavailable"
        };
        let response = json_response(status, &serde_json::to_string(&report)?);
        stream.write_all(response.as_bytes()).await?;
        return Ok(!close_requested);
    }

    let response = match tokio::time::timeout(
        request_budget,
        handle_http_request_with_session(
            method,
            path,
            &headers,
            body,
            storage,
            connection.metrics,
            connection.credential_validator,
            connection.readiness_checker,
            connection.shell_routes,
            connection.session,
        ),
    )
    .await
    {
        Ok(result) => result?,
        Err(_) => {
            let body = format!("request exceeded {request_budget:?}");
            let resp = text_response("504 Gateway Timeout", &body);
            let _ = stream.write_all(resp.as_bytes()).await;
            return Err(anyhow::anyhow!("request exceeded {request_budget:?}"));
        }
    };
    stream.write_all(response.as_bytes()).await?;

    Ok(!close_requested)
}

#[derive(Debug)]
struct SubscriptionFilter {
    resource_subscriptions: HashSet<String>,
    acknowledged_resource_subscriptions: Vec<String>,
}

fn subscription_filter(params: &Value) -> SubscriptionFilter {
    let requested = params
        .get("notifications")
        .and_then(|notifications| notifications.get("resourceSubscriptions"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);

    let mut resource_subscriptions = HashSet::new();
    let mut acknowledged_resource_subscriptions = Vec::new();
    for uri in requested {
        if dispatch::is_task_resource_uri(uri) && resource_subscriptions.insert(uri.to_string()) {
            acknowledged_resource_subscriptions.push(uri.to_string());
        }
    }

    SubscriptionFilter {
        resource_subscriptions,
        acknowledged_resource_subscriptions,
    }
}

fn accepts_mime(headers: &[(String, String)], mime: &str) -> bool {
    headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case("accept"))
        .flat_map(|(_, value)| value.split(','))
        .filter_map(|part| part.trim().split(';').next())
        .any(|part| part.eq_ignore_ascii_case(mime) || part == "*/*")
}

fn subscription_meta(subscription_id: &Value) -> Value {
    serde_json::json!({
        "io.modelcontextprotocol/subscriptionId": subscription_id
    })
}

fn subscription_ack_message(subscription_id: &Value, filter: &SubscriptionFilter) -> Value {
    let mut notifications = serde_json::Map::new();
    if !filter.acknowledged_resource_subscriptions.is_empty() {
        notifications.insert(
            "resourceSubscriptions".to_string(),
            Value::Array(
                filter
                    .acknowledged_resource_subscriptions
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
    }

    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/subscriptions/acknowledged",
        "params": {
            "_meta": subscription_meta(subscription_id),
            "notifications": Value::Object(notifications)
        }
    })
}

fn subscription_complete_message(subscription_id: &Value) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": subscription_id,
        "result": {
            "resultType": "complete",
            "_meta": subscription_meta(subscription_id)
        }
    })
}

fn resource_updated_message(subscription_id: &Value, uri: String) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/resources/updated",
        "params": {
            "_meta": subscription_meta(subscription_id),
            "uri": uri
        }
    })
}

fn subscribed_task_resource_updates(event: &VizEvent, filter: &SubscriptionFilter) -> Vec<String> {
    let VizEvent::SessionTaskChanged {
        session_id,
        workspaces,
        ..
    } = event
    else {
        return Vec::new();
    };

    let mut updates = Vec::new();
    if let Ok(session_id) = Uuid::parse_str(session_id) {
        updates.extend(
            dispatch::task_resource_uris(session_id)
                .into_iter()
                .filter(|uri| filter.resource_subscriptions.contains(uri)),
        );
    }
    updates.extend(workspaces.iter().filter_map(|workspace| {
        let uri = dispatch::task_workspace_resource_uri(workspace);
        filter.resource_subscriptions.contains(&uri).then_some(uri)
    }));
    updates
}

async fn write_sse_message<T: AsyncWriteExt + Unpin>(
    stream: &mut T,
    message: &Value,
) -> std::io::Result<()> {
    let json = serde_json::to_string(message).map_err(std::io::Error::other)?;
    stream.write_all(b"event: message\n").await?;
    stream.write_all(b"data: ").await?;
    stream.write_all(json.as_bytes()).await?;
    stream.write_all(b"\n\n").await?;
    stream.flush().await
}

async fn handle_mcp_subscription_stream_if_requested<T: AsyncWriteExt + Unpin>(
    stream: &mut T,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &str,
    credential_validator: &CredentialValidator,
    session: &dispatch::SessionState,
) -> anyhow::Result<Option<bool>> {
    if method != "POST" || path != "/mcp" {
        return Ok(None);
    }

    let Ok(rpc_request) = serde_json::from_str::<Value>(body) else {
        return Ok(None);
    };
    let rpc_method = rpc_request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("");
    if rpc_method != "subscriptions/listen" {
        return Ok(None);
    }

    let params = rpc_request.get("params").cloned().unwrap_or(Value::Null);
    let id = rpc_request.get("id").cloned();

    if let Err(message) = validate_origin(headers) {
        tracing::warn!(%message, "rejecting subscription request with invalid Origin header");
        let response = json_rpc_error_response(
            "403 Forbidden",
            id,
            crate::transport::INVALID_REQUEST,
            message,
            None,
        );
        stream.write_all(response.as_bytes()).await?;
        return Ok(Some(false));
    }

    if authenticate_from_headers(headers, credential_validator).is_err() {
        let response = unauthorized_response();
        stream.write_all(response.as_bytes()).await?;
        return Ok(Some(false));
    }

    if is_modern_mcp_http_request(rpc_method, headers, &params)
        && let Err(error) =
            validate_modern_mcp_http_request(headers, rpc_method, &params, id.as_ref())
    {
        let response =
            json_rpc_error_response("400 Bad Request", id, error.code, error.message, error.data);
        stream.write_all(response.as_bytes()).await?;
        return Ok(Some(false));
    }

    let Some(id) = id else {
        let response = json_rpc_error_response(
            "400 Bad Request",
            None,
            crate::transport::INVALID_PARAMS,
            "subscriptions/listen requires a JSON-RPC request id",
            None,
        );
        stream.write_all(response.as_bytes()).await?;
        return Ok(Some(false));
    };
    if !is_valid_json_rpc_id(&id) {
        let response = json_rpc_error_response(
            "400 Bad Request",
            Some(id),
            crate::transport::INVALID_PARAMS,
            "JSON-RPC id must be a string or integer and must not be null",
            None,
        );
        stream.write_all(response.as_bytes()).await?;
        return Ok(Some(false));
    }

    if !accepts_mime(headers, "text/event-stream") {
        let response = json_rpc_error_response(
            "406 Not Acceptable",
            Some(id),
            crate::transport::INVALID_REQUEST,
            "subscriptions/listen requires Accept: text/event-stream",
            None,
        );
        stream.write_all(response.as_bytes()).await?;
        return Ok(Some(false));
    }

    let filter = subscription_filter(&params);
    let response_headers = "HTTP/1.1 200 OK\r\n\
                            Content-Type: text/event-stream\r\n\
                            Cache-Control: no-cache\r\n\
                            Connection: keep-alive\r\n\
                            X-Accel-Buffering: no\r\n\
                            \r\n";
    stream.write_all(response_headers.as_bytes()).await?;
    write_sse_message(stream, &subscription_ack_message(&id, &filter)).await?;

    let mut rx = session.event_bus.subscribe();
    let mut keepalive = tokio::time::interval(std::time::Duration::from_secs(15));
    keepalive.tick().await;

    loop {
        tokio::select! {
            event = rx.recv() => {
                match event {
                    Ok(event) => {
                        for uri in subscribed_task_resource_updates(&event, &filter) {
                            if write_sse_message(stream, &resource_updated_message(&id, uri)).await.is_err() {
                                return Ok(Some(false));
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("mcp subscription stream lagged by {n} task events");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        let _ = write_sse_message(stream, &subscription_complete_message(&id)).await;
                        return Ok(Some(false));
                    }
                }
            }
            _ = keepalive.tick() => {
                if stream.write_all(b":\n\n").await.is_err() {
                    return Ok(Some(false));
                }
                if stream.flush().await.is_err() {
                    return Ok(Some(false));
                }
            }
        }
    }
}

#[cfg(feature = "long-running-operation-fixture")]
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LongRunningOperationFixtureRequest {
    operation_id: String,
    #[serde(default = "default_fixture_total_steps")]
    total_steps: u32,
    #[serde(default)]
    delay_ms: u64,
    #[serde(default)]
    cancel_at_step: Option<u32>,
}

#[cfg(feature = "long-running-operation-fixture")]
fn default_fixture_total_steps() -> u32 {
    3
}

#[cfg(feature = "long-running-operation-fixture")]
fn fixture_progress_message(operation_id: &str, completed_steps: u32, total_steps: u32) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": {
            "operationId": operation_id,
            "completedSteps": completed_steps,
            "totalSteps": total_steps
        }
    })
}

#[cfg(feature = "long-running-operation-fixture")]
fn fixture_complete_message(operation_id: &str, completed_steps: u32, status: &str) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": operation_id,
        "result": {
            "resultType": "complete",
            "status": status,
            "completedSteps": completed_steps
        }
    })
}

#[cfg(feature = "long-running-operation-fixture")]
async fn handle_long_running_operation_fixture_stream_if_requested<T: AsyncWriteExt + Unpin>(
    stream: &mut T,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &str,
    credential_validator: &CredentialValidator,
) -> anyhow::Result<Option<bool>> {
    if method != "POST" || path != "/_test/mcp/long-running-operation" {
        return Ok(None);
    }

    if authenticate_from_headers(headers, credential_validator).is_err() {
        stream.write_all(unauthorized_response().as_bytes()).await?;
        return Ok(Some(false));
    }
    if !accepts_mime(headers, "text/event-stream") {
        let response = json_rpc_error_response(
            "406 Not Acceptable",
            None,
            crate::transport::INVALID_REQUEST,
            "long-running operation fixture requires Accept: text/event-stream",
            None,
        );
        stream.write_all(response.as_bytes()).await?;
        return Ok(Some(false));
    }

    let request: LongRunningOperationFixtureRequest = serde_json::from_str(body)
        .map_err(|error| anyhow::anyhow!("invalid long-running operation fixture JSON: {error}"))?;
    if request.operation_id.trim().is_empty() {
        let response = json_rpc_error_response(
            "400 Bad Request",
            None,
            crate::transport::INVALID_PARAMS,
            "long-running operation fixture requires a non-empty operationId",
            None,
        );
        stream.write_all(response.as_bytes()).await?;
        return Ok(Some(false));
    }
    if request.total_steps == 0 {
        let response = json_rpc_error_response(
            "400 Bad Request",
            None,
            crate::transport::INVALID_PARAMS,
            "totalSteps must be greater than zero",
            None,
        );
        stream.write_all(response.as_bytes()).await?;
        return Ok(Some(false));
    }
    if request
        .cancel_at_step
        .is_some_and(|step| step > request.total_steps)
    {
        let response = json_rpc_error_response(
            "400 Bad Request",
            None,
            crate::transport::INVALID_PARAMS,
            "cancelAtStep must not exceed totalSteps",
            None,
        );
        stream.write_all(response.as_bytes()).await?;
        return Ok(Some(false));
    }

    stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
        )
        .await?;
    for step in 1..=request.total_steps {
        write_sse_message(
            stream,
            &fixture_progress_message(&request.operation_id, step, request.total_steps),
        )
        .await?;
        if request.cancel_at_step == Some(step) {
            write_sse_message(
                stream,
                &fixture_complete_message(&request.operation_id, step, "cancelled"),
            )
            .await?;
            return Ok(Some(false));
        }
        if request.delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(request.delay_ms)).await;
        }
    }
    write_sse_message(
        stream,
        &fixture_complete_message(&request.operation_id, request.total_steps, "completed"),
    )
    .await?;
    Ok(Some(false))
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn handle_http_request<S: Storage + OperatorQuerySurface>(
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &str,
    storage: &S,
    metrics: &MemoryMetrics,
    credential_validator: &CredentialValidator,
    readiness_checker: &ReadinessChecker,
    shell_routes: &ShellRouteConfig,
) -> anyhow::Result<String> {
    let session = dispatch::SessionState::default();
    handle_http_request_with_session(
        method,
        path,
        headers,
        body,
        storage,
        metrics,
        credential_validator,
        readiness_checker,
        shell_routes,
        &session,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn handle_http_request_with_session<S: Storage + OperatorQuerySurface>(
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &str,
    storage: &S,
    metrics: &MemoryMetrics,
    credential_validator: &CredentialValidator,
    readiness_checker: &ReadinessChecker,
    shell_routes: &ShellRouteConfig,
    session: &dispatch::SessionState,
) -> anyhow::Result<String> {
    if let Err(message) = validate_origin(headers) {
        tracing::warn!(%message, "rejecting request with invalid Origin header");
        return Ok(json_rpc_error_response(
            "403 Forbidden",
            None,
            crate::transport::INVALID_REQUEST,
            message,
            None,
        ));
    }

    if (method == "GET" || method == "HEAD") && path == "/viz" {
        let host = request_hostname(headers).unwrap_or("127.0.0.1");
        return Ok(redirect_response(&format!(
            "{}/viz",
            origin_for_host(&shell_routes.viz_scheme, host, shell_routes.viz_port)
        )));
    }

    if path == "/"
        || path.starts_with("/?")
        || path == "/workbench"
        || path == "/workbench/"
        || path.starts_with("/workbench/api/")
    {
        let ctx = match authenticate_from_headers(headers, credential_validator) {
            Ok(ctx) => ctx,
            Err(_) => return Ok(unauthorized_response()),
        };
        return match handle_operator_request(
            method,
            path,
            body,
            storage,
            &ctx,
            session,
            &render_workbench_html(shell_routes),
        )
        .await
        {
            Ok(response) => Ok(response),
            Err(error) => Ok(operator_error_response(&error)),
        };
    }

    match (method, path) {
        ("GET", "/health") | ("GET", "/healthz/live") => Ok(text_response("200 OK", "ok")),
        // Unauthenticated, like /health: build-time values only, and an
        // unknown commit is `null`, never a placeholder.
        ("GET", "/version") => Ok(json_response(
            "200 OK",
            &crate::telemetry::version_json().to_string(),
        )),
        ("GET", "/healthz/ready") => {
            match readiness_checker() {
                Ok(()) => Ok(text_response("200 OK", "ready")),
                // "not ready" stays the prefix: installers and healthchecks
                // match on it.
                Err(reason) => Ok(text_response(
                    "503 Service Unavailable",
                    &format!("not ready: {reason}"),
                )),
            }
        }
        ("GET", "/metrics") => {
            let mut buf = Vec::new();
            let encoder = prometheus::TextEncoder::new();
            prometheus::Encoder::encode(&encoder, &metrics.registry.gather(), &mut buf)?;
            let body = String::from_utf8(buf)?;
            Ok(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            ))
        }
        ("GET" | "DELETE", "/mcp") => {
            Ok("HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n".into())
        }
        #[cfg(feature = "subscription-fixture")]
        ("POST", "/_test/mcp/task-resource-update") => {
            if authenticate_from_headers(headers, credential_validator).is_err() {
                return Ok(unauthorized_response());
            }
            let payload: Value = serde_json::from_str(body)
                .map_err(|error| anyhow::anyhow!("invalid subscription fixture JSON: {error}"))?;
            let uri = payload.get("uri").and_then(Value::as_str).ok_or_else(|| {
                anyhow::anyhow!("subscription fixture requires a task resource uri")
            })?;
            dispatch::emit_task_resource_update_fixture(session, uri)
                .map_err(|error| anyhow::anyhow!(error))?;
            Ok(json_response(
                "200 OK",
                &serde_json::json!({ "emitted": uri }).to_string(),
            ))
        }
        ("POST", "/admin/tenants") => {
            Ok(handle_register_tenant(headers, body, storage, session).await)
        }
        ("POST", "/mcp") => {
            let caller = match authenticate_mcp_caller(
                headers,
                credential_validator,
                session,
                storage,
            )
            .await
            {
                Ok(caller) => caller,
                Err(response) => return Ok(response),
            };

            let rpc_request: serde_json::Value =
                serde_json::from_str(body).map_err(|e| anyhow::anyhow!("invalid JSON: {e}"))?;

            let rpc_method = rpc_request
                .get("method")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let params = rpc_request.get("params").cloned().unwrap_or(Value::Null);
            let id = rpc_request.get("id").cloned();
            let ctx = match &caller {
                McpCaller::Tenant(ctx) => ctx.clone(),
                McpCaller::Gateway(request) => {
                    let Some(gateway) = session.gateway.as_deref() else {
                        // `McpCaller::Gateway` is only built when a gateway is
                        // configured; refuse rather than serve unchecked.
                        tracing::error!("gateway request without a configured gateway authorizer");
                        return Ok(unauthorized_response());
                    };
                    if let Err(response) =
                        admit_gateway_call(gateway, request, rpc_method, &params, storage).await
                    {
                        return Ok(response);
                    }
                    request.tenant_context()
                }
            };
            let is_modern = is_modern_mcp_http_request(rpc_method, headers, &params);
            if is_modern
                && let Err(error) =
                    validate_modern_mcp_http_request(headers, rpc_method, &params, id.as_ref())
            {
                return Ok(json_rpc_error_response(
                    "400 Bad Request",
                    id,
                    error.code,
                    error.message,
                    error.data,
                ));
            }
            // Per MCP Streamable-HTTP (2025-03-26): a POST whose body
            // is a JSON-RPC notification (method present, `id` absent)
            // or a JSON-RPC response (no `method`) must return **HTTP
            // 202 Accepted with no body**. Returning a `{"id":null,
            // "result":null}` shape breaks Codex's rmcp transport —
            // it can't decode the response and quits the worker.
            let is_notification = id.is_none() && rpc_request.get("method").is_some();
            let is_client_response = rpc_request.get("method").is_none()
                && (rpc_request.get("result").is_some() || rpc_request.get("error").is_some());

            let result = if is_modern {
                dispatch::dispatch_modern(rpc_method, params, storage, &ctx, session).await
            } else {
                dispatch::dispatch(rpc_method, params, storage, &ctx, session).await
            };

            if is_notification || is_client_response {
                // Dispatch still runs for its side effects (logging,
                // readiness flips on `notifications/initialized`, etc.)
                // but the HTTP contract requires no response body.
                if let Err((code, msg)) = &result {
                    tracing::debug!(
                        method = rpc_method,
                        code,
                        msg,
                        "notification/response dispatch returned error (suppressed; 202 no body)"
                    );
                }
                return Ok(accepted_no_body_response());
            }

            let response_body = match result {
                Ok(val) => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": val
                }),
                Err((code, msg)) => serde_json::to_value(
                    crate::transport::JsonRpcResponse::dispatch_error(id, code, msg),
                )?,
            };

            let body_str = serde_json::to_string(&response_body)?;
            let status = if is_modern
                && response_body
                    .get("error")
                    .and_then(|error| error.get("code"))
                    .and_then(Value::as_i64)
                    == Some(i64::from(crate::transport::METHOD_NOT_FOUND))
            {
                "404 Not Found"
            } else {
                "200 OK"
            };
            Ok(json_response(status, &body_str))
        }
        // Unauthenticated loopback introspection (same exposure tier as /health
        // and /metrics). Lets a local controller (the Ferrosa workbench) map a
        // running ferrosa-memory server to its ferrosa cluster without the MCP
        // handshake. Reports config/identity from the startup snapshot plus live
        // reachability + cluster_info (best-effort). No secrets are included.
        ("GET", "/introspect") => {
            let info = &session.system_info;
            let reachable = readiness_checker().is_ok();
            let ferrosa = if reachable {
                match storage.cluster_info(&info.keyspace).await {
                    Ok(ci) => serde_json::json!({
                        "reachable": true,
                        "cluster_name": ci.cluster_name,
                        "release_version": ci.release_version,
                        "node_count": ci.node_count,
                        "peer_count": ci.peer_count,
                    }),
                    Err(_) => serde_json::json!({ "reachable": true }),
                }
            } else {
                serde_json::json!({ "reachable": false })
            };
            let body = serde_json::json!({
                "contract": "ferrosa-memory.introspect.v1",
                "version": info.version,
                "commit": info.commit,
                "pid": info.pid,
                "started_at": info.started_at,
                "transport": info.transport,
                "tenant_id": info.tenant_id,
                "session_id": info.session_id,
                "keyspace": info.keyspace,
                "contact_points": info.contact_points,
                "http_port": info.http_port,
                "public_port": info.public_port,
                "require_tls": info.require_tls,
                "viz_enabled": info.viz_enabled,
                "viz_port": info.viz_port,
                "bolt_uri": info.graph_bolt_uri,
                "graph_http_url": info.graph_http_url,
                "config_path": info.config_path,
                "ferrosa": ferrosa,
            });
            let body_str = serde_json::to_string(&body)?;
            Ok(json_response("200 OK", &body_str))
        }
        _ => Ok("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into()),
    }
}

fn text_response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    )
}

fn json_response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    )
}

fn json_rpc_error_response(
    status: &str,
    id: Option<Value>,
    code: i32,
    message: impl Into<String>,
    data: Option<Value>,
) -> String {
    let mut error = serde_json::Map::new();
    error.insert("code".to_string(), Value::from(code));
    error.insert("message".to_string(), Value::String(message.into()));
    if let Some(data) = data {
        error.insert("data".to_string(), data);
    }

    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id.unwrap_or(Value::Null),
        "error": Value::Object(error)
    });
    json_response(status, &body.to_string())
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn body_protocol_version(params: &Value) -> Option<&str> {
    params
        .get("_meta")
        .and_then(|meta| meta.get("io.modelcontextprotocol/protocolVersion"))
        .and_then(Value::as_str)
}

fn is_modern_mcp_http_request(method: &str, headers: &[(String, String)], params: &Value) -> bool {
    // A request is "modern" (2026-draft) only when the client has actually
    // negotiated the draft protocol — the `MCP-Protocol-Version` header carries
    // the DRAFT version, or the draft `_meta.protocolVersion` is present, or it
    // is a draft-only method. The `MCP-Protocol-Version` header is also part of
    // the STABLE spec (2025+), so keying "modern" off its mere presence forces
    // every stable client (which does not send the draft `_meta` fields) through
    // draft validation and rejects it — locking out the whole stable ecosystem.
    method == "server/discover"
        || header_value(headers, "MCP-Protocol-Version") == Some(dispatch::MODERN_PROTOCOL_VERSION)
        || body_protocol_version(params).is_some()
}

struct ModernHttpValidationError {
    code: i32,
    message: String,
    data: Option<Value>,
}

impl ModernHttpValidationError {
    fn header_mismatch(message: impl Into<String>) -> Self {
        Self {
            code: dispatch::HEADER_MISMATCH,
            message: message.into(),
            data: None,
        }
    }

    fn unsupported_version(requested: impl Into<String>) -> Self {
        let requested = requested.into();
        Self {
            code: dispatch::UNSUPPORTED_PROTOCOL_VERSION,
            message: format!("Unsupported MCP protocol version: {requested}"),
            data: Some(serde_json::json!({
                "requested": requested,
                "supported": [dispatch::MODERN_PROTOCOL_VERSION]
            })),
        }
    }

    fn invalid_params(message: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: message.into(),
            data: None,
        }
    }
}

fn validate_origin(headers: &[(String, String)]) -> Result<(), String> {
    let Some(origin) = header_value(headers, "Origin") else {
        return Ok(());
    };
    if origin == "null" {
        return Err("invalid Origin header: null origin is not allowed".to_string());
    }
    let Some(origin_host) = origin_host(origin) else {
        return Err(format!("invalid Origin header: {origin}"));
    };
    if is_loopback_host(origin_host) {
        return Ok(());
    }
    let Some(host_header) = header_value(headers, "Host") else {
        return Err(
            "invalid Origin header: Host header is required for non-loopback origins".to_string(),
        );
    };
    let Some(request_host) = host_without_port(host_header) else {
        return Err(format!("invalid Host header: {host_header}"));
    };
    if origin_host.eq_ignore_ascii_case(request_host) {
        Ok(())
    } else {
        Err(format!(
            "invalid Origin header: {origin_host} does not match Host {request_host}"
        ))
    }
}

fn origin_host(origin: &str) -> Option<&str> {
    let (_, rest) = origin.split_once("://")?;
    if rest.is_empty() || rest.contains('/') || rest.contains('?') || rest.contains('#') {
        return None;
    }
    host_without_port(rest)
}

fn host_without_port(host_port: &str) -> Option<&str> {
    if host_port.is_empty() {
        return None;
    }
    if let Some(rest) = host_port.strip_prefix('[') {
        let end = rest.find(']')?;
        return Some(&host_port[..=end + 1]);
    }
    Some(host_port.split(':').next().unwrap_or(host_port))
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || matches!(host, "127.0.0.1" | "[::1]" | "::1")
}

fn params_name_for_mcp_header<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    match method {
        "tools/call" | "prompts/get" => params.get("name").and_then(Value::as_str),
        "resources/read" => params.get("uri").and_then(Value::as_str),
        _ => None,
    }
}

fn validate_modern_mcp_http_request(
    headers: &[(String, String)],
    method: &str,
    params: &Value,
    id: Option<&Value>,
) -> Result<(), ModernHttpValidationError> {
    let header_version = header_value(headers, "MCP-Protocol-Version").ok_or_else(|| {
        ModernHttpValidationError::header_mismatch("missing MCP-Protocol-Version header")
    })?;
    validate_plain_header_value(header_version).map_err(|message| {
        ModernHttpValidationError::header_mismatch(format!(
            "invalid MCP-Protocol-Version header: {message}"
        ))
    })?;
    let body_version = body_protocol_version(params).ok_or_else(|| {
        ModernHttpValidationError::invalid_params(
            "missing params._meta.io.modelcontextprotocol/protocolVersion",
        )
    })?;
    if header_version != body_version {
        return Err(ModernHttpValidationError::header_mismatch(format!(
            "MCP-Protocol-Version header ({header_version}) does not match request _meta protocolVersion ({body_version})"
        )));
    }
    if header_version != dispatch::MODERN_PROTOCOL_VERSION {
        return Err(ModernHttpValidationError::unsupported_version(
            header_version.to_string(),
        ));
    }

    let header_method = header_value(headers, "Mcp-Method")
        .ok_or_else(|| ModernHttpValidationError::header_mismatch("missing Mcp-Method header"))?;
    validate_plain_header_value(header_method).map_err(|message| {
        ModernHttpValidationError::header_mismatch(format!("invalid Mcp-Method header: {message}"))
    })?;
    if header_method != method {
        return Err(ModernHttpValidationError::header_mismatch(format!(
            "Mcp-Method header ({header_method}) does not match JSON-RPC method ({method})"
        )));
    }

    let meta = params
        .get("_meta")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            ModernHttpValidationError::invalid_params("params._meta must be an object")
        })?;
    if !meta
        .get("io.modelcontextprotocol/clientCapabilities")
        .is_some_and(Value::is_object)
    {
        return Err(ModernHttpValidationError::invalid_params(
            "missing params._meta.io.modelcontextprotocol/clientCapabilities",
        ));
    }
    if let Some(client_info) = meta.get("io.modelcontextprotocol/clientInfo")
        && !client_info.is_object()
    {
        return Err(ModernHttpValidationError::invalid_params(
            "params._meta.io.modelcontextprotocol/clientInfo must be an object when present",
        ));
    }
    if let Some(id) = id
        && !is_valid_json_rpc_id(id)
    {
        return Err(ModernHttpValidationError::invalid_params(
            "JSON-RPC id must be a string or integer and must not be null",
        ));
    }

    if matches!(method, "tools/call" | "resources/read" | "prompts/get") {
        let expected = params_name_for_mcp_header(method, params).ok_or_else(|| {
            ModernHttpValidationError::header_mismatch(format!(
                "missing request name for {method} Mcp-Name validation"
            ))
        })?;
        let header_name = header_value(headers, "Mcp-Name")
            .ok_or_else(|| ModernHttpValidationError::header_mismatch("missing Mcp-Name header"))?;
        let decoded_header_name = decode_mcp_header_value(header_name).map_err(|message| {
            ModernHttpValidationError::header_mismatch(format!(
                "invalid Mcp-Name header: {message}"
            ))
        })?;
        if decoded_header_name != expected {
            return Err(ModernHttpValidationError::header_mismatch(format!(
                "Mcp-Name header ({decoded_header_name}) does not match request name ({expected})"
            )));
        }
    }

    Ok(())
}

fn validate_plain_header_value(value: &str) -> Result<(), &'static str> {
    if value.is_empty() {
        return Err("value is empty");
    }
    if value
        .as_bytes()
        .iter()
        .any(|byte| !matches!(*byte, 0x21..=0x7e))
    {
        return Err("value contains characters that must be encoded");
    }
    Ok(())
}

fn decode_mcp_header_value(value: &str) -> Result<String, String> {
    const PREFIX: &str = "=?base64?";
    const SUFFIX: &str = "?=";
    if let Some(encoded) = value
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.strip_suffix(SUFFIX))
    {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|error| format!("invalid base64 sentinel: {error}"))?;
        return String::from_utf8(decoded)
            .map_err(|error| format!("base64 sentinel did not decode to UTF-8: {error}"));
    }
    if value.starts_with("=?base64?") || value.ends_with("?=") {
        return Err("malformed base64 sentinel".to_string());
    }
    if value.is_empty() || value.trim_matches([' ', '\t']) != value {
        return Err("value must use base64 sentinel encoding".to_string());
    }
    if value
        .as_bytes()
        .iter()
        .any(|byte| !matches!(*byte, 0x20..=0x7e))
    {
        return Err("value contains characters that must be encoded".to_string());
    }
    Ok(value.to_string())
}

fn is_valid_json_rpc_id(id: &Value) -> bool {
    match id {
        Value::String(_) => true,
        Value::Number(number) => number.as_i64().is_some() || number.as_u64().is_some(),
        _ => false,
    }
}

fn parse_optional_positive_limit(path: &str) -> anyhow::Result<Option<usize>> {
    let Some(raw) = query_param(path, "limit") else {
        return Ok(None);
    };
    let limit = raw
        .parse::<usize>()
        .map_err(|_| anyhow::anyhow!("limit must be a positive integer"))?;
    anyhow::ensure!(limit > 0, "limit must be greater than zero");
    Ok(Some(limit))
}

fn short_id_label(id: &str) -> String {
    let prefix: String = id.chars().take(8).collect();
    format!("{prefix}...")
}

async fn write_viz_derived_fact_batch<S: Storage>(
    stream: &mut tokio::net::TcpStream,
    storage: &S,
    ctx: &TenantContext,
    session_uuid: Uuid,
    facts: Vec<crate::types::DerivedFact>,
    first: &mut bool,
    emitted: &mut usize,
) -> anyhow::Result<()> {
    let mut entity_ids: Vec<Uuid> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for fact in &facts {
        if let Ok(id) = Uuid::parse_str(&fact.src_id)
            && seen.insert(id)
        {
            entity_ids.push(id);
        }
        if let Ok(id) = Uuid::parse_str(&fact.dst_id)
            && seen.insert(id)
        {
            entity_ids.push(id);
        }
    }

    let mut entity_names: HashMap<String, String> = HashMap::new();
    if !entity_ids.is_empty() {
        match storage
            .entity_get_batch(ctx, session_uuid, &entity_ids)
            .await
        {
            Ok(entities) => {
                for entity in entities {
                    entity_names.insert(entity.entity_id.to_string(), entity.entity_name);
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, count = entity_ids.len(), "viz: entity_get_batch failed; entity names will be missing");
            }
        }
    }

    for fact in facts {
        if !*first {
            stream.write_all(b",").await?;
        }
        *first = false;
        let src_name = entity_names
            .get(&fact.src_id)
            .cloned()
            .unwrap_or_else(|| short_id_label(&fact.src_id));
        let dst_name = entity_names
            .get(&fact.dst_id)
            .cloned()
            .unwrap_or_else(|| short_id_label(&fact.dst_id));
        let item = serde_json::json!({
            "src_id": fact.src_id,
            "src_name": src_name,
            "pred": fact.pred,
            "dst_id": fact.dst_id,
            "dst_name": dst_name,
            "confidence": fact.confidence,
            "rule_id": fact.rule_id,
            "support_count": fact.support_count,
        })
        .to_string();
        stream.write_all(item.as_bytes()).await?;
        *emitted += 1;
    }
    Ok(())
}

async fn handle_viz_derived_facts_request<S: Storage + 'static>(
    stream: &mut tokio::net::TcpStream,
    storage: Arc<S>,
    ctx: Arc<TenantContext>,
    path: &str,
) -> anyhow::Result<()> {
    let limit = match parse_optional_positive_limit(path) {
        Ok(limit) => limit,
        Err(e) => {
            let response = json_response(
                "400 Bad Request",
                &serde_json::json!({ "error": e.to_string() }).to_string(),
            );
            stream.write_all(response.as_bytes()).await?;
            return Ok(());
        }
    };
    let session_id = query_param(path, "session_id")
        .unwrap_or_else(|| "00000000-0000-0000-0000-000000000000".to_string());
    let session_uuid = Uuid::parse_str(&session_id).unwrap_or(Uuid::nil());
    let cache_key = format!("consolidation:{session_uuid}");

    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let producer_storage = Arc::clone(&storage);
    let producer_ctx = (*ctx).clone();
    let producer_cache_key = cache_key.clone();
    tokio::spawn(async move {
        producer_storage
            .derived_cache_stream(
                producer_ctx,
                producer_cache_key,
                VIZ_DERIVED_FACT_CHUNK_SIZE,
                limit,
                tx,
            )
            .await;
    });

    let Some(first_batch) = rx.recv().await else {
        let response = json_response(
            "200 OK",
            &serde_json::json!({ "derived_facts": [], "count": 0, "total": 0 }).to_string(),
        );
        stream.write_all(response.as_bytes()).await?;
        return Ok(());
    };

    let mut first_batch = match first_batch {
        Ok(batch) => batch,
        Err(e) => {
            let response = json_response(
                "502 Bad Gateway",
                &serde_json::json!({ "error": e.to_string() }).to_string(),
            );
            stream.write_all(response.as_bytes()).await?;
            return Ok(());
        }
    };

    let headers = "HTTP/1.1 200 OK\r\n\
                   Content-Type: application/json\r\n\
                   Cache-Control: no-cache\r\n\
                   Access-Control-Allow-Origin: *\r\n\
                   Connection: close\r\n\r\n";
    stream.write_all(headers.as_bytes()).await?;
    stream.write_all(b"{\"derived_facts\":[").await?;

    let mut emitted = 0usize;
    let mut first = true;
    loop {
        if let Some(limit) = limit {
            if emitted >= limit {
                break;
            }
            first_batch.truncate(limit - emitted);
        }
        write_viz_derived_fact_batch(
            stream,
            storage.as_ref(),
            &ctx,
            session_uuid,
            first_batch,
            &mut first,
            &mut emitted,
        )
        .await?;

        if limit.is_some_and(|limit| emitted >= limit) {
            break;
        }
        first_batch = match rx.recv().await {
            Some(Ok(batch)) => batch,
            Some(Err(e)) => {
                let err = serde_json::to_string(&e.to_string())?;
                let suffix = format!("],\"count\":{emitted},\"total\":{emitted},\"error\":{err}}}");
                stream.write_all(suffix.as_bytes()).await?;
                return Ok(());
            }
            None => break,
        };
    }

    let suffix = format!("],\"count\":{emitted},\"total\":{emitted}}}");
    stream.write_all(suffix.as_bytes()).await?;
    Ok(())
}

fn snapshot_stream_required_response() -> String {
    let body = serde_json::json!({
        "error": "/viz/snapshot no longer returns a materialized full graph; connect to /viz/ws and consume SnapshotStreamStart/SnapshotStreamChunk/SnapshotStreamEnd events",
        "stream": "/viz/ws"
    })
    .to_string();
    json_response("410 Gone", &body)
}

fn redirect_response(location: &str) -> String {
    format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n")
}

fn unauthorized_response() -> String {
    let body = "unauthorized";
    format!(
        "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"Ferrosa Memory\"\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    )
}

fn html_response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-cache, no-store, must-revalidate\r\nPragma: no-cache\r\nExpires: 0\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    )
}

fn operator_error_response(error: &anyhow::Error) -> String {
    let raw = error.to_string();
    let lower = raw.to_lowercase();
    let (status, message) = if lower.contains("no keyspace specified") {
        (
            "400 Bad Request",
            format!(
                "{raw}. Ferrosa CQL currently requires explicit keyspace qualification, e.g. agent_memory.entity_store."
            ),
        )
    } else if lower.contains("requires filtering on non-indexed columns") {
        (
            "400 Bad Request",
            format!(
                "{raw}. This is a Ferrosa/Cassandra query-shape error; use a partition-key query or add ALLOW FILTERING only if that contract is intended."
            ),
        )
    } else if lower.contains("unexpected token keyword(limit)")
        || lower.contains("syntax")
        || lower.contains("missing query")
        || lower.contains("query must not be empty")
        || lower.contains("limit must be")
        || lower.contains("missing predicate")
        || lower.contains("invalid json")
        || lower.contains("did not return rows")
    {
        ("400 Bad Request", raw)
    } else if lower.contains("not yet established")
        || lower.contains("not configured")
        || lower.contains("not ready")
    {
        ("503 Service Unavailable", raw)
    } else {
        ("502 Bad Gateway", raw)
    };

    json_response(
        status,
        &serde_json::json!({
            "error": message,
        })
        .to_string(),
    )
}

fn request_hostname(headers: &[(String, String)]) -> Option<&str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.as_str())
        .and_then(|host| {
            if host.starts_with('[') {
                host.find(']').map(|end| &host[..=end]).or(Some(host))
            } else {
                host.rsplit_once(':')
                    .filter(|(_, port)| port.chars().all(|ch| ch.is_ascii_digit()))
                    .map(|(name, _)| name)
                    .or(Some(host))
            }
        })
}

fn query_param(path: &str, key: &str) -> Option<String> {
    let (_, query) = path.split_once('?')?;
    query.split('&').find_map(|pair| {
        let (k, value) = pair.split_once('=')?;
        if k == key {
            decode_query_component(value).ok()
        } else {
            None
        }
    })
}

fn decode_query_component(input: &str) -> anyhow::Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                anyhow::ensure!(i + 2 < bytes.len(), "truncated percent-encoding");
                let hi = hex_value(bytes[i + 1])
                    .ok_or_else(|| anyhow::anyhow!("invalid percent-encoding"))?;
                let lo = hex_value(bytes[i + 2])
                    .ok_or_else(|| anyhow::anyhow!("invalid percent-encoding"))?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|e| anyhow::anyhow!("invalid UTF-8 in query component: {e}"))
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn parse_limit(payload: &Value, default: usize, max: usize) -> anyhow::Result<usize> {
    match payload.get("limit") {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(number)) => {
            let raw = number
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("limit must be a positive integer"))?;
            anyhow::ensure!(raw > 0, "limit must be greater than zero");
            anyhow::ensure!(raw <= max as u64, "limit must be <= {max}");
            Ok(raw as usize)
        }
        Some(_) => anyhow::bail!("limit must be a positive integer"),
    }
}

fn parse_json_body(body: &str) -> anyhow::Result<Value> {
    if body.trim().is_empty() {
        Ok(Value::Object(serde_json::Map::new()))
    } else {
        serde_json::from_str(body).map_err(|e| anyhow::anyhow!("invalid JSON body: {e}"))
    }
}

async fn call_tool_http<S: Storage>(
    storage: &S,
    ctx: &TenantContext,
    session: &dispatch::SessionState,
    name: &str,
    arguments: Value,
) -> anyhow::Result<Value> {
    let result = dispatch::dispatch(
        "tools/call",
        serde_json::json!({
            "name": name,
            "arguments": arguments,
        }),
        storage,
        ctx,
        session,
    )
    .await
    .map_err(|(_, message)| anyhow::anyhow!(message))?;

    let text = result["content"][0]["text"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing tool response payload"))?;
    serde_json::from_str(text).map_err(|e| anyhow::anyhow!("invalid tool response JSON: {e}"))
}

/// Return one bounded operator catalog page. The workbench starts compact and
/// requests a full schema only for the selected public name.
async fn handle_tools_list(session: &dispatch::SessionState, path: &str) -> anyhow::Result<String> {
    let mut params = serde_json::json!({ "detail": "compact" });
    if let Some(query) = path.split_once('?').map(|(_, query)| query) {
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let value = decode_query_component(value)?;
            match key {
                "cursor" | "detail" | "query" => params[key] = Value::String(value),
                "names" | "categories" => {
                    params[key] = Value::Array(
                        value
                            .split(',')
                            .filter(|item| !item.is_empty())
                            .map(|item| Value::String(item.to_string()))
                            .collect(),
                    );
                }
                _ => {}
            }
        }
    }
    let query = dispatch::tool_catalog::CatalogQuery::for_surface(
        dispatch::tool_catalog::CatalogSurface::Operator,
        dispatch::tool_catalog::CatalogVisibility::Operator,
        params,
    )
    .map_err(|error| anyhow::anyhow!(error.data().to_string()))?;
    let result = dispatch::tool_catalog::build_catalog_page(&session.entity_types, &query)
        .map_err(|error| anyhow::anyhow!(error.data().to_string()))?;
    Ok(json_response("200 OK", &result.to_string()))
}

/// Operator tool runner: invoke a single tool by name with caller-supplied
/// arguments. Tool-level errors are surfaced inline (HTTP 200, `ok: false`) so
/// the debugging UI can render them instead of failing the whole request.
async fn handle_tool_call<S: Storage>(
    storage: &S,
    ctx: &TenantContext,
    session: &dispatch::SessionState,
    body: &str,
) -> anyhow::Result<String> {
    let payload = parse_json_body(body)?;
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| anyhow::anyhow!("missing tool name"))?;
    let arguments = match payload.get("arguments") {
        None | Some(Value::Null) => serde_json::json!({}),
        Some(value @ Value::Object(_)) => value.clone(),
        Some(_) => anyhow::bail!("arguments must be a JSON object"),
    };

    let body = match dispatch::dispatch(
        "tools/call",
        serde_json::json!({ "name": name, "arguments": arguments }),
        storage,
        ctx,
        session,
    )
    .await
    {
        Ok(result) => serde_json::json!({ "ok": true, "tool": name, "result": result }),
        Err((code, message)) => {
            serde_json::json!({ "ok": false, "tool": name, "code": code, "error": message })
        }
    };
    Ok(json_response("200 OK", &body.to_string()))
}

fn redacted_judge_config(config: &crate::config::JudgeConfig) -> Value {
    serde_json::json!({
        "enabled": config.enabled,
        "provider": &config.provider,
        "base_url": &config.base_url,
        "model": &config.model,
        "timeout_seconds": config.timeout_seconds,
        "max_rerank_candidates": config.max_rerank_candidates,
        "token_configured": config.token.as_deref().is_some_and(|token| !token.is_empty()),
    })
}

fn sanitized_config_string(
    payload: &Value,
    key: &str,
    current: &str,
    max_len: usize,
) -> anyhow::Result<String> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(current.to_string()),
        Some(Value::String(value)) => {
            let value = value.trim();
            anyhow::ensure!(!value.is_empty(), "{key} must not be empty");
            anyhow::ensure!(value.len() <= max_len, "{key} is too long");
            Ok(value.to_string())
        }
        Some(_) => anyhow::bail!("{key} must be a string"),
    }
}

async fn handle_judge_config_get(session: &dispatch::SessionState) -> anyhow::Result<String> {
    let config = session.judge_config.lock().await.clone();
    Ok(json_response(
        "200 OK",
        &redacted_judge_config(&config).to_string(),
    ))
}

/// Read an optional integer field within [min, max], keeping `current` when the
/// field is absent or null. Out-of-range or non-integer values fail loudly.
fn opt_u64_in_range(
    payload: &Value,
    key: &str,
    current: u64,
    min: u64,
    max: u64,
) -> anyhow::Result<u64> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(current),
        Some(Value::Number(number)) => {
            let raw = number
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("{key} must be a non-negative integer"))?;
            anyhow::ensure!(raw >= min, "{key} must be >= {min}");
            anyhow::ensure!(raw <= max, "{key} must be <= {max}");
            Ok(raw)
        }
        Some(_) => anyhow::bail!("{key} must be an integer"),
    }
}

/// Validate and apply a judge-config JSON payload onto `config` in place.
/// Shared by the dedicated judge endpoint and the unified config editor.
fn apply_judge_payload(
    config: &mut crate::config::JudgeConfig,
    payload: &Value,
) -> anyhow::Result<()> {
    let timeout_seconds =
        opt_u64_in_range(payload, "timeout_seconds", config.timeout_seconds, 1, 300)?;
    let provider = sanitized_config_string(payload, "provider", &config.provider, 64)?;
    let base_url = sanitized_config_string(payload, "base_url", &config.base_url, 2048)?;
    let model = sanitized_config_string(payload, "model", &config.model, 512)?;
    let max_rerank_candidates = opt_u64_in_range(
        payload,
        "max_rerank_candidates",
        config.max_rerank_candidates as u64,
        2,
        50,
    )? as usize;
    let enabled = payload
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(config.enabled);
    let token = match payload.get("token") {
        None => config.token.clone(),
        Some(Value::Null) => None,
        Some(Value::String(value)) if value.trim().is_empty() => None,
        Some(Value::String(value)) => {
            anyhow::ensure!(value.len() <= 8192, "token is too long");
            Some(value.to_string())
        }
        Some(_) => anyhow::bail!("token must be a string or null"),
    };

    *config = crate::config::JudgeConfig {
        enabled,
        provider,
        base_url,
        model,
        token,
        timeout_seconds,
        max_rerank_candidates,
    };
    Ok(())
}

async fn handle_judge_config_put(
    session: &dispatch::SessionState,
    body: &str,
) -> anyhow::Result<String> {
    let payload = parse_json_body(body)?;
    let mut config = session.judge_config.lock().await;
    apply_judge_payload(&mut config, &payload)?;
    Ok(json_response(
        "200 OK",
        &serde_json::json!({
            "saved": true,
            "config": redacted_judge_config(&config),
        })
        .to_string(),
    ))
}

/// Snapshot the workbench-editable tunables (search, retrieval, forget) for the
/// config editor. Judge config is read via the dedicated judge endpoint.
async fn handle_config_tunables_get(session: &dispatch::SessionState) -> anyhow::Result<String> {
    let search = session.search.lock().await.clone();
    let forget = session.forget.lock().await.clone();
    let default_limit = session
        .retrieval_default_limit
        .load(std::sync::atomic::Ordering::Relaxed);
    let body = serde_json::json!({
        "search": serde_json::to_value(&search)?,
        "retrieval": { "default_limit": default_limit },
        "forget": serde_json::to_value(&forget)?,
        "config_path": session.config_path.as_ref().map(|p| p.display().to_string()),
    });
    Ok(json_response("200 OK", &body.to_string()))
}

/// Apply judge + search + retrieval + forget edits to the running server, then
/// persist them to the managed block of `ferrosa-memory.toml` when a config file
/// was resolved at startup. Reports `persisted: false` (rather than faking it)
/// when there is no config file to write to.
async fn handle_config_tunables_put(
    session: &dispatch::SessionState,
    body: &str,
) -> anyhow::Result<String> {
    let payload = parse_json_body(body)?;
    let _edit = session.config_edits.lock().await;

    if let Some(judge_payload) = payload.get("judge").filter(|v| !v.is_null()) {
        let mut judge = session.judge_config.lock().await;
        apply_judge_payload(&mut judge, judge_payload)?;
    }
    if let Some(retrieval) = payload.get("retrieval").filter(|v| !v.is_null()) {
        let current = session
            .retrieval_default_limit
            .load(std::sync::atomic::Ordering::Relaxed) as u64;
        let limit = opt_u64_in_range(retrieval, "default_limit", current, 1, 50)? as usize;
        session
            .retrieval_default_limit
            .store(limit, std::sync::atomic::Ordering::Relaxed);
    }
    if let Some(s) = payload.get("search").filter(|v| !v.is_null()) {
        crate::search_tuning::update_locked(session, s, false).await?;
    }
    if let Some(f) = payload.get("forget").filter(|v| !v.is_null()) {
        let mut forget = session.forget.lock().await;
        forget.retract_purge_days = opt_u64_in_range(
            f,
            "retract_purge_days",
            forget.retract_purge_days as u64,
            0,
            3650,
        )? as u32;
        forget.candidate_limit =
            opt_u64_in_range(f, "candidate_limit", forget.candidate_limit as u64, 1, 200)? as usize;
        forget.candidate_max = opt_u64_in_range(
            f,
            "candidate_max",
            forget.candidate_max as u64,
            forget.candidate_limit as u64,
            1000,
        )? as usize;
        forget.token_ttl_seconds =
            opt_u64_in_range(f, "token_ttl_seconds", forget.token_ttl_seconds, 1, 86400)?;
        forget.high_impact_edge_threshold = opt_u64_in_range(
            f,
            "high_impact_edge_threshold",
            forget.high_impact_edge_threshold as u64,
            1,
            1000,
        )? as usize;
    }

    let judge = session.judge_config.lock().await.clone();
    let search = session.search.lock().await.clone();
    let forget = session.forget.lock().await.clone();
    let retrieval = crate::config::RetrievalConfig {
        default_limit: session
            .retrieval_default_limit
            .load(std::sync::atomic::Ordering::Relaxed),
    };
    let persisted = if let Some(path) = session.config_path.as_ref() {
        crate::config::write_managed_config_block(path, &judge, &search, &retrieval, &forget)?;
        true
    } else {
        false
    };

    let body = serde_json::json!({
        "persisted": persisted,
        "config_path": session.config_path.as_ref().map(|p| p.display().to_string()),
        "judge": redacted_judge_config(&judge),
        "search": serde_json::to_value(&search)?,
        "retrieval": { "default_limit": retrieval.default_limit },
        "forget": serde_json::to_value(&forget)?,
    });
    Ok(json_response("200 OK", &body.to_string()))
}

async fn handle_judge_models_get(
    session: &dispatch::SessionState,
    path: &str,
) -> anyhow::Result<String> {
    let mut config = session.judge_config.lock().await.clone();
    if let Some(provider) = query_param(path, "provider") {
        config.provider = provider;
    }
    if let Some(base_url) = query_param(path, "base_url") {
        config.base_url = base_url;
    }

    let base_url = config.base_url.trim_end_matches('/');
    anyhow::ensure!(!base_url.is_empty(), "base_url must not be empty");
    let provider = config.provider.to_ascii_lowercase();
    let ollama_like = provider == "ollama" || provider == "ollama.com";
    let url = if ollama_like {
        format!("{base_url}/api/tags")
    } else {
        format!("{base_url}/v1/models")
    };

    let timeout = std::time::Duration::from_secs(config.timeout_seconds.clamp(1, 300));
    let client = reqwest::Client::builder().timeout(timeout).build()?;
    let mut request = client.get(&url);
    if let Some(token) = config.token.as_deref()
        && !token.is_empty()
    {
        request = request.bearer_auth(token);
    }

    let response = request
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("model provider request failed: {e}"))?;
    let status = response.status();
    let value: Value = response
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("model provider returned non-JSON response: {e}"))?;
    if !status.is_success() {
        anyhow::bail!("model provider returned HTTP {status}");
    }

    let models = if ollama_like {
        value
            .get("models")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|model| {
                model
                    .get("name")
                    .or_else(|| model.get("model"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect::<Vec<_>>()
    } else {
        value
            .get("data")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|model| model.get("id").and_then(Value::as_str).map(str::to_string))
            .collect::<Vec<_>>()
    };

    let count = models.len();
    Ok(json_response(
        "200 OK",
        &serde_json::json!({
            "provider": &config.provider,
            "base_url": &config.base_url,
            "endpoint": url,
            "models": models,
            "count": count,
        })
        .to_string(),
    ))
}

async fn handle_workbench_summary_request<S: Storage + OperatorQuerySurface>(
    storage: &S,
    ctx: &TenantContext,
    summary_path: &str,
) -> anyhow::Result<String> {
    let explicit_session_id =
        query_param(summary_path, "session_id").and_then(|value| Uuid::parse_str(&value).ok());
    let session_id = explicit_session_id.unwrap_or_else(Uuid::nil);

    let entity_query = if explicit_session_id.is_some() {
        None
    } else {
        Some(crate::types::EntityListQuery {
            session_id,
            entity_type: None,
            filters: serde_json::Map::new(),
            scope: crate::types::EntityListScope::All,
            limit: 0,
        })
    };
    let mut approval_filters = serde_json::Map::new();
    approval_filters.insert(
        "decision".into(),
        Value::String(crate::types::ApprovalDecision::Proposed.to_string()),
    );
    let approval_query = crate::types::EntityListQuery {
        session_id,
        entity_type: Some(crate::expert_system::APPROVAL_MIRROR_ENTITY_TYPE.to_string()),
        filters: approval_filters,
        scope: if explicit_session_id.is_some() {
            crate::types::EntityListScope::Session
        } else {
            crate::types::EntityListScope::All
        },
        limit: 0,
    };

    let effective_rules_fut = crate::datalog::load_effective_rule_entries(storage, ctx, None);
    let entity_count_fut = async {
        match entity_query {
            Some(query) => storage.entity_count_matching(ctx, query).await,
            None => storage.entity_count(ctx, session_id).await,
        }
    };
    let edge_count_fut = storage.edge_count(ctx);
    let derived_fact_count_fut = storage.derived_cache_count(ctx);
    let pending_approvals_fut = storage.entity_count_matching(ctx, approval_query);
    let (effective_rules, entity_count, edge_count, derived_fact_count, pending_approvals) = tokio::join!(
        effective_rules_fut,
        entity_count_fut,
        edge_count_fut,
        derived_fact_count_fut,
        pending_approvals_fut
    );

    let summary_error = entity_count
        .as_ref()
        .err()
        .or_else(|| edge_count.as_ref().err())
        .or_else(|| derived_fact_count.as_ref().err())
        .or_else(|| pending_approvals.as_ref().err())
        .or_else(|| effective_rules.as_ref().err())
        .map(|e| e.to_string());
    let node_count = entity_count.unwrap_or(0);
    let edge_count = edge_count.unwrap_or(0);
    let derived_fact_count = derived_fact_count.unwrap_or(0);
    let pending = pending_approvals.unwrap_or(0);
    let session_id_text = if explicit_session_id.is_some() {
        session_id.to_string()
    } else {
        "all".to_string()
    };
    Ok(json_response(
        "200 OK",
        &serde_json::json!({
            "status": if summary_error.is_some() { "not_ready" } else { "ready" },
            "session_id": session_id_text,
            "node_count": node_count,
            "node_count_scope": if explicit_session_id.is_some() { "session" } else { "all" },
            "edge_count": edge_count,
            "derived_fact_count": derived_fact_count,
            "rule_count": effective_rules.unwrap_or_default().len(),
            "pending_approvals": pending,
            "query_rate_1m": 0,
            "error": summary_error,
        })
        .to_string(),
    ))
}

async fn handle_operator_request<S: Storage + OperatorQuerySurface>(
    method: &str,
    path: &str,
    body: &str,
    storage: &S,
    ctx: &TenantContext,
    session: &dispatch::SessionState,
    workbench_html: &str,
) -> anyhow::Result<String> {
    match (method, path) {
        ("GET", "/") => Ok(html_response("200 OK", workbench_html)),
        ("GET", "/workbench") | ("GET", "/workbench/") => {
            Ok(html_response("200 OK", workbench_html))
        }
        ("GET", "/workbench/api/auth/whoami") => {
            let reviewer = crate::expert_system::reviewer_from_ctx(ctx);
            Ok(json_response(
                "200 OK",
                &serde_json::json!({
                    "tenant_id": ctx.tenant_id,
                    "session_origin": ctx.session_origin,
                    "reviewer": reviewer,
                })
                .to_string(),
            ))
        }
        ("GET", "/workbench/api/summary") => {
            handle_workbench_summary_request(storage, ctx, "/workbench/api/summary").await
        }
        ("GET", summary_path) if summary_path.starts_with("/workbench/api/summary?") => {
            handle_workbench_summary_request(storage, ctx, summary_path).await
        }
        ("GET", "/workbench/api/judge/config") => handle_judge_config_get(session).await,
        ("POST", "/workbench/api/judge/config") | ("PUT", "/workbench/api/judge/config") => {
            handle_judge_config_put(session, body).await
        }
        ("GET", "/workbench/api/judge/models") => handle_judge_models_get(session, path).await,
        ("GET", models_path) if models_path.starts_with("/workbench/api/judge/models?") => {
            handle_judge_models_get(session, models_path).await
        }
        ("GET", tools_path)
            if tools_path == "/workbench/api/tools/list"
                || tools_path.starts_with("/workbench/api/tools/list?") =>
        {
            handle_tools_list(session, tools_path).await
        }
        ("POST", "/workbench/api/tools/call") => {
            handle_tool_call(storage, ctx, session, body).await
        }
        ("GET", "/workbench/api/config/tunables") => handle_config_tunables_get(session).await,
        ("POST", "/workbench/api/config/tunables") | ("PUT", "/workbench/api/config/tunables") => {
            handle_config_tunables_put(session, body).await
        }
        ("POST", "/workbench/api/cql/query") => {
            let payload = parse_json_body(body)?;
            let query = payload
                .get("query")
                .and_then(|value| value.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing query"))?;
            let limit = parse_limit(&payload, 200, 1000)?;
            let result = storage.cql_query_passthrough(ctx, query, limit).await?;
            Ok(json_response("200 OK", &result.to_string()))
        }
        ("POST", "/workbench/api/sparql/query") => {
            let payload = parse_json_body(body)?;
            let query = payload
                .get("query")
                .and_then(|value| value.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing query"))?;
            let limit = parse_limit(&payload, 200, 1000)?;
            let result = storage.sparql_query_passthrough(ctx, query, limit).await?;
            Ok(json_response("200 OK", &result.to_string()))
        }
        ("POST", "/workbench/api/datalog/query") => {
            let payload = parse_json_body(body)?;
            let predicate = payload
                .get("predicate")
                .and_then(|value| value.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing predicate"))?;
            let session_id = payload
                .get("session_id")
                .and_then(|value| value.as_str())
                .and_then(|value| Uuid::parse_str(value).ok())
                .unwrap_or(Uuid::nil());
            let mut query_args = serde_json::json!({
                "predicate": predicate,
                "session_id": session_id,
            });
            let derived =
                call_tool_http(storage, ctx, session, "query_derived", query_args.clone()).await?;
            let explain = call_tool_http(
                storage,
                ctx,
                session,
                "explain_derived",
                serde_json::json!({
                    "predicate": predicate,
                    "session_id": session_id,
                    "limit": 16,
                }),
            )
            .await?;
            query_args["derived_facts"] = derived["derived_facts"].clone();
            query_args["count"] = derived["count"].clone();
            query_args["explanations"] = explain["explanations"].clone();
            query_args["latency_ms"] = explain["latency_ms"].clone();
            Ok(json_response("200 OK", &query_args.to_string()))
        }
        ("GET", "/workbench/api/rules") => {
            let source = query_param(path, "source").unwrap_or_else(|| "effective".to_string());
            let family = query_param(path, "family").unwrap_or_else(|| "*".to_string());
            let family_arg = if family == "*" {
                Value::String("*".into())
            } else {
                Value::String(family.clone())
            };
            let result = call_tool_http(
                storage,
                ctx,
                session,
                "manage_rules",
                serde_json::json!({
                    "action": "list",
                    "source": source,
                    "family": family_arg,
                }),
            )
            .await?;
            let rows: Vec<Value> = result["rules"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|rule| {
                    let rule_id = rule["rule_id"].as_str().unwrap_or_default().to_string();
                    serde_json::json!({
                        "id": rule_id.clone(),
                        "rule_id": rule_id,
                        "name": rule["name"].clone(),
                        "source": rule["source"].clone(),
                        "scope": rule["source"].clone(),
                        "family": rule["family"].clone(),
                        "priority": rule["version"].clone(),
                        "version": rule["version"].clone(),
                        "approval_state": rule.get("approval_state").cloned().unwrap_or(Value::Null),
                        "condition": rule["rule_body"].clone(),
                        "rule_body": rule["rule_body"].clone(),
                        "rule_weight": rule.get("rule_weight").cloned().unwrap_or(Value::Null),
                        "state": rule["state"].clone(),
                        "updated_at": chrono::Utc::now(),
                        "enabled": rule["state"].as_str().unwrap_or("active") == "active",
                    })
                })
                .collect();
            Ok(json_response(
                "200 OK",
                &serde_json::json!({ "rules": rows }).to_string(),
            ))
        }
        ("GET", rules_path) if rules_path.starts_with("/workbench/api/rules?") => {
            let source =
                query_param(rules_path, "source").unwrap_or_else(|| "effective".to_string());
            let family = query_param(rules_path, "family").unwrap_or_else(|| "*".to_string());
            let family_arg = if family == "*" {
                Value::String("*".into())
            } else {
                Value::String(family.clone())
            };
            let result = call_tool_http(
                storage,
                ctx,
                session,
                "manage_rules",
                serde_json::json!({
                    "action": "list",
                    "source": source,
                    "family": family_arg,
                }),
            )
            .await?;
            let rows: Vec<Value> = result["rules"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|rule| {
                    let rule_id = rule["rule_id"].as_str().unwrap_or_default().to_string();
                    serde_json::json!({
                        "id": rule_id.clone(),
                        "rule_id": rule_id,
                        "name": rule["name"].clone(),
                        "source": rule["source"].clone(),
                        "scope": rule["source"].clone(),
                        "family": rule["family"].clone(),
                        "priority": rule["version"].clone(),
                        "version": rule["version"].clone(),
                        "approval_state": rule.get("approval_state").cloned().unwrap_or(Value::Null),
                        "condition": rule["rule_body"].clone(),
                        "rule_body": rule["rule_body"].clone(),
                        "rule_weight": rule.get("rule_weight").cloned().unwrap_or(Value::Null),
                        "state": rule["state"].clone(),
                        "updated_at": chrono::Utc::now(),
                        "enabled": rule["state"].as_str().unwrap_or("active") == "active",
                    })
                })
                .collect();
            Ok(json_response(
                "200 OK",
                &serde_json::json!({ "rules": rows }).to_string(),
            ))
        }
        ("POST", "/workbench/api/rules") => {
            let payload = parse_json_body(body)?;
            let action = payload
                .get("action")
                .and_then(|value| value.as_str())
                .unwrap_or("put");
            let result = match action {
                "put" => {
                    let name = payload
                        .get("name")
                        .and_then(|value| value.as_str())
                        .unwrap_or("workbench-rule");
                    let condition = payload
                        .get("condition")
                        .and_then(|value| value.as_str())
                        .ok_or_else(|| anyhow::anyhow!("missing condition"))?;
                    let rule_body = if payload
                        .get("rule_body")
                        .and_then(|value| value.as_str())
                        .is_some()
                    {
                        payload["rule_body"].as_str().unwrap().to_string()
                    } else {
                        let predicate = payload
                            .get("predicate")
                            .and_then(|value| value.as_str())
                            .unwrap_or_else(|| {
                                payload
                                    .get("family")
                                    .and_then(|value| value.as_str())
                                    .unwrap_or("derived_rule")
                            });
                        format!("{predicate} :- {condition}.")
                    };
                    let rule_id = payload
                        .get("rule_id")
                        .and_then(|value| value.as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| name.to_ascii_lowercase().replace(' ', "-"));
                    call_tool_http(
                        storage,
                        ctx,
                        session,
                        "manage_rules",
                        serde_json::json!({
                            "action": "put",
                            "rule_id": rule_id,
                            "name": name,
                            "family": payload.get("family").and_then(|value| value.as_str()),
                            "rule_weight": payload.get("rule_weight").and_then(|value| value.as_f64()).unwrap_or(1.0),
                            "rule_body": rule_body,
                        }),
                    )
                    .await?
                }
                "deprecate" => {
                    let rule_id = payload
                        .get("rule_id")
                        .and_then(|value| value.as_str())
                        .ok_or_else(|| anyhow::anyhow!("missing rule_id"))?;
                    call_tool_http(
                        storage,
                        ctx,
                        session,
                        "manage_rules",
                        serde_json::json!({
                            "action": "deprecate",
                            "rule_id": rule_id,
                        }),
                    )
                    .await?
                }
                "approve" | "reject" => {
                    let rule_id = payload
                        .get("rule_id")
                        .and_then(|value| value.as_str())
                        .ok_or_else(|| anyhow::anyhow!("missing rule_id"))?;
                    call_tool_http(
                        storage,
                        ctx,
                        session,
                        "manage_approvals",
                        serde_json::json!({
                            "action": "record",
                            "artifact_kind": "rule",
                            "artifact_ref": rule_id,
                            "decision": if action == "approve" { "approved" } else { "rejected" },
                            "review_note": payload.get("review_note").and_then(|value| value.as_str()),
                        }),
                    )
                    .await?
                }
                other => return Err(anyhow::anyhow!("unsupported rules action: {other}")),
            };
            Ok(json_response("200 OK", &result.to_string()))
        }
        ("GET", "/workbench/api/approvals") => {
            let approvals: Vec<Value> = storage
                .entity_list_all(ctx)
                .await
                .map_err(|e| anyhow::anyhow!("failed to list approval mirror entities: {e}"))?
                .into_iter()
                .filter(|entry| {
                    entry.entity_type == crate::expert_system::APPROVAL_MIRROR_ENTITY_TYPE
                })
                .map(|entry| {
                    let artifact_kind = entry
                        .properties
                        .get("artifact_kind")
                        .and_then(|v| v.as_str())
                        .unwrap_or("general");
                    let artifact_ref = entry
                        .properties
                        .get("artifact_ref")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    let session_scope = entry
                        .properties
                        .get("session_scope")
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "null".to_string());
                    serde_json::json!({
                        "id": format!("{artifact_kind}|{artifact_ref}|{session_scope}"),
                        "requester": entry.properties.get("reviewer").cloned().unwrap_or(Value::String("system".into())),
                        "kind": artifact_kind,
                        "target": artifact_ref,
                        "state": entry.properties.get("decision").cloned().unwrap_or(Value::String("proposed".into())),
                        "explanation": entry.properties.get("review_note").cloned().unwrap_or(Value::String("No explanation attached".into())),
                    })
                })
                .collect();
            Ok(json_response(
                "200 OK",
                &serde_json::json!({ "approvals": approvals }).to_string(),
            ))
        }
        ("GET", "/workbench/api/aliases") => {
            let aliases = if let Some(alias_name) = query_param(path, "alias_name") {
                call_tool_http(
                    storage,
                    ctx,
                    session,
                    "manage_aliases",
                    serde_json::json!({
                        "action": "list",
                        "alias_name": alias_name,
                    }),
                )
                .await?
                .get("aliases")
                .and_then(|value| value.as_array())
                .cloned()
                .unwrap_or_default()
            } else {
                storage
                    .entity_list_all(ctx)
                    .await
                    .map_err(|e| anyhow::anyhow!("failed to list alias mirror entities: {e}"))?
                    .into_iter()
                    .filter(|entry| entry.entity_type == crate::expert_system::ALIAS_MIRROR_ENTITY_TYPE)
                    .map(|entry| {
                        serde_json::json!({
                            "alias_id": entry.properties.get("alias_id").cloned().unwrap_or(Value::Null),
                            "alias_name": entry.properties.get("alias_name").cloned().unwrap_or(Value::String(entry.entity_name)),
                            "scope_kind": entry.properties.get("scope_kind").cloned().unwrap_or(Value::String("global".into())),
                            "scope_ref": entry.properties.get("scope_ref").cloned().unwrap_or(Value::String("*".into())),
                            "canonical_tool": entry.properties.get("canonical_tool").cloned().unwrap_or(Value::Null),
                            "status": entry.properties.get("status").cloned().unwrap_or(Value::String("proposed".into())),
                            "updated_at": entry.updated_at,
                        })
                    })
                    .collect()
            };
            Ok(json_response(
                "200 OK",
                &serde_json::json!({ "aliases": aliases }).to_string(),
            ))
        }
        ("GET", aliases_path) if aliases_path.starts_with("/workbench/api/aliases?") => {
            let aliases = if let Some(alias_name) = query_param(aliases_path, "alias_name") {
                call_tool_http(
                    storage,
                    ctx,
                    session,
                    "manage_aliases",
                    serde_json::json!({
                        "action": "list",
                        "alias_name": alias_name,
                    }),
                )
                .await?
                .get("aliases")
                .and_then(|value| value.as_array())
                .cloned()
                .unwrap_or_default()
            } else {
                storage
                    .entity_list_all(ctx)
                    .await
                    .map_err(|e| anyhow::anyhow!("failed to list alias mirror entities: {e}"))?
                    .into_iter()
                    .filter(|entry| entry.entity_type == crate::expert_system::ALIAS_MIRROR_ENTITY_TYPE)
                    .map(|entry| {
                        serde_json::json!({
                            "alias_id": entry.properties.get("alias_id").cloned().unwrap_or(Value::Null),
                            "alias_name": entry.properties.get("alias_name").cloned().unwrap_or(Value::String(entry.entity_name)),
                            "scope_kind": entry.properties.get("scope_kind").cloned().unwrap_or(Value::String("global".into())),
                            "scope_ref": entry.properties.get("scope_ref").cloned().unwrap_or(Value::String("*".into())),
                            "canonical_tool": entry.properties.get("canonical_tool").cloned().unwrap_or(Value::Null),
                            "status": entry.properties.get("status").cloned().unwrap_or(Value::String("proposed".into())),
                            "updated_at": entry.updated_at,
                        })
                    })
                    .collect()
            };
            Ok(json_response(
                "200 OK",
                &serde_json::json!({ "aliases": aliases }).to_string(),
            ))
        }
        ("POST", "/workbench/api/aliases") => {
            let payload = parse_json_body(body)?;
            let alias_name = payload
                .get("alias_name")
                .and_then(|value| value.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing alias_name"))?;
            let canonical_tool = payload
                .get("canonical_tool")
                .and_then(|value| value.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing canonical_tool"))?;
            let scope_kind = payload
                .get("scope_kind")
                .and_then(|value| value.as_str())
                .unwrap_or("global");
            let mut args = serde_json::json!({
                "action": "put",
                "alias_name": alias_name,
                "canonical_tool": canonical_tool,
                "scope_kind": scope_kind,
                "status": payload.get("status").and_then(|value| value.as_str()).unwrap_or("proposed"),
                "parameter_map": payload.get("parameter_map").cloned().unwrap_or_else(|| serde_json::json!({})),
                "fixed_arguments": payload.get("fixed_arguments").cloned().unwrap_or_else(|| serde_json::json!({})),
                "args_templates": payload.get("args_templates").cloned().unwrap_or_else(|| serde_json::json!({})),
            });
            if let Some(workspace_scope) = payload
                .get("workspace_scope")
                .and_then(|value| value.as_str())
            {
                args["workspace_scope"] = Value::String(workspace_scope.to_string());
            }
            if let Some(scope_ref) = payload.get("scope_ref").and_then(|value| value.as_str()) {
                args["scope_ref"] = Value::String(scope_ref.to_string());
            }
            if let Some(session_scope) = payload
                .get("session_scope")
                .and_then(|value| value.as_str())
            {
                args["session_scope"] = Value::String(session_scope.to_string());
            }
            let result = call_tool_http(storage, ctx, session, "manage_aliases", args).await?;
            Ok(json_response("200 OK", &result.to_string()))
        }
        ("POST", "/workbench/api/explanations/query") => {
            let payload = parse_json_body(body)?;
            let predicate = payload
                .get("predicate")
                .and_then(|value| value.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing predicate"))?;
            let mut args = serde_json::json!({
                "predicate": predicate,
                "limit": payload.get("limit").and_then(|value| value.as_u64()).unwrap_or(16),
            });
            if let Some(session_id) = payload.get("session_id").and_then(|value| value.as_str()) {
                args["session_id"] = Value::String(session_id.to_string());
            }
            if let Some(src_id) = payload.get("src_id").and_then(|value| value.as_str()) {
                args["src_id"] = Value::String(src_id.to_string());
            }
            if let Some(dst_id) = payload.get("dst_id").and_then(|value| value.as_str()) {
                args["dst_id"] = Value::String(dst_id.to_string());
            }
            let result = call_tool_http(storage, ctx, session, "explain_derived", args).await?;
            Ok(json_response("200 OK", &result.to_string()))
        }
        ("POST", approval_path)
            if approval_path.starts_with("/workbench/api/approvals/")
                && (approval_path.ends_with("/approve") || approval_path.ends_with("/reject")) =>
        {
            let approve = approval_path.ends_with("/approve");
            let artifact = approval_path
                .trim_start_matches("/workbench/api/approvals/")
                .trim_end_matches("/approve")
                .trim_end_matches("/reject");
            let artifact = decode_query_component(artifact)?;
            let parts: Vec<&str> = artifact.split('|').collect();
            anyhow::ensure!(parts.len() == 3, "invalid approval target id");
            let session_scope = parts[2].trim_matches('"').parse::<Uuid>().ok();
            let result = call_tool_http(
                storage,
                ctx,
                session,
                "manage_approvals",
                serde_json::json!({
                    "action": "record",
                    "artifact_kind": parts[0],
                    "artifact_ref": parts[1],
                    "decision": if approve { "approved" } else { "rejected" },
                    "session_scope": session_scope,
                }),
            )
            .await?;
            Ok(json_response("200 OK", &result.to_string()))
        }
        ("GET", viz_path) if viz_path.starts_with("/viz/snapshot") => {
            Ok(snapshot_stream_required_response())
        }
        ("GET", viz_path) if viz_path.starts_with("/viz/api/derived_facts") => {
            let session_id = query_param(viz_path, "session_id")
                .and_then(|value| Uuid::parse_str(&value).ok())
                .unwrap_or(Uuid::nil());
            let predicate = query_param(viz_path, "predicate").unwrap_or_else(|| "related".into());
            let facts = crate::datalog::query_predicate(
                storage,
                ctx,
                session_id,
                &predicate,
                &crate::config::DatalogConfig::default(),
            )
            .await
            .unwrap_or_default();
            Ok(json_response(
                "200 OK",
                &serde_json::json!({
                    "derived_facts": facts,
                    "count": facts.len(),
                    "total": facts.len(),
                })
                .to_string(),
            ))
        }
        _ => Ok("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into()),
    }
}

/// MCP Streamable-HTTP response for notifications and client-sent
/// JSON-RPC responses: 202 Accepted, zero body. `Content-Length: 0`
/// is explicit so keep-alive clients know where this response ends.
fn accepted_no_body_response() -> String {
    "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".into()
}

/// Run the visualization dashboard HTTP server on a dedicated port.
///
/// Serves the static HTML dashboard at `/viz` and upgrades `/viz/ws`
/// connections to WebSocket for live event streaming. Runs independently
/// of the MCP transport server.
///
/// On WebSocket connect, sends a `VizEvent::Snapshot` with current graph
/// state so new clients don't start with a blank canvas.
// Already sat at clippy's seven-argument threshold before auth existed; adding
// VizAuth tips it to eight. The three auth values are already bundled, and
// grouping the remaining unrelated parameters (bind, port, bus, storage, ctx,
// session, routes) purely to satisfy a counter would obscure them rather than
// clarify anything.
#[allow(clippy::too_many_arguments)]
pub async fn serve_viz<S: Storage + 'static>(
    bind_addr: &str,
    port: u16,
    event_bus: Arc<EventBus>,
    storage: Arc<S>,
    ctx: Arc<TenantContext>,
    session_id: Uuid,
    shell_routes: ShellRouteConfig,
    auth: VizAuth,
) -> anyhow::Result<()> {
    let addr = format!("{bind_addr}:{port}");
    let listener = TcpListener::bind(&addr).await?;
    tracing::info!("viz server listening on {addr}");

    loop {
        let (stream, peer) = listener.accept().await?;
        let bus = Arc::clone(&event_bus);
        let storage = Arc::clone(&storage);
        let ctx = Arc::clone(&ctx);
        let shell_routes = shell_routes.clone();
        let conn_auth = auth.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_viz_connection(
                stream,
                bus,
                storage,
                ctx,
                session_id,
                &shell_routes,
                &conn_auth,
            )
            .await
            {
                tracing::debug!("viz connection from {peer} closed: {e}");
            }
        });
    }
}

/// Parse `?session=<uuid>` out of a request path, ignoring malformed
/// values. Used by viz routes that can be scoped to a specific
/// session without reconnecting.
fn route_path(path: &str) -> &str {
    path.split_once('?').map(|(route, _)| route).unwrap_or(path)
}

fn session_override(path: &str) -> Option<Uuid> {
    let (_, query) = path.split_once('?')?;
    for pair in query.split('&') {
        if let Some(raw) = pair.strip_prefix("session=")
            && let Ok(id) = Uuid::parse_str(raw.trim())
        {
            return Some(id);
        }
    }
    None
}

fn viz_scope_override(path: &str) -> Option<VizSnapshotScope> {
    let (_, query) = path.split_once('?')?;
    for pair in query.split('&') {
        if let Some(raw) = pair.strip_prefix("scope=") {
            return Some(VizSnapshotScope::parse(raw.trim()));
        }
    }
    None
}

/// Run `/consolidate` on the spawned connection task. `run_consolidation`
/// is idempotent (edge upserts), so partial completion on cancellation
/// is safe; emitted `EdgeCreated` events are best-effort and a missed
/// event shows up on the next snapshot refresh.
async fn handle_consolidate<S: Storage>(
    stream: &mut tokio::net::TcpStream,
    storage: &S,
    ctx: &TenantContext,
    event_bus: &EventBus,
    session_id: Uuid,
) -> anyhow::Result<()> {
    let result = crate::dream::run_consolidation(storage, ctx, session_id).await;
    let (status, body) = match result {
        Ok(r) => {
            for (src, tgt) in &r.edges {
                event_bus.emit(crate::viz::VizEvent::EdgeCreated {
                    edge: crate::viz::VizEdge {
                        source: src.to_string(),
                        target: tgt.to_string(),
                        edge_type: "CO_OCCURS".into(),
                        strength: None,
                    },
                });
            }
            let json = serde_json::json!({
                "entities_processed": r.entities_processed,
                "connections_created": r.connections_created,
                "insights": r.insights,
            });
            ("200 OK", json.to_string())
        }
        Err(e) => (
            "500 Internal Server Error",
            serde_json::json!({"error": e.to_string()}).to_string(),
        ),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: application/json\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    Ok(())
}

/// Proxy to LM Studio's `/v1/models` for the viz enrichment tab.
/// Keeps the 5s reqwest timeout — a default `reqwest::Client` has
/// none, which would let a dead LLM hang the spawned task until the
/// outer `REQUEST_BUDGET` fires.
async fn handle_enrich_models(
    stream: &mut tokio::net::TcpStream,
    path: &str,
) -> anyhow::Result<()> {
    let llm_url = path
        .split('?')
        .nth(1)
        .and_then(|q| {
            q.split('&')
                .find_map(|p| p.strip_prefix("url="))
                .map(|raw| {
                    raw.replace("%3A", ":")
                        .replace("%2F", "/")
                        .replace("%3a", ":")
                        .replace("%2f", "/")
                })
        })
        .unwrap_or_else(|| "http://localhost:1234".to_string());

    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "viz: reqwest client build failed");
            let body = serde_json::json!({
                "error": format!("reqwest client build failed: {e}")
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 500 Internal Server Error\r\n\
                 Content-Type: application/json\r\n\
                 Access-Control-Allow-Origin: *\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await?;
            return Ok(());
        }
    };
    let (status, body) = match client
        .get(format!("{}/v1/models", llm_url.trim_end_matches('/')))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => match resp.text().await {
            Ok(t) => ("200 OK", t),
            Err(e) => {
                tracing::warn!(error = %e, "viz: LLM response body read failed");
                (
                    "502 Bad Gateway",
                    format!(
                        "{{\"error\":\"LLM response body read failed: {}\"}}",
                        e.to_string().replace('"', "'")
                    ),
                )
            }
        },
        Ok(resp) => (
            "502 Bad Gateway",
            format!("{{\"error\":\"LLM API returned {}\"}}", resp.status()),
        ),
        Err(e) => (
            "502 Bad Gateway",
            format!("{{\"error\":\"{}\"}}", e.to_string().replace('"', "'")),
        ),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: application/json\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    Ok(())
}

/// Everything viz needs to authenticate a caller.
///
/// Bundled because the three always travel together and are meaningless apart:
/// the validator says whether credentials are good, the sessions turn a good
/// credential into a browser cookie, and `tls_enabled` decides whether that
/// cookie may carry `Secure` (setting it over plain HTTP makes the browser drop
/// the cookie entirely).
#[derive(Clone)]
pub struct VizAuth {
    pub sessions: Arc<crate::viz_session::VizSessions>,
    pub credential_validator: Arc<CredentialValidator>,
    pub tls_enabled: bool,
}

/// Authorize a viz request, returning a `Set-Cookie` value when a new session
/// was just established.
///
/// Two accepted credentials, both checked against the SAME validator the other
/// ports use, so this is not a parallel auth scheme:
///   - a live session cookie (browsers, which cannot set headers on a
///     WebSocket handshake);
///   - `Authorization`, for everything that is not a browser (curl, the Rust
///     workbench). Presenting it also mints a session, so a browser that was
///     prompted for Basic auth on `/viz` carries a cookie afterwards and never
///     needs to send credentials on the upgrade.
fn viz_authorize(
    headers: &[(String, String)],
    validator: &CredentialValidator,
    sessions: &crate::viz_session::VizSessions,
) -> Option<Option<String>> {
    if let Some(token) = crate::viz_session::session_token_from_headers(headers)
        && sessions.validate(&token)
    {
        return Some(None);
    }

    if authenticate_from_headers(headers, validator).is_ok() {
        return Some(Some(sessions.issue()));
    }

    None
}

/// Handle a single viz HTTP connection.
///
/// Runs entirely in a spawned task — the accept loop does nothing
/// but hand off. Every route (including `POST /consolidate` and
/// `/viz/ws`) builds its own state lazily; the accept loop no longer
/// pre-builds snapshots or peeks request bytes.
async fn handle_viz_connection<S: crate::storage::Storage + 'static>(
    mut stream: tokio::net::TcpStream,
    event_bus: Arc<EventBus>,
    storage: Arc<S>,
    ctx: Arc<crate::types::TenantContext>,
    default_session_id: Uuid,
    shell_routes: &ShellRouteConfig,
    auth: &VizAuth,
) -> anyhow::Result<()> {
    let request = match read_http_request(&mut stream, MAX_REQUEST_BYTES).await {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!(error = %e, "viz: incomplete or malformed request");
            return Ok(());
        }
    };
    let (method, path, headers, _body) = parse_http_request(&request)?;
    let route = route_path(path);
    let effective_session = session_override(path).unwrap_or(default_session_id);
    let initial_viz_scope = viz_scope_override(path).unwrap_or(VizSnapshotScope::All);

    // Authorize BEFORE routing, so a route added later is protected by default.
    //
    // This is deliberate: the cross-origin hole existed because validate_origin
    // was a per-route control and /viz/ws was the one route that forgot it. A
    // gate in front of the match cannot be forgotten by a new arm.
    let issued_cookie = match viz_authorize(&headers, &*auth.credential_validator, &auth.sessions) {
        Some(issued) => issued,
        None => {
            let body = "viz requires authentication";
            let response = format!(
                "HTTP/1.1 401 Unauthorized\r\n\
                 WWW-Authenticate: Basic realm=\"Ferrosa Memory viz\"\r\n\
                 Content-Type: text/plain\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await?;
            return Ok(());
        }
    };
    let set_cookie = issued_cookie
        .map(|token| {
            format!(
                "Set-Cookie: {}\r\n",
                crate::viz_session::set_cookie_header(&token, auth.tls_enabled)
            )
        })
        .unwrap_or_default();

    match (method, route) {
        ("POST", p) if p.starts_with("/consolidate") => {
            handle_consolidate(&mut stream, &*storage, &ctx, &event_bus, default_session_id)
                .await?;
        }
        ("GET", p) if p.starts_with("/viz/api/enrich/models") => {
            handle_enrich_models(&mut stream, p).await?;
        }
        ("GET", "/") | ("GET", "/viz") => {
            let viz_html = render_viz_html(shell_routes);
            let response = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: text/html; charset=utf-8\r\n\
                 Cache-Control: no-cache, no-store, must-revalidate\r\n\
                 Pragma: no-cache\r\n\
                 Expires: 0\r\n\
                 {set_cookie}\
                 Content-Length: {}\r\n\r\n{}",
                viz_html.len(),
                viz_html
            );
            stream.write_all(response.as_bytes()).await?;
        }
        (method, route) if method == "GET" && route.starts_with("/viz/snapshot") => {
            let response = snapshot_stream_required_response();
            stream.write_all(response.as_bytes()).await?;
        }
        (method, route) if method == "GET" && route.starts_with("/viz/api/derived_facts") => {
            handle_viz_derived_facts_request(
                &mut stream,
                Arc::clone(&storage),
                Arc::clone(&ctx),
                path,
            )
            .await?;
        }
        ("GET", "/subscribe/anomalies") => {
            handle_anomaly_sse(stream, event_bus).await?;
        }
        ("GET", "/viz/ws") => {
            // Reject cross-origin upgrades BEFORE anything else.
            //
            // A WebSocket handshake is not subject to CORS: the browser will
            // open it and hand the response to the calling page. Loopback is no
            // defence, because the connection originates from the user's own
            // browser -- so any page they visit could open ws://127.0.0.1:<viz>
            // /viz/ws and read the entire graph. Confirmed against a running
            // daemon: `Origin: https://evil.example` returned 101 and streamed
            // SnapshotStreamChunk frames.
            //
            // validate_origin already guards the MCP surface (subscriptions and
            // requests). It was never applied here, which is the whole bug: a
            // non-loopback Origin is now rejected, and a same-origin or
            // header-less client (curl, the Rust workbench) still connects.
            if let Err(message) = validate_origin(&headers) {
                tracing::warn!(%message, "rejecting viz WebSocket upgrade with invalid Origin");
                let response = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n";
                stream.write_all(response.as_bytes()).await?;
                return Ok(());
            }

            // Validate WebSocket upgrade headers
            let has_upgrade = headers.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("upgrade") && v.eq_ignore_ascii_case("websocket")
            });
            if !has_upgrade {
                let response = "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n";
                stream.write_all(response.as_bytes()).await?;
                return Ok(());
            }

            // Extract Sec-WebSocket-Key for handshake
            let ws_key = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("sec-websocket-key"))
                .map(|(_, v)| v.as_str());

            if ws_key.is_none() {
                let response = "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n";
                stream.write_all(response.as_bytes()).await?;
                return Ok(());
            }

            // Complete WebSocket handshake manually then hand off to tungstenite
            let accept_key = compute_ws_accept(ws_key.unwrap());
            let handshake = format!(
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Accept: {accept_key}\r\n\r\n"
            );
            stream.write_all(handshake.as_bytes()).await?;

            // Wrap in tungstenite WebSocket (already upgraded)
            let ws_stream = tokio_tungstenite::WebSocketStream::from_raw_socket(
                stream,
                tokio_tungstenite::tungstenite::protocol::Role::Server,
                None,
            )
            .await;

            handle_viz_ws(
                ws_stream,
                event_bus,
                &*storage,
                (*ctx).clone(),
                effective_session,
                initial_viz_scope,
            )
            .await;
        }
        _ => {
            let response = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
            stream.write_all(response.as_bytes()).await?;
        }
    }

    Ok(())
}

/// Handle a WebSocket connection for the viz dashboard.
///
/// Sends a clustered `VizEvent::Snapshot` (crate level by default), then
/// listens for both event bus broadcasts and client drill-down messages.
/// The full flat node/edge data is kept in memory so drill-down requests
/// can be served without re-querying storage.
async fn send_viz_event(
    write: &mut futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        Message,
    >,
    event: &VizEvent,
) -> bool {
    let json = match serde_json::to_string(event) {
        Ok(j) => j,
        Err(e) => {
            tracing::warn!("viz: failed to serialize event: {e}");
            return false;
        }
    };
    write.send(Message::Text(json.into())).await.is_ok()
}

/// Transport for pushing viz events to one client. The production sink is
/// the websocket writer; unit tests drive the snapshot builder and its drain
/// loops with an in-memory collecting sink.
trait VizSink {
    /// Send one event. Returns `false` when the client is gone.
    fn send_event(&mut self, event: &VizEvent) -> impl std::future::Future<Output = bool> + Send;
}

impl VizSink
    for futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        Message,
    >
{
    async fn send_event(&mut self, event: &VizEvent) -> bool {
        send_viz_event(self, event).await
    }
}

/// One element produced by a paged snapshot stream.
enum SnapshotElem {
    Node(viz::VizNode),
    Edge(VizEdge),
}

/// How one paged stream drain ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainStatus {
    /// Producer finished normally and everything was flushed.
    Completed,
    /// Idle budget elapsed; partial data was served (fail-soft path for
    /// backend lane contention).
    IdleTimeout,
    /// Storage reported an error mid-stream; partial data was served.
    ProducerError,
    /// The cursor-progress guard stopped a non-progressing server cursor —
    /// a designed, loudly logged fallback for server-side paging bugs. The
    /// deduplicated rows collected so far were emitted and the snapshot ends
    /// with an error-bearing `SnapshotStreamEnd`.
    GuardTripped,
    /// A websocket send failed; the client is gone.
    SendFailed,
}

/// Mutable state shared by every paged stream within one snapshot.
struct SnapshotProgress {
    total_nodes: usize,
    total_edges: usize,
    /// Edge buffer shared across edge streams so small tails coalesce.
    edge_chunk: Vec<VizEdge>,
    /// Guard-trip descriptions, surfaced on `SnapshotStreamEnd` as `error`.
    truncations: Vec<String>,
}

impl SnapshotProgress {
    fn new(chunk_size: usize) -> Self {
        Self {
            total_nodes: 0,
            total_edges: 0,
            edge_chunk: Vec::with_capacity(chunk_size),
            truncations: Vec::new(),
        }
    }
}

/// Per-stream drain parameters.
struct DrainSpec<'a> {
    /// Human-readable stream label for logs and truncation errors.
    label: &'a str,
    chunk_size: usize,
    /// Cursor progress guard; fresh per stream because each stream is one
    /// server-side cursor.
    guard: viz::CursorProgressGuard,
    /// How long the producer may go silent before the drain gives up and
    /// serves a partial (truncated) snapshot. Defaults to
    /// [`VIZ_STREAM_IDLE_BUDGET`]; injectable so tests can trip the idle path
    /// deterministically without a multi-second wait.
    idle_budget: std::time::Duration,
}

impl<'a> DrainSpec<'a> {
    fn new(label: &'a str, chunk_size: usize) -> Self {
        Self {
            label,
            chunk_size,
            guard: viz::CursorProgressGuard::new(),
            idle_budget: VIZ_STREAM_IDLE_BUDGET,
        }
    }
}

/// Drain one paged storage stream into `SnapshotStreamChunk`s.
///
/// Every page is fed through the stream's [`viz::CursorProgressGuard`]: rows
/// are deduplicated by `key_of` (bounded by the guard's seen-key cap) and a
/// cursor that stops progressing — e.g. a server whose `paging_state` cycles
/// and re-serves the same row window forever — is terminated instead of
/// producing an infinite duplicate stream. Returning drops `producer`, which
/// cancels the underlying paged query.
///
/// The idle budget is the existing fail-soft path: if the producer goes
/// silent for `VIZ_STREAM_IDLE_BUDGET` the drain stops, serving partial
/// snapshot data instead of hanging the browser.
async fn drain_snapshot_stream<T, W: VizSink>(
    write: &mut W,
    producer: impl std::future::Future<Output = ()>,
    rx: &mut tokio::sync::mpsc::Receiver<anyhow::Result<Vec<T>>>,
    mut spec: DrainSpec<'_>,
    key_of: impl Fn(&T) -> u64,
    into_elem: impl Fn(T) -> SnapshotElem,
    progress: &mut SnapshotProgress,
) -> DrainStatus {
    tokio::pin!(producer);
    let idle_deadline = tokio::time::sleep(spec.idle_budget);
    tokio::pin!(idle_deadline);
    let mut producer_done = false;
    let mut node_chunk: Vec<viz::VizNode> = Vec::new();
    let mut status = DrainStatus::Completed;
    'stream: loop {
        tokio::select! {
            _ = &mut producer, if !producer_done => producer_done = true,
            _ = &mut idle_deadline, if !producer_done => {
                let idle_ms = spec.idle_budget.as_millis() as u64;
                tracing::warn!(
                    stream = spec.label,
                    timeout_ms = idle_ms,
                    "viz: snapshot stream idle timeout; serving partial snapshot"
                );
                // Fail loud: an idle-timeout drain serves a PARTIAL snapshot, so
                // record a truncation the end event surfaces as TRUNCATED rather
                // than letting the browser render a subset as a complete graph.
                progress.truncations.push(format!(
                    "{}: idle timeout after {idle_ms}ms; served partial snapshot",
                    spec.label,
                ));
                status = DrainStatus::IdleTimeout;
                break 'stream;
            }
            batch = rx.recv() => {
                match batch {
                    Some(Ok(rows)) => {
                        idle_deadline.as_mut().reset(
                            tokio::time::Instant::now() + spec.idle_budget,
                        );
                        spec.guard.begin_page();
                        for row in rows {
                            if !spec.guard.note_row(key_of(&row)) {
                                continue; // duplicate row: already emitted
                            }
                            match into_elem(row) {
                                SnapshotElem::Node(node) => {
                                    progress.total_nodes += 1;
                                    node_chunk.push(node);
                                    if node_chunk.len() >= spec.chunk_size {
                                        let nodes = std::mem::take(&mut node_chunk);
                                        if !write
                                            .send_event(&VizEvent::SnapshotStreamChunk {
                                                nodes,
                                                edges: Vec::new(),
                                            })
                                            .await
                                        {
                                            return DrainStatus::SendFailed;
                                        }
                                    }
                                }
                                SnapshotElem::Edge(edge) => {
                                    progress.total_edges += 1;
                                    progress.edge_chunk.push(edge);
                                    if progress.edge_chunk.len() >= spec.chunk_size {
                                        let edges = std::mem::take(&mut progress.edge_chunk);
                                        if !write
                                            .send_event(&VizEvent::SnapshotStreamChunk {
                                                nodes: Vec::new(),
                                                edges,
                                            })
                                            .await
                                        {
                                            return DrainStatus::SendFailed;
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(stall) = spec.guard.end_page() {
                            let stats = spec.guard.stats();
                            tracing::error!(
                                stream = spec.label,
                                reason = %stall,
                                pages = stats.pages,
                                rows_delivered = stats.delivered,
                                unique_rows = stats.unique,
                                "viz: snapshot cursor is not progressing; truncating \
                                 stream after emitting deduplicated rows (server-side \
                                 paging bug?)"
                            );
                            progress.truncations.push(format!(
                                "{}: server cursor not progressing ({stall}; pages={}, \
                                 rows_delivered={}, unique_rows={})",
                                spec.label, stats.pages, stats.delivered, stats.unique,
                            ));
                            status = DrainStatus::GuardTripped;
                            break 'stream;
                        }
                    }
                    Some(Err(e)) => {
                        tracing::warn!(
                            error = %e,
                            stream = spec.label,
                            "viz: snapshot stream failed; serving partial snapshot"
                        );
                        // Fail loud: the stream errored mid-flight, so the
                        // snapshot is partial. Record a truncation so the end
                        // event is TRUNCATED (with the cause), not a silent LIVE.
                        progress.truncations.push(format!(
                            "{}: stream error: {e}; served partial snapshot",
                            spec.label,
                        ));
                        status = DrainStatus::ProducerError;
                        break 'stream;
                    }
                    None if producer_done => break 'stream,
                    None => {}
                }
            }
        }
        if producer_done && rx.is_empty() {
            break;
        }
    }
    if !node_chunk.is_empty()
        && !write
            .send_event(&VizEvent::SnapshotStreamChunk {
                nodes: node_chunk,
                edges: Vec::new(),
            })
            .await
    {
        return DrainStatus::SendFailed;
    }
    status
}

/// Row identity for a typed edge (progress/dedup key). Includes `session_id`
/// so distinct rows that render as the same visual edge never look like a
/// stalled cursor.
fn typed_edge_row_key(edge: &crate::types::TypedEdge) -> u64 {
    viz::row_key(&(
        edge.session_id,
        edge.src_id,
        edge.edge_type.as_str(),
        edge.dst_id,
    ))
}

fn typed_edge_elem(edge: crate::types::TypedEdge) -> SnapshotElem {
    SnapshotElem::Edge(VizEdge {
        source: edge.src_id.to_string(),
        target: edge.dst_id.to_string(),
        edge_type: edge.edge_type,
        strength: Some(edge.weight as f32),
    })
}

/// Row identity for a temporal edge; includes `relation_time`/`ordinal`
/// because turn chains legitimately repeat (src, type, dst) triples.
fn temporal_edge_row_key(edge: &crate::context_segment::TemporalEdge) -> u64 {
    viz::row_key(&(
        edge.session_id,
        edge.src_id,
        edge.edge_type.as_str(),
        edge.dst_id,
        edge.relation_time,
        edge.ordinal,
    ))
}

/// Temporal edges have no weight, so `strength` is `None`.
fn temporal_edge_elem(edge: crate::context_segment::TemporalEdge) -> SnapshotElem {
    SnapshotElem::Edge(VizEdge {
        source: edge.src_id.to_string(),
        target: edge.dst_id.to_string(),
        edge_type: edge.edge_type,
        strength: None,
    })
}

fn entity_row_key(entity: &crate::types::EntityEntry) -> u64 {
    viz::row_key(&(entity.session_id, entity.entity_id))
}

fn entity_elem(entity: crate::types::EntityEntry) -> SnapshotElem {
    SnapshotElem::Node(viz::entity_to_viz_node(&entity))
}

fn fold_row_key(fold: &crate::types::FoldEntry) -> u64 {
    viz::row_key(&(fold.session_id, fold.fold_id))
}

fn fold_elem(fold: crate::types::FoldEntry) -> SnapshotElem {
    SnapshotElem::Node(viz::fold_to_viz_node(&fold))
}

/// Error surfaced on `SnapshotStreamEnd` when any stream's cursor-progress
/// guard tripped. `None` on a healthy snapshot.
fn snapshot_truncation_error(truncations: &[String]) -> Option<String> {
    if truncations.is_empty() {
        None
    } else {
        Some(format!("snapshot truncated: {}", truncations.join("; ")))
    }
}

async fn send_streaming_viz_snapshot<W: VizSink, S: Storage>(
    write: &mut W,
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    scope: VizSnapshotScope,
) -> bool {
    const VIZ_CHUNK_SIZE: usize = 500;

    if !write
        .send_event(&VizEvent::SnapshotStreamStart {
            level: None,
            parent: None,
        })
        .await
    {
        return false;
    }

    let mut progress = SnapshotProgress::new(VIZ_CHUNK_SIZE);

    match scope {
        VizSnapshotScope::All => {
            let (tx, mut rx) = tokio::sync::mpsc::channel(4);
            let producer = storage.entity_stream_all(ctx.clone(), VIZ_CHUNK_SIZE, tx);
            let status = drain_snapshot_stream(
                write,
                producer,
                &mut rx,
                DrainSpec::new("entities(all)", VIZ_CHUNK_SIZE),
                entity_row_key,
                entity_elem,
                &mut progress,
            )
            .await;
            if status == DrainStatus::SendFailed {
                return false;
            }
        }
        VizSnapshotScope::SessionOnly | VizSnapshotScope::GlobalOnly => {
            let sessions = match scope {
                VizSnapshotScope::SessionOnly => viz_scoped_overview_sessions(ctx, session_id),
                VizSnapshotScope::GlobalOnly => {
                    let mut sessions = vec![
                        Uuid::nil(),
                        crate::scope::tenant_global_session_uuid(ctx.tenant_id),
                    ];
                    sessions.sort_unstable();
                    sessions.dedup();
                    sessions
                }
                VizSnapshotScope::All => unreachable!(),
            };
            for sid in sessions {
                let (tx, mut rx) = tokio::sync::mpsc::channel(4);
                let producer = storage.entity_stream_session(ctx.clone(), sid, VIZ_CHUNK_SIZE, tx);
                let label = format!("entities(session {sid})");
                let status = drain_snapshot_stream(
                    write,
                    producer,
                    &mut rx,
                    DrainSpec::new(&label, VIZ_CHUNK_SIZE),
                    entity_row_key,
                    entity_elem,
                    &mut progress,
                )
                .await;
                if status == DrainStatus::SendFailed {
                    return false;
                }
            }
        }
    }

    {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let producer = storage.fold_stream_all(ctx.clone(), VIZ_CHUNK_SIZE, tx);
        let status = drain_snapshot_stream(
            write,
            producer,
            &mut rx,
            DrainSpec::new("folds(all)", VIZ_CHUNK_SIZE),
            fold_row_key,
            fold_elem,
            &mut progress,
        )
        .await;
        if status == DrainStatus::SendFailed {
            return false;
        }
    }

    let swapped_ctx = TenantContext {
        tenant_id: session_id,
        session_origin: ctx.session_origin.clone(),
    };

    // Do not run tenant-wide legacy edge-table scans as part of the initial
    // browser stream. Those tables require ALLOW FILTERING and can saturate
    // FerrosaDB bulk lanes on large persisted datasets. Tenant-wide all-scope
    // graph edges come from the typed_edges table, which is the current labeled
    // edge store and has a paged streaming storage path.
    match scope {
        VizSnapshotScope::All => {
            for (edge_ctx, label) in [
                (ctx.clone(), "current"),
                (swapped_ctx.clone(), "legacy-swapped"),
            ] {
                if label == "legacy-swapped" && edge_ctx.tenant_id == ctx.tenant_id {
                    continue;
                }
                let (tx, mut rx) = tokio::sync::mpsc::channel(4);
                let producer = storage.typed_edge_stream_all(edge_ctx, VIZ_CHUNK_SIZE, tx);
                let drain_label = format!("typed-edges({label})");
                let status = drain_snapshot_stream(
                    write,
                    producer,
                    &mut rx,
                    DrainSpec::new(&drain_label, VIZ_CHUNK_SIZE),
                    typed_edge_row_key,
                    typed_edge_elem,
                    &mut progress,
                )
                .await;
                if status == DrainStatus::SendFailed {
                    return false;
                }
            }
            // Stream temporal_edges (next_turn/previous_turn and *_context_segment)
            // tenant-wide so turn/segment chains render in the all-scope graph.
            // Same paged-cursor + idle-budget + progress-guard contract as the
            // typed-edge stream.
            for (edge_ctx, label) in [
                (ctx.clone(), "current"),
                (swapped_ctx.clone(), "legacy-swapped"),
            ] {
                if label == "legacy-swapped" && edge_ctx.tenant_id == ctx.tenant_id {
                    continue;
                }
                let (tx, mut rx) = tokio::sync::mpsc::channel(4);
                let producer = storage.temporal_edge_stream_all(edge_ctx, VIZ_CHUNK_SIZE, tx);
                let drain_label = format!("temporal-edges({label})");
                let status = drain_snapshot_stream(
                    write,
                    producer,
                    &mut rx,
                    DrainSpec::new(&drain_label, VIZ_CHUNK_SIZE),
                    temporal_edge_row_key,
                    temporal_edge_elem,
                    &mut progress,
                )
                .await;
                if status == DrainStatus::SendFailed {
                    return false;
                }
            }
        }
        _ => {
            let probe = match scope {
                VizSnapshotScope::SessionOnly => viz_scoped_overview_sessions(ctx, session_id),
                VizSnapshotScope::GlobalOnly => {
                    let mut probe = vec![
                        Uuid::nil(),
                        crate::scope::tenant_global_session_uuid(ctx.tenant_id),
                    ];
                    probe.sort_unstable();
                    probe.dedup();
                    probe
                }
                VizSnapshotScope::All => unreachable!(),
            };
            for probe_ctx in [ctx, &swapped_ctx] {
                for sid in &probe {
                    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
                    let producer = storage.typed_edge_stream_session(
                        (*probe_ctx).clone(),
                        *sid,
                        VIZ_CHUNK_SIZE,
                        tx,
                    );
                    let label = format!("typed-edges(session {sid})");
                    let status = drain_snapshot_stream(
                        write,
                        producer,
                        &mut rx,
                        DrainSpec::new(&label, VIZ_CHUNK_SIZE),
                        typed_edge_row_key,
                        typed_edge_elem,
                        &mut progress,
                    )
                    .await;
                    if status == DrainStatus::SendFailed {
                        return false;
                    }
                }
            }
            // Stream temporal_edges per probed session so turn/segment chains
            // (next_turn/previous_turn, *_context_segment) render in this scope.
            for probe_ctx in [ctx, &swapped_ctx] {
                for sid in &probe {
                    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
                    let producer = storage.temporal_edge_stream_session(
                        (*probe_ctx).clone(),
                        *sid,
                        VIZ_CHUNK_SIZE,
                        tx,
                    );
                    let label = format!("temporal-edges(session {sid})");
                    let status = drain_snapshot_stream(
                        write,
                        producer,
                        &mut rx,
                        DrainSpec::new(&label, VIZ_CHUNK_SIZE),
                        temporal_edge_row_key,
                        temporal_edge_elem,
                        &mut progress,
                    )
                    .await;
                    if status == DrainStatus::SendFailed {
                        return false;
                    }
                }
            }
        }
    }

    if !progress.edge_chunk.is_empty() {
        let edges = std::mem::take(&mut progress.edge_chunk);
        if !write
            .send_event(&VizEvent::SnapshotStreamChunk {
                nodes: Vec::new(),
                edges,
            })
            .await
        {
            return false;
        }
    }

    write
        .send_event(&VizEvent::SnapshotStreamEnd {
            total_nodes: progress.total_nodes,
            total_edges: progress.total_edges,
            error: snapshot_truncation_error(&progress.truncations),
        })
        .await
}

/// Handle a WebSocket connection for the viz dashboard.
///
/// Sends a bounded chunk stream, then listens for both event bus broadcasts and
/// client navigation messages. Navigation requests re-stream current storage
/// state instead of retaining a full server-side graph cache.
async fn handle_viz_ws<S: Storage>(
    ws_stream: tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    event_bus: Arc<EventBus>,
    storage: &S,
    ctx: TenantContext,
    session_id: Uuid,
    scope: VizSnapshotScope,
) {
    use futures_util::StreamExt;

    let (mut write, mut read) = futures_util::StreamExt::split(ws_stream);

    if !send_streaming_viz_snapshot(&mut write, storage, &ctx, session_id, scope).await {
        return;
    }

    let mut rx = event_bus.subscribe();

    loop {
        tokio::select! {
            result = rx.recv() => {
                match result {
                    Ok(event) => {
                        if !send_viz_event(&mut write, &event).await {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("viz: WebSocket client lagged by {n} events");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            msg = read.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(client_msg) = serde_json::from_str::<viz::VizClientMessage>(&text) {
                            let requested_scope = match client_msg {
                                viz::VizClientMessage::ToggleView { ref mode }
                                    if mode == "global" || mode == "overview" => VizSnapshotScope::GlobalOnly,
                                // Browser refresh/detail requests intentionally default to the
                                // tenant-wide stream. This is the stress-test path used to expose
                                // backpressure/materialization bugs in the async browser pipeline;
                                // keep it uncapped and chunked instead of silently falling back to
                                // the small scoped overview.
                                _ => VizSnapshotScope::All,
                            };
                            if !send_streaming_viz_snapshot(&mut write, storage, &ctx, session_id, requested_scope).await {
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }
}

/// Handle an SSE connection for anomaly alert subscriptions (Sprint 4.9).
///
/// Sends HTTP headers for Server-Sent Events, then subscribes to the event
/// bus and streams only `AnomalyDetected` events as SSE `data:` lines.
/// Runs until the client disconnects or the event bus is dropped.
async fn handle_anomaly_sse(
    mut stream: tokio::net::TcpStream,
    event_bus: Arc<EventBus>,
) -> anyhow::Result<()> {
    // Send SSE response headers
    let headers = "HTTP/1.1 200 OK\r\n\
                   Content-Type: text/event-stream\r\n\
                   Cache-Control: no-cache\r\n\
                   Connection: keep-alive\r\n\
                   \r\n";
    stream.write_all(headers.as_bytes()).await?;

    let mut rx = event_bus.subscribe();
    tracing::info!("anomaly SSE client connected");

    loop {
        match rx.recv().await {
            Ok(event) => {
                // Only forward AnomalyDetected events
                if !matches!(event, VizEvent::AnomalyDetected { .. }) {
                    continue;
                }
                let json = match serde_json::to_string(&event) {
                    Ok(j) => j,
                    Err(e) => {
                        tracing::warn!("anomaly SSE: failed to serialize event: {e}");
                        continue;
                    }
                };
                let sse_frame = format!("event: anomaly\ndata: {json}\n\n");
                if stream.write_all(sse_frame.as_bytes()).await.is_err() {
                    break; // Client disconnected
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                tracing::warn!("anomaly SSE: client lagged by {n} events");
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                break; // EventBus dropped
            }
        }
    }

    Ok(())
}

/// Scope of a viz snapshot: which partitions the builder pulls entities from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VizSnapshotScope {
    /// Just the configured viz session (pre-Sprint-1 behavior).
    SessionOnly,
    /// Only global-scope entities (tenant sentinel partition).
    GlobalOnly,
    /// Every entity for the tenant (union across sessions).
    #[default]
    All,
}

impl VizSnapshotScope {
    /// Parse a scope value from a query string. Unknown values → `All`.
    pub fn parse(raw: &str) -> Self {
        match raw {
            "session" => Self::SessionOnly,
            "global" => Self::GlobalOnly,
            _ => Self::All,
        }
    }
}

fn viz_scoped_overview_sessions(ctx: &TenantContext, session_id: Uuid) -> Vec<Uuid> {
    let mut sessions = vec![
        session_id,
        Uuid::nil(),
        crate::scope::tenant_global_session_uuid(ctx.tenant_id),
    ];
    sessions.sort_unstable();
    sessions.dedup();
    sessions
}

/// Build a `VizEvent::Snapshot` from current storage state.
///
/// Queries entities and edges for the given scope and converts them
/// to visualization types. `scope=SessionOnly` preserves pre-Sprint-1
/// behavior (one session); `All` unions every partition for the tenant;
/// `GlobalOnly` hits only the tenant-global sentinel.
#[cfg(test)]
async fn build_snapshot<S: Storage>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    scope: VizSnapshotScope,
) -> VizEvent {
    // Query entities for the configured scope.
    tracing::info!(
        tenant_id = %ctx.tenant_id,
        %session_id,
        session_is_nil = session_id.is_nil(),
        ?scope,
        "viz: building snapshot"
    );
    let entities_result = match scope {
        VizSnapshotScope::SessionOnly => storage.entity_list_session(ctx, session_id).await,
        VizSnapshotScope::GlobalOnly => {
            let global = crate::scope::tenant_global_session_uuid(ctx.tenant_id);
            storage.entity_list_session(ctx, global).await
        }
        VizSnapshotScope::All => storage.entity_list_all(ctx).await,
    };

    let mut nodes: Vec<viz::VizNode> = match &entities_result {
        Ok(entities) => {
            tracing::info!(count = entities.len(), "viz: loaded entities for snapshot");
            entities.iter().map(viz::entity_to_viz_node).collect()
        }
        Err(e) => {
            tracing::warn!("viz: failed to load entities for snapshot: {e}");
            Vec::new()
        }
    };

    // Load folds so MENTIONED_IN and FOLDED_INTO edges have visible targets.
    let folds_result = storage.fold_list_all(ctx).await;
    match folds_result {
        Ok(folds) => nodes.extend(folds.iter().map(viz::fold_to_viz_node)),
        Err(e) => tracing::warn!("viz: failed to load folds for snapshot: {e}"),
    }

    let node_ids: std::collections::HashSet<&str> = nodes.iter().map(|n| n.id.as_str()).collect();

    // Load edges using the swapped tenant context — legacy edges have
    // tenant_id and session_id swapped due to a data bug. The node_ids
    // filter below ensures only edges between visible entities are shown.
    let swapped_ctx = TenantContext {
        tenant_id: session_id,
        session_origin: ctx.session_origin.clone(),
    };
    let mut all_edges = match storage.edge_list_all(&swapped_ctx).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "viz: edge_list_all(swapped_ctx) failed; serving empty edge set");
            Vec::new()
        }
    };
    tracing::info!(
        swapped_count = all_edges.len(),
        "viz: loaded edges with swapped ctx"
    );
    // Also load correctly-keyed edges (from new consolidation runs).
    if let Ok(mut correct) = storage.edge_list_all(ctx).await {
        tracing::info!(
            correct_count = correct.len(),
            "viz: loaded edges with correct ctx"
        );
        all_edges.append(&mut correct);
    }
    tracing::info!(
        total_edges = all_edges.len(),
        node_count = node_ids.len(),
        "viz: total edges before node filter"
    );
    let edges_result: anyhow::Result<Vec<_>> = Ok(all_edges);

    // Send CO_OCCURS edges that have a real strength value.
    // Zero/null strength edges are noise (e.g., bulk-ingested entities that
    // co-occur only because they share the same session).
    let mut edges: Vec<VizEdge> = match edges_result {
        Ok(raw_edges) => raw_edges
            .into_iter()
            .filter_map(|(src, tgt, etype)| {
                let src_s = src.to_string();
                let tgt_s = tgt.to_string();
                if node_ids.contains(src_s.as_str()) && node_ids.contains(tgt_s.as_str()) {
                    Some(VizEdge {
                        source: src_s,
                        target: tgt_s,
                        edge_type: etype,
                        strength: None,
                    })
                } else {
                    None
                }
            })
            .collect(),
        Err(e) => {
            tracing::warn!("viz: failed to load edges for snapshot: {e}");
            Vec::new()
        }
    };
    // Assign default strength to CO_OCCURS edges that lack it (from co_occurs_with table).
    for e in &mut edges {
        if e.edge_type == "CO_OCCURS" && e.strength.is_none() {
            e.strength = Some(0.5);
        }
    }

    // Load typed edges (depends_on, contains, calls, TAGGED_AS, PARENT_TAG, etc.).
    //
    // When `scope == All` (the default), query every session for the tenant in
    // a single pass so that entities stored under any session (nil session for
    // forge ingest, tenant-global-session for skills/tags, per-session for
    // user work) all have their edges rendered. When a specific scope is
    // requested, probe only the sessions that scope covers.
    let mut typed_edges = match scope {
        VizSnapshotScope::All => match storage.typed_edge_list_all(ctx).await {
            Ok(typed_edge_rows) => {
                tracing::info!(
                    count = typed_edge_rows.len(),
                    "viz: loaded typed edges across all sessions"
                );
                typed_edge_rows
            }
            Err(e) => {
                tracing::warn!(error = %e, "viz: typed_edge_list_all failed");
                Vec::new()
            }
        },
        _ => {
            let mut probe = vec![session_id];
            let nil = uuid::Uuid::nil();
            if session_id != nil {
                probe.push(nil);
            }
            if matches!(scope, VizSnapshotScope::GlobalOnly) {
                let global = crate::scope::tenant_global_session_uuid(ctx.tenant_id);
                if !probe.contains(&global) {
                    probe.push(global);
                }
            }
            let mut acc = Vec::new();
            for sid in probe {
                match storage.typed_edge_list_session(ctx, sid).await {
                    Ok(mut typed_edge_rows) => {
                        tracing::info!(
                            session_id = %sid,
                            count = typed_edge_rows.len(),
                            "viz: loaded typed edges for session"
                        );
                        acc.append(&mut typed_edge_rows);
                    }
                    Err(e) => {
                        tracing::warn!(session_id = %sid, error = %e, "viz: typed_edge_list_session failed");
                    }
                }
            }
            acc
        }
    };

    // Legacy recovery path: older data could be written with tenant_id and
    // session_id swapped. Non-typed graph edges already probe `swapped_ctx`;
    // typed_edges need the same fallback or the viz can show zero edges while
    // the rows still exist on disk under the legacy tenant key.
    if swapped_ctx.tenant_id != ctx.tenant_id {
        match scope {
            VizSnapshotScope::All => match storage.typed_edge_list_all(&swapped_ctx).await {
                Ok(mut legacy) => {
                    tracing::info!(
                        count = legacy.len(),
                        "viz: loaded legacy swapped typed edges across all sessions"
                    );
                    typed_edges.append(&mut legacy);
                }
                Err(e) => {
                    tracing::warn!(error = %e, "viz: typed_edge_list_all(swapped_ctx) failed")
                }
            },
            _ => {
                let mut legacy_probe = vec![ctx.tenant_id, session_id];
                legacy_probe.sort_unstable();
                legacy_probe.dedup();
                for sid in legacy_probe {
                    match storage.typed_edge_list_session(&swapped_ctx, sid).await {
                        Ok(mut legacy) => {
                            tracing::info!(
                                session_id = %sid,
                                count = legacy.len(),
                                "viz: loaded legacy swapped typed edges for session"
                            );
                            typed_edges.append(&mut legacy);
                        }
                        Err(e) => {
                            tracing::warn!(session_id = %sid, error = %e, "viz: typed_edge_list_session(swapped_ctx) failed")
                        }
                    }
                }
            }
        }
    }

    let mut seen_typed_edges = std::collections::HashSet::new();
    for typed_edge in typed_edges {
        if !seen_typed_edges.insert((
            typed_edge.src_id,
            typed_edge.edge_type.clone(),
            typed_edge.dst_id,
        )) {
            continue;
        }
        let src_s = typed_edge.src_id.to_string();
        let dst_s = typed_edge.dst_id.to_string();
        if node_ids.contains(src_s.as_str()) && node_ids.contains(dst_s.as_str()) {
            edges.push(VizEdge {
                source: src_s,
                target: dst_s,
                edge_type: typed_edge.edge_type,
                strength: Some(typed_edge.weight as f32),
            });
        }
    }

    // Load temporal_edges (next_turn/previous_turn, *_context_segment) so turn
    // and segment chains render — mirrors the production /viz/ws streamer. This
    // test helper exercises the real streaming temporal_edge_stream_* methods,
    // draining their bounded channel into memory for assertions.
    let mut temporal_edges: Vec<crate::context_segment::TemporalEdge> = Vec::new();
    match scope {
        VizSnapshotScope::All => {
            let (tx, mut rx) = tokio::sync::mpsc::channel(64);
            let producer = storage.temporal_edge_stream_all(ctx.clone(), 500, tx);
            let collector = async {
                let mut out = Vec::new();
                while let Some(item) = rx.recv().await {
                    if let Ok(chunk) = item {
                        out.extend(chunk);
                    }
                }
                out
            };
            let (_, collected) = tokio::join!(producer, collector);
            temporal_edges.extend(collected);
        }
        _ => {
            let mut probe = vec![session_id];
            let nil = Uuid::nil();
            if session_id != nil {
                probe.push(nil);
            }
            if matches!(scope, VizSnapshotScope::GlobalOnly) {
                let global = crate::scope::tenant_global_session_uuid(ctx.tenant_id);
                if !probe.contains(&global) {
                    probe.push(global);
                }
            }
            for sid in probe {
                let (tx, mut rx) = tokio::sync::mpsc::channel(64);
                let producer = storage.temporal_edge_stream_session(ctx.clone(), sid, 500, tx);
                let collector = async {
                    let mut out = Vec::new();
                    while let Some(item) = rx.recv().await {
                        if let Ok(chunk) = item {
                            out.extend(chunk);
                        }
                    }
                    out
                };
                let (_, collected) = tokio::join!(producer, collector);
                temporal_edges.extend(collected);
            }
        }
    }
    let mut seen_temporal = std::collections::HashSet::new();
    for temporal_edge in temporal_edges {
        if !seen_temporal.insert((
            temporal_edge.src_id,
            temporal_edge.edge_type.clone(),
            temporal_edge.dst_id,
        )) {
            continue;
        }
        let src_s = temporal_edge.src_id.to_string();
        let dst_s = temporal_edge.dst_id.to_string();
        if node_ids.contains(src_s.as_str()) && node_ids.contains(dst_s.as_str()) {
            edges.push(VizEdge {
                source: src_s,
                target: dst_s,
                edge_type: temporal_edge.edge_type,
                strength: None,
            });
        }
    }

    let total_n = nodes.len();
    let total_e = edges.len();
    VizEvent::Snapshot {
        nodes,
        edges,
        level: None,
        parent: None,
        total_nodes: Some(total_n),
        total_edges: Some(total_e),
    }
}

/// Build a clustered `VizEvent::Snapshot` at the requested hierarchy level.
///
/// Operates on already-fetched full node/edge data (avoids requiring `Storage`
/// which is not `Send`-bounded, so this can run inside `tokio::spawn`).
///
/// - `level=crate` (default): groups entities by crate name (first `::` segment),
///   aggregates edges between crates. Non-code entities go into a "Research" cluster.
/// - `level=module&parent=X`: shows modules within crate X.
/// - `level=function&parent=X::Y`: shows leaf entities within module X::Y.
#[cfg(test)]
#[allow(dead_code)]
fn cluster_snapshot(
    all_nodes: &[viz::VizNode],
    all_edges: &[viz::VizEdge],
    level: &viz::VizLevel,
    parent: Option<&str>,
) -> VizEvent {
    let graph_total_nodes = all_nodes.len();
    let graph_total_edges = all_edges.len();
    // Helper: extract the crate name from an entity label (first `::` segment).
    fn crate_name(label: &str) -> &str {
        label.split("::").next().unwrap_or(label)
    }

    // Helper: extract crate::module from an entity label (first two `::` segments).
    fn module_name(label: &str) -> String {
        let parts: Vec<&str> = label.split("::").collect();
        if parts.len() >= 2 {
            format!("{}::{}", parts[0], parts[1])
        } else {
            label.to_string()
        }
    }

    // Classify entity types into "code" vs "research" for top-level grouping.
    fn is_code_entity(entity_type: &str) -> bool {
        matches!(
            entity_type,
            "crate"
                | "module"
                | "section"
                | "function"
                | "struct"
                | "enum"
                | "trait"
                | "impl"
                | "method"
                | "const"
                | "type"
                | "macro"
                | "mod"
                | "app"
        )
    }

    fn is_code_entity_group(group_name: &str) -> bool {
        !matches!(
            group_name,
            "Papers"
                | "People"
                | "Concepts"
                | "Organizations"
                | "Decisions"
                | "Skills"
                | "Tags"
                | "Other"
        )
    }

    match level {
        viz::VizLevel::Crate => {
            // Group all entities by crate. Non-code entities go to "Research".
            let mut crate_groups: std::collections::HashMap<String, Vec<usize>> =
                std::collections::HashMap::new();

            for (i, node) in all_nodes.iter().enumerate() {
                let group = if is_code_entity(&node.entity_type) {
                    let label = &node.label;
                    if label.contains("::") || node.entity_type == "crate" {
                        crate_name(label).to_string()
                    } else {
                        // Bare names (functions without crate prefix) → group as "Ungrouped Code"
                        "Ungrouped Code".to_string()
                    }
                } else {
                    // Group non-code entities by type: "Papers", "People", "Skills", etc.
                    match node.entity_type.as_str() {
                        "document" => "Papers".to_string(),
                        "person" => "People".to_string(),
                        "concept" => "Concepts".to_string(),
                        "org" => "Organizations".to_string(),
                        "bug" | "decision" | "pattern" | "preference" => "Decisions".to_string(),
                        "skill" => "Skills".to_string(),
                        "tag" => "Tags".to_string(),
                        _ => "Other".to_string(),
                    }
                };
                crate_groups.entry(group).or_default().push(i);
            }

            // Build one aggregate node per crate.
            let mut crate_nodes: Vec<viz::VizNode> = Vec::new();
            // Map original node id -> crate group name
            let mut node_to_crate: std::collections::HashMap<&str, String> =
                std::collections::HashMap::new();

            for (crate_label, member_indices) in &crate_groups {
                let child_count = member_indices.len();

                // Determine entity_type for the cluster node
                let entity_type = if matches!(
                    crate_label.as_str(),
                    "Papers"
                        | "People"
                        | "Concepts"
                        | "Organizations"
                        | "Decisions"
                        | "Skills"
                        | "Tags"
                        | "Other"
                ) {
                    match crate_label.as_str() {
                        "Papers" => "document",
                        "People" => "person",
                        "Concepts" => "concept",
                        "Organizations" => "org",
                        "Decisions" => "decision",
                        "Skills" => "skill",
                        "Tags" => "tag",
                        _ => "concept",
                    }
                    .to_string()
                } else {
                    "crate".to_string()
                };

                // Use max confidence from members
                let max_confidence = member_indices
                    .iter()
                    .map(|&i| all_nodes[i].confidence)
                    .fold(0.0_f64, f64::max);

                for &i in member_indices {
                    node_to_crate.insert(&all_nodes[i].id, crate_label.clone());
                }

                crate_nodes.push(viz::VizNode {
                    id: format!("cluster:{crate_label}"),
                    label: crate_label.clone(),
                    node_type: "cluster".into(),
                    entity_type,
                    state: "active".into(),
                    confidence: max_confidence,
                    created_at: String::new(),
                    context: format!("{child_count} entities"),
                    child_count: Some(child_count),
                    ..Default::default()
                });
            }

            // Aggregate edges between crate clusters.
            let mut edge_weights: std::collections::HashMap<(String, String), (f64, String)> =
                std::collections::HashMap::new();

            for edge in all_edges {
                let src_crate = node_to_crate.get(edge.source.as_str());
                let tgt_crate = node_to_crate.get(edge.target.as_str());
                if let (Some(sc), Some(tc)) = (src_crate, tgt_crate) {
                    if sc == tc {
                        continue; // skip intra-crate edges
                    }
                    let key = if sc < tc {
                        (format!("cluster:{sc}"), format!("cluster:{tc}"))
                    } else {
                        (format!("cluster:{tc}"), format!("cluster:{sc}"))
                    };
                    let weight = edge.strength.unwrap_or(0.5) as f64;
                    let entry = edge_weights
                        .entry(key)
                        .or_insert((0.0, edge.edge_type.clone()));
                    entry.0 += weight;
                }
            }

            let crate_edges: Vec<viz::VizEdge> = edge_weights
                .into_iter()
                .map(|((src, tgt), (weight, etype))| viz::VizEdge {
                    source: src,
                    target: tgt,
                    edge_type: etype,
                    strength: Some(weight.min(1.0) as f32),
                })
                .collect();

            VizEvent::Snapshot {
                nodes: crate_nodes,
                edges: crate_edges,
                level: Some("crate".into()),
                parent: None,
                total_nodes: Some(graph_total_nodes),
                total_edges: Some(graph_total_edges),
            }
        }

        viz::VizLevel::Module => {
            let parent_crate = parent.unwrap_or("");

            // Filter to entities belonging to the specified crate/group.
            let in_crate: Vec<&viz::VizNode> = all_nodes
                .iter()
                .filter(|n| {
                    if !is_code_entity_group(parent_crate) {
                        // For non-code groups, match by entity type
                        match parent_crate {
                            "Papers" => n.entity_type == "document",
                            "People" => n.entity_type == "person",
                            "Concepts" => n.entity_type == "concept",
                            "Organizations" => n.entity_type == "org",
                            "Decisions" => matches!(
                                n.entity_type.as_str(),
                                "decision" | "bug" | "pattern" | "preference"
                            ),
                            _ => !is_code_entity(&n.entity_type),
                        }
                    } else {
                        is_code_entity(&n.entity_type) && crate_name(&n.label) == parent_crate
                    }
                })
                .collect();

            // Group by module (second :: segment).
            let mut mod_groups: std::collections::HashMap<String, Vec<usize>> =
                std::collections::HashMap::new();

            // For non-code groups, show individual entities directly (flat, no sub-grouping)
            if !is_code_entity_group(parent_crate) {
                let node_ids: std::collections::HashSet<&str> =
                    in_crate.iter().map(|n| n.id.as_str()).collect();
                let flat_nodes: Vec<viz::VizNode> = in_crate.iter().map(|n| (*n).clone()).collect();
                let flat_edges: Vec<viz::VizEdge> = all_edges
                    .iter()
                    .filter(|e| {
                        node_ids.contains(e.source.as_str()) && node_ids.contains(e.target.as_str())
                    })
                    .cloned()
                    .collect();
                return VizEvent::Snapshot {
                    nodes: flat_nodes,
                    edges: flat_edges,
                    level: Some("function".into()), // leaf level — no further drill-down
                    parent: Some(parent_crate.to_string()),
                    total_nodes: Some(graph_total_nodes),
                    total_edges: Some(graph_total_edges),
                };
            }

            for (i, node) in in_crate.iter().enumerate() {
                let group = if false {
                    // (dead branch — non-code handled above)
                    node.entity_type.clone()
                } else {
                    let parts: Vec<&str> = node.label.split("::").collect();
                    if parts.len() >= 2 {
                        parts[1].to_string()
                    } else {
                        "(root)".to_string()
                    }
                };
                mod_groups.entry(group).or_default().push(i);
            }

            let mut mod_nodes: Vec<viz::VizNode> = Vec::new();
            let mut node_to_mod: std::collections::HashMap<&str, String> =
                std::collections::HashMap::new();

            for (mod_label, member_indices) in &mod_groups {
                let child_count = member_indices.len();
                let full_label = if !is_code_entity_group(parent_crate) {
                    mod_label.clone()
                } else {
                    format!("{parent_crate}::{mod_label}")
                };

                let max_confidence = member_indices
                    .iter()
                    .map(|&i| in_crate[i].confidence)
                    .fold(0.0_f64, f64::max);

                for &i in member_indices {
                    node_to_mod.insert(&in_crate[i].id, full_label.clone());
                }

                mod_nodes.push(viz::VizNode {
                    id: format!("cluster:{full_label}"),
                    label: mod_label.clone(),
                    node_type: "cluster".into(),
                    entity_type: "module".into(),
                    state: "active".into(),
                    confidence: max_confidence,
                    created_at: String::new(),
                    context: format!("{child_count} entities"),
                    child_count: Some(child_count),
                    ..Default::default()
                });
            }

            // Aggregate edges between modules.
            let member_ids: std::collections::HashSet<&str> =
                in_crate.iter().map(|n| n.id.as_str()).collect();

            let mut edge_weights: std::collections::HashMap<(String, String), (f64, String)> =
                std::collections::HashMap::new();

            for edge in all_edges {
                let src_in = member_ids.contains(edge.source.as_str());
                let tgt_in = member_ids.contains(edge.target.as_str());
                if !src_in || !tgt_in {
                    continue;
                }
                let src_mod = node_to_mod.get(edge.source.as_str());
                let tgt_mod = node_to_mod.get(edge.target.as_str());
                if let (Some(sm), Some(tm)) = (src_mod, tgt_mod) {
                    if sm == tm {
                        continue;
                    }
                    let key = if sm < tm {
                        (format!("cluster:{sm}"), format!("cluster:{tm}"))
                    } else {
                        (format!("cluster:{tm}"), format!("cluster:{sm}"))
                    };
                    let weight = edge.strength.unwrap_or(0.5) as f64;
                    let entry = edge_weights
                        .entry(key)
                        .or_insert((0.0, edge.edge_type.clone()));
                    entry.0 += weight;
                }
            }

            let mod_edges: Vec<viz::VizEdge> = edge_weights
                .into_iter()
                .map(|((src, tgt), (weight, etype))| viz::VizEdge {
                    source: src,
                    target: tgt,
                    edge_type: etype,
                    strength: Some(weight.min(1.0) as f32),
                })
                .collect();

            VizEvent::Snapshot {
                nodes: mod_nodes,
                edges: mod_edges,
                level: Some("module".into()),
                parent: Some(parent_crate.to_string()),
                total_nodes: Some(graph_total_nodes),
                total_edges: Some(graph_total_edges),
            }
        }

        viz::VizLevel::Function => {
            let parent_module = parent.unwrap_or("");

            // Filter to entities within the specified module.
            let in_module: Vec<&viz::VizNode> = all_nodes
                .iter()
                .filter(|n| {
                    if !is_code_entity(&n.entity_type) {
                        // For research drill-down, parent_module is the entity_type
                        n.entity_type == parent_module
                    } else {
                        let mn = module_name(&n.label);
                        mn == parent_module
                    }
                })
                .collect();

            let member_ids: std::collections::HashSet<&str> =
                in_module.iter().map(|n| n.id.as_str()).collect();

            // Return the raw entity nodes (no clustering).
            let leaf_nodes: Vec<viz::VizNode> = in_module.iter().map(|n| (*n).clone()).collect();

            let leaf_edges: Vec<viz::VizEdge> = all_edges
                .iter()
                .filter(|e| {
                    member_ids.contains(e.source.as_str()) && member_ids.contains(e.target.as_str())
                })
                .cloned()
                .collect();

            VizEvent::Snapshot {
                nodes: leaf_nodes,
                edges: leaf_edges,
                level: Some("function".into()),
                parent: Some(parent_module.to_string()),
                total_nodes: Some(graph_total_nodes),
                total_edges: Some(graph_total_edges),
            }
        }
    }
}

/// Build a `VizEvent::Snapshot` containing only the neighborhood of a given
/// entity, found by BFS through the edge list for up to `hops` levels.
///
/// Returns all reached nodes plus edges that connect any two reached nodes.
#[cfg(test)]
#[allow(dead_code)]
fn neighborhood_snapshot(
    all_nodes: &[viz::VizNode],
    all_edges: &[viz::VizEdge],
    entity_id: &str,
    hops: usize,
) -> VizEvent {
    use std::collections::{HashMap, HashSet, VecDeque};

    let graph_total_nodes = all_nodes.len();
    let graph_total_edges = all_edges.len();

    // Build adjacency list from edges.
    let mut adjacency: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in all_edges {
        adjacency
            .entry(edge.source.as_str())
            .or_default()
            .push(edge.target.as_str());
        adjacency
            .entry(edge.target.as_str())
            .or_default()
            .push(edge.source.as_str());
    }

    // BFS from entity_id for `hops` levels.
    let mut visited: HashSet<&str> = HashSet::new();
    let mut queue: VecDeque<(&str, usize)> = VecDeque::new();

    visited.insert(entity_id);
    queue.push_back((entity_id, 0));

    while let Some((current, depth)) = queue.pop_front() {
        if depth >= hops {
            continue;
        }
        if let Some(neighbors) = adjacency.get(current) {
            for &neighbor in neighbors {
                if visited.insert(neighbor) {
                    queue.push_back((neighbor, depth + 1));
                }
            }
        }
    }

    // Collect nodes that were reached.
    let neighborhood_nodes: Vec<viz::VizNode> = all_nodes
        .iter()
        .filter(|n| visited.contains(n.id.as_str()))
        .cloned()
        .collect();

    // Collect edges where both endpoints are in the neighborhood.
    let neighborhood_edges: Vec<viz::VizEdge> = all_edges
        .iter()
        .filter(|e| visited.contains(e.source.as_str()) && visited.contains(e.target.as_str()))
        .cloned()
        .collect();

    VizEvent::Snapshot {
        nodes: neighborhood_nodes,
        edges: neighborhood_edges,
        level: Some("neighborhood".into()),
        parent: Some(entity_id.to_string()),
        total_nodes: Some(graph_total_nodes),
        total_edges: Some(graph_total_edges),
    }
}

/// Compute the Sec-WebSocket-Accept value per RFC 6455.
fn compute_ws_accept(key: &str) -> String {
    use sha1::Digest;
    let mut hasher = sha1::Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let hash = hasher.finalize();
    base64_encode(hash.as_slice())
}

/// Minimal base64 encode (standard alphabet with padding).
fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);

        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Extract Basic auth credentials from HTTP headers and authenticate.
fn authenticate_from_headers(
    headers: &[(String, String)],
    validator: &CredentialValidator,
) -> anyhow::Result<TenantContext> {
    let (username, password) = credentials_from_headers(headers)?;
    auth::authenticate_http(&username, &password, |u, p| validator(u, p))
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// The `(username, password)` an `Authorization` header carries: Basic,
/// `Bearer user:pass`, or `Bearer base64(user:pass)`.
fn credentials_from_headers(headers: &[(String, String)]) -> anyhow::Result<(String, String)> {
    let auth_header = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        .map(|(_, v)| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("missing Authorization header"))?;

    let decoded = if let Some(encoded) = auth_header.strip_prefix("Basic ") {
        String::from_utf8(
            base64_decode(encoded).map_err(|e| anyhow::anyhow!("invalid base64: {e}"))?,
        )?
    } else if let Some(token) = auth_header.strip_prefix("Bearer ") {
        if token.contains(':') {
            token.to_string()
        } else {
            String::from_utf8(
                base64_decode(token).map_err(|e| anyhow::anyhow!("invalid bearer token: {e}"))?,
            )?
        }
    } else {
        anyhow::bail!("only Basic or Bearer auth supported");
    };

    let (username, password) = decoded
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("invalid auth credential format"))?;
    Ok((username.to_string(), password.to_string()))
}

/// Who is calling `/mcp`.
enum McpCaller {
    /// A tenant principal: served as its tenant, exactly as before M2.
    Tenant(TenantContext),
    /// The gateway, with a verified and re-checked assertion.
    Gateway(Box<crate::gateway_auth::RequestContext>),
}

fn gateway_error_response(error: &crate::gateway_auth::GatewayError) -> String {
    json_response(error.status, &error.body().to_string())
}

/// The gateway principal's credentials, when these headers carry them and
/// this server has a gateway configured.
fn gateway_principal<'a>(
    headers: &[(String, String)],
    session: &'a dispatch::SessionState,
) -> Option<&'a crate::gateway_auth::GatewayAuth> {
    let gateway = session.gateway.as_deref()?;
    let (user, pass) = credentials_from_headers(headers).ok()?;
    matches!(
        gateway.validator().authenticate(&user, &pass),
        Some(auth::AuthenticatedPrincipal::Gateway { .. })
    )
    .then_some(gateway)
}

/// Authenticate a `/mcp` caller. `Err` is the complete refusal response.
///
/// `Fmem-Assertion` is trusted only from the gateway principal; a tenant
/// principal that sends one is refused rather than having it ignored, because
/// it means a gateway is misconfigured with a tenant credential.
async fn authenticate_mcp_caller<S: Storage>(
    headers: &[(String, String)],
    validator: &CredentialValidator,
    session: &dispatch::SessionState,
    storage: &S,
) -> Result<McpCaller, String> {
    let assertion = header_value(headers, crate::gateway_assertion::ASSERTION_HEADER);
    if let Some(gateway) = gateway_principal(headers, session) {
        let now = chrono::Utc::now().timestamp();
        return match gateway.authorize(storage, assertion, now).await {
            Ok(request) => Ok(McpCaller::Gateway(Box::new(request))),
            Err(error) => {
                tracing::warn!(code = error.code, message = %error.message, "refused a gateway request");
                Err(gateway_error_response(&error))
            }
        };
    }
    if assertion.is_some() {
        tracing::warn!("refused Fmem-Assertion from a principal that is not the gateway");
        return Err(gateway_error_response(&crate::gateway_auth::GatewayError {
            status: "401 Unauthorized",
            code: "gateway_assertion_invalid",
            message: "Fmem-Assertion is accepted only from a kind = \"gateway\" principal".into(),
        }));
    }
    authenticate_from_headers(headers, validator)
        .map(McpCaller::Tenant)
        .map_err(|_| unauthorized_response())
}

/// Before a gateway request is dispatched: refuse a write without a write
/// tenant, record the actor of a write, and log every request's read set.
/// `Err` is the complete refusal response.
async fn admit_gateway_call<S: Storage>(
    gateway: &crate::gateway_auth::GatewayAuth,
    request: &crate::gateway_auth::RequestContext,
    rpc_method: &str,
    params: &Value,
    storage: &S,
) -> Result<(), String> {
    let tool = params.get("name").and_then(Value::as_str);
    let operation = match tool {
        Some(tool) if rpc_method == "tools/call" => format!("{rpc_method}:{tool}"),
        _ => rpc_method.to_string(),
    };
    tracing::info!(
        target: "gateway_audit",
        sub = %request.assertion.sub,
        dev = ?request.assertion.dev,
        act = request.actor.act(),
        jti = %request.assertion.jti,
        read = ?request.read,
        write = ?request.write,
        operation = %operation,
        "gateway request"
    );
    let reads_only = crate::gateway_auth::served_without_write_tenant(rpc_method, params);
    if request.write.is_none() && !reads_only {
        return Err(gateway_error_response(&crate::gateway_auth::GatewayError {
            status: "403 Forbidden",
            code: "no_write_tenant",
            message: format!(
                "{operation} writes, and this request's assertion names no write tenant"
            ),
        }));
    }
    // A super-admin on someone else's personal tenant: audit first, or refuse.
    gateway
        .audit_superadmin_access(request, &operation)
        .await
        .map_err(|error| gateway_error_response(&error))?;
    let Some(write) = request.write else {
        if reads_only {
            return Ok(());
        }
        return Err(gateway_error_response(&crate::gateway_auth::GatewayError {
            status: "403 Forbidden",
            code: "no_write_tenant",
            message: format!(
                "{operation} writes, and this request's assertion names no write tenant"
            ),
        }));
    };
    if reads_only {
        return Ok(());
    }
    let entry = crate::types::AuditEntry {
        tenant_id: write,
        audit_id: Uuid::now_v7(),
        operation: format!("gateway:{operation}"),
        target_table: "mcp_request".into(),
        target_id: request.assertion.jti.to_string(),
        session_id: Uuid::nil(),
        created_at: chrono::Utc::now(),
        actor: Some(request.audit_actor()),
    };
    // The signed trail is the defence against a compromised gateway, so a
    // write whose actor cannot be recorded is not performed.
    if let Err(error) = storage.audit_put(&request.tenant_context(), &entry).await {
        tracing::error!(%error, jti = %request.assertion.jti, "gateway write refused: its actor audit row could not be written");
        return Err(gateway_error_response(&crate::gateway_auth::GatewayError {
            status: "503 Service Unavailable",
            code: "audit_unavailable",
            message: format!("the actor audit row could not be written: {error}"),
        }));
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct RegisterTenantBody {
    tenant_id: Uuid,
    kind: String,
}

/// `POST /admin/tenants` — the gateway's registrar registers a tenant on this
/// memory cluster. Every replica serves it at once (the registry is read per
/// request) and starts its consolidation worker at its next registry poll.
async fn handle_register_tenant<S: Storage>(
    headers: &[(String, String)],
    body: &str,
    storage: &S,
    session: &dispatch::SessionState,
) -> String {
    use crate::gateway_auth::GatewayError;
    let Some(gateway) = gateway_principal(headers, session) else {
        return gateway_error_response(&GatewayError {
            status: "401 Unauthorized",
            code: "gateway_principal_required",
            message: "POST /admin/tenants is served only to the gateway principal".into(),
        });
    };
    let request: RegisterTenantBody = match serde_json::from_str(body) {
        Ok(request) => request,
        Err(error) => {
            return gateway_error_response(&GatewayError {
                status: "400 Bad Request",
                code: "invalid_request",
                message: format!("expected {{\"tenant_id\": <uuid>, \"kind\": <kind>}}: {error}"),
            });
        }
    };
    let kind = match crate::tenant_registry::TenantKind::parse(&request.kind) {
        Ok(kind) => kind,
        Err(error) => {
            return gateway_error_response(&GatewayError {
                status: "400 Bad Request",
                code: "tenant_kind_invalid",
                message: error.to_string(),
            });
        }
    };
    let now = chrono::Utc::now();
    let assertion = header_value(headers, crate::gateway_assertion::ASSERTION_HEADER);
    let verified = match gateway
        .authorize_registration(assertion, now.timestamp(), request.tenant_id, kind)
        .await
    {
        Ok(verified) => verified,
        Err(error) => {
            tracing::warn!(code = error.code, message = %error.message, "refused a tenant registration");
            return gateway_error_response(&error);
        }
    };
    let registered_by = format!("gateway:{}:{}", verified.actor.act(), verified.jti);
    match crate::gateway_auth::register_tenant(
        storage,
        request.tenant_id,
        kind,
        &registered_by,
        now,
    )
    .await
    {
        Ok(outcome) => {
            let row = &outcome.registration;
            let reply = serde_json::json!({
                "tenant_id": row.tenant_id,
                "short_id": row.short_id(),
                "kind": row.kind.as_str(),
                "status": row.status.as_str(),
                "created": outcome.created,
                "promoted_from_legacy": outcome.promoted_from_legacy,
            });
            let status = if outcome.created {
                "201 Created"
            } else {
                "200 OK"
            };
            json_response(status, &reply.to_string())
        }
        Err(error) => gateway_error_response(&error),
    }
}

/// Minimal base64 decode (standard alphabet, no padding required).
fn base64_decode(input: &str) -> Result<Vec<u8>, &'static str> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;

    for &byte in input.as_bytes() {
        if byte == b'=' {
            break;
        }
        let val = TABLE
            .iter()
            .position(|&b| b == byte)
            .ok_or("invalid base64 character")? as u32;
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }

    Ok(out)
}

/// Parsed HTTP request parts.
type ParsedRequest<'a> = (&'a str, &'a str, Vec<(String, String)>, &'a str);

/// Read a complete HTTP/1.1 request from `stream`.
///
/// Loops `stream.read` until the end of the header block (`\r\n\r\n`)
/// is seen, then — if the request carries a `Content-Length` — until
/// that many bytes of body have been read. Returns the assembled
/// `head + "\r\n\r\n" + body` as a single `String` suitable for
/// `parse_http_request`.
///
/// This is what the server needs in practice because clients routinely
/// split a request across multiple TCP writes — Python's
/// `http.client.HTTPConnection.send` calls `sock.sendall` for the
/// headers and again for the body, so a single-`read` server closes
/// the connection before the body arrives. Bounded by `max_bytes` so
/// a misbehaving peer can't stream into the process forever.
async fn read_http_request<T>(stream: &mut T, max_bytes: usize) -> anyhow::Result<String>
where
    T: AsyncReadExt + Unpin,
{
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 8192];

    // Phase 1: read until end-of-headers marker is present.
    let head_end = loop {
        if let Some(pos) = find_header_terminator(&buf) {
            break pos;
        }
        if buf.len() >= max_bytes {
            return Err(anyhow::anyhow!(
                "request headers exceeded {max_bytes} bytes without CRLFCRLF"
            ));
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(anyhow::anyhow!(
                "connection closed before request headers complete"
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    // Phase 2: if the request has a body, read until Content-Length
    // bytes have arrived. `body_end` is an absolute index into `buf`.
    let content_length = parse_content_length(&buf[..head_end])?;
    let body_end = head_end
        .checked_add(content_length)
        .ok_or_else(|| anyhow::anyhow!("Content-Length overflows request size"))?;
    if body_end > max_bytes {
        return Err(anyhow::anyhow!(
            "request size {body_end} exceeds limit {max_bytes}"
        ));
    }
    while buf.len() < body_end {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(anyhow::anyhow!(
                "connection closed before {content_length}-byte body complete"
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    }

    // Trim any bytes past the end of this request (pipelined follow-up,
    // if ever supported, would need to survive here — today we close).
    buf.truncate(body_end);
    String::from_utf8(buf).map_err(|e| anyhow::anyhow!("request is not valid UTF-8: {e}"))
}

/// Return the byte index **just past** the `\r\n\r\n` terminator, or
/// `None` if the header block isn't yet complete.
fn find_header_terminator(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

/// Find `Content-Length` in the raw header bytes and parse it.
/// Absent header → 0 (no body). Present but unparsable → error.
fn parse_content_length(head: &[u8]) -> anyhow::Result<usize> {
    let head_str = std::str::from_utf8(head)
        .map_err(|e| anyhow::anyhow!("request headers are not valid UTF-8: {e}"))?;
    for line in head_str.split("\r\n").skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            return value
                .trim()
                .parse::<usize>()
                .map_err(|e| anyhow::anyhow!("invalid Content-Length `{value}`: {e}"));
        }
    }
    Ok(0)
}

/// Parse a raw HTTP request into (method, path, headers, body).
fn parse_http_request(raw: &str) -> anyhow::Result<ParsedRequest<'_>> {
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw, ""));
    let mut lines = head.lines();

    let request_line = lines
        .next()
        .ok_or_else(|| anyhow::anyhow!("empty request"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing method"))?;
    let path = parts
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing path"))?;

    let headers: Vec<(String, String)> = lines
        .filter_map(|line| {
            let (k, v) = line.split_once(':')?;
            Some((k.trim().to_string(), v.trim().to_string()))
        })
        .collect();

    Ok((method, path, headers, body))
}

#[cfg(test)]
#[path = "http_gateway_tests.rs"]
mod gateway_tests;

#[cfg(test)]
mod tests {
    /// An unauthenticated viz request is refused by the gate in FRONT of the
    /// router, so the protection does not depend on each route remembering it.
    /// The cross-origin hole existed precisely because a per-route control was
    /// forgotten by one route.
    #[tokio::test]
    async fn viz_refuses_a_request_with_no_credentials() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_viz_connection(
                stream,
                Arc::new(EventBus::new()),
                Arc::new(MockStorage::new()),
                Arc::new(crate::auth::authenticate_stdio(uuid::Uuid::nil())),
                uuid::Uuid::nil(),
                &ShellRouteConfig::default(),
                &VizAuth {
                    sessions: Arc::new(crate::viz_session::VizSessions::new()),
                    credential_validator: Arc::new(|user: &str, pass: &str| {
                        (user == "viz" && pass == "secret").then(uuid::Uuid::nil)
                    }),
                    tls_enabled: false,
                },
            )
            .await
            .unwrap();
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /viz HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        server.await.unwrap();

        assert!(
            response.starts_with("HTTP/1.1 401 Unauthorized"),
            "viz must refuse an unauthenticated request: {response}"
        );
        assert!(
            response.contains("WWW-Authenticate: Basic"),
            "the browser needs a challenge to prompt with: {response}"
        );
    }

    // --- viz WebSocket origin guard -------------------------------------
    //
    // A WebSocket handshake is not subject to CORS. The browser opens it and
    // hands the response to the calling page, so loopback is no defence: the
    // connection comes from the user's own browser. Before this guard,
    // `Origin: https://evil.example` against a running daemon returned 101 and
    // streamed SnapshotStreamChunk frames carrying the graph.

    fn upgrade_headers(origin: Option<&str>) -> Vec<(String, String)> {
        let mut headers = vec![
            ("Host".to_owned(), "127.0.0.1:8766".to_owned()),
            ("Connection".to_owned(), "Upgrade".to_owned()),
            ("Upgrade".to_owned(), "websocket".to_owned()),
            ("Sec-WebSocket-Version".to_owned(), "13".to_owned()),
            (
                "Sec-WebSocket-Key".to_owned(),
                "x3JJHMbDL1EzLkh9GBhXDw==".to_owned(),
            ),
        ];
        if let Some(origin) = origin {
            headers.push(("Origin".to_owned(), origin.to_owned()));
        }
        headers
    }

    #[test]
    fn viz_upgrade_refuses_a_foreign_origin() {
        // The exact header set that streamed the graph in the wild.
        for origin in ["https://evil.example", "http://attacker.test", "null"] {
            let result = validate_origin(&upgrade_headers(Some(origin)));
            assert!(
                result.is_err(),
                "a {origin} upgrade must be refused, got {result:?}"
            );
        }
    }

    #[test]
    fn viz_upgrade_allows_the_dashboard_and_local_clients() {
        // The viz dashboard itself is served from loopback, and non-browser
        // clients (curl, the Rust workbench) send no Origin at all. Both must
        // still connect, or the guard breaks the feature it protects.
        for origin in ["http://127.0.0.1:8766", "http://localhost:8766"] {
            validate_origin(&upgrade_headers(Some(origin)))
                .expect("the dashboard's own origin must be allowed");
        }
        validate_origin(&upgrade_headers(None))
            .expect("a client sending no Origin must still connect");
    }

    use super::*;
    use crate::metrics::MemoryMetrics;
    use crate::storage::mock::MockStorage;

    fn valid_basic_auth_headers() -> Vec<(String, String)> {
        vec![(
            "Authorization".to_string(),
            "Basic dXNlcjpwYXNz".to_string(),
        )]
    }

    fn valid_credentials(user: &str, password: &str) -> Option<Uuid> {
        if user == "user" && password == "pass" {
            Some(Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap())
        } else {
            None
        }
    }

    fn response_json(response: &str) -> Value {
        let (_, body) = response
            .split_once("\r\n\r\n")
            .expect("HTTP response must contain body separator");
        serde_json::from_str(body).expect("response body must be JSON")
    }

    fn sse_data_messages(response: &str) -> Vec<Value> {
        response
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|line| serde_json::from_str(line).expect("SSE data must be JSON"))
            .collect()
    }

    #[tokio::test]
    async fn run_with_budget_times_out_on_stalled_future() {
        // Regression guard: the HTTPS accept loop wedged in the field
        // because a client opened TCP but never sent ClientHello, and
        // `acceptor.accept(...)` was awaited without a bound. Storage
        // trait futures aren't Send, so we can't just spawn each
        // connection — we instead cap handshake duration. This test
        // encodes the contract: when the wrapped op never resolves,
        // the helper returns an error that names the operation and
        // the budget, so operators can tell "slow client" apart from
        // "real TLS error". A 20ms budget keeps the test fast (vs the
        // 10s production budget); tokio's `test-util`/`start_paused`
        // would let us use the real constant but isn't enabled on the
        // workspace and isn't worth adding just for this.
        let stalled = std::future::pending::<std::io::Result<()>>();
        let budget = std::time::Duration::from_millis(20);
        let err = run_with_budget("tls handshake", stalled, budget)
            .await
            .expect_err("stalled future must not produce Ok");
        let msg = err.to_string();
        assert!(
            msg.contains("tls handshake") && msg.contains("timed out"),
            "error must name op + timeout; got {msg}"
        );
        assert!(
            msg.contains("20ms"),
            "error must mention the budget duration; got {msg}"
        );
    }

    #[tokio::test]
    async fn run_with_budget_propagates_op_error() {
        // Inner I/O errors surface with the op name prefixed so a
        // log reader can tell "tls handshake error: …" apart from
        // "tls handshake timed out …".
        let inner = std::future::ready::<std::io::Result<()>>(Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "client abandoned",
        )));
        let err = run_with_budget("tls handshake", inner, std::time::Duration::from_secs(1))
            .await
            .expect_err("inner Err must bubble out");
        let msg = err.to_string();
        assert!(msg.contains("tls handshake error"), "got {msg}");
        assert!(msg.contains("client abandoned"), "got {msg}");
    }

    /// Python's `http.client.HTTPConnection.send` calls `sock.sendall`
    /// twice — once for the request line + headers, once for the
    /// body. A single `stream.read` sees only the first segment, so
    /// parsing fails and fmem closes without a response. Regression
    /// guard: the reader must loop until `Content-Length` bytes of
    /// body have arrived.
    #[tokio::test]
    async fn read_http_request_assembles_headers_and_body_split_across_reads() {
        use tokio::io::AsyncWriteExt;
        let (mut client, mut server) = tokio::io::duplex(4096);
        let writer = tokio::spawn(async move {
            client
                .write_all(
                    b"POST /mcp HTTP/1.1\r\n\
                      Host: localhost\r\n\
                      Content-Type: application/json\r\n\
                      Content-Length: 17\r\n\r\n",
                )
                .await
                .unwrap();
            client.flush().await.unwrap();
            // Model the kernel delivering headers to the peer before
            // the second sendall writes the body.
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            client.write_all(b"{\"jsonrpc\":\"2.0\"}").await.unwrap();
            client.flush().await.unwrap();
            // Hold the write half open long enough for the server to
            // finish reading Content-Length bytes.
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            drop(client);
        });
        let raw = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read_http_request(&mut server, 65536),
        )
        .await
        .expect("read must not hang on multi-write client")
        .expect("read must succeed with full request");
        writer.await.unwrap();

        let (method, path, _headers, body) = parse_http_request(&raw).unwrap();
        assert_eq!(method, "POST");
        assert_eq!(path, "/mcp");
        assert_eq!(body, r#"{"jsonrpc":"2.0"}"#);
    }

    #[tokio::test]
    async fn read_http_request_accepts_single_write() {
        use tokio::io::AsyncWriteExt;
        let (mut client, mut server) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            client
                .write_all(
                    b"POST /mcp HTTP/1.1\r\n\
                      Content-Length: 2\r\n\r\nhi",
                )
                .await
                .unwrap();
            drop(client);
        });
        let raw = read_http_request(&mut server, 65536).await.unwrap();
        let (method, _p, _h, body) = parse_http_request(&raw).unwrap();
        assert_eq!(method, "POST");
        assert_eq!(body, "hi");
    }

    #[tokio::test]
    async fn read_http_request_returns_get_without_body() {
        use tokio::io::AsyncWriteExt;
        let (mut client, mut server) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            client
                .write_all(b"GET /healthz/live HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();
            drop(client);
        });
        let raw = read_http_request(&mut server, 65536).await.unwrap();
        let (method, path, _h, body) = parse_http_request(&raw).unwrap();
        assert_eq!(method, "GET");
        assert_eq!(path, "/healthz/live");
        assert_eq!(body, "");
    }

    #[tokio::test]
    async fn read_http_request_errors_on_eof_before_headers_complete() {
        use tokio::io::AsyncWriteExt;
        let (mut client, mut server) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            client
                .write_all(b"POST /mcp HTTP/1.1\r\nHost: loca")
                .await
                .unwrap();
            drop(client);
        });
        let err = read_http_request(&mut server, 65536)
            .await
            .expect_err("truncated request must not masquerade as success");
        assert!(
            err.to_string().to_lowercase().contains("closed")
                || err.to_string().to_lowercase().contains("incomplete"),
            "error must flag truncation, got: {err}"
        );
    }

    #[test]
    fn parse_http_get() {
        let raw = "GET /healthz/live HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let (method, path, headers, body) = parse_http_request(raw).unwrap();
        assert_eq!(method, "GET");
        assert_eq!(path, "/healthz/live");
        assert_eq!(headers.len(), 1);
        assert_eq!(body, "");
    }

    #[test]
    fn parse_http_post_with_body() {
        let raw = "POST /mcp HTTP/1.1\r\nContent-Type: application/json\r\nAuthorization: Basic dXNlcjpwYXNz\r\n\r\n{\"jsonrpc\":\"2.0\"}";
        let (method, path, headers, body) = parse_http_request(raw).unwrap();
        assert_eq!(method, "POST");
        assert_eq!(path, "/mcp");
        assert_eq!(headers.len(), 2);
        assert!(body.contains("jsonrpc"));
    }

    #[test]
    fn base64_decode_works() {
        // "user:pass" -> "dXNlcjpwYXNz"
        let decoded = base64_decode("dXNlcjpwYXNz").unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), "user:pass");
    }

    #[test]
    fn stable_protocol_header_is_not_modern_but_draft_version_is() {
        // A stable-spec client (2025) legitimately sends the MCP-Protocol-Version
        // header with a NON-draft version and none of the 2026-draft `_meta`
        // fields. It MUST take the classic path — being forced into modern
        // (draft) validation rejects it for a missing
        // `params._meta.io.modelcontextprotocol/protocolVersion`, which locks out
        // every stable client (e.g. Claude Code). Modern validation must key off
        // the negotiated *version*, not the mere presence of the header.
        let legacy_headers = vec![(
            "MCP-Protocol-Version".to_string(),
            dispatch::LEGACY_PROTOCOL_VERSION.to_string(),
        )];
        assert!(
            !is_modern_mcp_http_request("tools/call", &legacy_headers, &Value::Null),
            "a stable MCP-Protocol-Version must NOT trigger modern (draft) validation"
        );

        // The draft version in the header IS modern.
        let modern_headers = vec![(
            "MCP-Protocol-Version".to_string(),
            dispatch::MODERN_PROTOCOL_VERSION.to_string(),
        )];
        assert!(
            is_modern_mcp_http_request("tools/call", &modern_headers, &Value::Null),
            "the draft MCP-Protocol-Version must trigger modern validation"
        );

        // The draft `_meta.protocolVersion` also marks a modern request.
        let draft_params = serde_json::json!({
            "_meta": { "io.modelcontextprotocol/protocolVersion": dispatch::MODERN_PROTOCOL_VERSION }
        });
        assert!(
            is_modern_mcp_http_request("tools/call", &[], &draft_params),
            "draft _meta.protocolVersion must trigger modern validation"
        );

        // `server/discover` is a draft-only method — always modern.
        assert!(is_modern_mcp_http_request(
            "server/discover",
            &[],
            &Value::Null
        ));
    }

    #[test]
    fn base64_decode_with_padding() {
        // "a" -> "YQ=="
        let decoded = base64_decode("YQ==").unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), "a");
    }

    #[test]
    fn base64_encode_roundtrip() {
        let input = b"hello world";
        let encoded = base64_encode(input);
        let decoded = base64_decode(&encoded).unwrap();
        assert_eq!(decoded, input);
    }

    #[test]
    fn ws_accept_key_rfc6455_example() {
        // RFC 6455 Section 4.2.2 example
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let accept = compute_ws_accept(key);
        assert_eq!(accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn viz_html_is_embedded() {
        assert!(VIZ_HTML.contains("Ferrosa Memory"));
        assert!(VIZ_HTML.contains("WebSocket"));
    }

    #[test]
    fn rendered_viz_html_points_websocket_at_public_viz_port() {
        let routes = ShellRouteConfig {
            workbench_scheme: "http".into(),
            workbench_port: 18765,
            viz_scheme: "http".into(),
            viz_port: 18766,
        };
        let html = render_viz_html(&routes);
        assert!(
            html.contains("window.__FMEM_VIZ_PORT__ = 18766;"),
            "viz html must embed public viz port so pages served through the workbench port do not websocket to /viz/ws on 18765"
        );
        assert!(
            html.contains("new WebSocket(`${protocol}//${location.hostname}:${window.__FMEM_VIZ_PORT__}/viz/ws`)")
                || html.contains("new WebSocket(wsUrl)"),
            "viz html must construct websocket URL from public viz port; got snippet around websocket: {:?}",
            html.find("new WebSocket").map(|idx| &html[idx.saturating_sub(120)..html.len().min(idx + 220)])
        );
    }

    #[test]
    fn viz_html_renders_snapshot_stream_chunks_incrementally() {
        let chunk_case = VIZ_HTML
            .split("case 'SnapshotStreamChunk':")
            .nth(1)
            .and_then(|rest| rest.split("case 'SnapshotStreamEnd':").next())
            .expect("viz html must handle SnapshotStreamChunk events");
        assert!(
            chunk_case.contains("renderStreamChunk")
                || chunk_case.contains("applySnapshotStreamChunk"),
            "SnapshotStreamChunk handler must render incrementally instead of waiting for SnapshotStreamEnd; handler was: {chunk_case}"
        );
    }

    #[test]
    fn viz_html_renders_truncated_snapshot_end_loudly() {
        let end_case = VIZ_HTML
            .split("case 'SnapshotStreamEnd':")
            .nth(1)
            .and_then(|rest| rest.split("case 'EntityChanged':").next())
            .expect("viz html must handle SnapshotStreamEnd events");
        assert!(
            end_case.contains("event.error") && end_case.contains("TRUNCATED"),
            "SnapshotStreamEnd handler must surface the guard's truncation \
             error instead of silently showing a partial graph; handler was: {end_case}"
        );
    }

    #[test]
    fn viz_browser_paths_do_not_build_materialized_snapshots() {
        let source = include_str!("http.rs");
        let workbench_snapshot_route = source
            .split("viz_path.starts_with(\"/viz/snapshot\")")
            .nth(1)
            .and_then(|rest| {
                rest.split("viz_path.starts_with(\"/viz/api/derived_facts\")")
                    .next()
            })
            .expect("workbench /viz/snapshot route must exist");
        assert!(
            !workbench_snapshot_route.contains("build_snapshot"),
            "workbench /viz/snapshot must not materialize a full VizEvent::Snapshot; use websocket streaming instead: {workbench_snapshot_route}"
        );
        assert!(
            !workbench_snapshot_route.contains("serde_json::to_string(&snapshot"),
            "workbench /viz/snapshot must not serialize a giant snapshot body: {workbench_snapshot_route}"
        );

        let viz_snapshot_route = source
            .split("path.starts_with(\"/viz/snapshot\")")
            .nth(1)
            .and_then(|rest| {
                rest.split("path.starts_with(\"/viz/api/derived_facts\")")
                    .next()
            })
            .expect("viz /viz/snapshot route must exist");
        assert!(
            !viz_snapshot_route.contains("build_snapshot"),
            "viz /viz/snapshot must not materialize a full VizEvent::Snapshot; use websocket streaming instead: {viz_snapshot_route}"
        );
        assert!(
            !viz_snapshot_route.contains("serde_json::to_string(&snapshot"),
            "viz /viz/snapshot must not serialize a giant snapshot body: {viz_snapshot_route}"
        );
    }

    #[tokio::test]
    async fn viz_derived_facts_streams_and_honors_explicit_client_limit() {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let storage = Arc::new(MockStorage::new());
        let ctx = Arc::new(test_tenant());
        let session_id = Uuid::nil();
        let cache_key = format!("consolidation:{session_id}");
        storage
            .derived_cache_put(
                &ctx,
                &cache_key,
                &[
                    crate::types::DerivedFact {
                        src_id: Uuid::new_v4().to_string(),
                        pred: "related".into(),
                        dst_id: Uuid::new_v4().to_string(),
                        confidence: 0.9,
                        rule_id: "r1".into(),
                        support_count: 1,
                        provenance: vec![],
                    },
                    crate::types::DerivedFact {
                        src_id: Uuid::new_v4().to_string(),
                        pred: "related".into(),
                        dst_id: Uuid::new_v4().to_string(),
                        confidence: 0.8,
                        rule_id: "r2".into(),
                        support_count: 1,
                        provenance: vec![],
                    },
                    crate::types::DerivedFact {
                        src_id: Uuid::new_v4().to_string(),
                        pred: "related".into(),
                        dst_id: Uuid::new_v4().to_string(),
                        confidence: 0.7,
                        rule_id: "r3".into(),
                        support_count: 1,
                        provenance: vec![],
                    },
                ],
            )
            .await
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_storage = Arc::clone(&storage);
        let server_ctx = Arc::clone(&ctx);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_viz_connection(
                stream,
                Arc::new(EventBus::new()),
                server_storage,
                server_ctx,
                session_id,
                &ShellRouteConfig::default(),
                &VizAuth {
                    sessions: Arc::new(crate::viz_session::VizSessions::new()),
                    credential_validator: Arc::new(|user: &str, pass: &str| {
                        (user == "viz" && pass == "secret").then(uuid::Uuid::nil)
                    }),
                    tls_enabled: false,
                },
            )
            .await
            .unwrap();
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "GET /viz/api/derived_facts?session_id={session_id}&limit=2 HTTP/1.1\r\n\
             Host: 127.0.0.1\r\n\
             Authorization: Basic dml6OnNlY3JldA==\r\n\
             Connection: close\r\n\r\n"
        );
        client.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        server.await.unwrap();

        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(response.contains("\"count\":2"), "{response}");
        assert!(!response.contains("\"rule_id\":\"r3\""), "{response}");
        assert_eq!(
            storage
                .derived_cache_get_limited_calls
                .load(Ordering::Relaxed),
            1
        );
        assert_eq!(storage.derived_cache_get_calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn viz_derived_facts_route_uses_streaming_storage_without_hidden_caps() {
        let source = include_str!("http.rs");
        let route = source
            .split("async fn handle_viz_derived_facts_request")
            .nth(1)
            .and_then(|rest| rest.split("fn snapshot_stream_required_response").next())
            .expect("derived facts streaming handler must exist");
        assert!(
            route.contains("derived_cache_stream("),
            "viz derived facts must stream from storage instead of using a capped Vec API: {route}"
        );
        assert!(
            route.contains("VIZ_DERIVED_FACT_CHUNK_SIZE,\n                limit,"),
            "viz derived facts must push an explicit client limit into the streaming storage query without introducing a hidden cap: {route}"
        );
        assert!(
            !source
                .split("#[cfg(test)]")
                .next()
                .unwrap_or(source)
                .contains("VIZ_DERIVED_FACTS_DEFAULT_LIMIT")
                && !source
                    .split("#[cfg(test)]")
                    .next()
                    .unwrap_or(source)
                    .contains("VIZ_DERIVED_FACTS_MAX_LIMIT"),
            "viz derived facts must not use hidden default/max row caps"
        );
        assert!(
            !route.contains("derived_cache_get_limited"),
            "viz derived facts handler must stay on the streaming API; explicit limits belong in derived_cache_stream"
        );
        assert!(
            !route.contains("Content-Length"),
            "streaming derived facts response must not precompute the whole JSON body"
        );
    }

    #[test]
    fn viz_websocket_does_not_retain_full_graph_for_navigation() {
        let source = include_str!("http.rs");
        let handler = source
            .split("async fn handle_viz_ws")
            .nth(1)
            .and_then(|rest| rest.split("/// Handle an SSE connection").next())
            .expect("handle_viz_ws body must be present");
        assert!(
            !handler.contains("full_nodes"),
            "viz websocket must not retain every streamed node for drilldown/cache; re-query/stream instead: {handler}"
        );
        assert!(
            !handler.contains("full_edges"),
            "viz websocket must not retain every streamed edge for drilldown/cache; re-query/stream instead: {handler}"
        );
        assert!(
            handler.contains("_ => VizSnapshotScope::All"),
            "viz websocket browser refreshes must default to the tenant-wide all-node stream, not the small scoped overview: {handler}"
        );
        let streaming_snapshot = source
            .split("async fn send_streaming_viz_snapshot")
            .nth(1)
            .and_then(|rest| rest.split("/// Handle a WebSocket connection").next())
            .expect("send_streaming_viz_snapshot body must be present");
        assert!(
            !streaming_snapshot.contains("fold_list_all"),
            "viz streaming snapshot must stream folds instead of materializing fold_list_all: {streaming_snapshot}"
        );
        assert!(
            !streaming_snapshot.contains("storage.edge_stream_all("),
            "viz websocket connect must not trigger tenant-wide legacy edge scans; stream typed_edges instead: {streaming_snapshot}"
        );
        assert!(
            streaming_snapshot.contains("typed_edge_stream_all"),
            "viz websocket connect must stream all-scope typed_edges so the all-node graph has edges without falling back to session scope: {streaming_snapshot}"
        );
        assert!(
            streaming_snapshot.contains("(swapped_ctx.clone(), \"legacy-swapped\")")
                && streaming_snapshot.contains("typed_edge_stream_all(edge_ctx"),
            "all-scope streaming must preserve the old snapshot's legacy swapped-tenant typed edge fallback: {streaming_snapshot}"
        );
        assert!(
            streaming_snapshot.contains("drain_snapshot_stream"),
            "viz snapshot streams must go through the guarded drain loop: {streaming_snapshot}"
        );
        let drain = source
            .split("async fn drain_snapshot_stream")
            .nth(1)
            .and_then(|rest| rest.split("async fn send_streaming_viz_snapshot").next())
            .expect("drain_snapshot_stream body must be present");
        assert!(
            drain.contains("spec.idle_budget") && drain.contains("serving partial snapshot"),
            "viz snapshot streams must fail soft under backend lane contention (via the injectable idle budget) instead of hanging the browser: {drain}"
        );
        assert!(
            drain.contains("progress.truncations.push"),
            "every non-clean drain terminator (idle timeout / producer error / guard trip) must record a truncation so the end event is TRUNCATED, not a silent LIVE partial graph: {drain}"
        );
        assert!(
            drain.contains("guard.end_page()") && drain.contains("GuardTripped"),
            "the drain loop must terminate non-progressing server cursors via the progress guard: {drain}"
        );
    }

    #[test]
    fn scoped_viz_snapshot_streams_incrementally() {
        let source = include_str!("http.rs");
        let streaming_snapshot = source
            .split("async fn send_streaming_viz_snapshot")
            .nth(1)
            .and_then(|rest| rest.split("/// Handle a WebSocket connection").next())
            .expect("send_streaming_viz_snapshot body must be present");

        assert!(
            !streaming_snapshot.contains("entity_list_session"),
            "scoped viz snapshot must stream entity chunks instead of materializing session entities: {streaming_snapshot}"
        );
        assert!(
            !streaming_snapshot.contains("typed_edge_list_session"),
            "scoped viz snapshot must stream typed-edge chunks instead of materializing session edges: {streaming_snapshot}"
        );
        assert!(
            streaming_snapshot.contains("entity_stream_session")
                && streaming_snapshot.contains("typed_edge_stream_session"),
            "scoped viz snapshot must use the bounded session streaming APIs: {streaming_snapshot}"
        );
    }

    #[test]
    fn viz_websocket_route_ignores_query_string_for_session_override() {
        assert_eq!(
            route_path("/viz/ws?session=22222222-2222-2222-2222-222222222222"),
            "/viz/ws"
        );
        assert_eq!(route_path("/viz/ws"), "/viz/ws");
        assert_eq!(
            session_override("/viz/ws?session=22222222-2222-2222-2222-222222222222"),
            Some(Uuid::parse_str("22222222-2222-2222-2222-222222222222").unwrap())
        );
        assert_eq!(
            viz_scope_override("/viz/ws?scope=session"),
            Some(VizSnapshotScope::SessionOnly)
        );
        assert_eq!(
            viz_scope_override("/viz/ws?session=22222222-2222-2222-2222-222222222222&scope=all"),
            Some(VizSnapshotScope::All)
        );
        assert_eq!(
            viz_scope_override("/viz/ws?scope=global"),
            Some(VizSnapshotScope::GlobalOnly)
        );
        assert_eq!(viz_scope_override("/viz/ws"), None);
    }

    #[test]
    fn viz_websocket_scoped_overview_includes_current_nil_and_global_sessions() {
        let tenant_id = Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
        let session_id = Uuid::parse_str("22222222-2222-2222-2222-222222222222").unwrap();
        let ctx = TenantContext {
            tenant_id,
            session_origin: "test".into(),
        };
        let sessions = viz_scoped_overview_sessions(&ctx, session_id);
        assert!(
            sessions.contains(&session_id),
            "scoped viz overview must include the current configured session"
        );
        assert!(
            sessions.contains(&Uuid::nil()),
            "scoped viz overview must include nil-session rows used by older/global data"
        );
        assert!(
            sessions.contains(&crate::scope::tenant_global_session_uuid(tenant_id)),
            "scoped viz overview must include tenant-global rows so the initial graph is not blank"
        );
        assert_eq!(
            sessions.len(),
            3,
            "scoped viz overview must stay bounded to keyed partitions, not tenant-wide scans"
        );
    }

    #[tokio::test]
    async fn viz_snapshot_includes_legacy_swapped_tenant_typed_edges() {
        // Regression guard for live data recovered from the historical
        // tenant/session swap bug. The viz snapshot already probes
        // edge_list_all(swapped_ctx) for legacy co-occurs-style edges, but
        // typed_edges must get the same treatment or the graph appears to
        // have lost all labeled edges even though the rows are still on disk.
        let storage = MockStorage::new();
        let tenant_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let ctx = TenantContext {
            tenant_id,
            session_origin: "test".into(),
        };
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let now = chrono::Utc::now();

        for (entity_id, entity_name) in [(a, "alpha"), (b, "beta")] {
            storage
                .entity_put(
                    &ctx,
                    &crate::types::EntityEntry {
                        tenant_id,
                        session_id,
                        entity_id,
                        entity_name: entity_name.into(),
                        entity_type: "concept".into(),
                        confidence: 1.0,
                        created_at: now,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }

        storage
            .typed_edge_put(
                &ctx,
                &crate::types::TypedEdge {
                    // Legacy swapped-key rows have the viz session in tenant_id.
                    tenant_id: session_id,
                    session_id,
                    src_id: a,
                    edge_type: "TAGGED_AS".into(),
                    dst_id: b,
                    weight: 0.75,
                    metadata: None,
                    created_at: now,
                },
            )
            .await
            .unwrap();

        let snapshot = build_snapshot(&storage, &ctx, session_id, VizSnapshotScope::All).await;
        let VizEvent::Snapshot { edges, .. } = snapshot else {
            panic!("expected snapshot event");
        };
        assert!(
            edges.iter().any(|edge| {
                edge.source == a.to_string()
                    && edge.target == b.to_string()
                    && edge.edge_type == "TAGGED_AS"
            }),
            "viz snapshot must include typed edges stored under legacy swapped tenant_id; got {edges:?}"
        );
    }

    /// In-memory sink standing in for the websocket writer in drain tests.
    #[derive(Default)]
    struct CollectingSink {
        events: Vec<VizEvent>,
    }

    impl VizSink for CollectingSink {
        async fn send_event(&mut self, event: &VizEvent) -> bool {
            self.events.push(event.clone());
            true
        }
    }

    impl CollectingSink {
        fn chunk_edges(&self) -> Vec<VizEdge> {
            self.events
                .iter()
                .filter_map(|e| match e {
                    VizEvent::SnapshotStreamChunk { edges, .. } => Some(edges.clone()),
                    _ => None,
                })
                .flatten()
                .collect()
        }
    }

    fn make_typed_edges(count: usize) -> Vec<crate::types::TypedEdge> {
        let now = chrono::Utc::now();
        (0..count)
            .map(|i| crate::types::TypedEdge {
                tenant_id: Uuid::from_u128(1),
                session_id: Uuid::from_u128(2),
                src_id: Uuid::from_u128(1_000 + i as u128),
                edge_type: "RELATES_TO".into(),
                dst_id: Uuid::from_u128(1_000_000 + i as u128),
                weight: 1.0,
                metadata: None,
                created_at: now,
            })
            .collect()
    }

    /// A producer that mimics the live ferrosa paging bug: `paging_state`
    /// cycles, so the same window of pages is re-served forever and the
    /// storage stream never ends.
    async fn cycling_producer(
        pages: Vec<Vec<crate::types::TypedEdge>>,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<crate::types::TypedEdge>>>,
    ) {
        loop {
            for page in &pages {
                if tx.send(Ok(page.clone())).await.is_err() {
                    return;
                }
            }
        }
    }

    #[tokio::test]
    async fn viz_snapshot_drain_without_guard_streams_cycling_cursor_forever() {
        // RED baseline for the cursor-progress guard (fmem t_c081cbb7,
        // ferrosa paging bug t_a0f922a3): with progress detection disabled,
        // a cycling server cursor keeps the drain running unboundedly — a
        // live probe saw 37,347 chunks / 18.6M edge items from a ~50k-edge
        // table with no SnapshotStreamEnd. This test documents that failure
        // mode; the guarded test below proves the fix.
        let edges = make_typed_edges(1_000);
        let pages: Vec<Vec<_>> = edges.chunks(500).map(<[_]>::to_vec).collect();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let producer = cycling_producer(pages, tx);
        let mut sink = CollectingSink::default();
        let mut progress = SnapshotProgress::new(500);
        let disabled_guard = viz::CursorProgressGuard::with_config(viz::CursorGuardConfig {
            max_page_repeats: u32::MAX,
            duplication_factor: usize::MAX,
            duplication_floor_rows: usize::MAX,
            max_pages: usize::MAX,
            seen_key_cap: usize::MAX,
        });
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            drain_snapshot_stream(
                &mut sink,
                producer,
                &mut rx,
                DrainSpec {
                    label: "cycling(no guard)",
                    chunk_size: 500,
                    guard: disabled_guard,
                    idle_budget: VIZ_STREAM_IDLE_BUDGET,
                },
                typed_edge_row_key,
                typed_edge_elem,
                &mut progress,
            ),
        )
        .await;
        assert!(
            result.is_err(),
            "without the progress guard a cycling cursor must stream unboundedly \
             (this documents the pre-fix failure mode)"
        );
    }

    #[tokio::test]
    async fn viz_snapshot_drain_guard_terminates_cycling_cursor_emitting_unique_edges_once() {
        let edges = make_typed_edges(1_000);
        let pages: Vec<Vec<_>> = edges.chunks(500).map(<[_]>::to_vec).collect();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let producer = cycling_producer(pages, tx);
        let mut sink = CollectingSink::default();
        let mut progress = SnapshotProgress::new(500);
        let status = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            drain_snapshot_stream(
                &mut sink,
                producer,
                &mut rx,
                DrainSpec::new("typed-edges(cycling)", 500),
                typed_edge_row_key,
                typed_edge_elem,
                &mut progress,
            ),
        )
        .await
        .expect("the progress guard must terminate a cycling cursor promptly");

        assert_eq!(status, DrainStatus::GuardTripped);
        // Every unique edge is emitted exactly once (flushed chunks + residue).
        let mut emitted = sink.chunk_edges();
        emitted.extend(progress.edge_chunk.iter().cloned());
        assert_eq!(emitted.len(), 1_000, "each unique edge exactly once");
        let unique: std::collections::HashSet<(String, String)> = emitted
            .iter()
            .map(|e| (e.source.clone(), e.target.clone()))
            .collect();
        assert_eq!(unique.len(), 1_000, "no duplicate edges in the output");
        assert_eq!(progress.total_edges, 1_000);
        // The truncation is recorded for the error-bearing end event.
        assert_eq!(progress.truncations.len(), 1);
        assert!(
            progress.truncations[0].contains("server cursor not progressing"),
            "{}",
            progress.truncations[0]
        );
        assert!(
            snapshot_truncation_error(&progress.truncations)
                .expect("guard trip must surface an end-event error")
                .starts_with("snapshot truncated: ")
        );
    }

    #[tokio::test]
    async fn viz_snapshot_drain_completes_healthy_slow_stream_without_guard_trip() {
        // Healthy-but-slow paging: 12,000 unique edges (above the duplication
        // floor) where every page re-serves the previous page's last row —
        // duplicate ROWS across page boundaries, but always progressing.
        // The guard must never fire; duplicates are deduplicated on emission.
        let edges = make_typed_edges(12_000);
        let mut pages: Vec<Vec<crate::types::TypedEdge>> = Vec::new();
        let mut idx = 0usize;
        while idx < edges.len() {
            let mut page = Vec::new();
            if idx > 0 {
                page.push(edges[idx - 1].clone()); // boundary duplicate
            }
            let end = (idx + 499).min(edges.len());
            page.extend_from_slice(&edges[idx..end]);
            idx = end;
            pages.push(page);
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let producer = async move {
            for page in pages {
                if tx.send(Ok(page)).await.is_err() {
                    return;
                }
            }
        };
        let mut sink = CollectingSink::default();
        let mut progress = SnapshotProgress::new(500);
        let status = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            drain_snapshot_stream(
                &mut sink,
                producer,
                &mut rx,
                DrainSpec::new("typed-edges(healthy)", 500),
                typed_edge_row_key,
                typed_edge_elem,
                &mut progress,
            ),
        )
        .await
        .expect("healthy stream must complete");

        assert_eq!(
            status,
            DrainStatus::Completed,
            "the guard must never trip on a slow-but-progressing stream"
        );
        assert!(progress.truncations.is_empty());
        let mut emitted = sink.chunk_edges();
        emitted.extend(progress.edge_chunk.iter().cloned());
        assert_eq!(
            emitted.len(),
            12_000,
            "boundary duplicates deduplicated; every unique edge exactly once"
        );
    }

    #[tokio::test]
    async fn viz_snapshot_drain_producer_error_populates_truncations() {
        // A storage stream that errors mid-page serves a PARTIAL snapshot. That
        // partial must be surfaced as TRUNCATED (error set on the end event),
        // not silently ended as a complete LIVE graph. Regression for the
        // fail-silent drain terminator (t_0a2071d6).
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let producer = async move {
            let _ = tx.send(Ok(make_typed_edges(3))).await;
            let _ = tx
                .send(Err(anyhow::anyhow!("storage stream exploded")))
                .await;
        };
        let mut sink = CollectingSink::default();
        let mut progress = SnapshotProgress::new(500);
        let status = drain_snapshot_stream(
            &mut sink,
            producer,
            &mut rx,
            DrainSpec::new("typed-edges(erroring)", 500),
            typed_edge_row_key,
            typed_edge_elem,
            &mut progress,
        )
        .await;
        assert_eq!(status, DrainStatus::ProducerError);
        assert_eq!(
            progress.truncations.len(),
            1,
            "producer error must record a truncation so the end event is TRUNCATED, not LIVE"
        );
        assert!(
            progress.truncations[0].contains("typed-edges(erroring)")
                && progress.truncations[0].contains("stream error"),
            "truncation must name the stream and the cause; got: {}",
            progress.truncations[0]
        );
        assert!(
            snapshot_truncation_error(&progress.truncations).is_some(),
            "a producer-error drain must surface an end-event error"
        );
    }

    #[tokio::test]
    async fn viz_snapshot_drain_idle_timeout_populates_truncations() {
        // A producer that holds the channel open but goes silent must trip the
        // idle budget and serve a PARTIAL snapshot flagged TRUNCATED. A tiny
        // injected idle budget keeps the test fast + deterministic (no real
        // 5s wait, no tokio time-pause feature). Regression for t_0a2071d6.
        let (tx, mut rx) =
            tokio::sync::mpsc::channel::<anyhow::Result<Vec<crate::types::TypedEdge>>>(4);
        // Move `tx` into the producer so the channel stays OPEN (rx.recv()
        // pends instead of returning None) while the producer never sends and
        // never completes — the only way the idle deadline can fire.
        let producer = async move {
            let _hold = tx;
            std::future::pending::<()>().await;
        };
        let mut sink = CollectingSink::default();
        let mut progress = SnapshotProgress::new(500);
        let mut spec = DrainSpec::new("typed-edges(idle)", 500);
        spec.idle_budget = std::time::Duration::from_millis(30);
        let status = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            drain_snapshot_stream(
                &mut sink,
                producer,
                &mut rx,
                spec,
                typed_edge_row_key,
                typed_edge_elem,
                &mut progress,
            ),
        )
        .await
        .expect("idle budget must terminate a silent stream promptly");
        assert_eq!(status, DrainStatus::IdleTimeout);
        assert_eq!(
            progress.truncations.len(),
            1,
            "idle timeout must record a truncation so the end event is TRUNCATED, not LIVE"
        );
        assert!(
            progress.truncations[0].contains("typed-edges(idle)")
                && progress.truncations[0].contains("idle timeout"),
            "truncation must name the stream and the cause; got: {}",
            progress.truncations[0]
        );
        assert!(
            snapshot_truncation_error(&progress.truncations).is_some(),
            "an idle-timeout drain must surface an end-event error"
        );
    }

    #[tokio::test]
    async fn viz_streaming_snapshot_healthy_path_ends_without_error() {
        // Full builder over MockStorage: unchanged protocol on healthy data —
        // Start first, End last, End carries totals and NO error.
        let storage = MockStorage::new();
        let tenant_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let ctx = TenantContext {
            tenant_id,
            session_origin: "test".into(),
        };
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let now = chrono::Utc::now();
        for (entity_id, name) in [(a, "alpha"), (b, "beta")] {
            storage
                .entity_put(
                    &ctx,
                    &crate::types::EntityEntry {
                        tenant_id,
                        session_id,
                        entity_id,
                        entity_name: name.into(),
                        entity_type: "concept".into(),
                        confidence: 1.0,
                        created_at: now,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        storage
            .typed_edge_put(
                &ctx,
                &crate::types::TypedEdge {
                    tenant_id,
                    session_id,
                    src_id: a,
                    edge_type: "TAGGED_AS".into(),
                    dst_id: b,
                    weight: 0.5,
                    metadata: None,
                    created_at: now,
                },
            )
            .await
            .unwrap();

        let mut sink = CollectingSink::default();
        let ok = send_streaming_viz_snapshot(
            &mut sink,
            &storage,
            &ctx,
            session_id,
            VizSnapshotScope::All,
        )
        .await;
        assert!(ok, "healthy snapshot must complete");
        assert!(
            matches!(
                sink.events.first(),
                Some(VizEvent::SnapshotStreamStart { .. })
            ),
            "stream must open with SnapshotStreamStart"
        );
        match sink.events.last() {
            Some(VizEvent::SnapshotStreamEnd {
                total_nodes,
                total_edges,
                error,
            }) => {
                assert_eq!(*total_nodes, 2);
                assert_eq!(*total_edges, 1);
                assert!(
                    error.is_none(),
                    "healthy snapshot must not carry a truncation error: {error:?}"
                );
            }
            other => panic!("stream must close with SnapshotStreamEnd, got {other:?}"),
        }
    }

    #[test]
    fn workbench_html_is_embedded() {
        assert!(WORKBENCH_HTML.contains("Operator Workbench"));
        assert!(WORKBENCH_HTML.contains("/workbench/api"));
    }

    #[test]
    fn workbench_query_limit_inputs_match_api_cap() {
        assert!(WORKBENCH_HTML.contains(r#"id="cqlLimit" type="number" min="1" max="1000""#));
        assert!(WORKBENCH_HTML.contains(r#"id="sparqlLimit" type="number" min="1" max="1000""#));
    }

    #[test]
    fn workbench_html_includes_judge_config_tab() {
        assert!(WORKBENCH_HTML.contains(r#"data-section="judge""#));
        assert!(WORKBENCH_HTML.contains(r#"id="judgeForm""#));
        assert!(WORKBENCH_HTML.contains(r#"id="judgeRerankCandidates""#));
        assert!(WORKBENCH_HTML.contains("/workbench/api/judge/config"));
        assert!(WORKBENCH_HTML.contains("/workbench/api/judge/models"));
    }

    #[test]
    fn workbench_html_includes_tool_runner_config_and_forget_panels() {
        // Panels
        assert!(WORKBENCH_HTML.contains(r#"data-panel="tools""#));
        assert!(WORKBENCH_HTML.contains(r#"data-panel="config""#));
        assert!(WORKBENCH_HTML.contains(r#"data-panel="forget""#));
        // Nav entries
        assert!(WORKBENCH_HTML.contains(r#"data-section="tools""#));
        assert!(WORKBENCH_HTML.contains(r#"data-section="config""#));
        assert!(WORKBENCH_HTML.contains(r#"data-section="forget""#));
        // Endpoints the panels call (request() prefixes /workbench/api)
        assert!(WORKBENCH_HTML.contains("/tools/list"));
        assert!(WORKBENCH_HTML.contains("detail=compact"));
        assert!(WORKBENCH_HTML.contains("detail=schema&names="));
        assert!(WORKBENCH_HTML.contains("payload.next_cursor"));
        assert!(WORKBENCH_HTML.contains("/tools/call"));
        assert!(WORKBENCH_HTML.contains("/config/tunables"));
        // Brand tokens carry the published names: Core Blue is --primary and
        // Electric Cyan is --accent, matching the site's site.css. This used to
        // assert `--accent: #348cff`, which named Core Blue as the accent.
        assert!(WORKBENCH_HTML.contains("--primary: #348cff;"));
        assert!(WORKBENCH_HTML.contains("--accent: #7ee7ff;"));
        assert!(!WORKBENCH_HTML.contains("#e2725b"));
        // Topbar mark uses the brand logo-icon SVG art, not a text placeholder.
        assert!(WORKBENCH_HTML.contains(r#"class="shell-brand-mark"><svg"#));
        // The monogram is the COMPANY mark. Brand rules lock it to Fe/26:
        // "products do not get element tiles of their own", and "don't swap
        // element symbol or atomic number for products". This asset shipped an
        // invented "Fm" tile with atomic number 100 (Fermium) until that was
        // caught, so the absence is asserted, not just the presence.
        assert!(WORKBENCH_HTML.contains(r#"aria-label="Ferrosa AI""#));
        assert!(WORKBENCH_HTML.contains(">Fe</text>"));
        assert!(
            !WORKBENCH_HTML.contains(">Fm<"),
            "the Fe monogram is company-only"
        );
        assert!(
            !WORKBENCH_HTML.contains(">100</text>"),
            "atomic number is 26, not a per-product one"
        );
    }

    #[test]
    fn parse_viz_get_request() {
        let raw = "GET /viz HTTP/1.1\r\nHost: localhost:8766\r\n\r\n";
        let (method, path, _headers, _body) = parse_http_request(raw).unwrap();
        assert_eq!(method, "GET");
        assert_eq!(path, "/viz");
    }

    #[test]
    fn parse_viz_ws_upgrade_request() {
        let raw = "GET /viz/ws HTTP/1.1\r\nHost: localhost:8766\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
        let (method, path, headers, _body) = parse_http_request(raw).unwrap();
        assert_eq!(method, "GET");
        assert_eq!(path, "/viz/ws");
        let has_upgrade = headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("upgrade") && v.eq_ignore_ascii_case("websocket"));
        assert!(has_upgrade, "should detect upgrade header");
    }

    #[test]
    fn rate_limiter_allows_within_limit() {
        let limiter = RateLimiter::new(Some(5));
        let ip: IpAddr = "192.168.1.1".parse().unwrap();

        for i in 1..=5 {
            assert!(limiter.check(ip), "connection {i} should be allowed");
        }
    }

    #[test]
    fn rate_limiter_rejects_over_limit() {
        let limiter = RateLimiter::new(Some(3));
        let ip: IpAddr = "10.0.0.1".parse().unwrap();

        assert!(limiter.check(ip), "connection 1 should be allowed");
        assert!(limiter.check(ip), "connection 2 should be allowed");
        assert!(limiter.check(ip), "connection 3 should be allowed");
        assert!(!limiter.check(ip), "connection 4 should be rejected");
        assert!(!limiter.check(ip), "connection 5 should be rejected");
    }

    #[test]
    fn rate_limiter_unlimited_never_rejects_and_keeps_no_state() {
        // The loopback default. Tracking an unlimited IP would grow the map
        // for a client that is never policed.
        let limiter = RateLimiter::new(None);
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        for _ in 0..10_000 {
            assert!(limiter.check(ip));
        }
        assert!(
            limiter.limits.lock().unwrap().is_empty(),
            "an unlimited IP must not accumulate rate-limiter state"
        );
    }

    #[test]
    fn rate_limiter_override_gives_one_ip_a_different_tier() {
        let premium: IpAddr = "203.0.113.7".parse().unwrap();
        let basic: IpAddr = "198.51.100.4".parse().unwrap();
        let limiter = RateLimiter::with_overrides(
            Some(2),
            HashMap::from([(premium, Some(5)), (basic, Some(1))]),
        );

        for _ in 0..5 {
            assert!(limiter.check(premium), "premium tier is 5");
        }
        assert!(!limiter.check(premium), "premium tier stops at 5");

        assert!(limiter.check(basic), "basic tier is 1");
        assert!(!limiter.check(basic), "basic tier stops at 1");

        let default: IpAddr = "192.0.2.9".parse().unwrap();
        assert!(limiter.check(default));
        assert!(limiter.check(default));
        assert!(!limiter.check(default), "unlisted IPs get the default of 2");
    }

    #[test]
    fn rate_limiter_zero_budget_blocks_one_address_and_leaves_others_alone() {
        let banned: IpAddr = "203.0.113.7".parse().unwrap();
        let allowed: IpAddr = "192.0.2.9".parse().unwrap();
        let limiter = RateLimiter::with_overrides(Some(10), HashMap::from([(banned, Some(0))]));

        assert!(
            !limiter.check(banned),
            "a 0 budget refuses the first connection"
        );
        assert!(!limiter.check(banned));
        assert!(limiter.check(allowed), "other addresses are unaffected");
    }

    #[test]
    fn rate_limiter_override_can_be_unlimited_while_the_default_is_not() {
        let uncapped: IpAddr = "203.0.113.7".parse().unwrap();
        let limiter = RateLimiter::with_overrides(Some(1), HashMap::from([(uncapped, None)]));
        for _ in 0..1_000 {
            assert!(limiter.check(uncapped));
        }
        let other: IpAddr = "192.0.2.9".parse().unwrap();
        assert!(limiter.check(other));
        assert!(!limiter.check(other));
    }

    #[test]
    fn rate_limiter_independent_per_ip() {
        let limiter = RateLimiter::new(Some(2));
        let ip_a: IpAddr = "10.0.0.1".parse().unwrap();
        let ip_b: IpAddr = "10.0.0.2".parse().unwrap();

        assert!(limiter.check(ip_a));
        assert!(limiter.check(ip_a));
        assert!(!limiter.check(ip_a), "ip_a should be rejected at limit");

        // ip_b is independent and should still be allowed
        assert!(limiter.check(ip_b), "ip_b should be allowed");
        assert!(
            limiter.check(ip_b),
            "ip_b second connection should be allowed"
        );
        assert!(!limiter.check(ip_b), "ip_b should be rejected at limit");
    }

    #[test]
    fn accept_loop_treats_per_connection_errors_as_non_fatal() {
        use std::io::{Error, ErrorKind};
        // The failure mode we hit: under connection churn, a transient accept
        // error tore down the whole HTTP server. These must all be survivable.
        assert!(!is_fatal_accept_error(&Error::from_raw_os_error(EMFILE)));
        assert!(!is_fatal_accept_error(&Error::from_raw_os_error(ENFILE)));
        assert!(!is_fatal_accept_error(&Error::from_raw_os_error(4))); // EINTR
        assert!(!is_fatal_accept_error(&Error::new(
            ErrorKind::ConnectionAborted,
            "peer aborted before accept",
        )));
        // fd exhaustion is survivable but should trigger a backoff.
        assert!(is_fd_exhaustion(&Error::from_raw_os_error(EMFILE)));
        assert!(is_fd_exhaustion(&Error::from_raw_os_error(ENFILE)));
        assert!(!is_fd_exhaustion(&Error::new(
            ErrorKind::ConnectionAborted,
            "x"
        )));
    }

    #[test]
    fn accept_loop_only_dies_on_broken_listener() {
        use std::io::Error;
        // A broken/invalid listener fd is the only fatal accept error.
        assert!(is_fatal_accept_error(&Error::from_raw_os_error(EBADF)));
        assert!(is_fatal_accept_error(&Error::from_raw_os_error(EINVAL)));
    }

    #[test]
    fn rate_limited_tls_connection_is_dropped_not_sent_plaintext() {
        // Plaintext HTTP: a rate-limited client speaks HTTP, so a 429 is correct.
        assert!(
            rate_limited_should_send_plaintext_429(false),
            "plaintext HTTP should receive a 429"
        );
        // TLS: writing a plaintext 429 onto the raw socket corrupts the client's
        // in-flight TLS handshake (the bug that made HTTPS clients hang). A
        // rate-limited TLS connection must be dropped, never written plaintext.
        assert!(
            !rate_limited_should_send_plaintext_429(true),
            "TLS connection must not receive a plaintext 429"
        );
    }

    #[test]
    fn http_config_tls_fields() {
        let config = HttpConfig {
            bind_addr: "127.0.0.1".into(),
            port: 8765,
            request_budget: DEFAULT_REQUEST_BUDGET,
            require_tls: false,
            cert_path: None,
            key_path: None,
            rate_limit_per_minute: Some(50),
            rate_limit_overrides: std::collections::HashMap::new(),
            readiness_checker: Arc::new(|| Ok(())),
            shell_routes: ShellRouteConfig::default(),
            session: Arc::new(dispatch::SessionState::default()),
        };
        assert!(!config.require_tls);
        assert!(config.cert_path.is_none());
        assert!(config.key_path.is_none());

        let config_tls = HttpConfig {
            bind_addr: "127.0.0.1".into(),
            port: 443,
            request_budget: DEFAULT_REQUEST_BUDGET,
            require_tls: true,
            cert_path: Some("/etc/ssl/cert.pem".into()),
            key_path: Some("/etc/ssl/key.pem".into()),
            rate_limit_per_minute: Some(50),
            rate_limit_overrides: std::collections::HashMap::new(),
            readiness_checker: Arc::new(|| Ok(())),
            shell_routes: ShellRouteConfig::default(),
            session: Arc::new(dispatch::SessionState::default()),
        };
        assert!(config_tls.require_tls);
        assert_eq!(config_tls.cert_path.as_deref(), Some("/etc/ssl/cert.pem"));
        assert_eq!(config_tls.key_path.as_deref(), Some("/etc/ssl/key.pem"));
    }

    #[tokio::test]
    async fn healthz_ready_returns_503_when_not_ready() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let response = handle_http_request(
            "GET",
            "/healthz/ready",
            &[],
            "",
            &storage,
            &metrics,
            &|_, _| None,
            &|| Err("schema migrations incomplete (last failure: migration 75)".into()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 503 Service Unavailable"));
        // The "not ready" prefix stays: callers match on it.
        assert!(response.contains("not ready"));
        // t_8056ef46: the body names the unmet condition.
        assert!(
            response
                .ends_with("not ready: schema migrations incomplete (last failure: migration 75)"),
            "{response}"
        );
    }

    #[tokio::test]
    async fn healthz_live_returns_200_even_when_not_ready() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let response = handle_http_request(
            "GET",
            "/healthz/live",
            &[],
            "",
            &storage,
            &metrics,
            &|_, _| None,
            &|| Err("no CQL session".into()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("ok"));
    }

    #[tokio::test]
    async fn mcp_request_returns_401_on_invalid_credentials() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = vec![(
            "Authorization".to_string(),
            "Basic dXNlcjp3cm9uZw==".to_string(),
        )];
        let response = handle_http_request(
            "POST",
            "/mcp",
            &headers,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
            &storage,
            &metrics,
            &|_, _| None,
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 401 Unauthorized"));
        assert!(response.contains("WWW-Authenticate: Basic realm=\"Ferrosa Memory\""));
    }

    #[tokio::test]
    async fn modern_mcp_server_discover_returns_modern_result() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let mut headers = valid_basic_auth_headers();
        headers.extend([
            (
                "MCP-Protocol-Version".to_string(),
                dispatch::MODERN_PROTOCOL_VERSION.to_string(),
            ),
            ("Mcp-Method".to_string(), "server/discover".to_string()),
        ]);
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "server/discover",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": dispatch::MODERN_PROTOCOL_VERSION,
                    "io.modelcontextprotocol/clientInfo": {
                        "name": "test-client",
                        "version": "0.1.0"
                    },
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        })
        .to_string();
        let response = handle_http_request(
            "POST",
            "/mcp",
            &headers,
            &body,
            &storage,
            &metrics,
            &valid_credentials,
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        let body = response_json(&response);
        assert_eq!(body["result"]["resultType"], "complete");
        assert_eq!(
            body["result"]["supportedVersions"][0],
            dispatch::MODERN_PROTOCOL_VERSION
        );
    }

    #[tokio::test]
    async fn modern_mcp_prompts_get_validates_name_header_and_returns_workflow() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let mut headers = valid_basic_auth_headers();
        headers.extend([
            (
                "MCP-Protocol-Version".to_string(),
                dispatch::MODERN_PROTOCOL_VERSION.to_string(),
            ),
            ("Mcp-Method".to_string(), "prompts/get".to_string()),
            ("Mcp-Name".to_string(), "recall".to_string()),
        ]);
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "prompts/get",
            "params": {
                "name": "recall",
                "arguments": { "query": "MCP prompt support" },
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": dispatch::MODERN_PROTOCOL_VERSION,
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        })
        .to_string();
        let response = handle_http_request(
            "POST",
            "/mcp",
            &headers,
            &body,
            &storage,
            &metrics,
            &valid_credentials,
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        let response = response_json(&response);
        assert_eq!(response["result"]["resultType"], "complete");
        assert!(
            response["result"]["messages"][0]["content"]["text"]
                .as_str()
                .unwrap()
                .contains("hybrid_search")
        );
    }

    #[tokio::test]
    async fn modern_mcp_resources_read_validates_name_header() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let uri = dispatch::task_resource_uri(Uuid::nil(), dispatch::TaskResourceKind::List);
        let mut headers = valid_basic_auth_headers();
        headers.extend([
            (
                "MCP-Protocol-Version".to_string(),
                dispatch::MODERN_PROTOCOL_VERSION.to_string(),
            ),
            ("Mcp-Method".to_string(), "resources/read".to_string()),
            ("Mcp-Name".to_string(), uri.clone()),
        ]);
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "resources/read",
            "params": {
                "uri": uri,
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": dispatch::MODERN_PROTOCOL_VERSION,
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        })
        .to_string();
        let response = handle_http_request(
            "POST",
            "/mcp",
            &headers,
            &body,
            &storage,
            &metrics,
            &valid_credentials,
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        let body = response_json(&response);
        assert_eq!(body["result"]["resultType"], "complete");
        assert_eq!(
            body["result"]["contents"][0]["mimeType"],
            dispatch::TASK_RESOURCE_MIME_TYPE
        );
    }

    #[cfg(feature = "long-running-operation-fixture")]
    #[tokio::test]
    async fn long_running_operation_fixture_streams_progress_then_cancellation() {
        use tokio::io::AsyncReadExt;

        let (mut client, mut server) = tokio::io::duplex(16 * 1024);
        let body = serde_json::json!({
            "operationId": "fixture-cancel",
            "totalSteps": 3,
            "delayMs": 0,
            "cancelAtStep": 2
        })
        .to_string();
        let headers = vec![
            (
                "Authorization".to_string(),
                "Basic dXNlcjpwYXNz".to_string(),
            ),
            (
                "Accept".to_string(),
                "application/json, text/event-stream".to_string(),
            ),
        ];

        let server_task = tokio::spawn(async move {
            handle_long_running_operation_fixture_stream_if_requested(
                &mut server,
                "POST",
                "/_test/mcp/long-running-operation",
                &headers,
                &body,
                &valid_credentials,
            )
            .await
        });

        let mut buffer = vec![0; 16 * 1024];
        let read =
            tokio::time::timeout(std::time::Duration::from_secs(2), client.read(&mut buffer))
                .await
                .unwrap()
                .unwrap();
        let response = String::from_utf8_lossy(&buffer[..read]);
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        let messages = sse_data_messages(&response);
        assert_eq!(messages[0]["method"], "notifications/progress");
        assert_eq!(messages[0]["params"]["operationId"], "fixture-cancel");
        assert_eq!(messages[1]["method"], "notifications/progress");
        assert_eq!(messages[2]["id"], "fixture-cancel");
        assert_eq!(messages[2]["result"]["status"], "cancelled");
        assert_eq!(messages[2]["result"]["completedSteps"], 2);

        drop(client);
        server_task.await.unwrap().unwrap();
    }

    #[cfg(feature = "long-running-operation-fixture")]
    #[tokio::test]
    async fn long_running_operation_fixture_completes_after_all_steps() {
        use tokio::io::AsyncReadExt;

        let (mut client, mut server) = tokio::io::duplex(16 * 1024);
        let body = serde_json::json!({
            "operationId": "fixture-complete",
            "totalSteps": 2,
            "delayMs": 0
        })
        .to_string();
        let headers = vec![
            (
                "Authorization".to_string(),
                "Basic dXNlcjpwYXNz".to_string(),
            ),
            ("Accept".to_string(), "text/event-stream".to_string()),
        ];

        let server_task = tokio::spawn(async move {
            handle_long_running_operation_fixture_stream_if_requested(
                &mut server,
                "POST",
                "/_test/mcp/long-running-operation",
                &headers,
                &body,
                &valid_credentials,
            )
            .await
        });

        let mut buffer = vec![0; 16 * 1024];
        let read =
            tokio::time::timeout(std::time::Duration::from_secs(2), client.read(&mut buffer))
                .await
                .unwrap()
                .unwrap();
        let messages = sse_data_messages(&String::from_utf8_lossy(&buffer[..read]));
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[2]["result"]["status"], "completed");
        assert_eq!(messages[2]["result"]["completedSteps"], 2);

        drop(client);
        server_task.await.unwrap().unwrap();
    }

    #[cfg(feature = "long-running-operation-fixture")]
    #[tokio::test]
    async fn long_running_operation_fixture_rejects_unauthenticated_requests() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        let body = serde_json::json!({ "operationId": "fixture-auth" }).to_string();
        let headers = vec![("Accept".to_string(), "text/event-stream".to_string())];

        let server_task = tokio::spawn(async move {
            handle_long_running_operation_fixture_stream_if_requested(
                &mut server,
                "POST",
                "/_test/mcp/long-running-operation",
                &headers,
                &body,
                &valid_credentials,
            )
            .await
        });

        use tokio::io::AsyncReadExt;
        let mut buffer = vec![0; 1024];
        let read = client.read(&mut buffer).await.unwrap();
        assert!(String::from_utf8_lossy(&buffer[..read]).starts_with("HTTP/1.1 401 Unauthorized"));
        server_task.await.unwrap().unwrap();
    }

    #[cfg(feature = "subscription-fixture")]
    #[tokio::test]
    async fn subscription_fixture_endpoint_emits_a_subscribed_resource_update() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let session = Arc::new(dispatch::SessionState::default());
        let (mut client, mut server) = tokio::io::duplex(16 * 1024);
        let session_for_server = Arc::clone(&session);
        let session_id = Uuid::new_v4();
        let uri = dispatch::task_resource_uri(session_id, dispatch::TaskResourceKind::List);

        let server_task = tokio::spawn(async move {
            serve_one_connection_with_session(
                &mut server,
                &storage,
                ConnectionContext {
                    metrics: &metrics,
                    credential_validator: &valid_credentials,
                    readiness_checker: &|| Ok(()),
                    readiness_reporter: None,
                    shell_routes: &ShellRouteConfig::default(),
                    session: session_for_server.as_ref(),
                    request_budget: DEFAULT_REQUEST_BUDGET,
                },
            )
            .await
        });

        let subscription_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 31,
            "method": "subscriptions/listen",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": dispatch::MODERN_PROTOCOL_VERSION,
                    "io.modelcontextprotocol/clientCapabilities": {}
                },
                "notifications": {
                    "resourceSubscriptions": [uri]
                }
            }
        })
        .to_string();
        let subscription_request = format!(
            "POST /mcp HTTP/1.1\r\n\
             Host: localhost\r\n\
             Authorization: Basic dXNlcjpwYXNz\r\n\
             Content-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\n\
             MCP-Protocol-Version: {}\r\n\
             Mcp-Method: subscriptions/listen\r\n\
             Content-Length: {}\r\n\r\n{subscription_body}",
            dispatch::MODERN_PROTOCOL_VERSION,
            subscription_body.len()
        );
        client
            .write_all(subscription_request.as_bytes())
            .await
            .unwrap();
        client.flush().await.unwrap();

        let mut buf = vec![0u8; 16 * 1024];
        let n = tokio::time::timeout(std::time::Duration::from_secs(2), client.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let acknowledgement = String::from_utf8_lossy(&buf[..n]).to_string();
        assert_eq!(
            sse_data_messages(&acknowledgement)[0]["method"],
            "notifications/subscriptions/acknowledged"
        );

        let fixture_body = serde_json::json!({ "uri": uri }).to_string();
        let response = handle_http_request_with_session(
            "POST",
            "/_test/mcp/task-resource-update",
            &[
                (
                    "Authorization".to_string(),
                    "Basic dXNlcjpwYXNz".to_string(),
                ),
                ("Content-Type".to_string(), "application/json".to_string()),
            ],
            &fixture_body,
            &MockStorage::new(),
            &MemoryMetrics::new().unwrap(),
            &valid_credentials,
            &|| Ok(()),
            &ShellRouteConfig::default(),
            session.as_ref(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("\"emitted\""));

        let n = tokio::time::timeout(std::time::Duration::from_secs(2), client.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let update = String::from_utf8_lossy(&buf[..n]).to_string();
        let messages = sse_data_messages(&update);
        assert_eq!(messages[0]["method"], "notifications/resources/updated");
        assert_eq!(messages[0]["params"]["uri"], uri);

        drop(client);
        server_task.abort();
        let _ = server_task.await;
    }

    #[cfg(all(
        feature = "subscription-fixture",
        feature = "long-running-operation-fixture"
    ))]
    #[tokio::test]
    async fn draft_profile_end_to_end_smoke() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let session = Arc::new(dispatch::SessionState::default());
        let session_id = Uuid::new_v4();
        let uri = dispatch::task_resource_uri(session_id, dispatch::TaskResourceKind::List);

        for (id, method, mut params) in [
            (1, "server/discover", serde_json::json!({})),
            (2, "tools/list", serde_json::json!({})),
            (
                3,
                "tools/call",
                serde_json::json!({"name": "get_stats", "arguments": {}}),
            ),
        ] {
            params["_meta"] = serde_json::json!({
                "io.modelcontextprotocol/protocolVersion": dispatch::MODERN_PROTOCOL_VERSION,
                "io.modelcontextprotocol/clientCapabilities": {},
                "io.modelcontextprotocol/clientInfo": {
                    "name": "ferrosa-memory-conformance-smoke",
                    "version": env!("CARGO_PKG_VERSION")
                }
            });
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params
            })
            .to_string();
            let mut headers = valid_basic_auth_headers();
            headers.extend([
                (
                    "MCP-Protocol-Version".to_string(),
                    dispatch::MODERN_PROTOCOL_VERSION.to_string(),
                ),
                ("Mcp-Method".to_string(), method.to_string()),
            ]);
            if method == "tools/call" {
                headers.push(("Mcp-Name".to_string(), "get_stats".to_string()));
            }
            let response = handle_http_request_with_session(
                "POST",
                "/mcp",
                &headers,
                &body,
                &storage,
                &metrics,
                &valid_credentials,
                &|| Ok(()),
                &ShellRouteConfig::default(),
                session.as_ref(),
            )
            .await
            .unwrap();
            assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
            let response = response_json(&response);
            assert_eq!(response["result"]["resultType"], "complete", "{method}");
            if method == "server/discover" {
                assert_eq!(
                    response["result"]["supportedVersions"][0],
                    dispatch::MODERN_PROTOCOL_VERSION
                );
            }
            if method == "tools/list" {
                assert!(
                    response["result"]["tools"]
                        .as_array()
                        .is_some_and(|v| !v.is_empty())
                );
            }
        }

        let (mut subscription_client, mut subscription_server) = tokio::io::duplex(16 * 1024);
        let session_for_server = Arc::clone(&session);
        let subscription_server_task = tokio::spawn(async move {
            serve_one_connection_with_session(
                &mut subscription_server,
                &MockStorage::new(),
                ConnectionContext {
                    metrics: &MemoryMetrics::new().unwrap(),
                    credential_validator: &valid_credentials,
                    readiness_checker: &|| Ok(()),
                    readiness_reporter: None,
                    shell_routes: &ShellRouteConfig::default(),
                    session: session_for_server.as_ref(),
                    request_budget: DEFAULT_REQUEST_BUDGET,
                },
            )
            .await
        });
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "subscriptions/listen",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": dispatch::MODERN_PROTOCOL_VERSION,
                    "io.modelcontextprotocol/clientCapabilities": {}
                },
                "notifications": {"resourceSubscriptions": [uri]}
            }
        })
        .to_string();
        let request = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic dXNlcjpwYXNz\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: {}\r\nMcp-Method: subscriptions/listen\r\nContent-Length: {}\r\n\r\n{body}",
            dispatch::MODERN_PROTOCOL_VERSION,
            body.len()
        );
        subscription_client
            .write_all(request.as_bytes())
            .await
            .unwrap();
        subscription_client.flush().await.unwrap();
        let mut buffer = vec![0u8; 16 * 1024];
        let n = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            subscription_client.read(&mut buffer),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            sse_data_messages(&String::from_utf8_lossy(&buffer[..n]))[0]["method"],
            "notifications/subscriptions/acknowledged"
        );

        let fixture_body = serde_json::json!({"uri": uri}).to_string();
        let response = handle_http_request_with_session(
            "POST",
            "/_test/mcp/task-resource-update",
            &valid_basic_auth_headers(),
            &fixture_body,
            &storage,
            &metrics,
            &valid_credentials,
            &|| Ok(()),
            &ShellRouteConfig::default(),
            session.as_ref(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        let n = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            subscription_client.read(&mut buffer),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            sse_data_messages(&String::from_utf8_lossy(&buffer[..n]))[0]["method"],
            "notifications/resources/updated"
        );
        drop(subscription_client);
        subscription_server_task.abort();
        let _ = subscription_server_task.await;

        for (operation_id, cancel_at_step, expected_status, expected_steps) in [
            ("complete-smoke", None, "completed", 3),
            ("cancel-smoke", Some(2), "cancelled", 2),
        ] {
            let (mut fixture_client, mut fixture_server) = tokio::io::duplex(16 * 1024);
            let body = serde_json::json!({
                "operationId": operation_id,
                "totalSteps": 3,
                "delayMs": 0,
                "cancelAtStep": cancel_at_step
            })
            .to_string();
            let server_task = tokio::spawn(async move {
                handle_long_running_operation_fixture_stream_if_requested(
                    &mut fixture_server,
                    "POST",
                    "/_test/mcp/long-running-operation",
                    &[
                        (
                            "Authorization".to_string(),
                            "Basic dXNlcjpwYXNz".to_string(),
                        ),
                        ("Accept".to_string(), "text/event-stream".to_string()),
                    ],
                    &body,
                    &valid_credentials,
                )
                .await
            });
            let mut response = String::new();
            fixture_client.read_to_string(&mut response).await.unwrap();
            assert!(server_task.await.unwrap().unwrap().is_some());
            let messages = sse_data_messages(&response);
            let terminal = messages.last().unwrap();
            assert_eq!(terminal["result"]["status"], expected_status);
            assert_eq!(terminal["result"]["completedSteps"], expected_steps);
        }
    }

    #[tokio::test]
    async fn modern_mcp_subscriptions_listen_streams_task_resource_updates() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let session = Arc::new(dispatch::SessionState::default());
        let (mut client, mut server) = tokio::io::duplex(16 * 1024);
        let session_for_server = Arc::clone(&session);
        let session_id = Uuid::new_v4();
        let uri = dispatch::task_resource_uri(session_id, dispatch::TaskResourceKind::List);

        let server_task = tokio::spawn(async move {
            serve_one_connection_with_session(
                &mut server,
                &storage,
                ConnectionContext {
                    metrics: &metrics,
                    credential_validator: &valid_credentials,
                    readiness_checker: &|| Ok(()),
                    readiness_reporter: None,
                    shell_routes: &ShellRouteConfig::default(),
                    session: session_for_server.as_ref(),
                    request_budget: DEFAULT_REQUEST_BUDGET,
                },
            )
            .await
        });

        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "subscriptions/listen",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": dispatch::MODERN_PROTOCOL_VERSION,
                    "io.modelcontextprotocol/clientCapabilities": {}
                },
                "notifications": {
                    "resourceSubscriptions": [uri]
                }
            }
        })
        .to_string();
        let request = format!(
            "POST /mcp HTTP/1.1\r\n\
             Host: localhost\r\n\
             Authorization: Basic dXNlcjpwYXNz\r\n\
             Content-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\n\
             MCP-Protocol-Version: {}\r\n\
             Mcp-Method: subscriptions/listen\r\n\
             Content-Length: {}\r\n\r\n{body}",
            dispatch::MODERN_PROTOCOL_VERSION,
            body.len()
        );
        client.write_all(request.as_bytes()).await.unwrap();
        client.flush().await.unwrap();

        let mut buf = vec![0u8; 16 * 1024];
        let n = tokio::time::timeout(std::time::Duration::from_secs(2), client.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let first = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(first.starts_with("HTTP/1.1 200 OK"), "got: {first}");
        assert!(first.contains("Content-Type: text/event-stream"));
        assert!(first.contains("X-Accel-Buffering: no"));
        let messages = sse_data_messages(&first);
        assert_eq!(
            messages[0]["method"],
            "notifications/subscriptions/acknowledged"
        );
        assert_eq!(
            messages[0]["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
            21
        );

        session.event_bus.emit(VizEvent::SessionTaskChanged {
            session_id: session_id.to_string(),
            task_id: None,
            action: "task_put".to_string(),
            workspaces: Vec::new(),
        });

        let n = tokio::time::timeout(std::time::Duration::from_secs(2), client.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let second = String::from_utf8_lossy(&buf[..n]).to_string();
        let messages = sse_data_messages(&second);
        assert_eq!(messages[0]["method"], "notifications/resources/updated");
        assert_eq!(
            messages[0]["params"]["uri"],
            dispatch::task_resource_uri(session_id, dispatch::TaskResourceKind::List)
        );
        assert_eq!(
            messages[0]["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
            21
        );

        drop(client);
        server_task.abort();
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn modern_mcp_subscriptions_listen_streams_workspace_task_resource_updates() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let session = Arc::new(dispatch::SessionState::default());
        let (mut client, mut server) = tokio::io::duplex(16 * 1024);
        let session_for_server = Arc::clone(&session);
        let session_id = Uuid::new_v4();
        let workspace = "/repo/ferrosa-memory";
        let uri = dispatch::task_workspace_resource_uri(workspace);

        let server_task = tokio::spawn(async move {
            serve_one_connection_with_session(
                &mut server,
                &storage,
                ConnectionContext {
                    metrics: &metrics,
                    credential_validator: &valid_credentials,
                    readiness_checker: &|| Ok(()),
                    readiness_reporter: None,
                    shell_routes: &ShellRouteConfig::default(),
                    session: session_for_server.as_ref(),
                    request_budget: DEFAULT_REQUEST_BUDGET,
                },
            )
            .await
        });

        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "subscriptions/listen",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": dispatch::MODERN_PROTOCOL_VERSION,
                    "io.modelcontextprotocol/clientCapabilities": {}
                },
                "notifications": {
                    "resourceSubscriptions": [uri]
                }
            }
        })
        .to_string();
        let request = format!(
            "POST /mcp HTTP/1.1\r\n\
             Host: localhost\r\n\
             Authorization: Basic dXNlcjpwYXNz\r\n\
             Content-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\n\
             MCP-Protocol-Version: {}\r\n\
             Mcp-Method: subscriptions/listen\r\n\
             Content-Length: {}\r\n\r\n{body}",
            dispatch::MODERN_PROTOCOL_VERSION,
            body.len()
        );
        client.write_all(request.as_bytes()).await.unwrap();
        client.flush().await.unwrap();

        let mut buf = vec![0u8; 16 * 1024];
        let n = tokio::time::timeout(std::time::Duration::from_secs(2), client.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let first = String::from_utf8_lossy(&buf[..n]).to_string();
        let messages = sse_data_messages(&first);
        assert_eq!(
            messages[0]["method"],
            "notifications/subscriptions/acknowledged"
        );
        assert_eq!(
            messages[0]["params"]["notifications"]["resourceSubscriptions"][0],
            dispatch::task_workspace_resource_uri(workspace)
        );

        session.event_bus.emit(VizEvent::SessionTaskChanged {
            session_id: session_id.to_string(),
            task_id: None,
            action: "task_put".to_string(),
            workspaces: vec![workspace.to_string()],
        });

        let n = tokio::time::timeout(std::time::Duration::from_secs(2), client.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let second = String::from_utf8_lossy(&buf[..n]).to_string();
        let messages = sse_data_messages(&second);
        assert_eq!(messages[0]["method"], "notifications/resources/updated");
        assert_eq!(
            messages[0]["params"]["uri"],
            dispatch::task_workspace_resource_uri(workspace)
        );
        assert_eq!(
            messages[0]["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
            22
        );

        drop(client);
        server_task.abort();
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn modern_mcp_request_rejects_missing_method_header() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let mut headers = valid_basic_auth_headers();
        headers.push((
            "MCP-Protocol-Version".to_string(),
            dispatch::MODERN_PROTOCOL_VERSION.to_string(),
        ));
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": dispatch::MODERN_PROTOCOL_VERSION
                }
            }
        })
        .to_string();
        let response = handle_http_request(
            "POST",
            "/mcp",
            &headers,
            &body,
            &storage,
            &metrics,
            &valid_credentials,
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 400 Bad Request"));
        assert_eq!(
            response_json(&response)["error"]["code"],
            dispatch::HEADER_MISMATCH
        );
    }

    #[tokio::test]
    async fn modern_mcp_tool_call_rejects_mismatched_name_header() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let mut headers = valid_basic_auth_headers();
        headers.extend([
            (
                "MCP-Protocol-Version".to_string(),
                dispatch::MODERN_PROTOCOL_VERSION.to_string(),
            ),
            ("Mcp-Method".to_string(), "tools/call".to_string()),
            ("Mcp-Name".to_string(), "wrong_tool".to_string()),
        ]);
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "all_tools",
                "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": dispatch::MODERN_PROTOCOL_VERSION,
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        })
        .to_string();
        let response = handle_http_request(
            "POST",
            "/mcp",
            &headers,
            &body,
            &storage,
            &metrics,
            &valid_credentials,
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 400 Bad Request"));
        assert_eq!(
            response_json(&response)["error"]["code"],
            dispatch::HEADER_MISMATCH
        );
    }

    #[tokio::test]
    async fn modern_mcp_request_rejects_unsupported_protocol_version() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let requested = "2099-01-01";
        let mut headers = valid_basic_auth_headers();
        headers.extend([
            ("MCP-Protocol-Version".to_string(), requested.to_string()),
            ("Mcp-Method".to_string(), "tools/list".to_string()),
        ]);
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/list",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": requested
                }
            }
        })
        .to_string();
        let response = handle_http_request(
            "POST",
            "/mcp",
            &headers,
            &body,
            &storage,
            &metrics,
            &valid_credentials,
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 400 Bad Request"));
        let body = response_json(&response);
        assert_eq!(
            body["error"]["code"],
            dispatch::UNSUPPORTED_PROTOCOL_VERSION
        );
        assert_eq!(
            body["error"]["data"]["supported"][0],
            dispatch::MODERN_PROTOCOL_VERSION
        );
    }

    #[tokio::test]
    async fn modern_mcp_request_rejects_missing_client_capabilities_meta() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let mut headers = valid_basic_auth_headers();
        headers.extend([
            (
                "MCP-Protocol-Version".to_string(),
                dispatch::MODERN_PROTOCOL_VERSION.to_string(),
            ),
            ("Mcp-Method".to_string(), "tools/list".to_string()),
        ]);
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/list",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": dispatch::MODERN_PROTOCOL_VERSION,
                    "io.modelcontextprotocol/clientInfo": {
                        "name": "test-client",
                        "version": "0.1.0"
                    }
                }
            }
        })
        .to_string();
        let response = handle_http_request(
            "POST",
            "/mcp",
            &headers,
            &body,
            &storage,
            &metrics,
            &valid_credentials,
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 400 Bad Request"));
        assert_eq!(response_json(&response)["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn modern_mcp_tool_call_accepts_base64_encoded_name_header() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let mut headers = valid_basic_auth_headers();
        headers.extend([
            (
                "MCP-Protocol-Version".to_string(),
                dispatch::MODERN_PROTOCOL_VERSION.to_string(),
            ),
            ("Mcp-Method".to_string(), "tools/call".to_string()),
            (
                "Mcp-Name".to_string(),
                "=?base64?YWxsX3Rvb2xz?=".to_string(),
            ),
        ]);
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "all_tools",
                "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": dispatch::MODERN_PROTOCOL_VERSION,
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        })
        .to_string();
        let response = handle_http_request(
            "POST",
            "/mcp",
            &headers,
            &body,
            &storage,
            &metrics,
            &valid_credentials,
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(response_json(&response)["result"]["resultType"], "complete");
    }

    #[tokio::test]
    async fn modern_mcp_request_rejects_null_json_rpc_id() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let mut headers = valid_basic_auth_headers();
        headers.extend([
            (
                "MCP-Protocol-Version".to_string(),
                dispatch::MODERN_PROTOCOL_VERSION.to_string(),
            ),
            ("Mcp-Method".to_string(), "tools/list".to_string()),
        ]);
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": null,
            "method": "tools/list",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": dispatch::MODERN_PROTOCOL_VERSION,
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        })
        .to_string();
        let response = handle_http_request(
            "POST",
            "/mcp",
            &headers,
            &body,
            &storage,
            &metrics,
            &valid_credentials,
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 400 Bad Request"));
        assert_eq!(response_json(&response)["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn rejects_non_loopback_origin_that_does_not_match_host() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = vec![
            ("Host".to_string(), "memory.example.com".to_string()),
            ("Origin".to_string(), "https://evil.example.com".to_string()),
        ];
        let response = handle_http_request(
            "GET",
            "/health",
            &headers,
            "",
            &storage,
            &metrics,
            &valid_credentials,
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 403 Forbidden"));
    }

    #[tokio::test]
    async fn get_or_delete_mcp_returns_method_not_allowed() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        for method in ["GET", "DELETE"] {
            let response = handle_http_request(
                method,
                "/mcp",
                &[],
                "",
                &storage,
                &metrics,
                &valid_credentials,
                &|| Ok(()),
                &ShellRouteConfig::default(),
            )
            .await
            .unwrap();
            assert!(response.starts_with("HTTP/1.1 405 Method Not Allowed"));
        }
    }

    #[tokio::test]
    async fn legacy_mcp_tools_list_still_works_without_modern_headers() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = valid_basic_auth_headers();
        let response = handle_http_request(
            "POST",
            "/mcp",
            &headers,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/list","params":{}}"#,
            &storage,
            &metrics,
            &valid_credentials,
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        let body = response_json(&response);
        assert!(body["result"]["tools"].as_array().unwrap().len() > 5);
        assert!(body["result"]["resultType"].is_null());
    }

    #[tokio::test]
    async fn workbench_tool_catalog_pages_compact_then_fetches_named_schema() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = valid_basic_auth_headers();
        let first = handle_http_request(
            "GET",
            "/workbench/api/tools/list?detail=compact",
            &headers,
            "",
            &storage,
            &metrics,
            &valid_credentials,
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(first.starts_with("HTTP/1.1 200 OK"));
        let first_body = response_json(&first);
        assert!(first_body["hint"].is_object());
        let first_names: std::collections::HashSet<_> = first_body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect();
        for tool in first_body["tools"].as_array().unwrap() {
            assert!(tool["schema_digest"].is_string());
            assert!(tool["inputSchema"].is_null());
        }
        let cursor = first_body["next_cursor"].as_str().unwrap();
        let second = handle_http_request(
            "GET",
            &format!("/workbench/api/tools/list?detail=compact&cursor={cursor}"),
            &headers,
            "",
            &storage,
            &metrics,
            &valid_credentials,
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        let second_body = response_json(&second);
        assert!(
            second_body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| { !first_names.contains(tool["name"].as_str().unwrap()) })
        );

        let schema = handle_http_request(
            "GET",
            "/workbench/api/tools/list?detail=schema&names=search",
            &headers,
            "",
            &storage,
            &metrics,
            &valid_credentials,
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        let schema_body = response_json(&schema);
        assert_eq!(schema_body["tools"][0]["name"], "search");
        assert!(schema_body["tools"][0]["inputSchema"].is_object());
        assert!(schema_body.to_string().len() <= 16_384);
    }

    #[tokio::test]
    async fn workbench_root_requires_auth() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let response = handle_http_request(
            "GET",
            "/",
            &[],
            "",
            &storage,
            &metrics,
            &|_, _| None,
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 401 Unauthorized"));
        assert!(response.contains("WWW-Authenticate: Basic realm=\"Ferrosa Memory\""));
    }

    #[tokio::test]
    async fn workbench_root_serves_html_when_authenticated() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = vec![(
            "Authorization".to_string(),
            "Basic dXNlcjpwYXNz".to_string(),
        )];
        let response = handle_http_request(
            "GET",
            "/",
            &headers,
            "",
            &storage,
            &metrics,
            &|u, p| {
                if u == "user" && p == "pass" {
                    Some(Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap())
                } else {
                    None
                }
            },
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("Ferrosa Memory Operator Workbench"));
    }

    #[tokio::test]
    async fn workbench_named_route_serves_html_when_authenticated() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = vec![(
            "Authorization".to_string(),
            "Basic dXNlcjpwYXNz".to_string(),
        )];
        let response = handle_http_request(
            "GET",
            "/workbench",
            &headers,
            "",
            &storage,
            &metrics,
            &|u, p| {
                if u == "user" && p == "pass" {
                    Some(Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap())
                } else {
                    None
                }
            },
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("Ferrosa Memory Operator Workbench"));
    }

    #[tokio::test]
    async fn bearer_raw_credentials_are_accepted_for_workbench_requests() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = vec![("Authorization".to_string(), "Bearer user:pass".to_string())];
        let response = handle_http_request(
            "GET",
            "/workbench/api/auth/whoami",
            &headers,
            "",
            &storage,
            &metrics,
            &|u, p| {
                if u == "user" && p == "pass" {
                    Some(Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap())
                } else {
                    None
                }
            },
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("\"tenant_id\""));
    }

    #[test]
    fn query_param_decodes_percent_encoding_and_plus_space() {
        let value = query_param(
            "/workbench/api/aliases?alias_name=graph%2Fstatus%3Aok+now",
            "alias_name",
        )
        .unwrap();
        assert_eq!(value, "graph/status:ok now");
    }

    #[test]
    fn request_hostname_strips_numeric_port_and_preserves_ipv6_brackets() {
        assert_eq!(
            request_hostname(&[("Host".into(), "localhost:18765".into())]),
            Some("localhost")
        );
        assert_eq!(
            request_hostname(&[("Host".into(), "[::1]:18765".into())]),
            Some("[::1]")
        );
    }

    #[tokio::test]
    async fn viz_route_redirects_to_configured_viz_origin_without_auth() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = vec![("Host".to_string(), "localhost:18765".to_string())];
        for method in ["GET", "HEAD"] {
            let response = handle_http_request(
                method,
                "/viz",
                &headers,
                "",
                &storage,
                &metrics,
                &|_, _| None,
                &|| Ok(()),
                &ShellRouteConfig::default(),
            )
            .await
            .unwrap();
            assert!(response.starts_with("HTTP/1.1 302 Found"));
            assert!(response.contains("Location: http://localhost:18766/viz"));
        }
    }

    #[tokio::test]
    async fn workbench_cql_query_proxies_passthrough_results() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = vec![(
            "Authorization".to_string(),
            "Basic dXNlcjpwYXNz".to_string(),
        )];
        let response = handle_http_request(
            "POST",
            "/workbench/api/cql/query",
            &headers,
            r#"{"query":"SELECT * FROM entity_store LIMIT 3","limit":3}"#,
            &storage,
            &metrics,
            &|u, p| {
                if u == "user" && p == "pass" {
                    Some(Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap())
                } else {
                    None
                }
            },
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("\"source\":\"mock-cql\""));
        assert!(response.contains("\"query\":\"SELECT * FROM entity_store LIMIT 3\""));
    }

    #[tokio::test]
    async fn workbench_cql_query_returns_json_error_for_bad_passthrough_input() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = vec![(
            "Authorization".to_string(),
            "Basic dXNlcjpwYXNz".to_string(),
        )];
        let response = handle_http_request(
            "POST",
            "/workbench/api/cql/query",
            &headers,
            r#"{"query":"   ","limit":3}"#,
            &storage,
            &metrics,
            &|u, p| {
                if u == "user" && p == "pass" {
                    Some(Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap())
                } else {
                    None
                }
            },
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 400 Bad Request"));
        assert!(response.contains("\"error\":\"query must not be empty\""));
    }

    #[tokio::test]
    async fn workbench_cql_query_rejects_excessive_limits() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = vec![(
            "Authorization".to_string(),
            "Basic dXNlcjpwYXNz".to_string(),
        )];
        let response = handle_http_request(
            "POST",
            "/workbench/api/cql/query",
            &headers,
            r#"{"query":"SELECT * FROM entity_store LIMIT 3","limit":1001}"#,
            &storage,
            &metrics,
            &|u, p| {
                if u == "user" && p == "pass" {
                    Some(Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap())
                } else {
                    None
                }
            },
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 400 Bad Request"));
        assert!(response.contains("\"error\":\"limit must be <= 1000\""));
    }

    #[tokio::test]
    async fn workbench_judge_config_updates_runtime_state_and_redacts_token() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let session = dispatch::SessionState::default();
        let headers = vec![(
            "Authorization".to_string(),
            "Basic dXNlcjpwYXNz".to_string(),
        )];
        let validator = |u: &str, p: &str| {
            if u == "user" && p == "pass" {
                Some(Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap())
            } else {
                None
            }
        };

        let put_response = handle_http_request_with_session(
            "POST",
            "/workbench/api/judge/config",
            &headers,
            r#"{"enabled":true,"provider":"lmstudio","base_url":"http://127.0.0.1:1234","model":"local-judge","token":"super-secret","timeout_seconds":7,"max_rerank_candidates":25}"#,
            &storage,
            &metrics,
            &validator,
            &|| Ok(()),
            &ShellRouteConfig::default(),
            &session,
        )
        .await
        .unwrap();
        assert!(put_response.starts_with("HTTP/1.1 200 OK"));
        assert!(put_response.contains("\"enabled\":true"));
        assert!(put_response.contains("\"token_configured\":true"));
        assert!(!put_response.contains("super-secret"));

        let get_response = handle_http_request_with_session(
            "GET",
            "/workbench/api/judge/config",
            &headers,
            "",
            &storage,
            &metrics,
            &validator,
            &|| Ok(()),
            &ShellRouteConfig::default(),
            &session,
        )
        .await
        .unwrap();
        assert!(get_response.starts_with("HTTP/1.1 200 OK"));
        assert!(get_response.contains("\"enabled\":true"));
        assert!(get_response.contains("\"provider\":\"lmstudio\""));
        assert!(get_response.contains("\"base_url\":\"http://127.0.0.1:1234\""));
        assert!(get_response.contains("\"model\":\"local-judge\""));
        assert!(get_response.contains("\"timeout_seconds\":7"));
        assert!(get_response.contains("\"max_rerank_candidates\":25"));
        assert!(get_response.contains("\"token_configured\":true"));
        assert!(!get_response.contains("super-secret"));
    }

    #[tokio::test]
    async fn workbench_sparql_query_proxies_passthrough_results() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = vec![(
            "Authorization".to_string(),
            "Basic dXNlcjpwYXNz".to_string(),
        )];
        let response = handle_http_request(
            "POST",
            "/workbench/api/sparql/query",
            &headers,
            r#"{"query":"SELECT * WHERE { ?s ?p ?o } LIMIT 5","limit":5}"#,
            &storage,
            &metrics,
            &|u, p| {
                if u == "user" && p == "pass" {
                    Some(Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap())
                } else {
                    None
                }
            },
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("\"source\":\"mock-sparql\""));
        assert!(response.contains("\"query\":\"SELECT * WHERE { ?s ?p ?o } LIMIT 5\""));
    }

    #[tokio::test]
    async fn workbench_datalog_query_returns_derived_and_explanations() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = vec![(
            "Authorization".to_string(),
            "Basic dXNlcjpwYXNz".to_string(),
        )];
        let ctx = TenantContext {
            tenant_id: Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap(),
            session_origin: "test".into(),
        };
        let session_id = Uuid::new_v4();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let c = Uuid::new_v4();
        for edge in [
            TypedEdge {
                tenant_id: ctx.tenant_id,
                session_id,
                src_id: a,
                edge_type: "co_occurs".into(),
                dst_id: b,
                weight: 1.0,
                metadata: None,
                created_at: chrono::Utc::now(),
            },
            TypedEdge {
                tenant_id: ctx.tenant_id,
                session_id,
                src_id: b,
                edge_type: "co_occurs".into(),
                dst_id: c,
                weight: 1.0,
                metadata: None,
                created_at: chrono::Utc::now(),
            },
        ] {
            storage.typed_edge_put(&ctx, &edge).await.unwrap();
        }
        let response = handle_http_request(
            "POST",
            "/workbench/api/datalog/query",
            &headers,
            &format!(r#"{{"predicate":"related","session_id":"{session_id}"}}"#),
            &storage,
            &metrics,
            &move |u, p| {
                if u == "user" && p == "pass" {
                    Some(ctx.tenant_id)
                } else {
                    None
                }
            },
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("\"derived_facts\""));
        assert!(response.contains("\"explanations\""));
    }

    #[tokio::test]
    async fn workbench_aliases_endpoints_list_and_put_aliases() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = vec![(
            "Authorization".to_string(),
            "Basic dXNlcjpwYXNz".to_string(),
        )];
        let tenant_id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        let ctx = TenantContext {
            tenant_id,
            session_origin: "http:alice".into(),
        };

        let seeded = crate::types::AliasEntry {
            tenant_id,
            alias_id: Uuid::new_v4(),
            alias_name: "graph-status".into(),
            scope_kind: crate::types::AliasScopeKind::Global,
            scope_ref: "*".into(),
            canonical_tool: "query_derived".into(),
            parameter_map: serde_json::json!({}),
            fixed_arguments: serde_json::json!({}),
            args_templates: serde_json::json!({}),
            status: crate::types::ClaimStatus::Approved,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        storage.alias_put(&ctx, &seeded).await.unwrap();
        storage
            .entity_put(
                &ctx,
                &crate::expert_system::alias_mirror_entity(&seeded, None),
            )
            .await
            .unwrap();

        let get_response = handle_http_request(
            "GET",
            "/workbench/api/aliases?alias_name=graph-status",
            &headers,
            "",
            &storage,
            &metrics,
            &move |u, p| {
                if u == "user" && p == "pass" {
                    Some(tenant_id)
                } else {
                    None
                }
            },
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(get_response.starts_with("HTTP/1.1 200 OK"));
        assert!(get_response.contains("\"alias_name\":\"graph-status\""));

        let post_response = handle_http_request(
            "POST",
            "/workbench/api/aliases",
            &headers,
            r#"{"alias_name":"status-check","canonical_tool":"query_derived","scope_kind":"global","status":"approved"}"#,
            &storage,
            &metrics,
            &move |u, p| {
                if u == "user" && p == "pass" {
                    Some(tenant_id)
                } else {
                    None
                }
            },
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(post_response.starts_with("HTTP/1.1 200 OK"));
        assert!(post_response.contains("\"alias_name\":\"status-check\""));
    }

    #[tokio::test]
    async fn workbench_rules_endpoints_support_source_filters_and_actions() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = vec![(
            "Authorization".to_string(),
            "Basic dXNlcjpwYXNz".to_string(),
        )];
        let tenant_id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        let ctx = TenantContext {
            tenant_id,
            session_origin: "http:alice".into(),
        };
        let rule = crate::types::RuleEntry {
            tenant_id,
            rule_id: "rule-http-test".into(),
            version: 1,
            name: "rule-http-test".into(),
            family: "related".into(),
            state: crate::types::RuleState::Active,
            rule_body: r#"related(X, Z) :- edge(X, "shortcut", Z)."#.into(),
            rule_weight: 1.0,
            incremental: false,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        storage.rule_put(&ctx, &rule).await.unwrap();

        let list_response = handle_http_request(
            "GET",
            "/workbench/api/rules?source=registry&family=related",
            &headers,
            "",
            &storage,
            &metrics,
            &move |u, p| {
                if u == "user" && p == "pass" {
                    Some(tenant_id)
                } else {
                    None
                }
            },
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(list_response.starts_with("HTTP/1.1 200 OK"));
        assert!(list_response.contains("\"source\":\"registry\""));
        assert!(list_response.contains("\"family\":\"related\""));

        let approve_response = handle_http_request(
            "POST",
            "/workbench/api/rules",
            &headers,
            r#"{"action":"approve","rule_id":"rule-http-test","review_note":"approved in http test"}"#,
            &storage,
            &metrics,
            &move |u, p| {
                if u == "user" && p == "pass" {
                    Some(tenant_id)
                } else {
                    None
                }
            },
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        // The workbench authenticates with the same HTTP Basic credentials an
        // agent uses, so it is not a person's channel and cannot approve
        // (t_1e3244f0). The refusal is by name, never a 200.
        assert!(
            !approve_response.starts_with("HTTP/1.1 200 OK"),
            "{approve_response}"
        );
        assert!(
            approve_response.contains("human_approval_required"),
            "{approve_response}"
        );
        assert!(
            storage
                .approval_latest(&ctx, "rule", "rule-http-test")
                .await
                .unwrap()
                .is_none()
        );

        let deprecate_response = handle_http_request(
            "POST",
            "/workbench/api/rules",
            &headers,
            r#"{"action":"deprecate","rule_id":"rule-http-test"}"#,
            &storage,
            &metrics,
            &move |u, p| {
                if u == "user" && p == "pass" {
                    Some(tenant_id)
                } else {
                    None
                }
            },
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(deprecate_response.starts_with("HTTP/1.1 200 OK"));
        assert!(deprecate_response.contains("\"deprecated\":true"));
    }

    #[tokio::test]
    async fn workbench_rules_endpoint_supports_registry_wildcard_listing() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = vec![(
            "Authorization".to_string(),
            "Basic dXNlcjpwYXNz".to_string(),
        )];
        let tenant_id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        let ctx = TenantContext {
            tenant_id,
            session_origin: "http:alice".into(),
        };
        for (rule_id, family) in [("rule-related", "related"), ("rule-reachable", "reachable")] {
            storage
                .rule_put(
                    &ctx,
                    &crate::types::RuleEntry {
                        tenant_id,
                        rule_id: rule_id.into(),
                        version: 1,
                        name: rule_id.into(),
                        family: family.into(),
                        state: crate::types::RuleState::Active,
                        rule_body: format!("{family}(X, Y) :- edge(X, \"{family}\", Y)."),
                        rule_weight: 1.0,
                        incremental: false,
                        created_at: chrono::Utc::now(),
                        updated_at: chrono::Utc::now(),
                    },
                )
                .await
                .unwrap();
        }

        let response = handle_http_request(
            "GET",
            "/workbench/api/rules?source=registry",
            &headers,
            "",
            &storage,
            &metrics,
            &move |u, p| {
                if u == "user" && p == "pass" {
                    Some(tenant_id)
                } else {
                    None
                }
            },
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("\"rule_id\":\"rule-related\""));
        assert!(response.contains("\"rule_id\":\"rule-reachable\""));
    }

    #[tokio::test]
    async fn workbench_summary_reports_ready_when_storage_queries_succeed() {
        // A serving process installed its approval mode at startup; the
        // summary's rule count reads it.
        crate::enhanced_security::install_single_approver_for_tests();
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = vec![(
            "Authorization".to_string(),
            "Basic dXNlcjpwYXNz".to_string(),
        )];
        let tenant_id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        let ctx = TenantContext {
            tenant_id,
            session_origin: "http:alice".into(),
        };
        let summary_session_id = Uuid::new_v4();
        storage
            .entity_put(
                &ctx,
                &crate::types::EntityEntry {
                    tenant_id,
                    entity_id: Uuid::new_v4(),
                    session_id: summary_session_id,
                    entity_name: "summary-test".into(),
                    entity_type: "concept".into(),
                    source_fold_id: None,
                    context_snippet: "summary".into(),
                    entity_embedding: None,
                    confidence: 1.0,
                    created_at: chrono::Utc::now(),
                    state: crate::types::MemoryState::Active,
                    description: None,
                    description_embedding: None,
                    tags: Vec::new(),
                    properties: serde_json::json!({}),
                    content_hash: None,
                    updated_at: None,
                    scope: crate::types::EntityScope::Session,
                    ingested_by_session: None,
                },
            )
            .await
            .unwrap();
        storage
            .rule_put(
                &ctx,
                &crate::types::RuleEntry {
                    tenant_id,
                    rule_id: "summary-rule".into(),
                    version: 1,
                    name: "summary-rule".into(),
                    family: "related".into(),
                    state: crate::types::RuleState::Active,
                    rule_body: r#"related(X, Y) :- edge(X, "related", Y)."#.into(),
                    rule_weight: 1.0,
                    incremental: false,
                    created_at: chrono::Utc::now(),
                    updated_at: chrono::Utc::now(),
                },
            )
            .await
            .unwrap();
        let derived_facts: Vec<crate::types::DerivedFact> = (0..1_005)
            .map(|_| crate::types::DerivedFact {
                src_id: Uuid::new_v4().to_string(),
                pred: "related".into(),
                dst_id: Uuid::new_v4().to_string(),
                confidence: 1.0,
                rule_id: "summary-rule".into(),
                support_count: 1,
                provenance: Vec::new(),
            })
            .collect();
        storage
            .derived_cache_put(&ctx, "summary-derived", &derived_facts)
            .await
            .unwrap();
        storage
            .entity_put(
                &ctx,
                &crate::types::EntityEntry {
                    tenant_id,
                    entity_id: Uuid::new_v4(),
                    session_id: summary_session_id,
                    entity_name: "pending-approval".into(),
                    entity_type: crate::expert_system::APPROVAL_MIRROR_ENTITY_TYPE.into(),
                    source_fold_id: None,
                    context_snippet: "approval".into(),
                    entity_embedding: None,
                    confidence: 1.0,
                    created_at: chrono::Utc::now(),
                    state: crate::types::MemoryState::Active,
                    description: None,
                    description_embedding: None,
                    tags: Vec::new(),
                    properties: serde_json::json!({
                        "decision": crate::types::ApprovalDecision::Proposed.to_string()
                    }),
                    content_hash: None,
                    updated_at: None,
                    scope: crate::types::EntityScope::Session,
                    ingested_by_session: None,
                },
            )
            .await
            .unwrap();

        let response = handle_http_request(
            "GET",
            &format!("/workbench/api/summary?session_id={summary_session_id}"),
            &headers,
            "",
            &storage,
            &metrics,
            &move |u, p| {
                if u == "user" && p == "pass" {
                    Some(tenant_id)
                } else {
                    None
                }
            },
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("\"status\":\"ready\""));
        assert!(response.contains("\"node_count\":2"));
        assert!(response.contains("\"node_count_scope\":\"session\""));
        assert!(response.contains("\"derived_fact_count\":1005"));
        assert!(response.contains("\"pending_approvals\":1"));
        assert!(response.contains(&format!(
            "\"rule_count\":{}",
            crate::datalog::builtin_rules().len()
        )));

        let degraded_response = handle_http_request(
            "GET",
            "/workbench/api/summary",
            &headers,
            "",
            &storage,
            &metrics,
            &move |u, p| {
                if u == "user" && p == "pass" {
                    Some(tenant_id)
                } else {
                    None
                }
            },
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(degraded_response.starts_with("HTTP/1.1 200 OK"));
        assert!(degraded_response.contains("\"status\":\"ready\""));
        assert!(degraded_response.contains("\"node_count\":2"));
        assert!(degraded_response.contains("\"node_count_scope\":\"all\""));
        assert!(degraded_response.contains("\"derived_fact_count\":1005"));
        assert!(degraded_response.contains("\"pending_approvals\":1"));
    }

    #[test]
    fn workbench_summary_avoids_broad_entity_and_derived_cache_scans() {
        let source = include_str!("http.rs");
        let helper_start = source
            .find("async fn handle_workbench_summary_request")
            .expect("workbench summary helper must exist");
        let helper_tail = &source[helper_start..];
        let helper_end = helper_tail
            .find("async fn handle_operator_request")
            .unwrap_or(helper_tail.len());
        let route_source = &helper_tail[..helper_end];

        assert!(
            !route_source.contains("entity_list_all(ctx)"),
            "workbench summary must not materialize all entities for counts or approval mirrors"
        );
        assert!(
            !route_source.contains("derived_cache_list_all(ctx, 100_000)"),
            "workbench summary must not materialize a huge derived-cache sample for a count"
        );
        assert!(
            !route_source.contains("WORKBENCH_SUMMARY_"),
            "workbench summary must not use capped samples for counts"
        );
        assert!(
            route_source.contains("entity_count("),
            "workbench summary should use an aggregate entity count path"
        );
        assert!(
            route_source.contains("entity_count_matching("),
            "workbench summary should count matching approval mirrors without materializing them"
        );
        assert!(
            route_source.contains("derived_cache_count("),
            "workbench summary should use the storage count path for derived-cache rows"
        );
        assert!(
            route_source.contains("tokio::join!"),
            "workbench summary should run independent exact counts concurrently"
        );
    }

    #[tokio::test]
    async fn workbench_list_endpoints_propagate_entity_scan_errors() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        *storage.force_entity_list_all_error.lock().await =
            Some("entity list backpressure: row cap exceeded".to_string());
        let headers = vec![(
            "Authorization".to_string(),
            "Basic dXNlcjpwYXNz".to_string(),
        )];
        let tenant_id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();

        for path in ["/workbench/api/approvals", "/workbench/api/aliases"] {
            let response = handle_http_request(
                "GET",
                path,
                &headers,
                "",
                &storage,
                &metrics,
                &move |u, p| {
                    if u == "user" && p == "pass" {
                        Some(tenant_id)
                    } else {
                        None
                    }
                },
                &|| Ok(()),
                &ShellRouteConfig::default(),
            )
            .await
            .unwrap();

            assert!(
                response.starts_with("HTTP/1.1 502 Bad Gateway"),
                "{path} must fail loudly on storage scan errors, got: {response}"
            );
            assert!(
                response.contains("entity list backpressure"),
                "{path} response must preserve the storage error, got: {response}"
            );
        }
    }

    #[tokio::test]
    async fn workbench_explanations_endpoint_returns_explicit_drilldown() {
        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let headers = vec![(
            "Authorization".to_string(),
            "Basic dXNlcjpwYXNz".to_string(),
        )];
        let ctx = TenantContext {
            tenant_id: Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap(),
            session_origin: "test".into(),
        };
        let session_id = Uuid::new_v4();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let c = Uuid::new_v4();
        for edge in [
            TypedEdge {
                tenant_id: ctx.tenant_id,
                session_id,
                src_id: a,
                edge_type: "co_occurs".into(),
                dst_id: b,
                weight: 1.0,
                metadata: None,
                created_at: chrono::Utc::now(),
            },
            TypedEdge {
                tenant_id: ctx.tenant_id,
                session_id,
                src_id: b,
                edge_type: "co_occurs".into(),
                dst_id: c,
                weight: 1.0,
                metadata: None,
                created_at: chrono::Utc::now(),
            },
        ] {
            storage.typed_edge_put(&ctx, &edge).await.unwrap();
        }
        let response = handle_http_request(
            "POST",
            "/workbench/api/explanations/query",
            &headers,
            &format!(
                r#"{{"predicate":"related","session_id":"{session_id}","src_id":"{a}","dst_id":"{c}","limit":8}}"#
            ),
            &storage,
            &metrics,
            &move |u, p| {
                if u == "user" && p == "pass" {
                    Some(ctx.tenant_id)
                } else {
                    None
                }
            },
            &|| Ok(()),
            &ShellRouteConfig::default(),
        )
        .await
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("\"predicate\":\"related\""));
        assert!(response.contains("\"explanations\""));
        assert!(response.contains("\"support_chain\""));
    }

    #[tokio::test]
    async fn handle_connection_rw_allows_multiple_requests_on_keep_alive_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let metrics = MemoryMetrics::new().unwrap();
        let storage = MockStorage::new();
        let (mut client, mut server) = tokio::io::duplex(8192);

        let server_task = tokio::spawn(async move {
            serve_one_connection(
                &mut server,
                &storage,
                &metrics,
                &|u, p| {
                    if u == "user" && p == "pass" {
                        Some(Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap())
                    } else {
                        None
                    }
                },
                &|| Ok(()),
                &ShellRouteConfig::default(),
            )
            .await
            .unwrap();
        });

        let client_task = tokio::spawn(async move {
            const INIT_BODY: &str = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}";
            let initialize = format!(
                "POST /mcp HTTP/1.1\r\n\
                 Host: localhost\r\n\
                 Authorization: Basic dXNlcjpwYXNz\r\n\
                 Content-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n{INIT_BODY}",
                INIT_BODY.len()
            );
            client.write_all(initialize.as_bytes()).await.unwrap();
            client.flush().await.unwrap();

            let mut buf = vec![0u8; 4096];
            let n1 = client.read(&mut buf).await.unwrap();
            let first = String::from_utf8_lossy(&buf[..n1]).to_string();
            assert!(first.starts_with("HTTP/1.1 200 OK"), "got: {first}");
            assert!(first.contains("\"id\":1"), "got: {first}");

            const NOTIF_BODY: &str =
                "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}";
            let initialized = format!(
                "POST /mcp HTTP/1.1\r\n\
                 Host: localhost\r\n\
                 Authorization: Basic dXNlcjpwYXNz\r\n\
                 Content-Type: application/json\r\n\
                 Connection: close\r\n\
                 Content-Length: {}\r\n\r\n{NOTIF_BODY}",
                NOTIF_BODY.len()
            );
            client.write_all(initialized.as_bytes()).await.unwrap();
            client.flush().await.unwrap();

            // Per MCP Streamable-HTTP: a notification gets 202 Accepted
            // with empty body. Returning 200 + `{"id":null,"result":null}`
            // is exactly what broke Codex's rmcp transport.
            let n2 = client.read(&mut buf).await.unwrap();
            let second = String::from_utf8_lossy(&buf[..n2]).to_string();
            assert!(
                second.starts_with("HTTP/1.1 202 Accepted"),
                "expected 202 for notification, got: {second}"
            );
            assert!(
                second.contains("Content-Length: 0"),
                "202 must have empty body; got: {second}"
            );
        });

        client_task.await.unwrap();
        server_task.await.unwrap();
    }

    #[test]
    fn parse_anomaly_subscribe_request() {
        let raw = "GET /subscribe/anomalies HTTP/1.1\r\nHost: localhost:8766\r\nAccept: text/event-stream\r\n\r\n";
        let (method, path, headers, _body) = parse_http_request(raw).unwrap();
        assert_eq!(method, "GET");
        assert_eq!(path, "/subscribe/anomalies");
        let has_accept = headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("accept") && v.contains("text/event-stream"));
        assert!(has_accept, "should have SSE accept header");
    }

    // --- build_snapshot tests ---

    use crate::storage::mock::MockEdge;
    use crate::types::{EntityEntry, MemoryState, TenantContext, TypedEdge};

    fn test_tenant() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap(),
            session_origin: String::new(),
        }
    }

    fn test_entity(tenant_id: Uuid, session_id: Uuid, id: Uuid, name: &str) -> EntityEntry {
        EntityEntry {
            tenant_id,
            entity_id: id,
            session_id,
            entity_name: name.to_string(),
            entity_type: "concept".to_string(),
            source_fold_id: None,
            context_snippet: String::new(),
            entity_embedding: None,
            confidence: 0.9,
            state: MemoryState::Active,
            created_at: chrono::Utc::now(),
            ..Default::default()
        }
    }

    fn test_typed_edge(
        tenant_id: Uuid,
        session_id: Uuid,
        src: Uuid,
        dst: Uuid,
        edge_type: &str,
    ) -> TypedEdge {
        TypedEdge {
            tenant_id,
            session_id,
            src_id: src,
            edge_type: edge_type.to_string(),
            dst_id: dst,
            weight: 1.0,
            metadata: None,
            created_at: chrono::Utc::now(),
        }
    }

    #[tokio::test]
    async fn snapshot_typed_edges_from_nil_session_appear_with_nil_viz_session() {
        let ctx = test_tenant();
        let nil = Uuid::nil();
        let e1 = Uuid::new_v4();
        let e2 = Uuid::new_v4();

        let storage = MockStorage::new();
        storage.entities.lock().await.extend(vec![
            test_entity(ctx.tenant_id, nil, e1, "foo"),
            test_entity(ctx.tenant_id, nil, e2, "bar"),
        ]);
        storage.typed_edges.lock().await.push(test_typed_edge(
            ctx.tenant_id,
            nil,
            e1,
            e2,
            "depends_on",
        ));

        let snap = build_snapshot(&storage, &ctx, nil, VizSnapshotScope::SessionOnly).await;
        let VizEvent::Snapshot { edges, .. } = snap else {
            panic!("expected Snapshot");
        };
        assert_eq!(edges.len(), 1, "typed edge under nil session should appear");
        assert_eq!(edges[0].edge_type, "depends_on");
    }

    #[tokio::test]
    async fn snapshot_includes_next_turn_temporal_edge() {
        // Turn/segment chains live in the temporal_edges table (next_turn,
        // previous_turn, *_context_segment), separate from typed_edges. The viz
        // snapshot must stream them too, or linked turn chains render as nothing.
        let ctx = test_tenant();
        let sid = Uuid::new_v4();
        let e1 = Uuid::new_v4();
        let e2 = Uuid::new_v4();

        let storage = MockStorage::new();
        storage.entities.lock().await.extend(vec![
            test_entity(ctx.tenant_id, sid, e1, "turn one"),
            test_entity(ctx.tenant_id, sid, e2, "turn two"),
        ]);
        storage
            .temporal_edges
            .lock()
            .await
            .push(crate::context_segment::TemporalEdge {
                tenant_id: ctx.tenant_id,
                session_id: sid,
                src_id: e1,
                edge_type: "next_turn".into(),
                dst_id: e2,
                relation_time: chrono::Utc::now(),
                ordinal: 0,
                metadata: format!("session_id={sid}"),
                created_at: chrono::Utc::now(),
            });

        let snap = build_snapshot(&storage, &ctx, sid, VizSnapshotScope::SessionOnly).await;
        let VizEvent::Snapshot { edges, .. } = snap else {
            panic!("expected Snapshot");
        };
        let next = edges
            .iter()
            .find(|e| e.edge_type == "next_turn")
            .expect("next_turn temporal edge must appear in the viz snapshot");
        assert_eq!(next.source, e1.to_string());
        assert_eq!(next.target, e2.to_string());
    }

    #[tokio::test]
    async fn snapshot_typed_edges_from_nil_session_appear_with_nonnil_viz_session() {
        let ctx = test_tenant();
        let nil = Uuid::nil();
        let viz_session = Uuid::new_v4();
        let e1 = Uuid::new_v4();
        let e2 = Uuid::new_v4();

        let storage = MockStorage::new();
        // Entities under the viz session (entity_list_session filters by session)
        storage.entities.lock().await.extend(vec![
            test_entity(ctx.tenant_id, viz_session, e1, "foo"),
            test_entity(ctx.tenant_id, viz_session, e2, "bar"),
        ]);
        // Edge stored under nil session (e.g. frg ingest)
        storage.typed_edges.lock().await.push(test_typed_edge(
            ctx.tenant_id,
            nil,
            e1,
            e2,
            "contains",
        ));

        let snap = build_snapshot(&storage, &ctx, viz_session, VizSnapshotScope::SessionOnly).await;
        let VizEvent::Snapshot { edges, .. } = snap else {
            panic!("expected Snapshot");
        };
        assert_eq!(
            edges.len(),
            1,
            "nil-session typed edge should appear even when viz uses a different session"
        );
        assert_eq!(edges[0].edge_type, "contains");
    }

    #[tokio::test]
    async fn snapshot_combines_typed_edges_from_both_sessions() {
        let ctx = test_tenant();
        let nil = Uuid::nil();
        let viz_session = Uuid::new_v4();
        let e1 = Uuid::new_v4();
        let e2 = Uuid::new_v4();
        let e3 = Uuid::new_v4();

        let storage = MockStorage::new();
        // All entities under the viz session so they appear in the node set
        storage.entities.lock().await.extend(vec![
            test_entity(ctx.tenant_id, viz_session, e1, "a"),
            test_entity(ctx.tenant_id, viz_session, e2, "b"),
            test_entity(ctx.tenant_id, viz_session, e3, "c"),
        ]);
        // Edges split across nil and viz sessions
        storage.typed_edges.lock().await.extend(vec![
            test_typed_edge(ctx.tenant_id, nil, e1, e2, "calls"),
            test_typed_edge(ctx.tenant_id, viz_session, e2, e3, "depends_on"),
        ]);

        let snap = build_snapshot(&storage, &ctx, viz_session, VizSnapshotScope::SessionOnly).await;
        let VizEvent::Snapshot { edges, .. } = snap else {
            panic!("expected Snapshot");
        };
        assert_eq!(
            edges.len(),
            2,
            "should combine edges from nil and viz session"
        );
        let types: std::collections::HashSet<&str> =
            edges.iter().map(|e| e.edge_type.as_str()).collect();
        assert!(types.contains("calls"));
        assert!(types.contains("depends_on"));
    }

    #[tokio::test]
    async fn snapshot_excludes_typed_edges_with_missing_endpoints() {
        let ctx = test_tenant();
        let nil = Uuid::nil();
        let e1 = Uuid::new_v4();
        let orphan = Uuid::new_v4(); // not in entities

        let storage = MockStorage::new();
        storage
            .entities
            .lock()
            .await
            .push(test_entity(ctx.tenant_id, nil, e1, "foo"));
        // Edge points to entity not in the node set
        storage.typed_edges.lock().await.push(test_typed_edge(
            ctx.tenant_id,
            nil,
            e1,
            orphan,
            "references",
        ));

        let snap = build_snapshot(&storage, &ctx, nil, VizSnapshotScope::SessionOnly).await;
        let VizEvent::Snapshot { edges, .. } = snap else {
            panic!("expected Snapshot");
        };
        assert_eq!(
            edges.len(),
            0,
            "edge with missing endpoint should be excluded"
        );
    }

    #[tokio::test]
    async fn snapshot_filters_co_occurs_without_strength() {
        let ctx = test_tenant();
        let nil = Uuid::nil();
        let e1 = Uuid::new_v4();
        let e2 = Uuid::new_v4();

        let storage = MockStorage::new();
        storage.entities.lock().await.extend(vec![
            test_entity(ctx.tenant_id, nil, e1, "foo"),
            test_entity(ctx.tenant_id, nil, e2, "bar"),
        ]);
        // MockEdge produces CO_OCCURS with no strength via edge_list_all
        storage.edges.lock().await.push(MockEdge {
            source: e1,
            target: e2,
            edge_type: "CO_OCCURS".to_string(),
            session_id: nil,
            entity_id: None,
        });

        let snap = build_snapshot(&storage, &ctx, nil, VizSnapshotScope::SessionOnly).await;
        let VizEvent::Snapshot { edges, .. } = snap else {
            panic!("expected Snapshot");
        };
        // CO_OCCURS edges without strength now get a default strength of 0.5 (line 906-908)
        // so they are included in the snapshot rather than filtered out.
        // Note: edge appears twice because build_snapshot loads from both swapped_ctx and correct ctx,
        // and when session_id is nil, both are nil so the same edge is loaded twice.
        assert!(
            !edges.is_empty(),
            "CO_OCCURS edge should be present with default strength"
        );
        for edge in &edges {
            if edge.edge_type == "CO_OCCURS" {
                assert_eq!(
                    edge.strength,
                    Some(0.5),
                    "CO_OCCURS edge should have default strength 0.5"
                );
            }
        }
    }
}
