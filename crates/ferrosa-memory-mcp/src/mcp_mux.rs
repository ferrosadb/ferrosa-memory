//! Per-harness stdio MCP multiplexer for Ferrosa Memory endpoints.
//!
//! Sources are same-machine endpoints, WebRTC devices through the local app,
//! enrolled consoles' memory gateways (`ferrosa-gateway://<enrollment-id>`,
//! device-signed through `fmem_cli::gateway_mcp`), and HTTP remotes registered
//! with `fmem remote add` (`ferrosa-remote://<remote-id>`).
//!
//! # The registry default joins the profile
//!
//! The harness profile (`profiles/<harness>.json`) is merged, in memory and
//! never written back, with the default server of `config/servers.toml`
//! (`fmem set default`): an enrollment or registered-remote default becomes a
//! connected source (and the default write target when the profile names
//! none), with the default's tenant sent as `Fmem-Tenant` to an enrollment
//! alone; a local default is the default target only when the profile has
//! none; a default naming none of these is REPORTED as a per-source failure,
//! not queried.
//!
//! # Registered remotes
//!
//! A remote is reached by its id, never by a URL a profile carries: the URL
//! comes from `config/servers.toml` and the HTTP Basic credential from
//! `config/remote-credentials/<id>.toml` (0600, this user's), both read on
//! every call. So the `memory` tool can name only a remote the operator
//! registered, and the credential is on no command line, in no environment
//! and in no log. Unreachable, refused and missing-credential are each a
//! named error for that source; nothing falls back to another server.
//!
//! # Failures are per source, and logged on edges
//!
//! A source that refuses, times out or cannot be resolved is listed under
//! `failures` with its server id in the merged answer; the others still
//! answer. Each source's health is logged when it STARTS failing and when it
//! RECOVERS ([`SourceHealth`]), not on every call.
//!
//! Correctness: Correct when every configured source either contributes or is
//! named in `failures`, and only recorded enrollments are signed for.
//! Last revised: 2026-11-19
//! Last changed: Registered HTTP remotes as sources and as the default (broker option C).

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use ferrosa_memory_core::multi_memory::{
    ENROLLED_GATEWAY_SCHEME, MemoryProfile, MemorySearchCandidate, MemoryServer,
    REGISTERED_REMOTE_SCHEME, TrustLevel, enrolled_gateway_id, fanout_search, registered_remote_id,
};
use ferrosa_memory_core::multi_memory_store::MemoryProfileStore;
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use uuid::Uuid;

const MAX_REMOTE_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_APP_BRIDGE_REQUEST_BYTES: usize = 48 * 1024;
const MAX_QUERY_BYTES: usize = 16 * 1024;
const DEFAULT_LIMIT: usize = 24;
const MAX_LIMIT: usize = 100;
const LOCAL_STDIO_ENDPOINT: &str = "stdio://ferrosa-memory-mcp";

/// `User-Agent` on every outbound request: edges in front of enterprise
/// gateways refuse requests without one.
const USER_AGENT: &str = concat!("ferrosa-memory-mcp/", env!("CARGO_PKG_VERSION"));

pub(crate) struct Mux {
    harness_id: String,
    profiles: MemoryProfileStore,
    http: Client,
    app_bridge_socket: Option<PathBuf>,
    /// The Ferrosa home: enrollment records, device keys, `config/servers.toml`.
    root: PathBuf,
    health: Arc<SourceHealth>,
}

pub(crate) fn mux_http_client() -> reqwest::Result<Client> {
    Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(30))
        .build()
}

/// What reaching one source needs beyond its profile entry.
#[derive(Clone)]
struct Route {
    harness_id: String,
    app_bridge_socket: Option<PathBuf>,
    root: PathBuf,
    /// The registry default's endpoint and tenant: only that source is sent
    /// `Fmem-Tenant`.
    tenant: Option<(String, String)>,
}

impl Route {
    fn tenant_for(&self, endpoint: &str) -> Result<Option<Uuid>, String> {
        match &self.tenant {
            Some((tenant_endpoint, tenant)) if tenant_endpoint == endpoint => {
                fmem_cli::gateway_mcp::tenant_uuid(Some(tenant)).map_err(|e| e.to_string())
            }
            _ => Ok(None),
        }
    }
}

/// The profile a call runs against: the saved one plus the registry default.
struct Effective {
    profile: MemoryProfile,
    /// Registry entries that could not join, reported as per-source failures.
    notes: Vec<(String, String)>,
    tenant: Option<(String, String)>,
}

/// Which way a source's health just moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Edge {
    Steady,
    StartedFailing,
    Recovered,
}

/// Per-source failure state, so failures are logged on their edges: one line
/// when a source starts failing, one when it recovers, however long between.
/// Bounded by the number of sources a profile can name.
#[derive(Default)]
pub(crate) struct SourceHealth {
    failing: Mutex<HashSet<String>>,
}

impl SourceHealth {
    pub(crate) fn record(&self, server_id: &str, outcome: Result<(), &str>) -> Edge {
        // A poisoned lock still holds a usable set; health reporting must not
        // take the request down with it.
        let mut failing = self
            .failing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match outcome {
            Err(error) if failing.insert(server_id.to_owned()) => {
                tracing::warn!(server_id, error, "memory source started failing");
                Edge::StartedFailing
            }
            Ok(()) if failing.remove(server_id) => {
                tracing::info!(server_id, "memory source recovered");
                Edge::Recovered
            }
            _ => Edge::Steady,
        }
    }
}

impl Mux {
    pub(crate) fn new(harness_id: String) -> anyhow::Result<Self> {
        Ok(Self {
            harness_id,
            profiles: MemoryProfileStore::for_current_user(),
            http: mux_http_client()?,
            app_bridge_socket: std::env::var_os("FERROSA_MEMORY_APP_BRIDGE_SOCKET")
                .map(PathBuf::from),
            root: fmem_cli::settings::root(),
            health: Arc::default(),
        })
    }

    fn route(&self, tenant: Option<(String, String)>) -> Route {
        Route {
            harness_id: self.harness_id.clone(),
            app_bridge_socket: self.app_bridge_socket.clone(),
            root: self.root.clone(),
            tenant,
        }
    }

    fn record(&self, server_id: &str, outcome: &Result<Value, (i32, String)>) {
        self.health.record(
            server_id,
            outcome.as_ref().map(|_| ()).map_err(|(_, m)| m.as_str()),
        );
    }

    /// The saved profile merged with the registry default; see the module docs.
    fn load_profile(&self) -> Result<Effective, (i32, String)> {
        let stored = self
            .profiles
            .load(&self.harness_id)
            .map_err(|error| (-32000, error.to_string()))?;
        let mut notes = Vec::new();
        let registry = match fmem_cli::servers::load(&self.root) {
            Ok(registry) => Some(registry),
            Err(error) => {
                let path = fmem_cli::servers::registry_path(&self.root);
                let message = format!("reading {}: {error:#}", path.display());
                if stored.is_none() {
                    return Err((-32000, message));
                }
                notes.push((path.display().to_string(), message));
                None
            }
        };
        let had_profile = stored.is_some();
        let mut profile = stored.unwrap_or_else(|| MemoryProfile {
            harness_id: self.harness_id.clone(),
            default_server_id: None,
            servers: Vec::new(),
        });
        let mut tenant = None;
        if let Some(registry) = &registry {
            tenant = merge_registry_default(&mut profile, registry, &mut notes);
        }
        if !had_profile && profile.servers.is_empty() {
            return Err((
                -32000,
                format!(
                    "no memory profile saved for `{}` and no default server set with \
                     `fmem set default`",
                    self.harness_id
                ),
            ));
        }
        for (id, message) in &notes {
            self.health.record(id, Err(message));
        }
        Ok(Effective {
            profile,
            notes,
            tenant,
        })
    }

    pub(crate) async fn call(&self, method: &str, params: Value) -> Result<Value, (i32, String)> {
        match method {
            "initialize" => Ok(json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "ferrosa-memory-mcp", "version": env!("CARGO_PKG_VERSION")}
            })),
            "ping" => Ok(json!({})),
            "tools/list" => self.list_tools().await,
            "tools/call" => self.call_tool(params).await,
            other => {
                let Effective {
                    profile, tenant, ..
                } = self.load_profile()?;
                let mut params = params;
                let selected_id = strip_memory_server_selector(&mut params);
                let target = selected_server(&profile, selected_id.as_deref())?;
                let outcome =
                    remote_call(&self.http, target, other, params, &self.route(tenant)).await;
                self.record(&target.id, &outcome);
                outcome.map_err(|(code, message)| {
                        if target.id == profile.default_server_id.as_deref().unwrap_or_default() {
                            (code, default_request_failure(&target.id, &message))
                        } else {
                            (code, format!("memory server `{}` request failed: {message}. Check its connection and retry.", target.id))
                        }
                    })
            }
        }
    }

    /// The default server's tools plus the mux's own. When the default cannot
    /// be listed the mux's own tools are still served, so the `memory` tool can
    /// repair the profile, and the reason is logged.
    async fn list_tools(&self) -> Result<Value, (i32, String)> {
        let mut tools = match self.default_tools().await {
            Ok(tools) => tools,
            Err((_, reason)) => {
                tracing::warn!(
                    harness = %self.harness_id,
                    %reason,
                    "serving only the mux's own tools: the default memory server's tools are unavailable"
                );
                Vec::new()
            }
        };
        tools.push(memory_tool_schema());
        tools.push(hybrid_search_tool_schema());
        Ok(json!({"tools": tools}))
    }

    async fn default_tools(&self) -> Result<Vec<Value>, (i32, String)> {
        let Effective {
            profile, tenant, ..
        } = self.load_profile()?;
        let default = default_server(&profile)?;
        let outcome = remote_call(
            &self.http,
            default,
            "tools/list",
            json!({}),
            &self.route(tenant),
        )
        .await;
        self.record(&default.id, &outcome);
        let result = outcome?;
        let remote_tools = result
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                (
                    -32000,
                    format!("{}: tools/list carried no tools", default.id),
                )
            })?;
        let connected_ids = profile
            .retrieval_targets()
            .map_err(profile_error)?
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        Ok(remote_tools
            .iter()
            .cloned()
            .map(|mut tool| {
                add_server_selector(&mut tool, &connected_ids);
                tool
            })
            .collect())
    }

    async fn call_tool(&self, params: Value) -> Result<Value, (i32, String)> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "tools/call needs a tool name".to_owned()))?;
        let mut arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if name == "memory" {
            return self.manage_profile(arguments);
        }

        let effective = self.load_profile()?;
        if name == "hybrid_search" {
            if strip_memory_server_selector(&mut arguments).is_some() {
                return Err((
                    -32602,
                    "hybrid_search always queries the default and every connected source; remove memory_server_id".to_owned(),
                ));
            }
            return self.search(&effective, arguments).await;
        }

        let profile = &effective.profile;
        let selected_id = strip_memory_server_selector(&mut arguments);
        let target = selected_server(profile, selected_id.as_deref())?;
        let outcome = remote_call(
            &self.http,
            target,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
            &self.route(effective.tenant.clone()),
        )
        .await;
        self.record(&target.id, &outcome);
        outcome.map_err(|(code, message)| {
            let message = if target.id == profile.default_server_id.as_deref().unwrap_or_default() {
                default_request_failure(&target.id, &message)
            } else {
                format!("memory server `{}` operation failed: {message}. Check its connection and retry.", target.id)
            };
            (code, message)
        })
    }

    async fn search(
        &self,
        effective: &Effective,
        arguments: Value,
    ) -> Result<Value, (i32, String)> {
        let profile = &effective.profile;
        let query = arguments
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|query| !query.is_empty() && query.len() <= MAX_QUERY_BYTES)
            .ok_or_else(|| {
                (
                    -32602,
                    "hybrid_search query must contain 1..=16384 bytes".to_owned(),
                )
            })?
            .to_owned();
        let limit = arguments
            .get("limit")
            .and_then(Value::as_u64)
            .map(|limit| (limit as usize).clamp(1, MAX_LIMIT))
            .unwrap_or(DEFAULT_LIMIT);
        let client = self.http.clone();
        let route = self.route(effective.tenant.clone());
        let health = Arc::clone(&self.health);
        let outcome = fanout_search(profile, &query, limit, move |server, query, limit| {
            let client = client.clone();
            let route = route.clone();
            let health = Arc::clone(&health);
            async move {
                let found = search_server(&client, &server, &query, limit, &route).await;
                health.record(
                    &server.id,
                    found.as_ref().map(|_| ()).map_err(String::as_str),
                );
                found
            }
        })
        .await
        .map_err(|error| (-32000, error.to_string()))?;
        let results = outcome
            .hits
            .into_iter()
            .map(|hit| {
                json!({
                    "id": hit.id,
                    "content": hit.content,
                    "score": hit.score,
                    "server_id": hit.server_id,
                    "server_name": hit.server_name,
                    "trust": hit.trust,
                })
            })
            .collect::<Vec<_>>();
        // Registry entries that could not join are failures of their own
        // source, listed beside the ones that were queried and refused.
        let failures =
            effective
                .notes
                .iter()
                .map(|(server_id, message)| json!({"server_id": server_id, "error": message}))
                .chain(outcome.failures.into_iter().map(
                    |failure| json!({"server_id": failure.server_id, "error": failure.message}),
                ))
                .collect::<Vec<_>>();
        Ok(json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string(&json!({"results": results, "failures": failures}))
                    .map_err(|error| (-32603, error.to_string()))?,
            }],
            "isError": false,
        }))
    }

    fn manage_profile(&self, arguments: Value) -> Result<Value, (i32, String)> {
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "memory action is required".to_owned()))?;
        let mut profile = self
            .profiles
            .load(&self.harness_id)
            .map_err(|error| (-32000, error.to_string()))?
            .unwrap_or_else(|| MemoryProfile {
                harness_id: self.harness_id.clone(),
                default_server_id: None,
                servers: Vec::new(),
            });
        if profile.harness_id != self.harness_id {
            return Err((
                -32000,
                "profile identity does not match this harness".to_owned(),
            ));
        }
        match action {
            "list" => {}
            "connect" => {
                let server_id = required_id(&arguments)?;
                profile.connect(&server_id).map_err(profile_error)?;
            }
            "disconnect" => {
                let server_id = required_id(&arguments)?;
                profile.disconnect(&server_id).map_err(profile_error)?;
            }
            "set_default" => {
                let server_id = required_id(&arguments)?;
                profile.set_default(&server_id).map_err(profile_error)?;
            }
            "set_trust" => {
                let server_id = required_id(&arguments)?;
                let trust = arguments
                    .get("trust")
                    .and_then(Value::as_str)
                    .and_then(|value| serde_json::from_value::<TrustLevel>(json!(value)).ok())
                    .ok_or_else(|| {
                        (
                            -32602,
                            "trust must be trusted, standard, or limited".to_owned(),
                        )
                    })?;
                profile
                    .set_trust(&server_id, trust)
                    .map_err(profile_error)?;
            }
            "add" => {
                let server = MemoryServer {
                    id: required_id(&arguments)?,
                    name: required_string(&arguments, "name")?,
                    endpoint: required_string(&arguments, "endpoint")?,
                    connected: true,
                    trust: TrustLevel::Standard,
                };
                // Refused now rather than failing on every search: only an
                // enrollment recorded on this host, with a gateway, can sign.
                if let Some(enrollment) = enrolled_gateway_id(&server.endpoint) {
                    fmem_cli::gateway_mcp::resolve(&self.root, enrollment)
                        .map_err(|error| (-32602, error.to_string()))?;
                }
                // Likewise a remote: only one the operator registered.
                if let Some(remote) = registered_remote_id(&server.endpoint) {
                    registered_remote_url(&self.root, remote).map_err(|error| (-32602, error))?;
                }
                if profile
                    .servers
                    .iter()
                    .any(|existing| existing.id == server.id)
                {
                    return Err((-32602, format!("server `{}` already exists", server.id)));
                }
                profile.servers.push(server.clone());
                if profile.default_server_id.is_none() {
                    profile.default_server_id = Some(server.id);
                }
            }
            other => return Err((-32602, format!("unsupported memory action `{other}`"))),
        }
        if action != "list" {
            if !profile.servers.is_empty() || profile.default_server_id.is_some() {
                profile.retrieval_targets().map_err(profile_error)?;
            }
            self.profiles
                .save(&profile)
                .map_err(|error| (-32000, error.to_string()))?;
        }
        Ok(json!({
            "content": [{"type": "text", "text": serde_json::to_string(&profile).map_err(|error| (-32603, error.to_string()))?}],
            "isError": false,
        }))
    }
}

/// Merge the registry's default server into `profile` (see the module docs),
/// returning the (endpoint, tenant) the `Fmem-Tenant` header is sent to.
fn merge_registry_default(
    profile: &mut MemoryProfile,
    registry: &fmem_cli::servers::Registry,
    notes: &mut Vec<(String, String)>,
) -> Option<(String, String)> {
    let default = registry.default.as_ref()?;
    let id = default.server.clone();
    let endpoint = match id
        .strip_prefix("local:")
        .and_then(|port| port.parse::<u16>().ok())
    {
        // The harness profile names its own local default; a second route to
        // the same system would answer twice.
        Some(_) if profile.default_server_id.is_some() => return None,
        Some(port) => format!("http://127.0.0.1:{port}/mcp"),
        None if registry.remotes.iter().any(|remote| remote.id == id) => {
            let endpoint = format!("{REGISTERED_REMOTE_SCHEME}{id}");
            if registered_remote_id(&endpoint).is_none() {
                notes.push((
                    id,
                    "the default server is a registered remote whose id is not in the form \
                     `fmem remote add` writes (lowercase host, port and path), so it cannot be \
                     addressed; re-add it with `fmem remote add`"
                        .to_owned(),
                ));
                return None;
            }
            endpoint
        }
        None => {
            let endpoint = format!("{ENROLLED_GATEWAY_SCHEME}{id}");
            if enrolled_gateway_id(&endpoint).is_none() {
                notes.push((
                    id,
                    "the default server in config/servers.toml is not a local system, a \
                     console enrollment or a remote registered with `fmem remote add`, so it \
                     is not queried"
                        .to_owned(),
                ));
                return None;
            }
            endpoint
        }
    };
    // A profile that already lists this server keeps its own entry (and its
    // connection choice); otherwise the registry default joins, connected.
    let listed_as = profile
        .servers
        .iter()
        .find(|server| server.id == id || server.endpoint == endpoint)
        .map(|server| server.id.clone());
    let joined_as = match listed_as {
        Some(existing) => existing,
        None => {
            profile.servers.push(MemoryServer {
                id: id.clone(),
                name: registry
                    .names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| id.clone()),
                endpoint: endpoint.clone(),
                connected: true,
                trust: TrustLevel::Standard,
            });
            id
        }
    };
    if profile.default_server_id.is_none() {
        profile.default_server_id = Some(joined_as);
    }
    default.tenant.clone().map(|tenant| (endpoint, tenant))
}

fn default_request_failure(server_id: &str, message: &str) -> String {
    format!(
        "default memory server `{server_id}` request failed: {message}. Check its connection, reconnect it with the `memory` tool, then retry."
    )
}

fn memory_tool_schema() -> Value {
    json!({
        "name": "memory",
        "description": "List and manage this harness's explicitly connected Ferrosa Memory sources.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {"type":"string", "enum":["list","add","connect","disconnect","set_default","set_trust"]},
                "server_id": {"type":"string"},
                "name": {"type":"string"},
                "endpoint": {"type":"string", "description":"Memory MCP endpoint: local stdio, loopback HTTP(S), an authorized ferrosa-webrtc:// device endpoint, or ferrosa-gateway://<enrollment-id> for an enrolled console's memory gateway (see `fmem list`)."},
                "trust": {"type":"string", "enum":["trusted","standard","limited"]}
            },
            "required": ["action"]
        }
    })
}

fn hybrid_search_tool_schema() -> Value {
    json!({
        "name": "hybrid_search",
        "description": "Search the default memory server and every connected memory server. Results include the source server and any per-server failures.",
        "annotations": {"readOnlyHint": true},
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {"type": "string", "minLength": 1, "maxLength": MAX_QUERY_BYTES},
                "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIMIT}
            },
            "required": ["query"],
            "additionalProperties": false
        }
    })
}

fn add_server_selector(tool: &mut Value, connected_ids: &[String]) {
    let Some(schema) = tool.get_mut("inputSchema").and_then(Value::as_object_mut) else {
        return;
    };
    let properties = schema.entry("properties").or_insert_with(|| json!({}));
    let Some(properties) = properties.as_object_mut() else {
        return;
    };
    properties.insert(
        "memory_server_id".to_owned(),
        json!({
            "type":"string",
            "enum":connected_ids,
            "description":"Optional explicitly connected Ferrosa Memory server for this operation. Each server authorizes the harness independently."
        }),
    );
}

fn strip_memory_server_selector(arguments: &mut Value) -> Option<String> {
    arguments
        .as_object_mut()
        .and_then(|arguments| arguments.remove("memory_server_id"))
        .and_then(|value| value.as_str().map(str::to_owned))
}

fn selected_server<'a>(
    profile: &'a MemoryProfile,
    server_id: Option<&str>,
) -> Result<&'a MemoryServer, (i32, String)> {
    let Some(server_id) = server_id else {
        return default_server(profile);
    };
    let server = profile
        .servers
        .iter()
        .find(|server| server.id == server_id)
        .ok_or_else(|| {
            (
                -32602,
                format!("memory server `{server_id}` is not available to this harness"),
            )
        })?;
    if !server.connected {
        return Err((
            -32602,
            format!(
                "memory server `{server_id}` is disconnected; connect it before sending operations"
            ),
        ));
    }
    profile.retrieval_targets().map_err(profile_error)?;
    Ok(server)
}

fn default_server(profile: &MemoryProfile) -> Result<&MemoryServer, (i32, String)> {
    let targets = profile.retrieval_targets().map_err(profile_error)?;
    let default_id = profile
        .default_server_id
        .as_deref()
        .ok_or_else(|| (-32000, "no default memory server is configured".to_owned()))?;
    if targets.first().copied() != Some(default_id) {
        return Err((
            -32000,
            "default memory server is not a valid local retrieval target".to_owned(),
        ));
    }
    profile
        .servers
        .iter()
        .find(|server| server.id == default_id && server.connected)
        .ok_or_else(|| {
            (
                -32000,
                format!("default memory server `{default_id}` is not connected"),
            )
        })
}

fn required_id(arguments: &Value) -> Result<String, (i32, String)> {
    required_string(arguments, "server_id")
}

fn required_string(arguments: &Value, key: &str) -> Result<String, (i32, String)> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| (-32602, format!("{key} is required")))
}

fn profile_error(error: impl std::fmt::Display) -> (i32, String) {
    (-32602, error.to_string())
}

async fn search_server(
    client: &Client,
    server: &MemoryServer,
    query: &str,
    limit: usize,
    route: &Route,
) -> Result<Vec<MemorySearchCandidate>, String> {
    let result = remote_call(
        client,
        server,
        "tools/call",
        search_request(query, limit),
        route,
    )
    .await
    .map_err(|(_, message)| message)?;
    parse_candidates(&result)
}

/// What each source is asked. `search` is the memory server's semantic
/// search; `find` is entity retrieval, which returns nothing for a fact
/// ingested moments earlier, so fanning out over `find` hid every source's
/// recent memory behind an empty, successful result.
fn search_request(query: &str, limit: usize) -> Value {
    json!({"name": "search", "arguments": {"query": query, "limit": limit}})
}

/// The hits in a source's reply. A reply this cannot read is an error of that
/// source, never an empty result: an empty list here reads to the harness as
/// "nothing remembered", which is indistinguishable from a broken source.
fn parse_candidates(result: &Value) -> Result<Vec<MemorySearchCandidate>, String> {
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return Err(format!(
            "the source reported an error: {}",
            clip_reply(result)
        ));
    }
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|item| item.get("type").and_then(Value::as_str) == Some("text"))
        .and_then(|item| item.get("text").and_then(Value::as_str));
    let parsed = text
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .or_else(|| result.get("structuredContent").cloned());
    let Some(parsed) = parsed else {
        return Err(format!(
            "the source's reply has no JSON search result: {}",
            clip_reply(result)
        ));
    };
    let search_result = parsed.get("result").unwrap_or(&parsed);
    let results = search_result
        .as_array()
        .or_else(|| search_result.get("results").and_then(Value::as_array));
    let Some(results) = results else {
        return Err(format!(
            "the source's search result has no results list: {}",
            clip_reply(result)
        ));
    };
    Ok(results
        .iter()
        .enumerate()
        .map(|(index, item)| MemorySearchCandidate {
            id: item
                .get("id")
                .or_else(|| item.get("entity_id"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("result-{index}")),
            content: item
                .get("content")
                .or_else(|| item.get("text"))
                .or_else(|| item.get("description"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| item.to_string()),
            score: item
                .get("score")
                .or_else(|| item.get("relevance"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0) as f32,
        })
        .collect())
}

/// The first 200 characters of a reply, for an error message.
fn clip_reply(result: &Value) -> String {
    result.to_string().chars().take(200).collect()
}

async fn remote_call(
    client: &Client,
    server: &MemoryServer,
    method: &str,
    params: Value,
    route: &Route,
) -> Result<Value, (i32, String)> {
    if server.endpoint == LOCAL_STDIO_ENDPOINT {
        return local_stdio_call(server, method, params).await;
    }

    if let Some(target_device_id) = webrtc_target_device_id(&server.endpoint) {
        let socket_path = route.app_bridge_socket.as_deref().ok_or_else(|| {
            (
                -32000,
                format!(
                    "{}: WebRTC profile requires FERROSA_MEMORY_APP_BRIDGE_SOCKET",
                    server.id
                ),
            )
        })?;
        return webrtc_bridge_call(
            socket_path,
            &route.harness_id,
            &target_device_id,
            method,
            params,
        )
        .await
        .map_err(|message| (-32000, format!("{}: {message}", server.id)));
    }

    if let Some(enrollment) = enrolled_gateway_id(&server.endpoint) {
        return gateway_call(client, server, enrollment, method, params, route)
            .await
            .map_err(|message| (-32000, message));
    }

    if let Some(remote) = registered_remote_id(&server.endpoint) {
        return registered_remote_call(client, server, remote, method, params, route)
            .await
            .map_err(|message| (-32000, message));
    }

    let id = Uuid::now_v7().to_string();
    let mut request = client
        .post(&server.endpoint)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .header("MCP-Protocol-Version", "2025-03-26")
        .json(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
    if let Some((user, password)) = server_credentials(&server.id)? {
        request = request.basic_auth(user, Some(password));
    }
    let response = request
        .send()
        .await
        .map_err(|error| (-32000, format!("{}: {error}", server.id)))?;
    let status = response.status();
    let body = read_bounded(response, &server.id)
        .await
        .map_err(|message| (-32000, message))?;
    if !status.is_success() {
        let detail = String::from_utf8_lossy(&body);
        return Err((
            -32000,
            format!(
                "{} returned HTTP {status}: {}",
                server.id,
                detail.chars().take(256).collect::<String>()
            ),
        ));
    }
    rpc_result(&body, &server.id).map_err(|message| (-32000, message))
}

/// One MCP call to an enrolled console's gateway, device-signed.
///
/// The enrollment is resolved from its record on every call, so a gateway
/// changed with `fmem set gateway` or a key regenerated since is seen at once,
/// and an enrollment removed since fails here as this source.
async fn gateway_call(
    client: &Client,
    server: &MemoryServer,
    enrollment: &str,
    method: &str,
    params: Value,
    route: &Route,
) -> Result<Value, String> {
    let gateway = fmem_cli::gateway_mcp::resolve(&route.root, enrollment)
        .map_err(|error| error.to_string())?;
    let tenant = route.tenant_for(&server.endpoint)?;
    let id = Uuid::now_v7().to_string();
    let body =
        serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .map_err(|error| format!("{}: encoding the request: {error}", server.id))?;
    let response = gateway
        .request(client, body, tenant)
        .map_err(|error| error.to_string())?
        .header("MCP-Protocol-Version", "2025-03-26")
        .send()
        .await
        .map_err(|error| gateway.send_error(&error).to_string())?;
    let status = response.status();
    let body = read_bounded(response, &server.id).await?;
    if !status.is_success() {
        return Err(gateway.refusal(status.as_u16(), &body).to_string());
    }
    rpc_result(&body, &server.id)
}

/// Read a remote's credential, refusing a file that is missing, another
/// user's, readable by others, or malformed, without quoting it. The path rule
/// and the checks are `fmem_cli::remote_credential`'s, so `fmem remote
/// credential` writes exactly the file this reads. It never appears in a command line,
/// an environment variable, a log line or an error.
fn read_remote_credential(
    root: &std::path::Path,
    remote_id: &str,
) -> Result<(fmem_cli::remote_credential::RemoteCredential, PathBuf), String> {
    fmem_cli::remote_credential::read(root, remote_id)
}

/// The URL `fmem remote add` recorded for `remote_id`.
fn registered_remote_url(root: &std::path::Path, remote_id: &str) -> Result<String, String> {
    let registry = fmem_cli::servers::load(root).map_err(|error| {
        let path = fmem_cli::servers::registry_path(root);
        format!("reading {}: {error:#}", path.display())
    })?;
    registry
        .remotes
        .into_iter()
        .find(|remote| remote.id == remote_id)
        .map(|remote| remote.url)
        .ok_or_else(|| {
            format!(
                "remote memory `{remote_id}` is not registered on this host; register it with \
                 `fmem remote add <url>`"
            )
        })
}

/// One MCP call to a registered HTTP remote, with its credential.
///
/// The URL and credential are resolved on every call, so `fmem remote add`
/// or an edited credential file is seen at once. Unreachable and refused are
/// each one named error for this source; nothing falls back to another
/// server, and nothing is retried here.
async fn registered_remote_call(
    client: &Client,
    server: &MemoryServer,
    remote_id: &str,
    method: &str,
    params: Value,
    route: &Route,
) -> Result<Value, String> {
    let url = registered_remote_url(&route.root, remote_id)?;
    let (credential, path) = read_remote_credential(&route.root, remote_id)?;
    let id = Uuid::now_v7().to_string();
    let response = client
        .post(&url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .header("MCP-Protocol-Version", "2025-03-26")
        .basic_auth(&credential.username, Some(&credential.password))
        .json(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
        .send()
        .await
        .map_err(|error| format!("remote memory `{remote_id}` at {url} is unreachable: {error}"))?;
    let status = response.status();
    if matches!(status.as_u16(), 401 | 403) {
        return Err(format!(
            "remote memory `{remote_id}` at {url} refused the credential in {} (HTTP {status}); \
             check its username and password",
            path.display()
        ));
    }
    let body = read_bounded(response, &server.id).await?;
    if !status.is_success() {
        let detail = String::from_utf8_lossy(&body);
        return Err(format!(
            "remote memory `{remote_id}` at {url} returned HTTP {status}: {}",
            detail.chars().take(256).collect::<String>()
        ));
    }
    rpc_result(&body, &server.id)
}

/// Read a response body, refusing one larger than [`MAX_REMOTE_RESPONSE_BYTES`].
async fn read_bounded(response: reqwest::Response, server_id: &str) -> Result<Vec<u8>, String> {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| format!("{server_id}: {error}"))?;
        if body.len().saturating_add(chunk.len()) > MAX_REMOTE_RESPONSE_BYTES {
            return Err(format!("{server_id}: MCP response exceeded the size limit"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The `result` of a JSON-RPC answer, or its `error` as this source's failure.
fn rpc_result(body: &[u8], server_id: &str) -> Result<Value, String> {
    let value = parse_http_json(body).map_err(|error| format!("{server_id}: {error}"))?;
    if let Some(error) = value.get("error") {
        return Err(format!("{server_id} MCP error: {error}"));
    }
    value
        .get("result")
        .cloned()
        .ok_or_else(|| format!("{server_id}: MCP response has no result"))
}

fn webrtc_target_device_id(endpoint: &str) -> Option<String> {
    let raw = endpoint.strip_prefix("ferrosa-webrtc://")?;
    let device_id = Uuid::parse_str(raw).ok()?;
    (device_id.to_string() == raw).then(|| raw.to_owned())
}

#[cfg(unix)]
async fn webrtc_bridge_call(
    socket_path: &std::path::Path,
    harness_id: &str,
    target_device_id: &str,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    use tokio::net::UnixStream;

    let request_id = Uuid::now_v7().to_string();
    let envelope = json!({
        "version": 1,
        "harness_id": harness_id,
        "target_device_id": target_device_id,
        "request_id": request_id,
        "method": method,
        "params": params,
    });
    let mut encoded = serde_json::to_vec(&envelope).map_err(|error| error.to_string())?;
    if encoded.len() > MAX_APP_BRIDGE_REQUEST_BYTES {
        return Err("WebRTC bridge request exceeded the 48 KiB size limit".to_owned());
    }
    encoded.push(b'\n');

    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let stream = UnixStream::connect(socket_path)
            .await
            .map_err(|error| format!("cannot connect to the local app bridge: {error}"))?;
        let (read_half, mut write_half) = stream.into_split();
        write_half
            .write_all(&encoded)
            .await
            .map_err(|error| format!("cannot send request to the local app bridge: {error}"))?;
        write_half
            .shutdown()
            .await
            .map_err(|error| format!("cannot finish local app bridge request: {error}"))?;
        let mut reader = BufReader::new(read_half);
        let mut response_bytes = Vec::new();
        let read = (&mut reader)
            .take((MAX_REMOTE_RESPONSE_BYTES + 1) as u64)
            .read_until(b'\n', &mut response_bytes)
            .await
            .map_err(|error| format!("cannot read local app bridge response: {error}"))?;
        if read == 0 {
            return Err("local app bridge closed without a response".to_owned());
        }
        if response_bytes.len() > MAX_REMOTE_RESPONSE_BYTES {
            return Err("local app bridge response exceeded the size limit".to_owned());
        }
        let response: Value = serde_json::from_slice(&response_bytes)
            .map_err(|error| format!("invalid local app bridge response: {error}"))?;
        if response.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || response.get("id").and_then(Value::as_str) != Some(request_id.as_str())
        {
            return Err("local app bridge response did not match the request".to_owned());
        }
        if let Some(error) = response.get("error") {
            return Err(format!("remote MCP error: {error}"));
        }
        response
            .get("result")
            .cloned()
            .ok_or_else(|| "local app bridge MCP response has no result".to_owned())
    })
    .await
    .map_err(|_| "local app bridge request timed out".to_owned())?
}

#[cfg(not(unix))]
async fn webrtc_bridge_call(
    _socket_path: &std::path::Path,
    _harness_id: &str,
    _target_device_id: &str,
    _method: &str,
    _params: Value,
) -> Result<Value, String> {
    Err("local app bridge transport is unavailable on this platform".to_owned())
}

async fn local_stdio_call(
    server: &MemoryServer,
    method: &str,
    params: Value,
) -> Result<Value, (i32, String)> {
    let executable = std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.parent()
                .map(|parent| parent.join("ferrosa-memory-mcp"))
        })
        .filter(|path| path.is_file())
        .unwrap_or_else(|| "ferrosa-memory-mcp".into());
    let mut command = Command::new(executable);
    command
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // The child is the local memory backend for this in-process mux.
        // Prevent it from wrapping itself in another mux, or listing the
        // brokered tools this process already lists.
        .env("FERROSA_MEMORY_DISABLE_MUX", "1")
        .env(crate::brokered::DISABLE_ENV, "1");
    if let Some(config) = server_config(&server.id)? {
        command.env("FERROSA_MEMORY_CONFIG", config);
    }

    let mut child = command.spawn().map_err(|error| {
        (
            -32000,
            format!("{}: could not launch local memory MCP: {error}", server.id),
        )
    })?;
    let request_id = Uuid::now_v7().to_string();
    let request = json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": method,
        "params": params,
    });
    let mut encoded = serde_json::to_vec(&request).map_err(|error| {
        (
            -32603,
            format!("could not encode local MCP request: {error}"),
        )
    })?;
    encoded.push(b'\n');
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| (-32000, "local memory MCP stdin is unavailable".to_owned()))?;
    stdin.write_all(&encoded).await.map_err(|error| {
        (
            -32000,
            format!("{}: local MCP request write failed: {error}", server.id),
        )
    })?;
    drop(stdin);

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| (-32000, "local memory MCP stdout is unavailable".to_owned()))?;
    let mut reader = BufReader::new(stdout).take((MAX_REMOTE_RESPONSE_BYTES + 1) as u64);
    let mut line = Vec::new();
    let read = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let mut buffer = [0_u8; 8192];
        loop {
            let count = reader.read(&mut buffer).await?;
            if count == 0 {
                return Ok::<usize, std::io::Error>(line.len());
            }
            let end = buffer[..count]
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(count, |index| index + 1);
            line.extend_from_slice(&buffer[..end]);
            if end < count || buffer[end - 1] == b'\n' {
                return Ok(line.len());
            }
            if line.len() > MAX_REMOTE_RESPONSE_BYTES {
                return Ok(line.len());
            }
        }
    })
    .await
    .map_err(|_| {
        (
            -32000,
            format!("{}: local MCP request timed out", server.id),
        )
    })?
    .map_err(|error| {
        (
            -32000,
            format!("{}: local MCP response read failed: {error}", server.id),
        )
    })?;
    if read == 0 {
        return Err((
            -32000,
            format!("{}: local memory MCP exited without a response", server.id),
        ));
    }
    if line.len() > MAX_REMOTE_RESPONSE_BYTES {
        return Err((
            -32000,
            format!("{}: local MCP response exceeded the size limit", server.id),
        ));
    }
    let response: Value = serde_json::from_slice(&line).map_err(|error| {
        (
            -32000,
            format!("{}: invalid local MCP response: {error}", server.id),
        )
    })?;
    let _ = child.kill().await;
    if let Some(error) = response.get("error") {
        return Err((-32000, format!("{} MCP error: {error}", server.id)));
    }
    response.get("result").cloned().ok_or_else(|| {
        (
            -32000,
            format!("{}: local MCP response has no result", server.id),
        )
    })
}

fn server_config(server_id: &str) -> Result<Option<String>, (i32, String)> {
    let suffix = server_env_suffix(server_id)?;
    Ok(std::env::var(format!("FERROSA_MEMORY_SERVER_{suffix}_CONFIG")).ok())
}

fn server_env_suffix(server_id: &str) -> Result<String, (i32, String)> {
    let suffix = server_id.to_ascii_uppercase().replace('-', "_");
    if !suffix
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err((
            -32602,
            "server id cannot be used as a credential key".to_owned(),
        ));
    }
    Ok(suffix)
}

fn parse_http_json(body: &[u8]) -> Result<Value, String> {
    if let Ok(value) = serde_json::from_slice(body) {
        return Ok(value);
    }
    let text = std::str::from_utf8(body).map_err(|error| error.to_string())?;
    for line in text.lines() {
        if let Some(payload) = line.strip_prefix("data:")
            && let Ok(value) = serde_json::from_str(payload.trim())
        {
            return Ok(value);
        }
    }
    Err("response was neither JSON nor a JSON event stream".to_owned())
}

fn server_credentials(server_id: &str) -> Result<Option<(String, String)>, (i32, String)> {
    let suffix = server_env_suffix(server_id)?;
    let user = std::env::var(format!("FERROSA_MEMORY_SERVER_{suffix}_USER")).ok();
    let password = std::env::var(format!("FERROSA_MEMORY_SERVER_{suffix}_PASSWORD")).ok();
    match (user, password) {
        (None, None) => Ok(None),
        (Some(user), Some(password)) => Ok(Some((user, password))),
        _ => Err((
            -32000,
            format!("credentials for memory server `{server_id}` are incomplete"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_APP_BRIDGE_REQUEST_BYTES, Mux, add_server_selector, default_request_failure,
        hybrid_search_tool_schema, parse_candidates, remote_call, selected_server,
        strip_memory_server_selector, webrtc_bridge_call,
    };
    use ferrosa_memory_core::multi_memory::{MemoryProfile, MemoryServer, TrustLevel};
    use ferrosa_memory_core::multi_memory_store::MemoryProfileStore;
    use reqwest::Client;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    #[cfg(unix)]
    use tokio::net::UnixListener;
    use uuid::Uuid;

    #[test]
    fn parses_hybrid_search_from_the_mcp_structured_result_wrapper() {
        let response = serde_json::json!({
            "structuredContent": {
                "tool": "hybrid_search",
                "result": {
                    "results": [{"id":"entity-1", "content":"memory text", "score":0.75}]
                }
            }
        });

        let candidates = parse_candidates(&response).expect("valid structured result");

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].id, "entity-1");
        assert_eq!(candidates[0].content, "memory text");
        assert_eq!(candidates[0].score, 0.75);
    }

    #[test]
    fn parses_find_array_results_from_the_local_memory_mcp() {
        let result = serde_json::json!({
            "content": [{
                "type": "text",
                "text": "[{\"entity_id\":\"entity-1\",\"content\":\"redacted test memory\",\"relevance\":0.75}]"
            }]
        });
        let candidates = parse_candidates(&result).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].id, "entity-1");
        assert_eq!(candidates[0].content, "redacted test memory");
        assert_eq!(candidates[0].score, 0.75);
    }

    #[test]
    fn each_source_is_asked_for_semantic_search_bounded_by_limit() {
        let request = super::search_request("copper cabinets", 7);
        assert_eq!(request["name"], "search", "{request}");
        assert_eq!(request["arguments"]["query"], "copper cabinets");
        assert_eq!(request["arguments"]["limit"], 7);
    }

    #[test]
    fn an_empty_results_list_is_an_empty_result() {
        let result = json!({"content":[{"type":"text","text":"{\"results\":[]}"}]});
        assert!(parse_candidates(&result).unwrap().is_empty());
    }

    #[test]
    fn an_unreadable_reply_is_an_error_not_an_empty_result() {
        for (case, result) in [
            ("no content", json!({})),
            (
                "text that is not JSON",
                json!({"content":[{"type":"text","text":"server busy"}]}),
            ),
            (
                "JSON with no results",
                json!({"content":[{"type":"text","text":"{\"count\":3}"}]}),
            ),
            (
                "a tool error",
                json!({"isError":true,"content":[{"type":"text","text":"{\"results\":[]}"}]}),
            ),
        ] {
            let error = parse_candidates(&result).expect_err(case);
            assert!(error.contains("source"), "{case}: {error}");
        }
    }

    #[test]
    fn failed_default_memory_requests_tell_the_harness_to_reconnect() {
        let message = default_request_failure("primary", "connection refused");

        assert!(message.contains("primary"));
        assert!(message.contains("connection refused"));
        assert!(message.contains("reconnect"));
    }

    fn profile() -> MemoryProfile {
        MemoryProfile {
            harness_id: "codex".into(),
            default_server_id: Some("primary".into()),
            servers: vec![
                MemoryServer {
                    id: "primary".into(),
                    name: "Primary".into(),
                    endpoint: "http://127.0.0.1:9410/mcp".into(),
                    connected: true,
                    trust: TrustLevel::Standard,
                },
                MemoryServer {
                    id: "secondary".into(),
                    name: "Secondary".into(),
                    endpoint: "http://127.0.0.1:9420/mcp".into(),
                    connected: true,
                    trust: TrustLevel::Standard,
                },
                MemoryServer {
                    id: "offline".into(),
                    name: "Offline".into(),
                    endpoint: "http://127.0.0.1:9430/mcp".into(),
                    connected: false,
                    trust: TrustLevel::Standard,
                },
            ],
        }
    }

    #[test]
    fn full_operations_can_select_an_explicitly_connected_server() {
        let profile = profile();
        let selected =
            selected_server(&profile, Some("secondary")).expect("connected server can be selected");

        assert_eq!(selected.id, "secondary");
    }

    #[test]
    fn full_operations_reject_unknown_or_disconnected_servers() {
        assert!(selected_server(&profile(), Some("offline")).is_err());
        assert!(selected_server(&profile(), Some("other-account")).is_err());
    }

    #[test]
    fn mux_server_selector_is_removed_before_forwarding_to_memory_tool() {
        let mut arguments = serde_json::json!({
            "query":"hello",
            "memory_server_id":"secondary"
        });

        assert_eq!(
            strip_memory_server_selector(&mut arguments),
            Some("secondary".into())
        );
        assert_eq!(arguments, serde_json::json!({"query":"hello"}));
    }

    #[test]
    fn tool_schema_exposes_only_connected_server_choices() {
        let mut tool = serde_json::json!({
            "name":"ingest",
            "inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}
        });
        add_server_selector(&mut tool, &["primary".into(), "secondary".into()]);

        assert_eq!(
            tool["inputSchema"]["properties"]["memory_server_id"]["enum"],
            serde_json::json!(["primary", "secondary"])
        );
        assert_eq!(hybrid_search_tool_schema()["name"], "hybrid_search");
    }

    async fn one_request_mcp_server(
        server_id: &'static str,
    ) -> (String, tokio::task::JoinHandle<()>) {
        one_request_mcp_server_answering(server_id, None).await
    }

    /// A primary that answers a fan-out search as the memory server's
    /// `search` does: a text item holding `{"results": []}`.
    async fn one_request_search_server(
        server_id: &'static str,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let empty = json!({"content":[{"type":"text","text":"{\"results\":[]}"}]});
        one_request_mcp_server_answering(server_id, Some(empty)).await
    }

    /// One request, answered with `result`, or by echoing the server id and
    /// method when `result` is None.
    async fn one_request_mcp_server_answering(
        server_id: &'static str,
        result: Option<Value>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let body_start = loop {
                let count = stream.read(&mut buffer).await.unwrap();
                assert!(count > 0, "client closed before sending a request");
                request.extend_from_slice(&buffer[..count]);
                if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let header = String::from_utf8_lossy(&request[..body_start]);
            let content_length = header
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")
                        .map(str::to_owned)
                })
                .unwrap()
                .parse::<usize>()
                .unwrap();
            while request.len() < body_start + content_length {
                let count = stream.read(&mut buffer).await.unwrap();
                assert!(count > 0, "client closed before completing a request");
                request.extend_from_slice(&buffer[..count]);
            }
            let body: Value =
                serde_json::from_slice(&request[body_start..body_start + content_length]).unwrap();
            let result =
                result.unwrap_or_else(|| json!({"server_id":server_id,"method":body["method"]}));
            let response = serde_json::to_vec(&json!({
                "jsonrpc":"2.0",
                "id":body["id"],
                "result":result
            }))
            .unwrap();
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len()
            );
            stream.write_all(headers.as_bytes()).await.unwrap();
            stream.write_all(&response).await.unwrap();
        });
        (endpoint, task)
    }

    #[tokio::test]
    async fn full_tool_calls_reach_default_and_explicitly_selected_local_servers() {
        let (primary_endpoint, primary_task) = one_request_mcp_server("primary").await;
        let (secondary_endpoint, secondary_task) = one_request_mcp_server("secondary").await;
        let profile = MemoryProfile {
            harness_id: "codex".into(),
            default_server_id: Some("primary".into()),
            servers: vec![
                MemoryServer {
                    id: "primary".into(),
                    name: "Primary".into(),
                    endpoint: primary_endpoint,
                    connected: true,
                    trust: TrustLevel::Standard,
                },
                MemoryServer {
                    id: "secondary".into(),
                    name: "Secondary".into(),
                    endpoint: secondary_endpoint,
                    connected: true,
                    trust: TrustLevel::Standard,
                },
            ],
        };
        let directory = std::env::temp_dir().join(format!("ferrosa-mux-test-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&directory).unwrap();
        let store = MemoryProfileStore::new(&directory);
        store.save(&profile).unwrap();
        // An empty Ferrosa home: no registry, so the saved profile is used as is.
        let home = tempfile::tempdir().unwrap();
        let mux = Mux {
            harness_id: "codex".into(),
            profiles: store,
            http: Client::new(),
            app_bridge_socket: None,
            root: home.path().to_path_buf(),
            health: std::sync::Arc::default(),
        };

        let default = mux
            .call_tool(json!({
                "name":"ingest",
                "arguments":{"text":"default write"}
            }))
            .await
            .unwrap();
        let selected = mux
            .call_tool(json!({
                "name":"ingest",
                "arguments":{"text":"secondary write","memory_server_id":"secondary"}
            }))
            .await
            .unwrap();

        assert_eq!(default["server_id"], "primary");
        assert_eq!(selected["server_id"], "secondary");
        assert_eq!(selected["method"], "tools/call");
        primary_task.await.unwrap();
        secondary_task.await.unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn webrtc_target_forwards_a_bounded_device_bound_request_to_the_local_app() {
        let device_id = Uuid::from_u128(0x5678).to_string();
        // Unix domain socket paths have a small platform-specific limit.
        let socket_path = std::env::temp_dir().join(format!("fmb-{}.sock", Uuid::now_v7()));
        let listener = UnixListener::bind(&socket_path).unwrap();
        let expected_target = device_id.clone();
        let expected_target_in_server = expected_target.clone();
        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut reader = tokio::io::BufReader::new(reader);
            let mut encoded = Vec::new();
            reader.read_until(b'\n', &mut encoded).await.unwrap();
            let request: Value = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(request["harness_id"], "codex");
            assert_eq!(request["target_device_id"], expected_target_in_server);
            assert_eq!(request["method"], "tools/call");
            assert_eq!(request["params"]["name"], "entity_create");
            let response = json!({
                "jsonrpc":"2.0",
                "id":request["request_id"],
                "result":{"target_device_id":request["target_device_id"]}
            });
            writer
                .write_all(&serde_json::to_vec(&response).unwrap())
                .await
                .unwrap();
            writer.write_all(b"\n").await.unwrap();
        });
        let server = MemoryServer {
            id: "account-memory-1".into(),
            name: "Remote memory".into(),
            endpoint: format!("ferrosa-webrtc://{device_id}"),
            connected: true,
            trust: TrustLevel::Standard,
        };

        let route = super::Route {
            harness_id: "codex".into(),
            app_bridge_socket: Some(socket_path.clone()),
            root: std::env::temp_dir(),
            tenant: None,
        };
        let result = remote_call(
            &Client::new(),
            &server,
            "tools/call",
            json!({"name":"entity_create","arguments":{"name":"example"}}),
            &route,
        )
        .await
        .unwrap();

        assert_eq!(result["target_device_id"], expected_target);
        server_task.await.unwrap();
        std::fs::remove_file(socket_path).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn webrtc_bridge_rejects_a_response_for_another_request() {
        let socket_path = std::env::temp_dir().join(format!("fmb-{}.sock", Uuid::now_v7()));
        let listener = UnixListener::bind(&socket_path).unwrap();
        let server_task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            stream.read_to_end(&mut request).await.unwrap();
            stream
                .write_all(br#"{"jsonrpc":"2.0","id":"not-the-request","result":{}}"#)
                .await
                .unwrap();
            stream.write_all(b"\n").await.unwrap();
        });

        let error = webrtc_bridge_call(
            &socket_path,
            "codex",
            &Uuid::from_u128(0x5678).to_string(),
            "tools/list",
            json!({}),
        )
        .await
        .unwrap_err();

        assert!(error.contains("did not match the request"));
        server_task.await.unwrap();
        std::fs::remove_file(socket_path).unwrap();
    }

    // ---- Enrolled gateways as fan-out sources (t_628ba07f) -------------------
    //
    // Test list:
    // - the registry's default enrollment joins the fan-out as a source,
    //   device-signed (verified by a fake gateway), with Fmem-Tenant, and its
    //   hits are labelled with its server id;
    // - with no saved profile, the registry default IS the default target;
    // - a refusing (503 engine_principal_unresolved) or unreachable gateway is
    //   a per-source failure in the merged answer, never a dropped source, and
    //   the other sources still answer;
    // - a profile entry naming an enrollment this host does not have fails as
    //   that source; `memory add` refuses it up front;
    // - an HTTP remote as registry default is reported, not queried;
    // - failures are logged on edges: started failing, recovered.

    struct GatewayHit {
        path: String,
        tenant: Option<String>,
        user_agent: Option<String>,
        verified: Result<(), String>,
    }

    type GatewayLog = std::sync::Arc<std::sync::Mutex<Vec<GatewayHit>>>;

    /// A gateway that verifies the v1 device signature like the real one and
    /// answers 401 when it does not verify, else `status` with `result` as the
    /// JSON-RPC result (or `{"error": code}` when `status` is not 200).
    async fn fake_gateway(
        key: std::path::PathBuf,
        status: u16,
        answer: Value,
    ) -> (String, GatewayLog) {
        let public = ferrosa_memory_p2p::peer_cli::load_identity(&key)
            .unwrap()
            .public_identity();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let log: GatewayLog = std::sync::Arc::default();
        let record = log.clone();
        tokio::spawn(async move {
            for _ in 0..32 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (method, path, headers, body) = read_request(&mut stream).await;
                let header = |name: &str| {
                    headers
                        .iter()
                        .find(|(k, _)| k == name)
                        .map(|(_, v)| v.clone())
                };
                let signed = ferrosa_memory_p2p::device_request::SignedHeaders {
                    fingerprint: header("x-device-fingerprint").unwrap_or_default(),
                    timestamp: header("x-device-timestamp").unwrap_or_default(),
                    nonce: header("x-device-nonce").unwrap_or_default(),
                    signature: header("x-device-signature").unwrap_or_default(),
                };
                let now = chrono::Utc::now().timestamp();
                let verified = ferrosa_memory_p2p::device_request::verify_request(
                    &public, &method, &path, &body, &signed, now,
                )
                .map_err(|e| e.to_string());
                let (code, reply) = match (&verified, status) {
                    (Err(_), _) => (401, json!({"error":"device_authentication_failed"})),
                    (Ok(()), 200) => {
                        let request: Value = serde_json::from_slice(&body).unwrap();
                        (
                            200,
                            json!({"jsonrpc":"2.0","id":request["id"],"result":answer.clone()}),
                        )
                    }
                    (Ok(()), other) => (other, answer.clone()),
                };
                record.lock().unwrap().push(GatewayHit {
                    path,
                    tenant: header("fmem-tenant"),
                    user_agent: header("user-agent"),
                    verified,
                });
                let reply = serde_json::to_vec(&reply).unwrap();
                let head = format!(
                    "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                );
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.write_all(&reply).await.unwrap();
            }
        });
        (origin, log)
    }

    async fn read_request(
        stream: &mut tokio::net::TcpStream,
    ) -> (String, String, Vec<(String, String)>, Vec<u8>) {
        let mut raw = Vec::new();
        let mut buffer = [0_u8; 4096];
        let head_end = loop {
            let count = stream.read(&mut buffer).await.unwrap();
            assert!(count > 0, "client closed before sending a request");
            raw.extend_from_slice(&buffer[..count]);
            if let Some(index) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
        let mut lines = head.lines();
        let mut first = lines.next().unwrap().split_whitespace();
        let method = first.next().unwrap().to_owned();
        let path = first.next().unwrap().to_owned();
        let headers: Vec<(String, String)> = lines
            .filter_map(|l| {
                let (k, v) = l.split_once(':')?;
                Some((k.trim().to_ascii_lowercase(), v.trim().to_owned()))
            })
            .collect();
        let length = headers
            .iter()
            .find(|(k, _)| k == "content-length")
            .map(|(_, v)| v.parse::<usize>().unwrap())
            .unwrap_or(0);
        while raw.len() < head_end + length {
            let count = stream.read(&mut buffer).await.unwrap();
            assert!(count > 0, "client closed mid-body");
            raw.extend_from_slice(&buffer[..count]);
        }
        (
            method,
            path,
            headers,
            raw[head_end..head_end + length].to_vec(),
        )
    }

    const TENANT: &str = "5f0c6a1e-8a51-4c1b-9d0e-2f6f7f1d2a3b";
    const ENROLLMENT: &str = "console.ent.example@43971";

    /// A Ferrosa root with system 43971, its key, and an enrollment with
    /// `console.ent.example` whose gateway is `gateway`.
    fn ferrosa_root(gateway: Option<&str>) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let devices = config.join("devices");
        std::fs::create_dir_all(&devices).unwrap();
        std::fs::write(
            config.join("memory-43971.toml"),
            "[server]\ntransport = \"http\"\nhttp_port = 43971\n",
        )
        .unwrap();
        let identity = ferrosa_memory_p2p::peer_cli::keygen(&devices.join("43971.json")).unwrap();
        let mut record = json!({
            "contract": "ferrosa-memory.enrollment.v1",
            "system_port": 43971,
            "device_id": Uuid::from_u128(7).to_string(),
            "fingerprint": identity.public_identity().public_key_fingerprint.0,
            "kind": "memory",
            "label": "studio:43971",
            "email": null,
            "console_url": "https://console.ent.example",
        });
        if let Some(gateway) = gateway {
            record["gateway_url"] = json!(gateway);
            record["gateway_source"] = json!("console");
        }
        std::fs::write(
            devices.join("43971.enrollment.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        root
    }

    fn set_registry_default(root: &std::path::Path, server: &str, tenant: Option<&str>) {
        let tenant = tenant
            .map(|t| format!("tenant = \"{t}\"\n"))
            .unwrap_or_default();
        std::fs::write(
            root.join("config").join("servers.toml"),
            format!("schema_version = 2\n\n[default]\nserver = \"{server}\"\n{tenant}"),
        )
        .unwrap();
    }

    fn key_of(root: &std::path::Path) -> std::path::PathBuf {
        root.join("config").join("devices").join("43971.json")
    }

    fn mux_over(
        root: &std::path::Path,
        profile: Option<MemoryProfile>,
    ) -> (Mux, tempfile::TempDir) {
        let profiles = tempfile::tempdir().unwrap();
        let store = MemoryProfileStore::new(profiles.path());
        if let Some(profile) = profile {
            store.save(&profile).unwrap();
        }
        let mux = Mux {
            harness_id: "codex".into(),
            profiles: store,
            http: super::mux_http_client().unwrap(),
            app_bridge_socket: None,
            root: root.to_path_buf(),
            health: std::sync::Arc::default(),
        };
        (mux, profiles)
    }

    fn local_profile(endpoint: String) -> MemoryProfile {
        MemoryProfile {
            harness_id: "codex".into(),
            default_server_id: Some("primary".into()),
            servers: vec![MemoryServer {
                id: "primary".into(),
                name: "Primary".into(),
                endpoint,
                connected: true,
                trust: TrustLevel::Standard,
            }],
        }
    }

    fn find_answer(id: &str) -> Value {
        json!({"content":[{"type":"text","text":
            serde_json::to_string(&json!([{"entity_id":id,"content":"remote memory","relevance":0.9}])).unwrap()}]})
    }

    async fn search(mux: &Mux) -> Value {
        let result = mux
            .call_tool(json!({"name":"hybrid_search","arguments":{"query":"backpressure"}}))
            .await
            .unwrap();
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn enrolled_gateway_default_joins_hybrid_search_signed_with_tenant() {
        let root = ferrosa_root(None);
        let (gateway, log) = fake_gateway(key_of(root.path()), 200, find_answer("remote-1")).await;
        record_gateway(root.path(), &gateway);
        set_registry_default(root.path(), ENROLLMENT, Some(TENANT));
        let (primary, primary_task) = one_request_search_server("primary").await;
        let (mux, _profiles) = mux_over(root.path(), Some(local_profile(primary)));

        let merged = search(&mux).await;

        assert_eq!(merged["failures"], json!([]), "{merged}");
        let hits = merged["results"].as_array().unwrap();
        let remote = hits
            .iter()
            .find(|hit| hit["id"] == "remote-1")
            .unwrap_or_else(|| panic!("no gateway hit in {merged}"));
        assert_eq!(remote["server_id"], ENROLLMENT);
        primary_task.await.unwrap();
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].verified, Ok(()), "the gateway refused our signature");
        assert_eq!(log[0].path, "/mcp");
        assert_eq!(log[0].tenant.as_deref(), Some(TENANT));
        assert!(
            log[0]
                .user_agent
                .as_deref()
                .is_some_and(|ua| ua.starts_with("ferrosa-memory-mcp/")),
            "{:?}",
            log[0].user_agent
        );
    }

    fn record_gateway(root: &std::path::Path, gateway: &str) {
        let path = root
            .join("config")
            .join("devices")
            .join("43971.enrollment.json");
        let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        record["gateway_url"] = json!(gateway);
        record["gateway_source"] = json!("console");
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    }

    #[tokio::test]
    async fn with_no_saved_profile_the_registry_default_is_the_target() {
        let root = ferrosa_root(None);
        let (gateway, log) =
            fake_gateway(key_of(root.path()), 200, json!({"answered":"gateway"})).await;
        record_gateway(root.path(), &gateway);
        set_registry_default(root.path(), ENROLLMENT, None);
        let (mux, _profiles) = mux_over(root.path(), None);

        let result = mux
            .call_tool(json!({"name":"ingest","arguments":{"text":"to the default"}}))
            .await
            .unwrap();

        assert_eq!(result["answered"], "gateway");
        let log = log.lock().unwrap();
        assert_eq!(log[0].verified, Ok(()));
        assert_eq!(log[0].tenant, None);
    }

    #[tokio::test]
    async fn engine_principal_unresolved_is_a_named_per_source_failure() {
        let root = ferrosa_root(None);
        let (gateway, _log) = fake_gateway(
            key_of(root.path()),
            503,
            json!({"error":"engine_principal_unresolved"}),
        )
        .await;
        record_gateway(root.path(), &gateway);
        set_registry_default(root.path(), ENROLLMENT, Some(TENANT));
        let (primary, primary_task) = one_request_search_server("primary").await;
        let (mux, _profiles) = mux_over(root.path(), Some(local_profile(primary)));

        let merged = search(&mux).await;

        let failures = merged["failures"].as_array().unwrap();
        assert_eq!(failures.len(), 1, "{merged}");
        assert_eq!(failures[0]["server_id"], ENROLLMENT);
        let message = failures[0]["error"].as_str().unwrap();
        assert!(message.contains("engine_principal_unresolved"), "{message}");
        assert!(message.contains("gateway-side"), "{message}");
        primary_task.await.unwrap();
    }

    #[tokio::test]
    async fn an_unreachable_gateway_is_a_per_source_failure() {
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", dead.local_addr().unwrap());
        drop(dead);
        let root = ferrosa_root(Some(&origin));
        set_registry_default(root.path(), ENROLLMENT, None);
        let (primary, primary_task) = one_request_search_server("primary").await;
        let (mux, _profiles) = mux_over(root.path(), Some(local_profile(primary)));

        let merged = search(&mux).await;

        let failures = merged["failures"].as_array().unwrap();
        assert_eq!(failures.len(), 1, "{merged}");
        assert_eq!(failures[0]["server_id"], ENROLLMENT);
        assert!(
            failures[0]["error"].as_str().unwrap().contains(&origin),
            "{merged}"
        );
        primary_task.await.unwrap();
    }

    #[tokio::test]
    async fn a_profile_entry_for_an_enrollment_this_host_lacks_fails_as_that_source() {
        let root = ferrosa_root(Some("https://gw.example"));
        let (primary, primary_task) = one_request_search_server("primary").await;
        let mut profile = local_profile(primary);
        profile.servers.push(MemoryServer {
            id: "elsewhere".into(),
            name: "Elsewhere".into(),
            endpoint: "ferrosa-gateway://console.other.example@43971".into(),
            connected: true,
            trust: TrustLevel::Standard,
        });
        let (mux, _profiles) = mux_over(root.path(), Some(profile));

        let merged = search(&mux).await;

        let failures = merged["failures"].as_array().unwrap();
        assert_eq!(failures.len(), 1, "{merged}");
        assert_eq!(failures[0]["server_id"], "elsewhere");
        assert!(
            failures[0]["error"]
                .as_str()
                .unwrap()
                .contains("not an enrollment on this host"),
            "{merged}"
        );
        primary_task.await.unwrap();
    }

    #[tokio::test]
    async fn adding_a_gateway_endpoint_that_is_not_enrolled_is_refused() {
        let root = ferrosa_root(Some("https://gw.example"));
        let (mux, _profiles) = mux_over(root.path(), None);
        let refused = mux
            .call_tool(json!({"name":"memory","arguments":{
                "action":"add","server_id":"x","name":"X",
                "endpoint":"ferrosa-gateway://console.other.example@43971"}}))
            .await
            .unwrap_err();
        assert!(
            refused.1.contains("not an enrollment on this host"),
            "{refused:?}"
        );

        let added = mux
            .call_tool(json!({"name":"memory","arguments":{
                "action":"add","server_id":"ent","name":"Enterprise",
                "endpoint":format!("ferrosa-gateway://{ENROLLMENT}")}}))
            .await;
        assert!(added.is_ok(), "{added:?}");
    }

    /// A registry default that is neither a local system, an enrollment nor
    /// a registered remote names nothing this host can reach: reported as
    /// that source's failure, never guessed at.
    #[tokio::test]
    async fn a_registry_default_naming_no_known_server_is_reported_not_queried() {
        let root = ferrosa_root(None);
        set_registry_default(root.path(), "remote:gpu.example", None);
        let (primary, primary_task) = one_request_search_server("primary").await;
        let (mux, _profiles) = mux_over(root.path(), Some(local_profile(primary)));

        let merged = search(&mux).await;

        let failures = merged["failures"].as_array().unwrap();
        assert_eq!(failures.len(), 1, "{merged}");
        assert_eq!(failures[0]["server_id"], "remote:gpu.example");
        assert!(
            failures[0]["error"]
                .as_str()
                .unwrap()
                .contains("fmem remote add"),
            "{merged}"
        );
        primary_task.await.unwrap();
    }

    // ---- a registered HTTP remote as the upstream (option C) ----------------

    const VM_USER: &str = "ben-mac";
    const VM_PASSWORD: &str = "pw-7f3a9c-never-print-me";

    #[derive(Debug, Clone, PartialEq)]
    struct MemoryHit {
        authorized: bool,
        method: String,
        tool: Option<String>,
    }

    type MemoryLog = std::sync::Arc<std::sync::Mutex<Vec<MemoryHit>>>;

    /// A stand-in for a VM-hosted memory server over plain HTTP: Basic auth
    /// against one user, 401 otherwise. Answers tools/list with one memory
    /// tool and echoes tools/call.
    async fn fake_memory_server() -> (String, MemoryLog) {
        use base64::Engine as _;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let expected = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{VM_USER}:{VM_PASSWORD}"))
        );
        let log: MemoryLog = std::sync::Arc::default();
        let record = log.clone();
        tokio::spawn(async move {
            for _ in 0..32 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (_, _, headers, body) = read_request(&mut stream).await;
                let authorized = headers
                    .iter()
                    .any(|(k, v)| k == "authorization" && *v == expected);
                let request: Value = serde_json::from_slice(&body).unwrap();
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                let tool = request["params"]["name"].as_str().map(str::to_owned);
                record.lock().unwrap().push(MemoryHit {
                    authorized,
                    method: method.clone(),
                    tool: tool.clone(),
                });
                let (code, reply) = if !authorized {
                    (401, json!({"error":"unauthorized"}))
                } else if method == "tools/list" {
                    let tools =
                        json!({"tools":[{"name":"ingest","inputSchema":{"type":"object"}}]});
                    (
                        200,
                        json!({"jsonrpc":"2.0","id":request["id"],"result":tools}),
                    )
                } else {
                    let answer = json!({"answered":"vm","tool":tool});
                    (
                        200,
                        json!({"jsonrpc":"2.0","id":request["id"],"result":answer}),
                    )
                };
                let reply = serde_json::to_vec(&reply).unwrap();
                let head = format!(
                    "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                );
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.write_all(&reply).await.unwrap();
            }
        });
        (url, log)
    }

    /// Register `url` with the id `fmem remote add` gives it and make it the
    /// default, as `fmem remote add` + `fmem set default` would.
    fn register_remote_default(root: &std::path::Path, url: &str) -> String {
        let parsed = reqwest::Url::parse(url).unwrap();
        let id = fmem_cli::servers::remote_id(&parsed);
        std::fs::write(
            root.join("config").join("servers.toml"),
            format!(
                "schema_version = 2\n\n[default]\nserver = \"{id}\"\n\n[[remotes]]\nid = \"{id}\"\nurl = \"{url}\"\n"
            ),
        )
        .unwrap();
        id
    }

    fn write_credential(
        root: &std::path::Path,
        id: &str,
        password: &str,
        mode: u32,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = fmem_cli::remote_credential::path(root, id);
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            &path,
            format!("username = \"{VM_USER}\"\npassword = \"{password}\"\n"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    /// Everything logged while the guard lives, for asserting what was NOT.
    fn capture_logs() -> (
        std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        tracing::subscriber::DefaultGuard,
    ) {
        #[derive(Clone)]
        struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buffer = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Sink(buffer.clone());
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || sink.clone())
            .finish();
        (buffer, tracing::subscriber::set_default(subscriber))
    }

    fn logged(buffer: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>) -> String {
        String::from_utf8_lossy(&buffer.lock().unwrap()).into_owned()
    }

    #[tokio::test]
    async fn a_registered_remote_default_receives_memory_calls_with_its_credential() {
        let (logs, _guard) = capture_logs();
        let root = ferrosa_root(None);
        let (url, log) = fake_memory_server().await;
        let id = register_remote_default(root.path(), &url);
        write_credential(root.path(), &id, VM_PASSWORD, 0o600);
        let (mux, _profiles) = mux_over(root.path(), None);

        let listed = mux.call("tools/list", json!({})).await.unwrap();
        let names: Vec<_> = listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(names, ["ingest", "memory", "hybrid_search"]);
        let answered = mux
            .call_tool(json!({"name":"ingest","arguments":{"text":"to the vm"}}))
            .await
            .unwrap();
        assert_eq!(answered, json!({"answered":"vm","tool":"ingest"}));

        let hits = log.lock().unwrap().clone();
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert!(hits.iter().all(|hit| hit.authorized), "{hits:?}");
        assert!(
            !logged(&logs).contains(VM_PASSWORD),
            "the password reached a log line"
        );
    }

    /// The local broker's tools are served here while memory goes to the VM.
    #[tokio::test]
    async fn a_brokered_tool_is_served_locally_while_memory_goes_to_the_remote() {
        use ferrosa_memory_broker::wire::ToolDescriptor;
        use std::os::unix::fs::PermissionsExt;
        let root = ferrosa_root(None);
        let (url, log) = fake_memory_server().await;
        let id = register_remote_default(root.path(), &url);
        write_credential(root.path(), &id, VM_PASSWORD, 0o600);
        let key = ed25519_dalek::SigningKey::from_bytes(&[11; 32]);
        let policy = ferrosa_memory_broker::socket::policy_path(root.path());
        std::fs::write(
            &policy,
            format!(
                "{}\n[callers]\nlocal = [\"observe\"]\n",
                ferrosa_memory_broker::identity::enrolment_stanza("listener", &key, &["observe"])
            ),
        )
        .unwrap();
        std::fs::set_permissions(&policy, std::fs::Permissions::from_mode(0o600)).unwrap();
        // The socket path must fit sun_path; the tempdir root can be long.
        let short = tempfile::Builder::new()
            .prefix("mx")
            .tempdir_in("/tmp")
            .unwrap();
        let providers = ferrosa_memory_broker::socket::providers_dir(short.path());
        let _serving = ferrosa_memory_broker::serve(
            &providers,
            ferrosa_memory_broker::ProviderSpec {
                id: "listener".into(),
                key,
                tools: vec![ToolDescriptor {
                    name: "status".into(),
                    description: "d".into(),
                    input_schema: json!({"type":"object"}),
                    grant: "observe".into(),
                    timeout_ms: None,
                }],
                handler: std::sync::Arc::new(|_, _, _| {
                    Box::pin(async { Ok(json!({"served":"locally"})) })
                }),
            },
        )
        .await
        .unwrap();
        let (mux, _profiles) = mux_over(root.path(), None);
        let mux = std::sync::Arc::new(mux);
        let broker = ferrosa_memory_broker::Broker::new(ferrosa_memory_broker::BrokerConfig {
            dir: providers,
            ..ferrosa_memory_broker::BrokerConfig::for_prefix(root.path())
        });
        let brokered = crate::brokered::Brokered::over(broker, None);
        let through = |method: &str, params: Value| {
            let mux = mux.clone();
            let method = method.to_owned();
            let brokered = &brokered;
            async move {
                brokered
                    .handle(&method, params, |m, p| async move { mux.call(&m, p).await })
                    .await
            }
        };

        let listed = through("tools/list", json!({})).await.unwrap();
        let names: Vec<_> = listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            names,
            ["ingest", "memory", "hybrid_search", "listener_status"]
        );
        let local = through("tools/call", json!({"name":"listener_status"}))
            .await
            .unwrap();
        assert_eq!(
            local["content"][0]["text"],
            json!("{\"served\":\"locally\"}")
        );
        let remote = through("tools/call", json!({"name":"ingest","arguments":{}}))
            .await
            .unwrap();
        assert_eq!(remote["answered"], "vm");

        let hits = log.lock().unwrap().clone();
        let tools: Vec<_> = hits.iter().filter_map(|hit| hit.tool.clone()).collect();
        assert_eq!(
            tools,
            ["ingest"],
            "only memory calls reach the VM: {hits:?}"
        );
    }

    #[tokio::test]
    async fn an_unreachable_remote_is_a_named_error_not_a_fallback() {
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", dead.local_addr().unwrap());
        drop(dead);
        let root = ferrosa_root(None);
        let id = register_remote_default(root.path(), &url);
        write_credential(root.path(), &id, VM_PASSWORD, 0o600);
        let (mux, _profiles) = mux_over(root.path(), None);

        let (_, message) = mux
            .call_tool(json!({"name":"ingest","arguments":{}}))
            .await
            .unwrap_err();

        assert!(message.contains("unreachable"), "{message}");
        assert!(message.contains(&url), "{message}");
        assert!(message.contains(&id), "{message}");
        assert!(!message.contains(VM_PASSWORD), "{message}");
    }

    #[tokio::test]
    async fn a_refused_credential_is_a_named_error() {
        let (logs, _guard) = capture_logs();
        let root = ferrosa_root(None);
        let (url, log) = fake_memory_server().await;
        let id = register_remote_default(root.path(), &url);
        let path = write_credential(root.path(), &id, "wrong-password-also-secret", 0o600);
        let (mux, _profiles) = mux_over(root.path(), None);

        let (_, message) = mux
            .call_tool(json!({"name":"ingest","arguments":{}}))
            .await
            .unwrap_err();

        assert!(message.contains("refused the credential"), "{message}");
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(message.contains("401"), "{message}");
        assert!(!message.contains("wrong-password-also-secret"), "{message}");
        // Positive control: the capture works, and the refusal IS logged (on
        // the source's failure edge), so the absence below means something.
        let logs = logged(&logs);
        assert!(
            logs.contains("refused the credential"),
            "nothing captured: {logs}"
        );
        assert!(!logs.contains("wrong-password-also-secret"), "{logs}");
        assert_eq!(log.lock().unwrap().len(), 1, "one attempt, no retry");
    }

    #[tokio::test]
    async fn a_missing_or_shared_credential_file_is_refused_before_any_request() {
        let root = ferrosa_root(None);
        let (url, log) = fake_memory_server().await;
        let id = register_remote_default(root.path(), &url);
        let (mux, _profiles) = mux_over(root.path(), None);
        let (_, missing) = mux
            .call_tool(json!({"name":"ingest","arguments":{}}))
            .await
            .unwrap_err();
        let path = fmem_cli::remote_credential::path(root.path(), &id);
        assert!(missing.contains(&path.display().to_string()), "{missing}");
        assert!(missing.contains("no credential"), "{missing}");

        write_credential(root.path(), &id, VM_PASSWORD, 0o644);
        let (_, shared) = mux
            .call_tool(json!({"name":"ingest","arguments":{}}))
            .await
            .unwrap_err();
        assert!(shared.contains("0600"), "{shared}");
        assert!(
            log.lock().unwrap().is_empty(),
            "no request without a usable credential"
        );
    }

    /// A credential file that does not parse is refused WITHOUT the parser's
    /// message: a TOML error quotes the offending line, which here would be
    /// the password.
    #[tokio::test]
    async fn a_malformed_credential_file_is_refused_without_quoting_it() {
        use std::os::unix::fs::PermissionsExt;
        let root = ferrosa_root(None);
        let (url, _log) = fake_memory_server().await;
        let id = register_remote_default(root.path(), &url);
        let path = write_credential(root.path(), &id, VM_PASSWORD, 0o600);
        std::fs::write(
            &path,
            format!("username = \"{VM_USER}\"\npassword = {VM_PASSWORD}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let (mux, _profiles) = mux_over(root.path(), None);
        let (_, message) = mux
            .call_tool(json!({"name":"ingest","arguments":{}}))
            .await
            .unwrap_err();
        assert!(message.contains("does not parse"), "{message}");
        assert!(!message.contains(VM_PASSWORD), "{message}");
    }

    #[test]
    fn a_credential_never_prints_its_password() {
        let credential = fmem_cli::remote_credential::RemoteCredential {
            username: VM_USER.into(),
            password: VM_PASSWORD.into(),
        };
        let shown = format!("{credential:?}");
        assert!(!shown.contains(VM_PASSWORD), "{shown}");
        assert!(shown.contains(VM_USER), "{shown}");
    }

    /// The `memory` tool can name a registered remote, but not one this host
    /// never registered: an agent cannot add an endpoint of its own choosing.
    #[tokio::test]
    async fn adding_an_unregistered_remote_endpoint_is_refused() {
        let root = ferrosa_root(None);
        let (url, _log) = fake_memory_server().await;
        let id = register_remote_default(root.path(), &url);
        let (mux, _profiles) = mux_over(root.path(), None);
        let refused = mux
            .call_tool(json!({"name":"memory","arguments":{
                "action":"add","server_id":"x","name":"X",
                "endpoint":"ferrosa-remote://remote:evil.example/mcp"}}))
            .await
            .unwrap_err();
        assert!(refused.1.contains("fmem remote add"), "{refused:?}");
        let added = mux
            .call_tool(json!({"name":"memory","arguments":{
                "action":"add","server_id":"vm","name":"VM",
                "endpoint":format!("ferrosa-remote://{id}")}}))
            .await;
        assert!(added.is_ok(), "{added:?}");
    }

    #[test]
    fn source_health_reports_edges_not_events() {
        use super::{Edge, SourceHealth};
        let health = SourceHealth::default();
        assert_eq!(health.record("g", Ok(())), Edge::Steady);
        assert_eq!(health.record("g", Err("refused")), Edge::StartedFailing);
        assert_eq!(health.record("g", Err("refused")), Edge::Steady);
        assert_eq!(health.record("other", Err("down")), Edge::StartedFailing);
        assert_eq!(health.record("g", Ok(())), Edge::Recovered);
        assert_eq!(health.record("g", Ok(())), Edge::Steady);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn webrtc_bridge_rejects_oversized_requests_before_connecting() {
        let error = webrtc_bridge_call(
            std::path::Path::new("/no-such-ferrosa-app-bridge.sock"),
            "codex",
            &Uuid::from_u128(0x5678).to_string(),
            "tools/call",
            json!({"payload":"x".repeat(MAX_APP_BRIDGE_REQUEST_BYTES)}),
        )
        .await
        .unwrap_err();

        assert!(error.contains("48 KiB size limit"));
    }
}
