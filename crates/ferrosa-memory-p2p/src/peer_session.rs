//! Peer session drivers (MAAS-T-36): broker-consented WebRTC pack transfer.
//!
//! Orchestrates one sealed-pack transfer end-to-end against the T-29 broker
//! contract ([`crate::signaling_client::SignalingApi`]):
//!
//! 1. **Consent** — the teacher's offer is accepted by the learner (broker
//!    enforces mutual-contact + single-use acceptance; both sides' device
//!    fingerprints are registry-vouched there).
//! 2. **Connect** — non-trickle SDP offer/answer through the broker, STUN-only
//!    ICE. A pair that cannot connect directly fails LOUD with
//!    [`PeerSessionError::NatTraversalFailed`] within the bounded timeout —
//!    never a hang (TURN relay is deliberately out of MVP scope).
//! 3. **Bind** — a signed-Hello exchange as the FIRST channel traffic. Each
//!    side signs (session id ‖ role ‖ ephemeral X25519 public key ‖ SHA-256 of
//!    both SDPs) with its device Ed25519 key via the existing
//!    [`SignedEnvelope`] machinery. The receiver requires the sender's
//!    self-carried public identity to hash to the fingerprint the BROKER
//!    vouched for that side. Signing the SDP hashes binds the exchange to
//!    this DTLS session (each SDP embeds its `a=fingerprint` cert line), so a
//!    relay-in-the-middle that terminates DTLS presents different SDPs and
//!    the signature check fails — with **zero pack bytes sent**.
//! 4. **Key** — IKM = X25519(local ephemeral secret, peer ephemeral public):
//!    signed-ephemeral DH, so pack confidentiality never depends on the
//!    broker and the content key has forward secrecy per session. The pack
//!    crypto additionally binds both vouched fingerprints
//!    ([`derive_content_key`]'s existing contract).
//! 5. **Transfer** — teacher seals and streams the pack over the channel; the
//!    learner's [`PackReceiver`] verifies-before-parse and applies with the
//!    channel-attested [`ChannelAttestation`] built from the vouched pair.
//!
//! [`derive_content_key`]: crate::pack_crypto::derive_content_key

// Fail-loud on untrusted input; production paths never unwrap. Tests assert
// on known-good fixtures and are exempt.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)
)]

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2_kdf::{Digest, Sha256};
use tokio::sync::mpsc;
use uuid::Uuid;

use ferrosa_memory_core::remote_identity::{
    InstancePublicIdentity, InstanceSigningIdentity, PublicKeyFingerprint, SignedEnvelope,
};

use ferrosa_peer_path::stack::{
    AddressFamilies, ChannelInbox, ChannelPolicy, Gathering, IceServer, InboundPolicy, InboxEnd,
    OfferGathering, Overflow, PeerProfile, PeerStack, RtcChannel, RtcPeer,
};

use crate::learner_ingest::{ChannelAttestation, PackApplyStore};
use crate::pack_crypto::{CipherFloor, Secret};
use crate::peer_transport::webrtc::{PackReceiver, ReceiverHealth, RtcDataChannel, send_pack_ref};
use crate::peer_transport::{AssemblerLimits, PeerTransport, SendLimits};
use crate::replication::{BuildReport, PackBuildParams, TeacherSelection, build_and_seal};
use crate::signaling_client::{BrokerSignal, SignalingApi, SignalingClientError};

/// Configuration for one peer session.
#[derive(Debug, Clone)]
pub struct PeerSessionConfig {
    /// STUN servers for ICE, as advertised by the authenticated gateway
    /// (STUN-only per D-MVP-1; no TURN). Empty until the gateway advertises
    /// one — there is no compiled-in default; see `ice_config`.
    pub stun_urls: Vec<String>,
    /// How long the teacher waits for the learner to accept the offer.
    pub accept_timeout: Duration,
    /// Bound on SDP exchange + ICE + DTLS + channel-open. Exceeding it is
    /// [`PeerSessionError::NatTraversalFailed`].
    pub connect_timeout: Duration,
    /// Bound on the hello/bind exchange and on the pack transfer + apply.
    pub transfer_timeout: Duration,
    /// Broker polling interval.
    pub poll_interval: Duration,
    /// Gather loopback candidates (in-process tests only; keep `false` for
    /// real peers so only routable candidates are offered).
    pub allow_loopback: bool,
    /// Largest wire frame payload.
    pub max_frame_payload: usize,
    /// Send/assembly bounds.
    pub max_pack_bytes: usize,
}

impl Default for PeerSessionConfig {
    fn default() -> Self {
        Self {
            stun_urls: Vec::new(),
            accept_timeout: Duration::from_secs(300),
            connect_timeout: Duration::from_secs(30),
            transfer_timeout: Duration::from_secs(120),
            poll_interval: Duration::from_millis(250),
            allow_loopback: false,
            max_frame_payload: 16 * 1024,
            max_pack_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Peer-session failures. Every variant is terminal and loud.
#[derive(Debug, thiserror::Error)]
pub enum PeerSessionError {
    /// Broker call failed.
    #[error("signaling: {0}")]
    Signaling(#[from] SignalingClientError),
    /// The peers could not establish a direct (STUN-only) connection within
    /// the bound — the MVP's explicit NAT-blocked failure (no TURN).
    #[error("direct peer connection failed within the bound (STUN-only, no TURN relay)")]
    NatTraversalFailed,
    /// A bounded wait elapsed.
    #[error("timed out waiting for {0}")]
    Timeout(&'static str),
    /// The peer's hello failed identity/channel binding — no pack bytes flow.
    #[error("channel attestation failed: {0}")]
    Attestation(String),
    /// WebRTC stack error.
    #[error("webrtc: {0}")]
    Rtc(String),
    /// Pack build/seal/send error.
    #[error("pack transfer: {0}")]
    Transfer(String),
    /// The learner reported the transfer failed (receiver health).
    #[error("learner failed to apply the pack: {0}")]
    LearnerFailed(String),
}

// ---------------------------------------------------------------------------
// Control protocol (text frames; the FIRST traffic on the channel)
// ---------------------------------------------------------------------------

/// The signed hello payload — the channel/identity/key binding statement.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HelloPayload {
    /// The broker session this binding belongs to.
    pub session_id: Uuid,
    /// `"teacher"` or `"learner"`.
    pub role: String,
    /// The sender's ephemeral X25519 public key, hex.
    pub eph_pub_hex: String,
    /// SHA-256 (hex) of the SDP offer as this side observed it.
    pub offer_sdp_sha256: String,
    /// SHA-256 (hex) of the SDP answer as this side observed it.
    pub answer_sdp_sha256: String,
}

/// The hello frame body (sender identity + signed binding payload).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct HelloFrame {
    identity: InstancePublicIdentity,
    envelope: SignedEnvelope<HelloPayload>,
}

/// Text control frames exchanged on the data channel.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "t")]
enum ControlFrame {
    /// The signed binding hello (first frame from each side). Boxed: it is
    /// far larger than the marker frames.
    Hello(Box<HelloFrame>),
    /// Learner is bound + receiver installed; teacher may stream.
    Ready,
    /// Learner applied the pack.
    Applied,
    /// Teacher received the learner's applied receipt.
    AppliedAck,
    /// Learner received the teacher's receipt acknowledgement and is ready
    /// for the session to close.
    Complete,
    /// Learner failed terminally.
    Failed { error: String },
}

fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let digest = Sha256::digest(bytes);
    digest.iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn hex32(bytes: &[u8; 32]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn parse_hex32(hex: &str) -> Result<[u8; 32], PeerSessionError> {
    if hex.len() != 64 {
        return Err(PeerSessionError::Attestation(
            "ephemeral key must be 64 hex chars".into(),
        ));
    }
    let mut out = [0u8; 32];
    // The length check above guarantees 32 whole pairs and an empty remainder;
    // `as_chunks` yields `&[u8; 2]`, so the pair length is known at compile time.
    let (pairs, _remainder) = hex.as_bytes().as_chunks::<2>();
    for (i, chunk) in pairs.iter().enumerate() {
        let hi = hex_val(chunk.first().copied())
            .ok_or_else(|| PeerSessionError::Attestation("ephemeral key must be hex".into()))?;
        let lo = hex_val(chunk.get(1).copied())
            .ok_or_else(|| PeerSessionError::Attestation("ephemeral key must be hex".into()))?;
        if let Some(slot) = out.get_mut(i) {
            *slot = (hi << 4) | lo;
        }
    }
    Ok(out)
}

fn hex_val(c: Option<u8>) -> Option<u8> {
    match c? {
        c @ b'0'..=b'9' => Some(c - b'0'),
        c @ b'a'..=b'f' => Some(c - b'a' + 10),
        c @ b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Verify a peer hello: envelope signature over the payload, identity →
/// vouched fingerprint, session/role match, and SDP-hash channel binding.
/// Returns the peer's ephemeral X25519 public key.
fn verify_peer_hello(
    identity: &InstancePublicIdentity,
    envelope: &SignedEnvelope<HelloPayload>,
    vouched_fingerprint: &str,
    session_id: Uuid,
    expected_role: &str,
    offer_sdp_sha256: &str,
    answer_sdp_sha256: &str,
) -> Result<x25519_dalek::PublicKey, PeerSessionError> {
    // The self-carried identity must hash to the fingerprint the broker
    // vouched for this side of the session (registry ownership was enforced
    // there). This is what makes the hello unforgeable by a third party.
    if identity.public_key_fingerprint.0 != vouched_fingerprint {
        return Err(PeerSessionError::Attestation(format!(
            "peer identity fingerprint {} does not match the broker-vouched {}",
            identity.public_key_fingerprint.0, vouched_fingerprint
        )));
    }
    envelope
        .verify(identity)
        .map_err(|e| PeerSessionError::Attestation(format!("hello signature invalid: {e}")))?;
    let payload = &envelope.payload;
    if payload.session_id != session_id {
        return Err(PeerSessionError::Attestation(
            "hello bound to a different session".into(),
        ));
    }
    if payload.role != expected_role {
        return Err(PeerSessionError::Attestation(format!(
            "hello role {} where {expected_role} was required",
            payload.role
        )));
    }
    // Channel binding: both sides must have observed the SAME SDP pair. The
    // SDPs embed the DTLS certificate fingerprints, so a DTLS-terminating
    // middlebox cannot satisfy both legs.
    if payload.offer_sdp_sha256 != offer_sdp_sha256
        || payload.answer_sdp_sha256 != answer_sdp_sha256
    {
        return Err(PeerSessionError::Attestation(
            "SDP hash mismatch — channel binding failed".into(),
        ));
    }
    let bytes = parse_hex32(&payload.eph_pub_hex)?;
    Ok(x25519_dalek::PublicKey::from(bytes))
}

// ---------------------------------------------------------------------------
// Channel plumbing
// ---------------------------------------------------------------------------

/// Inbound routing, the one reader of the channel's inbox: text frames go to
/// the control inbox; binary frames go to the pack receiver once one is armed
/// (early binary is a loud protocol violation).
struct InboundRouter<S: PackApplyStore + Send + Sync + 'static> {
    control_tx: mpsc::UnboundedSender<ControlFrame>,
    receiver: std::sync::Mutex<Option<Arc<PackReceiver<S>>>>,
}

impl<S: PackApplyStore + Send + Sync + 'static> InboundRouter<S> {
    fn new(control_tx: mpsc::UnboundedSender<ControlFrame>) -> Arc<Self> {
        Arc::new(Self {
            control_tx,
            receiver: std::sync::Mutex::new(None),
        })
    }

    fn arm(&self, receiver: Arc<PackReceiver<S>>) {
        if let Ok(mut slot) = self.receiver.lock() {
            *slot = Some(receiver);
        }
    }

    /// Start reading the channel's inbox. The task ends with the channel.
    fn spawn(self: &Arc<Self>, inbox: ChannelInbox) {
        tokio::spawn(Arc::clone(self).serve(inbox));
    }

    async fn serve(self: Arc<Self>, mut inbox: ChannelInbox) {
        loop {
            let message = match inbox.recv().await {
                Ok(message) => message,
                Err(InboxEnd::Closed) => return,
                Err(InboxEnd::Overflowed) => {
                    tracing::warn!("pack session channel closed: inbound queue overflowed");
                    return;
                }
            };
            if message.is_text {
                match serde_json::from_slice::<ControlFrame>(&message.data) {
                    Ok(frame) => {
                        // The driver dropping its receiver means the session
                        // already ended; nothing reads frames after that.
                        if self.control_tx.send(frame).is_err() {
                            tracing::debug!("control frame after the session driver ended");
                            return;
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "malformed control frame dropped");
                    }
                }
                continue;
            }
            let receiver = match self.receiver.lock() {
                Ok(slot) => slot.clone(),
                Err(_) => {
                    tracing::error!("pack receiver slot is poisoned; binary frame dropped");
                    None
                }
            };
            match receiver {
                Some(r) => r.handle_frame_bytes(&message.data).await,
                // Binary before the bind completes is a protocol
                // violation — dropped loudly, never buffered or parsed.
                None => tracing::warn!("binary frame before channel bind — dropped"),
            }
        }
    }
}

async fn send_control(dc: &RtcChannel, frame: &ControlFrame) -> Result<(), PeerSessionError> {
    let text = serde_json::to_string(frame)
        .map_err(|e| PeerSessionError::Transfer(format!("control encode: {e}")))?;
    dc.send_text(&text)
        .await
        .map_err(|e| PeerSessionError::Rtc(format!("control send: {e}")))?;
    Ok(())
}

async fn next_control(
    rx: &mut mpsc::UnboundedReceiver<ControlFrame>,
    deadline: Duration,
    what: &'static str,
) -> Result<ControlFrame, PeerSessionError> {
    tokio::time::timeout(deadline, rx.recv())
        .await
        .map_err(|_| PeerSessionError::Timeout(what))?
        .ok_or(PeerSessionError::Rtc("channel closed".into()))
}

/// What a pack session's peer connection needs from the stack.
///
/// This channel is `maas-pack`, not the control channel, but it is the same
/// SCTP over the same kind of path, so it comes from the same stack and the
/// same packet budget. IPv4 only, as it has always been.
fn peer_profile(cfg: &PeerSessionConfig) -> PeerProfile {
    PeerProfile {
        families: AddressFamilies::Ipv4,
        loopback: cfg.allow_loopback,
        ice_timeouts: None,
        gathering: Gathering::AllInterfaces,
    }
}

fn build_peer_stack(cfg: &PeerSessionConfig) -> Result<PeerStack, PeerSessionError> {
    PeerStack::build(&peer_profile(cfg)).map_err(PeerSessionError::Rtc)
}

/// Messages the `maas-pack` channel queues before the router reads them.
///
/// The router ingests one frame at a time; while it is busy the queue fills,
/// and then the channel stops reading the association instead of dropping a
/// frame. A pack lost mid-stream is a failed session, so nothing here may
/// shed load.
const PACK_INBOX_MESSAGES: usize = 64;

/// What the `maas-pack` channel holds unacknowledged before a send waits.
///
/// The connection's send mark and the transport's buffered bound are the one
/// number, so the transport's backpressure waits on the channel's own room.
const PACK_SEND_MARK_BYTES: usize = 256 * 1024;

fn pack_channel_policy() -> ChannelPolicy {
    ChannelPolicy {
        inbound: InboundPolicy {
            capacity: PACK_INBOX_MESSAGES,
            overflow: Overflow::Backpressure,
        },
        send_mark: PACK_SEND_MARK_BYTES,
    }
}

/// Logged once per process: a session that keeps retrying does not make a
/// missing STUN advertisement any more true the tenth time.
static WARNED_HOST_CANDIDATES_ONLY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn ice_servers(cfg: &PeerSessionConfig) -> Result<Vec<IceServer>, PeerSessionError> {
    let servers = match crate::ice_config::resolve_ice_servers(&cfg.stun_urls) {
        Ok(crate::ice_config::IceServers::Advertised(urls)) => vec![IceServer {
            urls,
            ..Default::default()
        }],
        Ok(crate::ice_config::IceServers::HostCandidatesOnly(reason)) => {
            if !WARNED_HOST_CANDIDATES_ONLY.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::warn!(
                    ?reason,
                    "no STUN server advertised by the gateway; peer sessions will gather host \
                     candidates only and will not traverse NAT"
                );
            }
            Vec::new()
        }
        Err(crate::ice_config::IceConfigError::UnsupportedScheme { url }) => {
            return Err(PeerSessionError::Rtc(format!(
                "direct peer path accepts STUN URLs only, got {url}"
            )));
        }
    };
    Ok(servers)
}

/// Poll `take_signals` until a matcher yields, within `deadline`.
async fn poll_signal<S: SignalingApi, T>(
    api: &S,
    session_id: Uuid,
    cfg: &PeerSessionConfig,
    deadline: Duration,
    what: &'static str,
    mut matcher: impl FnMut(BrokerSignal) -> Option<T>,
) -> Result<T, PeerSessionError> {
    let start = tokio::time::Instant::now();
    loop {
        for signal in api.take_signals(session_id).await? {
            if let Some(hit) = matcher(signal) {
                return Ok(hit);
            }
        }
        if start.elapsed() > deadline {
            return Err(PeerSessionError::Timeout(what));
        }
        tokio::time::sleep(cfg.poll_interval).await;
    }
}

fn fresh_ephemeral() -> ([u8; 32], x25519_dalek::PublicKey) {
    use rand::RngCore;
    let mut secret = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut secret);
    let pk = x25519_dalek::PublicKey::from(&x25519_dalek::StaticSecret::from(secret));
    (secret, pk)
}

fn dh_ikm(local_secret: [u8; 32], peer_pub: &x25519_dalek::PublicKey) -> Secret {
    let shared = x25519_dalek::StaticSecret::from(local_secret).diffie_hellman(peer_pub);
    Secret::new(shared.as_bytes().to_vec())
}

// ---------------------------------------------------------------------------
// Teacher driver
// ---------------------------------------------------------------------------

/// Run the teacher side of an already-offered session: wait for acceptance,
/// connect, bind, seal, stream, and wait for the learner's applied receipt.
///
/// `params.provenance` fingerprints are overwritten with the broker-vouched
/// pair (self-claims never survive).
pub async fn run_teacher_session<S: SignalingApi>(
    api: &S,
    identity: &InstanceSigningIdentity,
    session_id: Uuid,
    selection: &TeacherSelection,
    params: &mut PackBuildParams,
    cfg: &PeerSessionConfig,
) -> Result<BuildReport, PeerSessionError> {
    // 1. Wait for consent.
    let start = tokio::time::Instant::now();
    let view = loop {
        let view = api.session(session_id).await?;
        if view.is_accepted() {
            break view;
        }
        if start.elapsed() > cfg.accept_timeout {
            return Err(PeerSessionError::Timeout("learner acceptance"));
        }
        tokio::time::sleep(cfg.poll_interval).await;
    };
    let my_fp = identity.public_identity().public_key_fingerprint;
    if view.teacher_fingerprint != my_fp.0 {
        return Err(PeerSessionError::Attestation(
            "session was vouched for a different teacher device".into(),
        ));
    }
    let learner_fp = view.learner_fingerprint.clone().ok_or_else(|| {
        PeerSessionError::Attestation("accepted session lacks learner fingerprint".into())
    })?;

    // 2. Connect (offerer, non-trickle).
    // The teacher opens the channel and accepts none: dropping the incoming
    // half has the stack close any the learner opens.
    let (pc, _refused) = build_peer_stack(cfg)?
        .new_peer_connection(ice_servers(cfg)?, pack_channel_policy())
        .await
        .map_err(|e| PeerSessionError::Rtc(format!("new_peer_connection: {e}")))?;
    let (dc, inbox) = pc
        .create_channel("maas-pack")
        .await
        .map_err(PeerSessionError::Rtc)?;
    let (control_tx, mut control_rx) = mpsc::unbounded_channel();
    // The teacher never receives pack frames; the router still guards them.
    let router: Arc<InboundRouter<NullApplyStore>> = InboundRouter::new(control_tx);
    router.spawn(inbox);

    let local_sdp = pc
        .offer(OfferGathering::Complete)
        .await
        .map_err(PeerSessionError::Rtc)?;
    api.post_signal(session_id, &BrokerSignal::SdpOffer(local_sdp.clone()))
        .await?;

    let answer_sdp = poll_signal(
        api,
        session_id,
        cfg,
        cfg.connect_timeout,
        "sdp answer",
        |s| match s {
            BrokerSignal::SdpAnswer(sdp) => Some(sdp),
            _ => None,
        },
    )
    .await?;
    pc.accept_answer(&answer_sdp)
        .await
        .map_err(PeerSessionError::Rtc)?;

    if !wait_channel_open(&dc, cfg.connect_timeout).await {
        close_quietly(&pc).await;
        return Err(PeerSessionError::NatTraversalFailed);
    }

    // 3. Bind: signed hello exchange (first traffic, before any pack bytes).
    let offer_hash = sha256_hex(local_sdp.as_bytes());
    let answer_hash = sha256_hex(answer_sdp.as_bytes());
    let (eph_secret, eph_pub) = fresh_ephemeral();
    let payload = HelloPayload {
        session_id,
        role: "teacher".into(),
        eph_pub_hex: hex32(eph_pub.as_bytes()),
        offer_sdp_sha256: offer_hash.clone(),
        answer_sdp_sha256: answer_hash.clone(),
    };
    let envelope = identity
        .sign(payload)
        .map_err(|e| PeerSessionError::Attestation(format!("hello sign: {e}")))?;
    send_control(
        &dc,
        &ControlFrame::Hello(Box::new(HelloFrame {
            identity: identity.public_identity(),
            envelope,
        })),
    )
    .await?;

    let peer_eph = loop {
        match next_control(&mut control_rx, cfg.transfer_timeout, "learner hello").await? {
            ControlFrame::Hello(frame) => {
                break verify_peer_hello(
                    &frame.identity,
                    &frame.envelope,
                    &learner_fp,
                    session_id,
                    "learner",
                    &offer_hash,
                    &answer_hash,
                )?;
            }
            ControlFrame::Failed { error } => {
                return Err(PeerSessionError::LearnerFailed(error));
            }
            _ => continue,
        }
    };
    let ikm = dh_ikm(eph_secret, &peer_eph);

    // 4. Wait for the learner's receiver to be armed.
    loop {
        match next_control(&mut control_rx, cfg.transfer_timeout, "learner ready").await? {
            ControlFrame::Ready => break,
            ControlFrame::Failed { error } => {
                return Err(PeerSessionError::LearnerFailed(error));
            }
            _ => continue,
        }
    }

    // 5. Seal with the broker-vouched fingerprint pair and stream.
    params.provenance.teacher_fingerprint = my_fp.clone();
    params.provenance.learner_fingerprint = PublicKeyFingerprint(learner_fp.clone());
    let (pack_ref, report) = build_and_seal(
        selection,
        params,
        &ikm,
        cfg.max_frame_payload / 2,
        CipherFloor::default(),
    )
    .map_err(|e| PeerSessionError::Transfer(format!("build_and_seal: {e}")))?;

    let rtc = RtcDataChannel::attach(dc.clone(), PACK_SEND_MARK_BYTES);
    let mut transport = PeerTransport::new(
        rtc,
        SendLimits {
            max_buffered_bytes: PACK_SEND_MARK_BYTES,
            max_frame_payload: cfg.max_frame_payload,
            max_chunks: 8192,
        },
    );
    transport
        .mark_open()
        .map_err(|e| PeerSessionError::Transfer(format!("mark_open: {e}")))?;
    send_pack_ref(&mut transport, &pack_ref, cfg.max_frame_payload)
        .await
        .map_err(|e| PeerSessionError::Transfer(format!("send_pack_ref: {e}")))?;

    // 6. Wait for the applied receipt.
    loop {
        match next_control(&mut control_rx, cfg.transfer_timeout, "applied receipt").await? {
            ControlFrame::Applied => {
                send_control(&dc, &ControlFrame::AppliedAck).await?;
                break;
            }
            ControlFrame::Failed { error } => {
                return Err(PeerSessionError::LearnerFailed(error));
            }
            _ => continue,
        }
    }
    loop {
        match next_control(&mut control_rx, cfg.transfer_timeout, "receipt completion").await? {
            ControlFrame::Complete => break,
            ControlFrame::Failed { error } => {
                return Err(PeerSessionError::LearnerFailed(error));
            }
            _ => continue,
        }
    }
    close_quietly(&pc).await;
    Ok(report)
}

// ---------------------------------------------------------------------------
// Learner driver
// ---------------------------------------------------------------------------

/// Run the learner side: accept the offer (vouching this device), connect,
/// bind, receive + apply the pack, and send the applied receipt.
///
/// `remote_id` labels provenance rows for this teacher relationship.
pub async fn run_learner_session<S, ST>(
    api: &S,
    identity: &InstanceSigningIdentity,
    session_id: Uuid,
    store: ST,
    remote_id: Uuid,
    cfg: &PeerSessionConfig,
) -> Result<ReceiverHealth, PeerSessionError>
where
    S: SignalingApi,
    ST: PackApplyStore + Send + Sync + 'static,
{
    let my_fp = identity.public_identity().public_key_fingerprint;
    // 1. Consent (single-use; the broker re-checks mutual contact).
    let view = api.accept(session_id, &my_fp.0).await?;
    let teacher_fp = view.teacher_fingerprint.clone();

    // 2. Connect (answerer, non-trickle).
    let (pc, mut incoming) = build_peer_stack(cfg)?
        .new_peer_connection(ice_servers(cfg)?, pack_channel_policy())
        .await
        .map_err(|e| PeerSessionError::Rtc(format!("new_peer_connection: {e}")))?;
    let (control_tx, mut control_rx) = mpsc::unbounded_channel();
    let router: Arc<InboundRouter<ST>> = InboundRouter::new(control_tx);

    let offer_sdp = poll_signal(
        api,
        session_id,
        cfg,
        cfg.connect_timeout,
        "sdp offer",
        |s| match s {
            BrokerSignal::SdpOffer(sdp) => Some(sdp),
            _ => None,
        },
    )
    .await?;
    let local_sdp = pc.answer(&offer_sdp).await.map_err(PeerSessionError::Rtc)?;
    api.post_signal(session_id, &BrokerSignal::SdpAnswer(local_sdp.clone()))
        .await?;

    let dc = match tokio::time::timeout(cfg.connect_timeout, incoming.next()).await {
        Ok(Some((dc, inbox))) => {
            router.spawn(inbox);
            dc
        }
        _ => {
            close_quietly(&pc).await;
            return Err(PeerSessionError::NatTraversalFailed);
        }
    };
    // The teacher opens one channel. Any further one is closed by the stack,
    // because nothing reads `incoming` after this.
    drop(incoming);
    if !wait_channel_open(&dc, cfg.connect_timeout).await {
        close_quietly(&pc).await;
        return Err(PeerSessionError::NatTraversalFailed);
    }

    // 3. Bind.
    let offer_hash = sha256_hex(offer_sdp.as_bytes());
    let answer_hash = sha256_hex(local_sdp.as_bytes());
    let (eph_secret, eph_pub) = fresh_ephemeral();
    let payload = HelloPayload {
        session_id,
        role: "learner".into(),
        eph_pub_hex: hex32(eph_pub.as_bytes()),
        offer_sdp_sha256: offer_hash.clone(),
        answer_sdp_sha256: answer_hash.clone(),
    };
    let envelope = identity
        .sign(payload)
        .map_err(|e| PeerSessionError::Attestation(format!("hello sign: {e}")))?;
    send_control(
        &dc,
        &ControlFrame::Hello(Box::new(HelloFrame {
            identity: identity.public_identity(),
            envelope,
        })),
    )
    .await?;

    let peer_eph = loop {
        match next_control(&mut control_rx, cfg.transfer_timeout, "teacher hello").await? {
            ControlFrame::Hello(frame) => {
                match verify_peer_hello(
                    &frame.identity,
                    &frame.envelope,
                    &teacher_fp,
                    session_id,
                    "teacher",
                    &offer_hash,
                    &answer_hash,
                ) {
                    Ok(pk) => break pk,
                    Err(e) => {
                        // Tell the teacher (zero pack bytes have flowed) and abort.
                        let _ = send_control(
                            &dc,
                            &ControlFrame::Failed {
                                error: e.to_string(),
                            },
                        )
                        .await;
                        close_quietly(&pc).await;
                        return Err(e);
                    }
                }
            }
            _ => continue,
        }
    };
    let ikm = dh_ikm(eph_secret, &peer_eph);

    // 4. Arm the receiver with the channel-attested fingerprint pair, then
    //    tell the teacher to stream.
    let attestation = ChannelAttestation {
        attested_teacher: PublicKeyFingerprint(teacher_fp),
        attested_learner: my_fp,
        remote_id,
    };
    let receiver = Arc::new(PackReceiver::new(
        store,
        ikm,
        attestation,
        CipherFloor::default(),
        AssemblerLimits {
            max_chunks: 8192,
            max_total_bytes: cfg.max_pack_bytes,
            max_frame_payload: cfg.max_frame_payload,
        },
        cfg.max_frame_payload,
    ));
    router.arm(receiver.clone());
    send_control(&dc, &ControlFrame::Ready).await?;

    // 5. Wait for the pack to apply (bounded), then send the receipt.
    let start = tokio::time::Instant::now();
    let health = loop {
        let health = receiver.health();
        if health.packs_applied >= 1 {
            break health;
        }
        if health.packs_failed >= 1 {
            let error = health
                .last_error
                .clone()
                .unwrap_or_else(|| "pack apply failed".to_string());
            let _ = send_control(
                &dc,
                &ControlFrame::Failed {
                    error: error.clone(),
                },
            )
            .await;
            close_quietly(&pc).await;
            return Err(PeerSessionError::LearnerFailed(error));
        }
        if start.elapsed() > cfg.transfer_timeout {
            close_quietly(&pc).await;
            return Err(PeerSessionError::Timeout("pack transfer"));
        }
        tokio::time::sleep(cfg.poll_interval).await;
    };
    send_control(&dc, &ControlFrame::Applied).await?;
    loop {
        match next_control(
            &mut control_rx,
            cfg.transfer_timeout,
            "receipt acknowledgement",
        )
        .await?
        {
            ControlFrame::AppliedAck => {
                send_control(&dc, &ControlFrame::Complete).await?;
                if !wait_channel_closed(&dc, cfg.transfer_timeout).await {
                    return Err(PeerSessionError::Timeout("session close"));
                }
                break;
            }
            ControlFrame::Failed { error } => {
                return Err(PeerSessionError::LearnerFailed(error));
            }
            _ => continue,
        }
    }
    close_quietly(&pc).await;
    Ok(health)
}

/// A `PackApplyStore` for the teacher-side router type parameter — the teacher
/// never receives pack frames; if one arrives it fails loud.
pub struct NullApplyStore;

impl PackApplyStore for NullApplyStore {
    async fn last_applied(
        &self,
        _pack_id: Uuid,
    ) -> anyhow::Result<Option<crate::learner_ingest::AppliedVersion>> {
        anyhow::bail!("teacher side never applies packs")
    }
    async fn stage(&self, _staged: &crate::learner_ingest::StagedPack) -> anyhow::Result<()> {
        anyhow::bail!("teacher side never applies packs")
    }
    async fn flip(
        &self,
        _staged: &crate::learner_ingest::StagedPack,
    ) -> anyhow::Result<crate::learner_ingest::FlipOutcome> {
        anyhow::bail!("teacher side never applies packs")
    }
}

/// Wait for a data channel to be open. The stack publishes the channel's
/// state on a watch, so an open that happened before this call is seen.
async fn wait_channel_open(dc: &RtcChannel, deadline: Duration) -> bool {
    match dc.wait_open(deadline).await {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, "pack channel did not open");
            false
        }
    }
}

/// Wait for the peer to close after the final receipt handshake. The learner
/// must keep the channel alive after sending `Complete`; closing immediately
/// can discard that last control frame before the teacher receives it.
async fn wait_channel_closed(dc: &RtcChannel, deadline: Duration) -> bool {
    dc.wait_closed(deadline).await
}

async fn close_quietly(pc: &RtcPeer) {
    if let Err(e) = pc.close().await {
        tracing::debug!(error = %e, "peer connection close");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrosa_memory_core::remote_identity::InstanceId;

    /// The regression this exists for: a compiled-in ICE server sent every
    /// peer's address to Google with nothing configured, chosen, or visible
    /// to an operator. The only source of an ICE server is now the
    /// authenticated gateway's advertisement — see `ice_config`.
    #[test]
    fn the_default_config_carries_no_ice_server() {
        assert!(
            PeerSessionConfig::default().stun_urls.is_empty(),
            "a peer session must not gather ICE candidates against a server nobody configured"
        );
    }

    /// A gateway that has not advertised a STUN server yet degrades to host
    /// candidates rather than refusing to build a configuration.
    #[test]
    fn an_empty_stun_advertisement_resolves_to_a_configuration() {
        let config = PeerSessionConfig::default();
        let resolved = ice_servers(&config);
        assert!(resolved.is_ok());
        assert!(resolved.unwrap().iter().all(|s| s.urls.is_empty()));
    }

    /// The pack session's stack, pinned field by field: what it built before
    /// the stack had one constructor.
    #[test]
    fn peer_profile_is_pinned() {
        let cfg = PeerSessionConfig::default();
        assert_eq!(
            peer_profile(&cfg),
            PeerProfile {
                families: AddressFamilies::Ipv4,
                loopback: cfg.allow_loopback,
                ice_timeouts: None,
                gathering: Gathering::AllInterfaces,
            }
        );
        let looped = PeerSessionConfig {
            allow_loopback: true,
            ..Default::default()
        };
        assert!(peer_profile(&looped).loopback);
    }

    /// TURN is a separate, paid relay path and is refused here even when a
    /// caller populates it directly.
    #[test]
    fn ice_servers_refuses_a_turn_url() {
        let config = PeerSessionConfig {
            stun_urls: vec!["turn:relay.example.com:3478".to_owned()],
            ..Default::default()
        };
        assert!(ice_servers(&config).is_err());
    }

    fn identity(seed: u128) -> InstanceSigningIdentity {
        InstanceSigningIdentity::generate(InstanceId(Uuid::from_u128(seed)))
    }

    fn hello(
        id: &InstanceSigningIdentity,
        session: Uuid,
        role: &str,
        eph: &x25519_dalek::PublicKey,
        offer_hash: &str,
        answer_hash: &str,
    ) -> (InstancePublicIdentity, SignedEnvelope<HelloPayload>) {
        let payload = HelloPayload {
            session_id: session,
            role: role.into(),
            eph_pub_hex: hex32(eph.as_bytes()),
            offer_sdp_sha256: offer_hash.into(),
            answer_sdp_sha256: answer_hash.into(),
        };
        let envelope = id.sign(payload).expect("sign");
        (id.public_identity(), envelope)
    }

    #[test]
    fn hello_verification_accepts_the_genuine_peer() {
        let session = Uuid::new_v4();
        let learner = identity(1);
        let (eph_secret, eph_pub) = fresh_ephemeral();
        let vouched = learner.public_identity().public_key_fingerprint.0;
        let (pid, env) = hello(&learner, session, "learner", &eph_pub, "oh", "ah");
        let got = verify_peer_hello(&pid, &env, &vouched, session, "learner", "oh", "ah")
            .expect("verify");
        assert_eq!(got.as_bytes(), eph_pub.as_bytes());
        // And the DH agrees from both directions.
        let (peer_secret, peer_pub) = fresh_ephemeral();
        let a = dh_ikm(eph_secret, &peer_pub);
        let b = dh_ikm(peer_secret, &eph_pub);
        assert_eq!(a.expose(), b.expose());
    }

    #[test]
    fn hello_verification_rejects_wrong_identity_session_role_and_binding() {
        let session = Uuid::new_v4();
        let learner = identity(1);
        let mallory = identity(2);
        let (_, eph_pub) = fresh_ephemeral();
        let vouched = learner.public_identity().public_key_fingerprint.0;

        // Mallory's identity does not hash to the vouched fingerprint.
        let (pid, env) = hello(&mallory, session, "learner", &eph_pub, "oh", "ah");
        assert!(matches!(
            verify_peer_hello(&pid, &env, &vouched, session, "learner", "oh", "ah"),
            Err(PeerSessionError::Attestation(_))
        ));

        // Wrong session.
        let (pid, env) = hello(&learner, Uuid::new_v4(), "learner", &eph_pub, "oh", "ah");
        assert!(matches!(
            verify_peer_hello(&pid, &env, &vouched, session, "learner", "oh", "ah"),
            Err(PeerSessionError::Attestation(_))
        ));

        // Wrong role.
        let (pid, env) = hello(&learner, session, "teacher", &eph_pub, "oh", "ah");
        assert!(matches!(
            verify_peer_hello(&pid, &env, &vouched, session, "learner", "oh", "ah"),
            Err(PeerSessionError::Attestation(_))
        ));

        // SDP binding mismatch (a DTLS-terminating middlebox).
        let (pid, env) = hello(&learner, session, "learner", &eph_pub, "OTHER", "ah");
        assert!(matches!(
            verify_peer_hello(&pid, &env, &vouched, session, "learner", "oh", "ah"),
            Err(PeerSessionError::Attestation(_))
        ));

        // Tampered payload breaks the signature.
        let (pid, mut env) = hello(&learner, session, "learner", &eph_pub, "oh", "ah");
        env.payload.answer_sdp_sha256 = "tampered".into();
        assert!(matches!(
            verify_peer_hello(&pid, &env, &vouched, session, "learner", "oh", "ah"),
            Err(PeerSessionError::Attestation(_))
        ));
    }

    #[test]
    fn ephemeral_key_hex_roundtrips_and_rejects_garbage() {
        let (_, pk) = fresh_ephemeral();
        let hex = hex32(pk.as_bytes());
        let back = parse_hex32(&hex).expect("parse");
        assert_eq!(&back, pk.as_bytes());
        assert!(parse_hex32("zz").is_err());
        assert!(parse_hex32(&"zz".repeat(32)).is_err());
    }
}
