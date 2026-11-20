//! Client for the MaaS signaling broker (MAAS-T-36 ↔ T-29 contract).
//!
//! Mirrors the gateway's `/v1/p2p` surface: offers, single-use acceptance,
//! session views (which carry both vouched fingerprints), and SDP/ICE signal
//! relay. The [`SignalingApi`] trait is the seam the loopback harness mocks
//! with an in-process broker implementing the same state machine, so the peer
//! session logic is tested against the T-29 contract without a network.
//!
//! Fail-closed: every non-2xx response and every decode failure is an error —
//! there is no "assume accepted" or empty-result fallback anywhere.

// Fail-loud on untrusted input; production paths never unwrap. Tests assert
// on known-good fixtures and are exempt.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)
)]

use ferrosa_memory_core::remote_identity::InstanceSigningIdentity;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A participant's view of a broker session (mirror of the gateway's
/// `SessionView`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrokerSessionView {
    /// Session (offer token) id.
    pub session_id: Uuid,
    /// `offered` | `accepted` | `closed`.
    pub phase: String,
    /// The offering account.
    pub teacher_account: Uuid,
    /// The accepting account.
    pub learner_account: Uuid,
    /// The pack this consent covers.
    pub pack_id: Uuid,
    /// The teacher's vouched DTLS/device fingerprint.
    pub teacher_fingerprint: String,
    /// The learner's vouched fingerprint (present once accepted).
    pub learner_fingerprint: Option<String>,
}

impl BrokerSessionView {
    /// Whether the learner has consented.
    pub fn is_accepted(&self) -> bool {
        self.phase == "accepted"
    }
}

/// Device-targeted control signaling session returned by `/v1/control`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlBrokerSessionView {
    /// Ephemeral offer/session token.
    pub session_id: Uuid,
    /// `offered` | `accepted` | `closed`.
    pub phase: String,
    /// Account owning the controller and server devices.
    pub account_id: Uuid,
    /// Mobile controller device fixed at offer time.
    pub controller_device_id: Uuid,
    /// Controller's gateway-vouched fingerprint.
    pub controller_fingerprint: String,
    /// Exact Ferrosa Memory server device fixed at offer time.
    pub server_device_id: Uuid,
    /// Server's gateway-vouched fingerprint, present after acceptance.
    pub server_fingerprint: Option<String>,
    /// Gateway-attested capabilities of the controller. AUTHORIZES NOTHING on
    /// this host (roles R1); reviewed only to log what it no longer grants.
    #[serde(default)]
    pub granted_capabilities: Vec<String>,
    /// Gateway-attested identity role: "owner" admits the device as this
    /// host's owner when it matches the host's record (roles R4).
    #[serde(default = "default_controller_role")]
    pub controller_role: String,
    /// The controller's user: the OIDC identity its device enrolled with.
    /// Optional until the gateway sends it; without it a device can be
    /// admitted only as the attested owner (roles R3).
    #[serde(default)]
    pub controller_principal: Option<Principal>,
}

/// A user: the OIDC identity the gateway attests for a controller device.
pub use crate::principal::Principal;

/// An accept's answer from a gateway asked to take the controller's signals.
///
/// `signals` is `None` from a gateway that predates the request: it ignored the
/// query and answered the bare view, so the signals are still queued and must
/// be read separately.
#[derive(Debug, Clone, Deserialize)]
pub struct ControlAcceptedView {
    /// The accepted session.
    #[serde(flatten)]
    pub view: ControlBrokerSessionView,
    /// The controller's signals the accept drained, if the gateway did.
    #[serde(default)]
    pub signals: Option<Vec<BrokerSignal>>,
}

fn default_controller_role() -> String {
    "controller".to_owned()
}

/// Registered gateway device view used by the operator enrollment command.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayDeviceView {
    pub device_id: Uuid,
    /// Additive account device kind; absent/unknown devices are not pool hosts.
    #[serde(default)]
    pub kind: Option<String>,
    pub public_key: String,
    pub fingerprint: String,
    pub label: String,
    pub revoked_at: Option<String>,
}

/// Authenticated account identity returned by `/v1/whoami`. Which credential
/// signed the request decides the second field: an API key answers `key_id`, a
/// signed device answers `device_id`. Only `account_id` is always present.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayIdentityView {
    pub account_id: Uuid,
    #[serde(default)]
    pub key_id: Option<Uuid>,
    #[serde(default)]
    pub device_id: Option<Uuid>,
}

/// One ICE server group returned by `/v1/control/ice-servers`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GatewayIceServerView {
    pub urls: Vec<String>,
    pub username: Option<String>,
    pub credential: Option<String>,
}

/// Entitlement-aware ICE configuration returned by the gateway.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GatewayIceServersView {
    pub ice_servers: Vec<GatewayIceServerView>,
    pub expires_at: Option<i64>,
    pub relay: bool,
}

impl ControlBrokerSessionView {
    /// Whether the exact target server accepted the session.
    pub fn is_accepted(&self) -> bool {
        self.phase == "accepted"
    }
}

/// One relayed signal (wire mirror of the gateway's `Signal`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "kind", content = "payload")]
pub enum BrokerSignal {
    /// SDP offer (teacher → learner).
    SdpOffer(String),
    /// SDP answer (learner → teacher).
    SdpAnswer(String),
    /// One ICE candidate line (unused in the non-trickle MVP flow).
    Ice(String),
}

/// Signaling client errors. All fail-closed.
#[derive(Debug, thiserror::Error)]
pub enum SignalingClientError {
    /// Transport-level failure reaching the broker.
    #[error("broker transport error: {0}")]
    Transport(String),
    /// The broker refused the request (4xx/5xx with its opaque category).
    #[error("broker refused: http {status}: {body}")]
    Refused { status: u16, body: String },
    /// The broker response did not decode as the expected shape.
    #[error("broker response decode error: {0}")]
    Decode(String),
}

/// The T-29 broker contract as seen by a peer.
///
/// RPITIT (like `PackApplyStore`) so implementations stay allocation-free and
/// the loopback mock is trivial; peer-session drivers are generic over it.
pub trait SignalingApi: Send + Sync {
    /// Offer `pack_id` to `learner_account`, vouching `fingerprint`.
    /// Returns the session id (single-use offer token).
    fn offer(
        &self,
        learner_account: Uuid,
        pack_id: Uuid,
        fingerprint: &str,
    ) -> impl std::future::Future<Output = Result<Uuid, SignalingClientError>> + Send;

    /// The caller's pending offers (learner side).
    fn pending_offers(
        &self,
    ) -> impl std::future::Future<Output = Result<Vec<BrokerSessionView>, SignalingClientError>> + Send;

    /// Accept an offer, vouching the learner `fingerprint` (single-use).
    fn accept(
        &self,
        session_id: Uuid,
        fingerprint: &str,
    ) -> impl std::future::Future<Output = Result<BrokerSessionView, SignalingClientError>> + Send;

    /// A participant's current session view.
    fn session(
        &self,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = Result<BrokerSessionView, SignalingClientError>> + Send;

    /// Post one signal to the peer.
    fn post_signal(
        &self,
        session_id: Uuid,
        signal: &BrokerSignal,
    ) -> impl std::future::Future<Output = Result<(), SignalingClientError>> + Send;

    /// Drain the caller's inbox.
    fn take_signals(
        &self,
        session_id: Uuid,
    ) -> impl std::future::Future<Output = Result<Vec<BrokerSignal>, SignalingClientError>> + Send;
}

/// Device-targeted signaling contract for the separate mobile control data
/// channel. Application commands and events do not transit this API.
pub trait ControlSignalingApi: Send + Sync {
    /// Controller offers a session to one exact Ferrosa Memory server device.
    fn control_offer(
        &self,
        server_device_id: Uuid,
        controller_fingerprint: &str,
    ) -> impl std::future::Future<Output = Result<Uuid, SignalingClientError>> + Send;

    /// Server lists offers addressed to its own vouched device fingerprint.
    fn control_pending_offers(
        &self,
        fingerprint: &str,
    ) -> impl std::future::Future<
        Output = Result<Vec<ControlBrokerSessionView>, SignalingClientError>,
    > + Send;

    /// Exact target server accepts once with its own vouched fingerprint.
    fn control_accept(
        &self,
        session_id: Uuid,
        fingerprint: &str,
    ) -> impl std::future::Future<Output = Result<ControlBrokerSessionView, SignalingClientError>> + Send;

    /// Accept, and take the controller's queued signals in the same request,
    /// held until the first one lands.
    ///
    /// Saves the separate read of the controller's SDP offer that followed
    /// every accept. The default is the plain accept with no signals, which is
    /// what a gateway that predates the request answers too; callers then read
    /// the signals as before.
    fn control_accept_taking_signals(
        &self,
        session_id: Uuid,
        fingerprint: &str,
    ) -> impl std::future::Future<Output = Result<ControlAcceptedView, SignalingClientError>> + Send
    {
        async move {
            let view = self.control_accept(session_id, fingerprint).await?;
            Ok(ControlAcceptedView {
                view,
                signals: None,
            })
        }
    }

    /// Exact participant reads the current session view.
    fn control_session(
        &self,
        session_id: Uuid,
        fingerprint: &str,
    ) -> impl std::future::Future<Output = Result<ControlBrokerSessionView, SignalingClientError>> + Send;

    /// Exact participant posts one SDP/ICE signal to the peer.
    fn control_post_signal(
        &self,
        session_id: Uuid,
        fingerprint: &str,
        signal: &BrokerSignal,
    ) -> impl std::future::Future<Output = Result<(), SignalingClientError>> + Send;

    /// Exact participant drains SDP/ICE signals posted by the peer.
    fn control_take_signals(
        &self,
        session_id: Uuid,
        fingerprint: &str,
    ) -> impl std::future::Future<Output = Result<Vec<BrokerSignal>, SignalingClientError>> + Send;
}

/// How a client proves who it is.
///
/// Device identities do NOT use API keys. A key is a bearer secret that sits on
/// the machine and authorises everything until it is revoked; a device signs
/// each request, so a captured one cannot be lifted onto another call and there
/// is nothing on disk worth stealing. The API-key arm remains only for callers
/// that predate enrolment and have no identity yet.
pub enum Credential {
    /// Legacy account-scoped bearer key.
    ApiKey(String),
    /// A device identity, signing every request (`X-Device-*`).
    ///
    /// `Arc` rather than an owned value so a caller that also needs the
    /// identity — the control session signs its hello with the same key —
    /// shares ONE copy. Cloning it would put a second copy of the secret in
    /// memory to satisfy a borrow checker, and re-reading the file would put it
    /// through the filesystem twice.
    Device(std::sync::Arc<InstanceSigningIdentity>),
}

impl Credential {
    /// Build a device credential from an enrolled identity.
    pub fn device(identity: std::sync::Arc<InstanceSigningIdentity>) -> Self {
        Self::Device(identity)
    }

    /// Authenticate one request.
    ///
    /// `body` must be the exact bytes being sent: the signature covers their
    /// hash, so hashing one serialization and sending another would sign
    /// something the server never receives.
    fn apply(
        &self,
        req: reqwest::RequestBuilder,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> reqwest::RequestBuilder {
        let req = req.header(
            reqwest::header::USER_AGENT,
            concat!("fmem/", env!("CARGO_PKG_VERSION")),
        );
        match self {
            Self::ApiKey(key) => req.header("Api-Key", key),
            Self::Device(identity) => {
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64);
                let nonce = Uuid::new_v4().to_string();
                let signed = crate::device_request::sign_request(
                    identity, method, path, body, timestamp, &nonce,
                );
                signed
                    .pairs()
                    .into_iter()
                    .fold(req, |r, (name, value)| r.header(name, value))
            }
        }
    }
}

/// Response header a long-polling gateway sends on its control reads: the
/// longest hold, in ms, it grants (ferrosa-dbaas #278).
pub const LONG_POLL_HEADER: &str = "x-ferrosa-long-poll-max-ms";

/// The longest hold this client asks for, whatever a gateway advertises.
pub const MAX_LONG_POLL_MS: u64 = 5_000;

/// HTTPS client for a live gateway broker.
pub struct HttpSignalingClient {
    base: String,
    credential: Credential,
    http: reqwest::Client,
    /// Hold to ask for on long-pollable reads, from the gateway's last
    /// [`LONG_POLL_HEADER`]; 0 until it advertises one, and again if it stops.
    long_poll_ms: std::sync::atomic::AtomicU64,
}

impl HttpSignalingClient {
    /// Build a client for `base` (e.g. `https://gw.example`) with `api_key`.
    pub fn new(base: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self::with_credential(base, Credential::ApiKey(api_key.into()))
    }

    /// Build a client that signs every request with a device identity.
    pub fn with_credential(base: impl Into<String>, credential: Credential) -> Self {
        Self {
            base: base.into().trim_end_matches('/').to_string(),
            credential,
            http: reqwest::Client::new(),
            long_poll_ms: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Record what a control-read response says about long-polling. Logs only
    /// when it changes, so a listener polling for days writes two lines per
    /// gateway roll, not one per poll.
    fn observe_long_poll(&self, headers: &reqwest::header::HeaderMap) {
        let advertised = headers
            .get(LONG_POLL_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .map_or(0, |ms| ms.min(MAX_LONG_POLL_MS));
        self.set_long_poll(advertised);
    }

    fn set_long_poll(&self, ms: u64) {
        let previous = self
            .long_poll_ms
            .swap(ms, std::sync::atomic::Ordering::SeqCst);
        if previous != ms {
            tracing::info!(
                gateway = %self.base,
                hold_ms = ms,
                previous_hold_ms = previous,
                "gateway long-poll capability changed (0 = plain polling)"
            );
        }
    }

    /// GET a long-pollable control read. `path` already carries its query.
    ///
    /// Sends `wait_ms` only once the gateway has advertised long-polling. A
    /// 400 on a held read means the gateway no longer knows the field (rolled
    /// back): the capability is dropped and the read is retried once as a
    /// plain poll, which is what it would have been before.
    async fn get_json_held<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<T, SignalingClientError> {
        let wait = self.long_poll_ms.load(std::sync::atomic::Ordering::SeqCst);
        if wait == 0 {
            return self.get_json_observed(path, true).await;
        }
        match self
            .get_json_observed(&format!("{path}&wait_ms={wait}"), true)
            .await
        {
            Err(SignalingClientError::Refused { status: 400, body }) => {
                tracing::warn!(
                    gateway = %self.base,
                    %body,
                    "gateway refused a long-polled read; dropping long-poll and retrying plain"
                );
                self.set_long_poll(0);
                self.get_json_observed(path, true).await
            }
            other => other,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// The path the signature covers: everything before any query string.
    ///
    /// The gateway verifies against `uri().path()`, so signing the query too
    /// would 401 every request that carries one — and it would look like a
    /// credential fault rather than a formatting one.
    fn signed_path(path: &str) -> &str {
        match path.split_once('?') {
            Some((before, _)) => before,
            None => path,
        }
    }

    async fn check(resp: reqwest::Response) -> Result<reqwest::Response, SignalingClientError> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        // The body is how a caller tells one refusal from another, so failing
        // to read it is reported in its place rather than becoming "".
        let body = match resp.text().await {
            Ok(body) => body,
            Err(e) => format!("<refusal body unreadable: {e}>"),
        };
        Err(SignalingClientError::Refused {
            status: status.as_u16(),
            body,
        })
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<T, SignalingClientError> {
        self.get_json_observed(path, false).await
    }

    /// GET and decode; with `observe`, also record the response's long-poll
    /// advertisement (only the control reads that the gateway can hold).
    async fn get_json_observed<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        observe: bool,
    ) -> Result<T, SignalingClientError> {
        #[cfg(any(test, feature = "test-gateway"))]
        if let Some(reply) = test_gateway::request(self, path, None) {
            return reply.and_then(|value| {
                serde_json::from_value(value)
                    .map_err(|error| SignalingClientError::Decode(error.to_string()))
            });
        }
        let resp = self
            .credential
            .apply(
                self.http.get(self.url(path)),
                "GET",
                Self::signed_path(path),
                b"",
            )
            .send()
            .await
            .map_err(|e| SignalingClientError::Transport(e.to_string()))?;
        if observe {
            self.observe_long_poll(resp.headers());
        }
        Self::check(resp)
            .await?
            .json::<T>()
            .await
            .map_err(|e| SignalingClientError::Decode(e.to_string()))
    }

    async fn post_json<B: Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, SignalingClientError> {
        // Serialized ONCE. The signature covers the hash of these bytes, so
        // letting reqwest re-serialize the value would sign something other
        // than what is transmitted.
        let bytes =
            serde_json::to_vec(body).map_err(|e| SignalingClientError::Decode(e.to_string()))?;
        #[cfg(any(test, feature = "test-gateway"))]
        if let Some(reply) = test_gateway::request(self, path, Some(&bytes)) {
            return reply.and_then(|value| {
                serde_json::from_value(value)
                    .map_err(|error| SignalingClientError::Decode(error.to_string()))
            });
        }
        let resp = self
            .credential
            .apply(
                self.http
                    .post(self.url(path))
                    .header("content-type", "application/json"),
                "POST",
                Self::signed_path(path),
                &bytes,
            )
            .body(bytes.clone())
            .send()
            .await
            .map_err(|e| SignalingClientError::Transport(e.to_string()))?;
        Self::check(resp)
            .await?
            .json::<T>()
            .await
            .map_err(|e| SignalingClientError::Decode(e.to_string()))
    }

    async fn post_json_no_body<B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<(), SignalingClientError> {
        let bytes =
            serde_json::to_vec(body).map_err(|e| SignalingClientError::Decode(e.to_string()))?;
        let resp = self
            .credential
            .apply(
                self.http
                    .post(self.url(path))
                    .header("content-type", "application/json"),
                "POST",
                Self::signed_path(path),
                &bytes,
            )
            .body(bytes.clone())
            .send()
            .await
            .map_err(|e| SignalingClientError::Transport(e.to_string()))?;
        Self::check(resp).await.map(|_| ())
    }

    /// Return the authenticated account identity used in approval signatures.
    pub async fn whoami(&self) -> Result<GatewayIdentityView, SignalingClientError> {
        self.get_json("/v1/whoami").await
    }

    /// List all registered devices for the authenticated account.
    pub async fn devices(&self) -> Result<Vec<GatewayDeviceView>, SignalingClientError> {
        self.get_json("/v1/devices").await
    }

    /// List devices still awaiting an enrolled-device signature.
    pub async fn pending_devices(&self) -> Result<Vec<GatewayDeviceView>, SignalingClientError> {
        self.get_json("/v1/devices/pending").await
    }

    /// Fetch fresh ICE servers and short-lived TURN credentials for this device.
    pub async fn control_ice_servers(&self) -> Result<GatewayIceServersView, SignalingClientError> {
        self.get_json("/v1/control/ice-servers").await
    }

    /// Register another device's public key, signed by this client's
    /// credential (`POST /v1/devices`). The gateway holds it pending.
    ///
    /// `body` is sent as given: which fields it carries is the caller's
    /// decision, because an old gateway refuses fields it does not know.
    pub async fn register_device<B: Serialize, T: serde::de::DeserializeOwned>(
        &self,
        body: &B,
    ) -> Result<T, SignalingClientError> {
        self.post_json("/v1/devices", body).await
    }

    /// Approve one exact device with an already-enrolled device signature.
    pub async fn approve_device(
        &self,
        target_device_id: Uuid,
        approved_by_device_id: Uuid,
        signature: &str,
    ) -> Result<(), SignalingClientError> {
        self.post_json_no_body(
            &format!("/v1/devices/{target_device_id}/approve"),
            &serde_json::json!({
                "approved_by_device_id": approved_by_device_id,
                "signature": signature,
            }),
        )
        .await
    }
}

#[derive(Debug, Deserialize)]
struct OfferCreated {
    session_id: Uuid,
}

impl SignalingApi for HttpSignalingClient {
    async fn offer(
        &self,
        learner_account: Uuid,
        pack_id: Uuid,
        fingerprint: &str,
    ) -> Result<Uuid, SignalingClientError> {
        let created: OfferCreated = self
            .post_json(
                "/v1/p2p/offers",
                &serde_json::json!({
                    "learner_account_id": learner_account,
                    "pack_id": pack_id,
                    "fingerprint": fingerprint,
                }),
            )
            .await?;
        Ok(created.session_id)
    }

    async fn pending_offers(&self) -> Result<Vec<BrokerSessionView>, SignalingClientError> {
        self.get_json("/v1/p2p/offers").await
    }

    async fn accept(
        &self,
        session_id: Uuid,
        fingerprint: &str,
    ) -> Result<BrokerSessionView, SignalingClientError> {
        self.post_json(
            &format!("/v1/p2p/offers/{session_id}/accept"),
            &serde_json::json!({"fingerprint": fingerprint}),
        )
        .await
    }

    async fn session(&self, session_id: Uuid) -> Result<BrokerSessionView, SignalingClientError> {
        self.get_json(&format!("/v1/p2p/sessions/{session_id}"))
            .await
    }

    async fn post_signal(
        &self,
        session_id: Uuid,
        signal: &BrokerSignal,
    ) -> Result<(), SignalingClientError> {
        self.post_json_no_body(&format!("/v1/p2p/sessions/{session_id}/signals"), signal)
            .await
    }

    async fn take_signals(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<BrokerSignal>, SignalingClientError> {
        self.get_json(&format!("/v1/p2p/sessions/{session_id}/signals"))
            .await
    }
}

impl ControlSignalingApi for HttpSignalingClient {
    async fn control_offer(
        &self,
        server_device_id: Uuid,
        controller_fingerprint: &str,
    ) -> Result<Uuid, SignalingClientError> {
        let created: OfferCreated = self
            .post_json(
                "/v1/control/offers",
                &serde_json::json!({
                    "server_device_id": server_device_id,
                    "controller_fingerprint": controller_fingerprint,
                }),
            )
            .await?;
        Ok(created.session_id)
    }

    async fn control_pending_offers(
        &self,
        fingerprint: &str,
    ) -> Result<Vec<ControlBrokerSessionView>, SignalingClientError> {
        self.get_json_held(&format!("/v1/control/offers?fingerprint={fingerprint}"))
            .await
    }

    async fn control_accept(
        &self,
        session_id: Uuid,
        fingerprint: &str,
    ) -> Result<ControlBrokerSessionView, SignalingClientError> {
        self.post_json(
            &format!("/v1/control/offers/{session_id}/accept"),
            &serde_json::json!({"fingerprint": fingerprint}),
        )
        .await
    }

    async fn control_accept_taking_signals(
        &self,
        session_id: Uuid,
        fingerprint: &str,
    ) -> Result<ControlAcceptedView, SignalingClientError> {
        // Sent whatever the gateway has advertised: an older gateway has no
        // query on accept and ignores these, rather than refusing them.
        self.post_json(
            &format!(
                "/v1/control/offers/{session_id}/accept?take_signals=true&wait_ms={MAX_LONG_POLL_MS}"
            ),
            &serde_json::json!({"fingerprint": fingerprint}),
        )
        .await
    }

    async fn control_session(
        &self,
        session_id: Uuid,
        fingerprint: &str,
    ) -> Result<ControlBrokerSessionView, SignalingClientError> {
        self.get_json_held(&format!(
            "/v1/control/sessions/{session_id}?fingerprint={fingerprint}"
        ))
        .await
    }

    async fn control_post_signal(
        &self,
        session_id: Uuid,
        fingerprint: &str,
        signal: &BrokerSignal,
    ) -> Result<(), SignalingClientError> {
        self.post_json_no_body(
            &format!("/v1/control/sessions/{session_id}/signals"),
            &serde_json::json!({
                "fingerprint": fingerprint,
                "signal": signal,
            }),
        )
        .await
    }

    async fn control_take_signals(
        &self,
        session_id: Uuid,
        fingerprint: &str,
    ) -> Result<Vec<BrokerSignal>, SignalingClientError> {
        self.get_json_held(&format!(
            "/v1/control/sessions/{session_id}/signals?fingerprint={fingerprint}"
        ))
        .await
    }
}

#[cfg(test)]
mod long_poll_tests {
    //! The client sends `wait_ms` only to a gateway that has advertised it:
    //! an older gateway refuses the unknown query field with 400 (t_c2ccb523).

    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// One canned reply: status, the long-poll header value if any, body.
    type Reply = (u16, Option<&'static str>, &'static str);

    /// A gateway on loopback that answers each connection with the next
    /// reply and records each request target.
    async fn gateway(replies: Vec<Reply>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        tokio::spawn(async move {
            for (status, header, body) in replies {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = socket.read(&mut buf).await.expect("read");
                    assert!(n > 0, "client closed before sending a request");
                    request.extend_from_slice(&buf[..n]);
                }
                let line = String::from_utf8_lossy(&request);
                let target = line.split(' ').nth(1).expect("request target").to_owned();
                record.lock().expect("record").push(target);
                let extra = header
                    .map(|v| format!("{LONG_POLL_HEADER}: {v}\r\n"))
                    .unwrap_or_default();
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\n{extra}connection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.expect("write");
            }
        });
        (base, seen)
    }

    fn targets(seen: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        seen.lock().expect("seen").clone()
    }

    #[tokio::test]
    async fn a_gateway_that_never_advertises_long_poll_never_gets_wait_ms() {
        let (base, seen) = gateway(vec![(200, None, "[]"), (200, None, "[]")]).await;
        let client = HttpSignalingClient::new(base, "key");
        client.control_pending_offers("fp").await.expect("first");
        client.control_pending_offers("fp").await.expect("second");
        assert!(
            targets(&seen).iter().all(|t| !t.contains("wait_ms")),
            "{:?}",
            targets(&seen)
        );
    }

    #[tokio::test]
    async fn once_advertised_every_long_pollable_read_carries_wait_ms() {
        let session = Uuid::nil();
        let view = r#"{"session_id":"00000000-0000-0000-0000-000000000000","phase":"accepted","account_id":"00000000-0000-0000-0000-000000000000","controller_device_id":"00000000-0000-0000-0000-000000000000","controller_fingerprint":"c","server_device_id":"00000000-0000-0000-0000-000000000000"}"#;
        let (base, seen) = gateway(vec![
            (200, Some("5000"), "[]"),
            (200, Some("5000"), "[]"),
            (200, Some("5000"), view),
            (200, Some("5000"), "[]"),
        ])
        .await;
        let client = HttpSignalingClient::new(base, "key");
        client.control_pending_offers("fp").await.expect("learns");
        client.control_pending_offers("fp").await.expect("offers");
        client
            .control_session(session, "fp")
            .await
            .expect("session");
        client
            .control_take_signals(session, "fp")
            .await
            .expect("signals");
        let seen = targets(&seen);
        assert!(!seen[0].contains("wait_ms"), "{seen:?}");
        for target in &seen[1..] {
            assert!(target.ends_with("&wait_ms=5000"), "{seen:?}");
        }
    }

    #[tokio::test]
    async fn a_400_on_a_held_read_drops_the_capability_and_retries_plain() {
        // Learn the capability, then the gateway is rolled back: the held read
        // is refused for its unknown field, retried without it, and wait_ms is
        // not sent again.
        let (base, seen) = gateway(vec![
            (200, Some("5000"), "[]"),
            (400, None, r#"{"error":"unknown field `wait_ms`"}"#),
            (200, None, "[]"),
            (200, None, "[]"),
        ])
        .await;
        let client = HttpSignalingClient::new(base, "key");
        client.control_pending_offers("fp").await.expect("learns");
        client
            .control_pending_offers("fp")
            .await
            .expect("retried plain");
        client.control_pending_offers("fp").await.expect("plain");
        let seen = targets(&seen);
        assert!(seen[1].contains("wait_ms"), "{seen:?}");
        assert!(!seen[2].contains("wait_ms"), "{seen:?}");
        assert!(!seen[3].contains("wait_ms"), "{seen:?}");
    }

    const ACCEPTED_VIEW: &str = r#"{"session_id":"00000000-0000-0000-0000-000000000000","phase":"accepted","account_id":"00000000-0000-0000-0000-000000000000","controller_device_id":"00000000-0000-0000-0000-000000000000","controller_fingerprint":"c","server_device_id":"00000000-0000-0000-0000-000000000000","server_fingerprint":"fp"}"#;

    #[tokio::test]
    async fn an_accept_asks_for_the_controllers_signals_and_returns_them() {
        const WITH_SIGNALS: &str = r#"{"session_id":"00000000-0000-0000-0000-000000000000","phase":"accepted","account_id":"00000000-0000-0000-0000-000000000000","controller_device_id":"00000000-0000-0000-0000-000000000000","controller_fingerprint":"c","server_device_id":"00000000-0000-0000-0000-000000000000","server_fingerprint":"fp","signals":[{"kind":"sdp_offer","payload":"v=0"}]}"#;
        let (base, seen) = gateway(vec![(200, Some("5000"), WITH_SIGNALS)]).await;
        let client = HttpSignalingClient::new(base, "key");
        let accepted = client
            .control_accept_taking_signals(Uuid::nil(), "fp")
            .await
            .expect("accept");
        assert_eq!(accepted.view.server_fingerprint.as_deref(), Some("fp"));
        assert_eq!(
            accepted.signals,
            Some(vec![BrokerSignal::SdpOffer("v=0".into())])
        );
        assert_eq!(
            targets(&seen),
            vec![format!(
                "/v1/control/offers/{}/accept?take_signals=true&wait_ms={MAX_LONG_POLL_MS}",
                Uuid::nil()
            )]
        );
    }

    #[tokio::test]
    async fn an_older_gateways_bare_accept_carries_no_signals() {
        let (base, _) = gateway(vec![(200, None, ACCEPTED_VIEW)]).await;
        let client = HttpSignalingClient::new(base, "key");
        let accepted = client
            .control_accept_taking_signals(Uuid::nil(), "fp")
            .await
            .expect("accept");
        assert_eq!(
            accepted.signals, None,
            "absent, so the caller reads the signals separately"
        );
    }

    #[tokio::test]
    async fn an_advertised_hold_is_bounded_by_the_client() {
        let (base, seen) = gateway(vec![
            (200, Some("600000"), "[]"),
            (200, Some("600000"), "[]"),
        ])
        .await;
        let client = HttpSignalingClient::new(base, "key");
        client.control_pending_offers("fp").await.expect("learns");
        client.control_pending_offers("fp").await.expect("held");
        assert!(
            targets(&seen)[1].ends_with(&format!("&wait_ms={MAX_LONG_POLL_MS}")),
            "{:?}",
            targets(&seen)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whoami_decodes_for_an_api_key_and_for_a_signed_device() {
        // An API key answers with key_id; a device-signed request (every
        // `device-approve`) answers with device_id and no key_id. Requiring
        // key_id made device-approve fail with a bare decode error.
        let account = "0193a1b2-0000-7000-8000-000000000001";
        let key: GatewayIdentityView = serde_json::from_value(serde_json::json!({
            "account_id": account,
            "key_id": "0193a1b2-0000-7000-8000-000000000002",
        }))
        .expect("api-key whoami");
        assert_eq!(key.account_id.to_string(), account);
        assert!(key.key_id.is_some() && key.device_id.is_none());

        let device: GatewayIdentityView = serde_json::from_value(serde_json::json!({
            "account_id": account,
            "device_id": "0193a1b2-0000-7000-8000-000000000003",
        }))
        .expect("device whoami");
        assert_eq!(device.account_id.to_string(), account);
        assert!(device.key_id.is_none() && device.device_id.is_some());

        serde_json::from_value::<GatewayIdentityView>(serde_json::json!({"key_id": account}))
            .expect_err("account_id stays required");
    }

    #[test]
    fn broker_signal_wire_format_matches_the_gateway() {
        // The gateway serializes Signal with tag "kind" / content "payload"
        // in snake_case. This wire contract must not drift.
        let s = BrokerSignal::SdpOffer("v=0".into());
        let json = serde_json::to_value(&s).expect("serialize");
        assert_eq!(
            json,
            serde_json::json!({"kind": "sdp_offer", "payload": "v=0"})
        );
        let back: BrokerSignal =
            serde_json::from_value(serde_json::json!({"kind": "ice", "payload": "candidate x"}))
                .expect("deserialize");
        assert_eq!(back, BrokerSignal::Ice("candidate x".into()));
    }

    #[test]
    fn session_view_decodes_the_gateway_shape() {
        let json = serde_json::json!({
            "session_id": Uuid::new_v4(),
            "phase": "accepted",
            "teacher_account": Uuid::new_v4(),
            "learner_account": Uuid::new_v4(),
            "pack_id": Uuid::new_v4(),
            "teacher_fingerprint": "ab".repeat(32),
            "learner_fingerprint": null,
        });
        let view: BrokerSessionView = serde_json::from_value(json).expect("decode");
        assert!(view.is_accepted());
        assert!(view.learner_fingerprint.is_none());
    }

    #[test]
    fn control_session_view_decodes_gateway_shape() {
        let controller_device_id = Uuid::new_v4();
        let server_device_id = Uuid::new_v4();
        let json = serde_json::json!({
            "session_id": Uuid::new_v4(),
            "phase": "accepted",
            "account_id": Uuid::new_v4(),
            "controller_device_id": controller_device_id,
            "controller_fingerprint": "ab".repeat(32),
            "server_device_id": server_device_id,
            "server_fingerprint": "cd".repeat(32),
        });

        let view: ControlBrokerSessionView = serde_json::from_value(json).expect("decode");

        assert!(view.is_accepted());
        assert_eq!(view.controller_device_id, controller_device_id);
        assert_eq!(view.server_device_id, server_device_id);
        assert!(view.granted_capabilities.is_empty());
        assert_eq!(view.controller_role, "controller");
    }

    #[test]
    fn control_session_view_keeps_gateway_attested_grants() {
        let json = serde_json::json!({
            "session_id": Uuid::new_v4(),
            "phase": "accepted",
            "account_id": Uuid::new_v4(),
            "controller_device_id": Uuid::new_v4(),
            "controller_fingerprint": "ab".repeat(32),
            "server_device_id": Uuid::new_v4(),
            "server_fingerprint": "cd".repeat(32),
            "granted_capabilities": ["manage_agent_harnesses"],
            "controller_role": "superuser",
        });

        let view: ControlBrokerSessionView = serde_json::from_value(json).expect("decode");

        assert_eq!(view.granted_capabilities, ["manage_agent_harnesses"]);
        assert_eq!(view.controller_role, "superuser");
    }
}

/// A stand-in gateway for socket-free tests of code built on this client.
///
/// Inside [`scope`](test_gateway::scope), every request this client would send
/// is built and signed exactly as in production, then handed to the scope's
/// handler instead of the network. Outside a scope nothing changes. Compiled
/// for this crate's tests and for a crate that turns on the `test-gateway`
/// feature from a dev-dependency; never in a release build.
#[cfg(any(test, feature = "test-gateway"))]
#[doc(hidden)]
pub mod test_gateway {
    use super::{HttpSignalingClient, SignalingClientError};
    use crate::device_request::{
        HDR_FINGERPRINT, HDR_NONCE, HDR_SIGNATURE, HDR_TIMESTAMP, SignedHeaders,
    };
    use std::cell::RefCell;
    use std::future::Future;

    /// One request the client would have sent, signed.
    pub struct Request<'a> {
        /// `GET` or `POST`.
        pub method: &'static str,
        /// The path asked for, query included.
        pub path: &'a str,
        /// The path the signature covers.
        pub signed_path: &'a str,
        /// The exact body bytes the signature covers; empty for a GET.
        pub body: &'a [u8],
        /// The device signature the client attached.
        pub headers: SignedHeaders,
    }

    /// What answers a request inside a scope.
    pub type Handler =
        Box<dyn FnMut(Request<'_>) -> Result<serde_json::Value, SignalingClientError>>;

    tokio::task_local! {
        static HANDLER: RefCell<Handler>;
    }

    /// Run `body` with every client request answered by `handler`.
    pub async fn scope<F: Future>(handler: Handler, body: F) -> F::Output {
        HANDLER.scope(RefCell::new(handler), body).await
    }

    pub(super) fn request(
        client: &HttpSignalingClient,
        path: &str,
        body: Option<&[u8]>,
    ) -> Option<Result<serde_json::Value, SignalingClientError>> {
        HANDLER
            .try_with(|handler| {
                let method = if body.is_some() { "POST" } else { "GET" };
                let bytes = body.unwrap_or_default();
                let signed_path = HttpSignalingClient::signed_path(path);
                let verb = if body.is_some() {
                    reqwest::Method::POST
                } else {
                    reqwest::Method::GET
                };
                let request = client
                    .credential
                    .apply(
                        client.http.request(verb, client.url(path)),
                        method,
                        signed_path,
                        bytes,
                    )
                    .build()
                    .map_err(|error| SignalingClientError::Transport(error.to_string()))?;
                let header = |name: &str| {
                    request
                        .headers()
                        .get(name)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned()
                };
                let headers = SignedHeaders {
                    fingerprint: header(HDR_FINGERPRINT),
                    timestamp: header(HDR_TIMESTAMP),
                    nonce: header(HDR_NONCE),
                    signature: header(HDR_SIGNATURE),
                };
                (handler.borrow_mut())(Request {
                    method,
                    path,
                    signed_path,
                    body: bytes,
                    headers,
                })
            })
            .ok()
    }
}

#[cfg(test)]
mod gateway_identity_tests {
    use super::GatewayIdentityView;
    use serde_json::json;
    #[test]
    fn whoami_supports_device_and_legacy_key_credentials() {
        let account = uuid::Uuid::new_v4();
        let device = uuid::Uuid::new_v4();
        let signed = json!({"account_id": account, "credential": "device", "device_id": device});
        let identity: GatewayIdentityView =
            serde_json::from_value(signed).expect("signed device whoami");
        assert_eq!(identity.account_id, account);
        let legacy = json!({"account_id": account, "key_id": uuid::Uuid::new_v4()});
        let identity: GatewayIdentityView =
            serde_json::from_value(legacy).expect("legacy key whoami");
        assert_eq!(identity.account_id, account);
        assert!(
            serde_json::from_value::<GatewayIdentityView>(json!({"device_id": device})).is_err()
        );
    }
}
