//! The CLI's MCP transport: where the endpoint and credentials come from, how a tool is
//! called, and how the tool catalog is read.
//!
//! ## Why the CLI reuses the hook's environment variables
//!
//! The agent hooks already read `FERROSA_MEMORY_MCP_URL`, `..._USER` and `..._PASSWORD`
//! from `~/.config/ferrosa-memory/hooks/env`. Inventing a second set of names would mean
//! an operator with a working hook points the CLI at the wrong server, or at nothing,
//! while everything else looks configured. One convention, one file.
//!
//! ## Why calling is generic
//!
//! The server advertises its tools through `all_tools`, and there are on the order of a
//! hundred of them. A subcommand per tool would be a hundred commands to keep in step
//! with a server that can add one without telling us. So there is one `call` that takes
//! a tool name and a JSON argument object, and `tools` that lists what is available with
//! the arguments each takes. The typed commands (`search`) exist where a shape is worth
//! teaching; everything else is reachable through `call`.
//!
//! Correctness: Correct when the CLI reaches the server the hooks use, sends the
//! arguments it was given, and reports a refusal as a refusal rather than as an empty
//! result.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

/// The environment variables the agent hooks already use.
pub const ENV_URL: &str = "FERROSA_MEMORY_MCP_URL";
pub const ENV_USER: &str = "FERROSA_MEMORY_MCP_USER";
pub const ENV_PASSWORD: &str = "FERROSA_MEMORY_MCP_PASSWORD";
pub const ENV_AUTH_HEADER: &str = "FERROSA_MEMORY_AUTH_HEADER";

/// Where the hook environment file lives, relative to the user's home.
pub const HOOK_ENV_RELATIVE: &str = ".config/ferrosa-memory/hooks/env";

/// Parse a shell `export NAME=value` file into pairs.
///
/// Handles the forms the hook env file actually uses: `export NAME=value`, a bare
/// `NAME=value`, comments, blank lines, and values wrapped in single or double quotes.
/// It is not a shell: no expansion, no command substitution, because executing the
/// content of a credentials file is not a thing a CLI should do.
pub fn parse_env_file(contents: &str) -> BTreeMap<String, String> {
    let mut pairs = BTreeMap::new();
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let raw = value.trim();
        // A quoted value is taken whole, spaces and all: a password or a path may well
        // contain one. The quote check has to happen BEFORE stripping, or `'a b'` becomes
        // `a b` and is then cut at the space by the comment strip below -- which silently
        // truncated the value.
        let value = if raw.starts_with('"') || raw.starts_with('\'') {
            strip_matching_quotes(raw)
        } else {
            // An unquoted value ends at whitespace, so a trailing inline comment is not
            // part of it.
            raw.split_whitespace().next().unwrap_or("")
        };
        pairs.insert(name.to_owned(), value.to_owned());
    }
    pairs
}

fn strip_matching_quotes(value: &str) -> &str {
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|s| s.strip_suffix(quote))
        {
            return inner;
        }
    }
    value
}

/// The `Authorization` header to send, or `None` when nothing usable was configured.
///
/// An explicit header wins: it is how an operator points the CLI at a bearer-token or
/// proxied endpoint, and building a Basic header over the top would ignore them. Half a
/// credential is not a credential, so a user without a password yields no header rather
/// than a request that is certain to be refused.
pub fn resolve_auth(
    header: Option<String>,
    user: Option<&str>,
    password: Option<&str>,
) -> Option<String> {
    if let Some(header) = header.filter(|value| !value.trim().is_empty()) {
        return Some(header);
    }
    match (user, password) {
        (Some(user), Some(password)) if !user.is_empty() => Some(basic_auth_header(user, password)),
        _ => None,
    }
}

/// `Authorization: Basic base64(user:password)`.
pub fn basic_auth_header(user: &str, password: &str) -> String {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
    format!("Basic {encoded}")
}

/// The MCP endpoint to use: an explicit URL, else the environment, else this host's port.
pub fn resolve_endpoint(explicit: Option<&str>, from_env: Option<&str>, port: u16) -> String {
    if let Some(url) = explicit.filter(|value| !value.trim().is_empty()) {
        return url.to_owned();
    }
    if let Some(url) = from_env.filter(|value| !value.trim().is_empty()) {
        return url.to_owned();
    }
    format!("http://127.0.0.1:{port}/mcp")
}

/// The environment for a CLI invocation: the process environment first, then the hook
/// env file, which is parsed and never sourced.
pub fn search_environment() -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    for name in [ENV_URL, ENV_USER, ENV_PASSWORD, ENV_AUTH_HEADER] {
        if let Ok(value) = std::env::var(name) {
            values.insert(name.to_owned(), value);
        }
    }
    // Relative to HOME, not to the Ferrosa home: the hook env file lives at
    // `~/.config/ferrosa-memory/hooks/env` and is shared with the agent hooks.
    let env_file = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(HOOK_ENV_RELATIVE);
    if let Ok(contents) = std::fs::read_to_string(&env_file) {
        for (name, value) in parse_env_file(&contents) {
            // The process environment wins: overriding one variable for one command
            // should not require editing the file.
            values.entry(name).or_insert(value);
        }
    }
    values
}

/// Build a client from the environment, with an optional endpoint override.
pub fn client_from_environment(endpoint: Option<&str>, port: u16) -> McpClient {
    let environment = search_environment();
    let url = resolve_endpoint(endpoint, environment.get(ENV_URL).map(String::as_str), port);
    McpClient::new(url, environment_auth(&environment))
}

fn environment_auth(environment: &BTreeMap<String, String>) -> Option<String> {
    resolve_auth(
        environment.get(ENV_AUTH_HEADER).cloned(),
        environment.get(ENV_USER).map(String::as_str),
        environment.get(ENV_PASSWORD).map(String::as_str),
    )
}

/// The MCP port of the memory system used when nothing else names a server.
pub const FALLBACK_PORT: u16 = 43971;

/// Choose the memory server an MCP command (`search`, `tools`, `call`,
/// `share`) talks to, and say which on stderr in one line.
///
/// Precedence, explicit first: `--endpoint`, then `FERROSA_MEMORY_MCP_URL`,
/// then `--system <port>`, then the default server (`fmem get default`), and
/// only when no default is set, this host's port [`FALLBACK_PORT`]. The default
/// resolves by kind: a local system to its loopback port; an enrollment to its
/// gateway `/mcp`, device-signed, with the default's tenant as `Fmem-Tenant`;
/// a remote to its URL.
///
/// # Errors
///
/// The registry cannot be read; the default names a server this host does not
/// know; an enrollment default cannot sign or has no gateway; or the tenant is
/// not a full UUID. None of these falls back to port 43971: that would answer
/// from a different memory than the one the operator chose.
pub fn client_for_command(
    root: &std::path::Path,
    endpoint: Option<&str>,
    system: Option<u16>,
) -> anyhow::Result<McpClient> {
    let (client, said) = choose_client(root, endpoint, system)?;
    eprintln!("fmem: memory server {said}");
    Ok(client)
}

fn choose_client(
    root: &std::path::Path,
    endpoint: Option<&str>,
    system: Option<u16>,
) -> anyhow::Result<(McpClient, String)> {
    let environment = search_environment();
    let auth = environment_auth(&environment);
    fn explicit(value: Option<&str>) -> Option<&str> {
        value.map(str::trim).filter(|v| !v.is_empty())
    }
    if let Some(url) = explicit(endpoint) {
        return Ok((
            McpClient::new(url.to_owned(), auth),
            format!("{url} (from --endpoint)"),
        ));
    }
    // Only the PROCESS environment is an explicit choice. The hook env file is
    // written by the installer on every host for the agent hooks; a URL read
    // from it ranks below the default (below) and is named as the file.
    let process_url = std::env::var(ENV_URL).ok();
    if let Some(url) = explicit(process_url.as_deref()) {
        return Ok((
            McpClient::new(url.to_owned(), auth),
            format!("{url} (from {ENV_URL})"),
        ));
    }
    if let Some(port) = system {
        let url = loopback(port);
        return Ok((
            McpClient::new(url.clone(), auth),
            format!("local:{port} at {url} (from --system)"),
        ));
    }
    let registry = crate::servers::load(root)?;
    let Some(default) = registry.default.clone() else {
        if let Some(url) = explicit(environment.get(ENV_URL).map(String::as_str)) {
            return Ok((
                McpClient::new(url.to_owned(), auth),
                format!("{url} (from ~/{HOOK_ENV_RELATIVE}; no default is set)"),
            ));
        }
        let url = loopback(FALLBACK_PORT);
        return Ok((
            McpClient::new(url.clone(), auth),
            format!(
                "local:{FALLBACK_PORT} at {url} (no default is set; choose one with \
                 `fmem set default <id|name>`)"
            ),
        ));
    };
    let servers = crate::servers::inventory(root, &registry)?;
    let Some(server) = servers.iter().find(|s| s.id == default.server) else {
        anyhow::bail!(
            "the default memory server is {}, which this host no longer knows. Choose another \
             with `fmem set default <id|name>`, or pass --endpoint; see `fmem list`.",
            default.server
        );
    };
    let shown = crate::servers::describe(server);
    match &server.kind {
        crate::servers::Kind::Enrollment { .. } => {
            let tenant = crate::gateway_mcp::tenant_uuid(default.tenant.as_deref())?;
            let gateway = crate::gateway_mcp::resolve(root, &server.id)?;
            let tenant_note = tenant.map(|t| format!("; tenant {t}")).unwrap_or_default();
            let said = format!(
                "{shown} at {} (default; signed with this system's device key{tenant_note})",
                gateway.mcp_url()
            );
            Ok((McpClient::enrolled(gateway, tenant), said))
        }
        crate::servers::Kind::Local { system, .. } => {
            warn_tenant_ignored(&default);
            let url = loopback(system.port);
            Ok((
                McpClient::new(url.clone(), auth),
                format!("{shown} at {url} (default)"),
            ))
        }
        crate::servers::Kind::Remote { url, .. } => {
            warn_tenant_ignored(&default);
            let url = remote_mcp_url(url);
            let (auth, from_file) =
                remote_auth(process_auth(), root, &server.id).map_err(anyhow::Error::msg)?;
            let note = from_file
                .map(|path| format!("; Basic credential from {}", path.display()))
                .unwrap_or_default();
            Ok((
                McpClient::new(url.clone(), auth),
                format!("{shown} at {url} (default{note})"),
            ))
        }
    }
}

/// The `Authorization` for a registered remote: the credential `fmem remote
/// credential` stored for THIS remote (the one the stdio mux uses), else an
/// explicit header or user and password from the PROCESS environment, else none.
///
/// Never the hook env file's: that file holds the credential for the server
/// the agent hooks were installed against, and sending it to a different
/// remote would hand one server's password to another.
///
/// # Errors
///
/// A stored credential file that is not safe or does not parse. Sending no
/// credential instead would be refused by the remote and read as its fault.
fn remote_auth(
    process: Option<String>,
    root: &std::path::Path,
    remote_id: &str,
) -> Result<(Option<String>, Option<std::path::PathBuf>), String> {
    if !crate::remote_credential::path(root, remote_id).exists() {
        return Ok((process, None));
    }
    let (credential, path) = crate::remote_credential::read(root, remote_id)?;
    Ok((
        Some(basic_auth_header(
            &credential.username,
            &credential.password,
        )),
        Some(path),
    ))
}

/// The `Authorization` the PROCESS environment names, ignoring the hook env file.
fn process_auth() -> Option<String> {
    resolve_auth(
        std::env::var(ENV_AUTH_HEADER).ok(),
        std::env::var(ENV_USER).ok().as_deref(),
        std::env::var(ENV_PASSWORD).ok().as_deref(),
    )
}

/// A tenant only travels to an enrollment's gateway. Said, not dropped quietly.
fn warn_tenant_ignored(default: &crate::servers::DefaultSelection) {
    if let Some(tenant) = &default.tenant {
        eprintln!(
            "fmem: WARNING: the default's tenant {tenant} is not sent: only an enrollment's \
             gateway takes a tenant."
        );
    }
}

fn loopback(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp")
}

/// A remote's MCP endpoint: its URL as recorded, with `/mcp` added only when
/// the URL names no path at all.
fn remote_mcp_url(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(parsed) if parsed.path() == "/" || parsed.path().is_empty() => {
            format!("{}/mcp", url.trim_end_matches('/'))
        }
        _ => url.to_owned(),
    }
}

/// One tool the server advertises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    /// The tool's JSON Schema for its arguments, when it declares one.
    pub input_schema: Option<serde_json::Value>,
}

impl ToolInfo {
    /// The argument names the tool takes, for a one-line summary.
    pub fn argument_names(&self) -> Vec<String> {
        self.input_schema
            .as_ref()
            .and_then(|schema| schema.get("properties"))
            .and_then(|properties| properties.as_object())
            .map(|properties| properties.keys().cloned().collect())
            .unwrap_or_default()
    }
}

/// Why an MCP call could not be made or understood.
#[derive(Debug)]
pub enum McpError {
    /// The endpoint could not be reached.
    Unreachable { endpoint: String, detail: String },
    /// The server refused the credentials.
    Unauthorized { endpoint: String },
    /// The server answered, but not with something usable.
    Protocol { detail: String },
    /// The HTTP call itself failed.
    Http { detail: String },
    /// An enrolled gateway was unreachable or refused; the message says which
    /// and who can fix it.
    Gateway(crate::gateway_mcp::GatewayMcpError),
}

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable { endpoint, detail } => write!(
                f,
                "cannot reach the memory server at {endpoint}: {detail}\n\
                 Set {ENV_URL}, or pass --endpoint, to point at another server."
            ),
            Self::Unauthorized { endpoint } => write!(
                f,
                "the memory server at {endpoint} refused these credentials.\n\
                 Set {ENV_USER} and {ENV_PASSWORD} (or {ENV_AUTH_HEADER}) in \
                 ~/{HOOK_ENV_RELATIVE}."
            ),
            Self::Protocol { detail } => {
                write!(f, "unexpected reply from the memory server: {detail}")
            }
            Self::Http { detail } => write!(f, "the request failed: {detail}"),
            Self::Gateway(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for McpError {}

/// A minimal MCP client: enough to list the tools and call one.
#[derive(Debug, Clone)]
pub struct McpClient {
    endpoint: String,
    auth: Option<String>,
    /// Set for an enrolled gateway: requests are device-signed instead of
    /// carrying `auth`, with the tenant as `Fmem-Tenant`.
    device: Option<(crate::gateway_mcp::EnrolledGateway, Option<uuid::Uuid>)>,
    /// The tenant a plain (not enrolled) client names, sent as `Fmem-Tenant`.
    tenant: Option<uuid::Uuid>,
}

impl McpClient {
    pub fn new(endpoint: String, auth: Option<String>) -> Self {
        Self {
            endpoint,
            auth,
            device: None,
            tenant: None,
        }
    }

    /// The tenant this client names on every request, if any.
    #[must_use]
    pub fn tenant(&self) -> Option<uuid::Uuid> {
        match &self.device {
            Some((_, tenant)) => *tenant,
            None => self.tenant,
        }
    }

    /// Name `tenant` on every request (`Fmem-Tenant`).
    ///
    /// # Errors
    ///
    /// The client already names a different tenant, such as the one the default
    /// enrollment carries. Two tenants for one request is a configuration error,
    /// and picking either would write to a memory nobody chose.
    pub fn with_tenant(mut self, tenant: uuid::Uuid) -> Result<Self, String> {
        match self.tenant() {
            Some(existing) if existing != tenant => {
                return Err(format!(
                    "the memory server is chosen for tenant {existing}, but tenant {tenant} \
                     is configured; nothing was sent"
                ));
            }
            _ => {}
        }
        match &mut self.device {
            Some((_, device_tenant)) => *device_tenant = Some(tenant),
            None => self.tenant = Some(tenant),
        }
        Ok(self)
    }

    /// A client for an enrolled gateway's `/mcp`, device-signed.
    pub fn enrolled(
        gateway: crate::gateway_mcp::EnrolledGateway,
        tenant: Option<uuid::Uuid>,
    ) -> Self {
        Self {
            endpoint: gateway.mcp_url().to_owned(),
            auth: None,
            device: Some((gateway, tenant)),
            tenant: None,
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Send one JSON-RPC request and return the `result` object.
    async fn send(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, McpError> {
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });

        let client = crate::http_client()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|error| McpError::Http {
                detail: error.to_string(),
            })?;

        if let Some((gateway, tenant)) = &self.device {
            let bytes = serde_json::to_vec(&body).map_err(|error| McpError::Protocol {
                detail: format!("encoding the request: {error}"),
            })?;
            let answer = crate::gateway_mcp::post(&client, gateway, bytes, *tenant)
                .await
                .map_err(McpError::Gateway)?;
            return result_of(&parse_rpc_body(&answer)?);
        }

        let mut request = client
            .post(&self.endpoint)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .json(&body);
        if let Some(auth) = &self.auth {
            request = request.header("Authorization", auth);
        }
        if let Some(tenant) = self.tenant {
            request = request.header(crate::gateway_mcp::TENANT_HEADER, tenant.to_string());
        }

        let response = request.send().await.map_err(|error| {
            if error.is_connect() {
                McpError::Unreachable {
                    endpoint: self.endpoint.clone(),
                    detail: error.to_string(),
                }
            } else {
                McpError::Http {
                    detail: error.to_string(),
                }
            }
        })?;

        if response.status() == reqwest::StatusCode::UNAUTHORIZED
            || response.status() == reqwest::StatusCode::FORBIDDEN
        {
            return Err(McpError::Unauthorized {
                endpoint: self.endpoint.clone(),
            });
        }
        if !response.status().is_success() {
            return Err(McpError::Protocol {
                detail: format!("HTTP {}", response.status()),
            });
        }

        let envelope: serde_json::Value =
            response.json().await.map_err(|error| McpError::Protocol {
                detail: format!("not a JSON-RPC response: {error}"),
            })?;
        result_of(&envelope)
    }
}

/// A gateway answer as JSON-RPC: a JSON body, or the first JSON `data:` line of
/// an event stream (the gateway relays the engine's streamable-HTTP reply).
pub(crate) fn parse_rpc_body(body: &[u8]) -> Result<serde_json::Value, McpError> {
    if let Ok(value) = serde_json::from_slice(body) {
        return Ok(value);
    }
    String::from_utf8_lossy(body)
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .find_map(|payload| serde_json::from_str(payload.trim()).ok())
        .ok_or_else(|| McpError::Protocol {
            detail: "the gateway's answer is neither JSON nor a JSON event stream".to_owned(),
        })
}

/// The `result` of a JSON-RPC envelope, or its `error` as a refusal.
fn result_of(envelope: &serde_json::Value) -> Result<serde_json::Value, McpError> {
    if let Some(error) = envelope.get("error") {
        // A JSON-RPC error is the server refusing the request -- an unknown tool, a
        // bad argument. Reported with its message, because that message is the only
        // thing that says which argument was wrong.
        let message = error
            .get("message")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| error.to_string());
        return Err(McpError::Protocol { detail: message });
    }

    envelope
        .get("result")
        .cloned()
        .ok_or_else(|| McpError::Protocol {
            detail: "the response carried no result".to_owned(),
        })
}

impl McpClient {
    /// List every tool the server advertises.
    ///
    /// `tools/list` is paginated; the pages are followed until there are no more, so
    /// `fmem tools` shows the whole catalog rather than the first page.
    pub async fn list_tools(&self) -> Result<Vec<ToolInfo>, McpError> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        // Bounded so a server that echoes a cursor forever cannot spin here. Eleven pages
        // of 100 is far more than a real catalog.
        for _ in 0..11 {
            let params = match &cursor {
                Some(cursor) => serde_json::json!({ "cursor": cursor }),
                None => serde_json::json!({}),
            };
            let result = self.send("tools/list", params).await?;
            let page = result
                .get("tools")
                .and_then(|tools| tools.as_array())
                .map(|tools| {
                    tools
                        .iter()
                        .map(|tool| ToolInfo {
                            name: tool
                                .get("name")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            description: tool
                                .get("description")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            input_schema: tool.get("inputSchema").cloned(),
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            tools.extend(page);

            cursor = result
                .get("nextCursor")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            if cursor.is_none() {
                return Ok(tools);
            }
        }
        Ok(tools)
    }

    /// Call a tool and return its payload.
    ///
    /// A tool returns its result as text inside an MCP `content` envelope. That text is
    /// usually JSON and is parsed so the caller can read fields; when it is not JSON it
    /// is returned as a string rather than discarded, because a tool that answers in
    /// prose is still answering.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, McpError> {
        let result = self
            .send(
                "tools/call",
                serde_json::json!({ "name": name, "arguments": arguments }),
            )
            .await?;

        // A tool that reports failure sets `isError` while still returning content. That
        // is a refusal, not a result, and must not be printed as one.
        if result
            .get("isError")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            let text =
                first_text(&result).unwrap_or_else(|| "the tool reported an error".to_owned());
            return Err(McpError::Protocol {
                detail: format!("{name} refused: {text}"),
            });
        }

        let text = first_text(&result).ok_or_else(|| McpError::Protocol {
            detail: format!("{name} returned no content"),
        })?;

        Ok(serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text)))
    }
}

/// The text of the first `content` entry, which is how an MCP tool carries its result.
fn first_text(result: &serde_json::Value) -> Option<String> {
    result
        .get("content")
        .and_then(|content| content.as_array())
        .and_then(|content| content.first())
        .and_then(|first| first.get("text"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// Parse `name=value` arguments, or a bare `key:=<json>` for a non-string value.
///
/// Repeated `--arg` values become a list when the same key appears twice, so a tool
/// taking an array (a tag list, say) is expressible without a JSON blob. A `:=` form
/// takes any JSON, for numbers, booleans, objects and arrays.
pub fn parse_arguments(pairs: &[String]) -> Result<serde_json::Value, String> {
    let mut object = serde_json::Map::new();
    for pair in pairs {
        let (key, raw, is_json) = if let Some((key, value)) = pair.split_once(":=") {
            (key.trim(), value.trim(), true)
        } else if let Some((key, value)) = pair.split_once('=') {
            (key.trim(), value.trim(), false)
        } else {
            return Err(format!(
                "`{pair}` is not an argument; write it as name=value, or name:=<json> for \
                 a number, boolean, list or object"
            ));
        };
        if key.is_empty() {
            return Err(format!("`{pair}` has no argument name"));
        }

        let value = if is_json {
            serde_json::from_str(raw)
                .map_err(|error| format!("`{pair}` is not valid JSON: {error}"))?
        } else {
            serde_json::Value::String(raw.to_owned())
        };

        match object.get_mut(key) {
            // A repeated key means the tool wants a list.
            Some(serde_json::Value::Array(list)) => list.push(value),
            Some(existing) => {
                let first = existing.take();
                *existing = serde_json::Value::Array(vec![first, value]);
            }
            None => {
                object.insert(key.to_owned(), value);
            }
        }
    }
    Ok(serde_json::Value::Object(object))
}

#[cfg(test)]
mod remote_auth_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn stored(root: &std::path::Path, id: &str) -> std::path::PathBuf {
        crate::remote_credential::write(
            root,
            id,
            &crate::remote_credential::RemoteCredential {
                username: "eval".into(),
                password: "pw".into(),
            },
        )
        .expect("write")
    }

    #[test]
    fn a_stored_remote_credential_becomes_basic_auth() {
        let root = tempfile::tempdir().expect("root");
        let path = stored(root.path(), "remote:vm:18765/mcp");
        let (auth, from) = remote_auth(None, root.path(), "remote:vm:18765/mcp").expect("ok");
        assert_eq!(
            auth.as_deref(),
            Some(basic_auth_header("eval", "pw").as_str())
        );
        assert_eq!(from, Some(path));
    }

    /// The stored credential belongs to this remote, so it wins over anything
    /// the process names; with none stored, the process's header is used.
    #[test]
    fn the_stored_credential_wins_and_the_process_header_is_the_fallback() {
        let root = tempfile::tempdir().expect("root");
        stored(root.path(), "remote:vm");
        let (auth, from) =
            remote_auth(Some("Bearer t".into()), root.path(), "remote:vm").expect("ok");
        assert_eq!(
            auth.as_deref(),
            Some(basic_auth_header("eval", "pw").as_str())
        );
        assert!(from.is_some());
        assert_eq!(
            remote_auth(Some("Bearer t".into()), root.path(), "remote:other").expect("ok"),
            (Some("Bearer t".into()), None)
        );
        assert_eq!(
            remote_auth(None, root.path(), "remote:other").expect("ok"),
            (None, None)
        );
    }

    #[test]
    fn an_unsafe_stored_credential_is_an_error_not_silence() {
        let root = tempfile::tempdir().expect("root");
        let path = stored(root.path(), "remote:vm");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        let error = remote_auth(None, root.path(), "remote:vm").expect_err("0644");
        assert!(error.contains("0600"), "{error}");
    }
}
