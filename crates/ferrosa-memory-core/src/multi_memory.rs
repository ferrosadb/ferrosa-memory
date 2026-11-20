//! Per-harness memory server profiles for the local MCP mux.
//!
//! The default server is always queried and receives ordinary saves. Other
//! servers take part in retrieval only after an explicit connection. Trust is
//! result treatment metadata; it does not represent a server permission.
//!
//! Endpoints are same-machine (`stdio://`, loopback HTTP(S)), a WebRTC device
//! routed through the local app (`ferrosa-webrtc://<device-uuid>`), or an
//! enrolled console's memory gateway (`ferrosa-gateway://<enrollment-id>`),
//! which the mux resolves from the enrollment record and signs with this
//! system's device key, or an HTTP remote registered with `fmem remote add`
//! (`ferrosa-remote://<remote-id>`), whose URL and credential the mux reads
//! from this host's records. Any other URL is [`ProfileError::NonLocalEndpoint`].

use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum number of concurrently queried servers in one harness profile.
pub const MAX_CONNECTED_MEMORY_SERVERS: usize = 16;
const RRF_RANK_CONSTANT: f32 = 60.0;

/// How retrieved content from a server should be treated by the local mux.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustLevel {
    /// The user explicitly trusts this source's context.
    Trusted,
    /// Default treatment for a newly connected source.
    Standard,
    /// Content must pass the limited-source filter before ranking or emission.
    Limited,
}

/// One discovered Ferrosa Memory server in a harness profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryServer {
    /// Stable account-scoped identifier supplied by discovery.
    pub id: String,
    /// User-facing server name.
    pub name: String,
    /// MCP endpoint. Credentials must be resolved separately and must not be
    /// embedded in this value.
    pub endpoint: String,
    /// True only after the user explicitly connects this server.
    pub connected: bool,
    /// Per-source result handling preference.
    pub trust: TrustLevel,
}

/// The persisted connection and default-write choices for one harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryProfile {
    /// Stable local harness identity, such as `codex` or `claude`.
    pub harness_id: String,
    /// Server that receives ordinary memory saves and is also queried.
    pub default_server_id: Option<String>,
    /// Discovered servers and their explicit connection state.
    pub servers: Vec<MemoryServer>,
}

/// A profile cannot be routed safely when its default is unavailable or not
/// explicitly connected.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProfileError {
    /// Server ids must be unique so routing cannot silently target the wrong server.
    #[error("memory profile contains duplicate server id `{0}`")]
    DuplicateServerId(String),
    /// The requested operation named an undiscovered server.
    #[error("memory server `{0}` is not available to this profile")]
    UnknownServer(String),
    /// Bound remote fanout, resource use, and the amount of untrusted context.
    #[error("memory profile has more than {max} connected servers")]
    TooManyConnectedServers { max: usize },
    /// The default write server must be changed before disconnecting it.
    #[error("default memory server `{0}` cannot be disconnected")]
    CannotDisconnectDefault(String),
    /// Only same-machine endpoints, enrolled gateways and registered remotes
    /// are reachable by the local mux. Any other remote server must first be
    /// registered with `fmem remote add`, enrolled with its console, or
    /// presented through an authenticated local tunnel.
    #[error(
        "memory server `{0}` must use a same-machine proxy endpoint, an enrolled gateway \
         (ferrosa-gateway://<enrollment-id>) or a registered remote \
         (ferrosa-remote://<remote-id> from `fmem remote add`)"
    )]
    NonLocalEndpoint(String),
    /// The profile does not select a default write server.
    #[error("memory profile has no default write server")]
    MissingDefault,
    /// The default server id does not occur in the profile.
    #[error("default memory server `{0}` is not in the profile")]
    UnknownDefault(String),
    /// The default server exists, but the user has disconnected it.
    #[error("default memory server `{0}` is not connected")]
    DisconnectedDefault(String),
}

/// One candidate returned by a connected memory server before local ranking.
#[derive(Debug, Clone, PartialEq)]
pub struct MemorySearchCandidate {
    pub id: String,
    pub content: String,
    pub score: f32,
}

/// Candidate tagged with its origin and the profile's trust treatment.
#[derive(Debug, Clone, PartialEq)]
pub struct MemorySearchHit {
    pub id: String,
    pub content: String,
    pub score: f32,
    pub server_id: String,
    pub server_name: String,
    pub trust: TrustLevel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemorySearchFailure {
    pub server_id: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MemorySearchOutcome {
    pub hits: Vec<MemorySearchHit>,
    pub failures: Vec<MemorySearchFailure>,
}

/// Query every connected source concurrently, apply limited-source filtering,
/// and rank the combined candidates locally. Per-source errors remain visible
/// while successful sources still contribute context.
pub async fn fanout_search<F, Fut>(
    profile: &MemoryProfile,
    query: &str,
    limit: usize,
    search: F,
) -> Result<MemorySearchOutcome, ProfileError>
where
    F: Fn(MemoryServer, String, usize) -> Fut + Sync,
    Fut: std::future::Future<Output = Result<Vec<MemorySearchCandidate>, String>>,
{
    let targets = profile.retrieval_targets()?;
    let servers = targets
        .into_iter()
        .map(|id| {
            profile
                .servers
                .iter()
                .find(|server| server.id == id)
                .expect("retrieval_targets returns configured server ids")
                .clone()
        })
        .collect::<Vec<_>>();
    let responses = join_all(
        servers
            .iter()
            .cloned()
            .map(|server| search(server, query.to_owned(), limit)),
    )
    .await;

    let mut outcome = MemorySearchOutcome {
        hits: Vec::new(),
        failures: Vec::new(),
    };
    for (server, response) in servers.into_iter().zip(responses) {
        match response {
            Ok(mut candidates) => {
                candidates.retain(|candidate| candidate.score.is_finite());
                if server.trust == TrustLevel::Limited {
                    candidates.retain(|candidate| {
                        let safety = crate::remotes::safety::classify_safety(&candidate.content);
                        !safety.redacted && !safety.requires_human
                    });
                }
                candidates.sort_by(|left, right| {
                    right
                        .score
                        .total_cmp(&left.score)
                        .then_with(|| left.id.cmp(&right.id))
                });
                for (rank, candidate) in candidates.into_iter().take(limit).enumerate() {
                    outcome.hits.push(MemorySearchHit {
                        id: candidate.id,
                        content: candidate.content,
                        // Scores from separate indexes are not comparable. Reciprocal
                        // rank fusion keeps each source's ordering and combines ranks
                        // locally without trusting source-specific score scales.
                        score: 1.0 / (RRF_RANK_CONSTANT + rank as f32 + 1.0),
                        server_id: server.id.clone(),
                        server_name: server.name.clone(),
                        trust: server.trust,
                    });
                }
            }
            Err(message) => outcome.failures.push(MemorySearchFailure {
                server_id: server.id,
                message,
            }),
        }
    }

    outcome.hits.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left.server_id.cmp(&right.server_id))
            .then_with(|| left.id.cmp(&right.id))
    });
    outcome.hits.truncate(limit);
    Ok(outcome)
}

impl MemoryProfile {
    /// Explicitly connect a server already returned by account discovery.
    pub fn connect(&mut self, server_id: &str) -> Result<(), ProfileError> {
        let server = self
            .servers
            .iter_mut()
            .find(|server| server.id == server_id)
            .ok_or_else(|| ProfileError::UnknownServer(server_id.to_owned()))?;
        server.connected = true;
        Ok(())
    }

    /// Disconnect a retrieval source. The default must be changed first.
    pub fn disconnect(&mut self, server_id: &str) -> Result<(), ProfileError> {
        if self.default_server_id.as_deref() == Some(server_id) {
            return Err(ProfileError::CannotDisconnectDefault(server_id.to_owned()));
        }
        let server = self
            .servers
            .iter_mut()
            .find(|server| server.id == server_id)
            .ok_or_else(|| ProfileError::UnknownServer(server_id.to_owned()))?;
        server.connected = false;
        Ok(())
    }

    /// Select a connected server as the profile's default write target.
    pub fn set_default(&mut self, server_id: &str) -> Result<(), ProfileError> {
        let server = self
            .servers
            .iter()
            .find(|server| server.id == server_id)
            .ok_or_else(|| ProfileError::UnknownServer(server_id.to_owned()))?;
        if !server.connected {
            return Err(ProfileError::DisconnectedDefault(server_id.to_owned()));
        }
        self.default_server_id = Some(server_id.to_owned());
        Ok(())
    }

    /// Set how results from one connected or discovered source are treated.
    pub fn set_trust(&mut self, server_id: &str, trust: TrustLevel) -> Result<(), ProfileError> {
        let server = self
            .servers
            .iter_mut()
            .find(|server| server.id == server_id)
            .ok_or_else(|| ProfileError::UnknownServer(server_id.to_owned()))?;
        server.trust = trust;
        Ok(())
    }

    /// Return the default first, then only explicitly connected sources.
    ///
    /// The returned ids are stable and preserve profile order for remaining
    /// sources. Callers must still authorize every operation at each server.
    pub fn retrieval_targets(&self) -> Result<Vec<&str>, ProfileError> {
        let mut ids = std::collections::HashSet::with_capacity(self.servers.len());
        for server in &self.servers {
            if !ids.insert(server.id.as_str()) {
                return Err(ProfileError::DuplicateServerId(server.id.clone()));
            }
        }
        let connected_count = self
            .servers
            .iter()
            .filter(|server| server.connected)
            .count();
        if connected_count > MAX_CONNECTED_MEMORY_SERVERS {
            return Err(ProfileError::TooManyConnectedServers {
                max: MAX_CONNECTED_MEMORY_SERVERS,
            });
        }

        let default_id = self
            .default_server_id
            .as_deref()
            .ok_or(ProfileError::MissingDefault)?;
        let default = self
            .servers
            .iter()
            .find(|server| server.id == default_id)
            .ok_or_else(|| ProfileError::UnknownDefault(default_id.to_owned()))?;
        if !default.connected {
            return Err(ProfileError::DisconnectedDefault(default_id.to_owned()));
        }

        let mut targets = Vec::with_capacity(self.servers.len());
        targets.push(default_id);
        targets.extend(
            self.servers
                .iter()
                .filter(|server| server.connected && server.id != default_id)
                .map(|server| server.id.as_str()),
        );
        for server_id in &targets {
            let server = self
                .servers
                .iter()
                .find(|server| server.id == *server_id)
                .expect("retrieval target exists in profile");
            if !is_local_proxy_endpoint(&server.endpoint) {
                return Err(ProfileError::NonLocalEndpoint(server.id.clone()));
            }
        }
        Ok(targets)
    }
}

/// Scheme of an endpoint that names an enrolled console's memory gateway.
pub const ENROLLED_GATEWAY_SCHEME: &str = "ferrosa-gateway://";

/// The enrollment id an enrolled-gateway endpoint names, or `None` when the
/// endpoint is not exactly `ferrosa-gateway://<console-host>[:port]@<system-port>`.
///
/// The endpoint carries an enrollment id and never a URL. The gateway URL is
/// read from that enrollment's record when the call is made, so a profile can
/// only reach a gateway this machine was actually enrolled with; anything that
/// could smuggle a host (a scheme, a path, a query, a credential) is refused
/// here and the endpoint falls through to [`ProfileError::NonLocalEndpoint`].
#[must_use]
pub fn enrolled_gateway_id(endpoint: &str) -> Option<&str> {
    let id = endpoint.strip_prefix(ENROLLED_GATEWAY_SCHEME)?;
    let (console, port) = id.rsplit_once('@')?;
    port.parse::<u16>().ok().filter(|port| *port != 0)?;
    if port.starts_with('+') || port.starts_with('0') {
        return None;
    }
    let (host, console_port) = match console.rsplit_once(':') {
        Some((host, p)) => (host, Some(p)),
        None => (console, None),
    };
    if let Some(p) = console_port
        && (p.parse::<u16>().is_err() || p.starts_with('+'))
    {
        return None;
    }
    let host_ok = !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    host_ok.then_some(id)
}

/// Scheme of an endpoint that names an HTTP remote registered on this host
/// with `fmem remote add` (`config/servers.toml` `[[remotes]]`).
pub const REGISTERED_REMOTE_SCHEME: &str = "ferrosa-remote://";

/// The remote id a registered-remote endpoint names, or `None` when the
/// endpoint is not exactly `ferrosa-remote://remote:<host>[:port][/path]` in
/// the lowercase form `fmem remote add` writes.
///
/// Like [`enrolled_gateway_id`], the endpoint carries an id and never a URL.
/// The mux reads the URL from the registry and the credential from this
/// host's credential file when the call is made, so an endpoint added through
/// the `memory` tool can reach only a remote the operator registered.
#[must_use]
pub fn registered_remote_id(endpoint: &str) -> Option<&str> {
    let id = endpoint.strip_prefix(REGISTERED_REMOTE_SCHEME)?;
    let rest = id.strip_prefix("remote:")?;
    let valid = !rest.is_empty()
        && rest.bytes().all(|b| {
            b.is_ascii_lowercase()
                || b.is_ascii_digit()
                || matches!(b, b'.' | b'-' | b':' | b'/' | b'_')
        });
    valid.then_some(id)
}

fn is_local_proxy_endpoint(endpoint: &str) -> bool {
    if endpoint == "stdio://ferrosa-memory-mcp" {
        return true;
    }
    if is_webrtc_proxy_endpoint(endpoint) {
        return true;
    }
    if enrolled_gateway_id(endpoint).is_some() || registered_remote_id(endpoint).is_some() {
        return true;
    }
    let Ok(url) = reqwest::Url::parse(endpoint) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// A remote target is addressed by its authenticated device UUID. No URI path,
/// query, credentials, or caller-selected relay is allowed: the app resolves
/// the target to its own live control session over the same-machine bridge.
fn is_webrtc_proxy_endpoint(endpoint: &str) -> bool {
    let Some(device_id) = endpoint.strip_prefix("ferrosa-webrtc://") else {
        return false;
    };
    let Ok(device_id) = uuid::Uuid::parse_str(device_id) else {
        return false;
    };
    endpoint == format!("ferrosa-webrtc://{device_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test list for the WebRTC profile endpoint contract:
    /// - a canonical device UUID is accepted as a local WebRTC route;
    /// - paths, credentials, query strings, and malformed IDs are rejected;
    /// - local HTTP and stdio endpoint behavior stays unchanged.
    #[test]
    fn connected_webrtc_device_is_a_local_proxy_target() {
        let device_id = uuid::Uuid::from_u128(0x1234).to_string();
        let profile = MemoryProfile {
            harness_id: "codex".into(),
            default_server_id: Some("remote".into()),
            servers: vec![MemoryServer {
                id: "remote".into(),
                name: "Remote memory".into(),
                endpoint: format!("ferrosa-webrtc://{device_id}"),
                connected: true,
                trust: TrustLevel::Standard,
            }],
        };

        assert_eq!(profile.retrieval_targets().unwrap(), vec!["remote"]);
    }

    /// Test list for the enrolled-gateway endpoint contract (t_628ba07f):
    /// - `ferrosa-gateway://<console-host>[:port]@<system-port>` names an
    ///   enrollment by its id and is a retrieval target;
    /// - the id is the whole authority: no URL, path, query, credential, or
    ///   missing/invalid system port is accepted;
    /// - an arbitrary remote https URL is still `NonLocalEndpoint`.
    #[test]
    fn an_enrolled_gateway_id_is_a_retrieval_target() {
        let profile = MemoryProfile {
            harness_id: "codex".into(),
            default_server_id: Some("ent".into()),
            servers: vec![MemoryServer {
                id: "ent".into(),
                name: "Enterprise".into(),
                endpoint: "ferrosa-gateway://console.ent.ferrosa.ai@43971".into(),
                connected: true,
                trust: TrustLevel::Standard,
            }],
        };
        assert_eq!(profile.retrieval_targets().unwrap(), vec!["ent"]);
        assert_eq!(
            enrolled_gateway_id("ferrosa-gateway://127.0.0.1:5555@43971"),
            Some("127.0.0.1:5555@43971")
        );
    }

    #[test]
    fn an_enrolled_gateway_endpoint_is_an_id_not_a_url() {
        for endpoint in [
            "ferrosa-gateway://",
            "ferrosa-gateway://console.fmem.ai",
            "ferrosa-gateway://console.fmem.ai@",
            "ferrosa-gateway://console.fmem.ai@notaport",
            "ferrosa-gateway://console.fmem.ai@70000",
            "ferrosa-gateway://https://evil.example@43971",
            "ferrosa-gateway://console.fmem.ai/mcp@43971",
            "ferrosa-gateway://console.fmem.ai@43971/mcp",
            "ferrosa-gateway://console.fmem.ai@43971?x=1",
            "ferrosa-gateway://user@console.fmem.ai@43971",
            "ferrosa-gateway://console fmem@43971",
        ] {
            assert!(
                enrolled_gateway_id(endpoint).is_none(),
                "unexpectedly accepted {endpoint}"
            );
            assert!(!is_local_proxy_endpoint(endpoint), "{endpoint}");
        }
        let remote = MemoryProfile {
            harness_id: "codex".into(),
            default_server_id: Some("r".into()),
            servers: vec![MemoryServer {
                id: "r".into(),
                name: "Remote".into(),
                endpoint: "https://gateway.example/mcp".into(),
                connected: true,
                trust: TrustLevel::Standard,
            }],
        };
        assert_eq!(
            remote.retrieval_targets(),
            Err(ProfileError::NonLocalEndpoint("r".into()))
        );
    }

    /// A registered remote is named by its `fmem remote add` id, never by a
    /// URL: the URL and the credential are read from this host's own records
    /// when the call is made, so an endpoint an agent writes can only reach a
    /// remote the operator registered.
    #[test]
    fn a_registered_remote_is_a_retrieval_target_named_by_id() {
        let profile = MemoryProfile {
            harness_id: "codex".into(),
            default_server_id: Some("vm".into()),
            servers: vec![MemoryServer {
                id: "vm".into(),
                name: "VM".into(),
                endpoint: "ferrosa-remote://remote:memory-vm.local:43971/mcp".into(),
                connected: true,
                trust: TrustLevel::Standard,
            }],
        };
        assert_eq!(profile.retrieval_targets().unwrap(), vec!["vm"]);
        assert_eq!(
            registered_remote_id("ferrosa-remote://remote:10.0.0.5:43971/mcp"),
            Some("remote:10.0.0.5:43971/mcp")
        );
        for endpoint in [
            "ferrosa-remote://",
            "ferrosa-remote://remote:",
            "ferrosa-remote://memory-vm.local:43971",
            "ferrosa-remote://https://evil.example/mcp",
            "ferrosa-remote://remote:user@evil.example",
            "ferrosa-remote://remote:evil.example/mcp?x=1",
            "ferrosa-remote://remote:evil.example/mcp#f",
            "ferrosa-remote://remote:Evil.example",
            "ferrosa-remote://remote:evil example",
        ] {
            assert!(
                registered_remote_id(endpoint).is_none(),
                "accepted {endpoint}"
            );
            assert!(!is_local_proxy_endpoint(endpoint), "{endpoint}");
        }
    }

    #[test]
    fn webrtc_proxy_endpoint_rejects_non_device_authorities() {
        for endpoint in [
            "ferrosa-webrtc://not-a-device",
            "ferrosa-webrtc://00000000-0000-0000-0000-000000000001/path",
            "ferrosa-webrtc://user@00000000-0000-0000-0000-000000000001",
            "ferrosa-webrtc://00000000-0000-0000-0000-000000000001?fallback=localhost",
        ] {
            assert!(
                !is_local_proxy_endpoint(endpoint),
                "unexpectedly accepted {endpoint}"
            );
        }
    }
}
