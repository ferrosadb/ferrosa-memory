//! The one way to build the WebRTC stack a control-carrying peer connection
//! comes from, and the only public file that names the WebRTC library's
//! peer-connection and data-channel types.
//!
//! [`ControlSettingEngine`](crate::settings::ControlSettingEngine) made
//! the packet budget impossible to forget. Each caller still assembled the
//! rest by hand: a `MediaEngine`, the default interceptors, the mDNS mode, the
//! candidate families, and finally the connection builder. Behind this module a
//! caller says WHAT its connection needs, as a
//! [`PeerProfile`](crate::stack::PeerProfile), and names none of the
//! library's construction types; moving the library is then a change to this
//! file rather than to every caller. That is how the 0.17 fork became the
//! registry's 0.21 without a caller changing shape.
//!
//! The same holds after construction. A caller holds an
//! [`RtcPeer`](crate::stack::RtcPeer) and its
//! [`RtcChannel`](crate::stack::RtcChannel)s, never the library's
//! connection. webrtc 0.21 delivers a connection's events through ONE handler
//! fixed when it is built, and a data channel's through a `poll()` that must be
//! driven: an unpolled channel throttles the association every other channel
//! shares. So every channel this module hands out has its own pump, and every
//! event a caller needs is published here on a channel or a watch: the peer's
//! state, the channels the remote opens, each channel's state and messages.
//!
//! Send pacing is the library's own send-buffer limit. A connection is built
//! with a send mark; a channel's outstanding bytes (handed to it and not yet
//! acknowledged) are held to it, and
//! [`RtcChannel::room`](crate::stack::RtcChannel::room) waits, level
//! triggered, until they are under it. 0.21's buffered-amount-low event follows
//! SCTP's post-packetization count, which can sit under a threshold while the
//! outstanding count is still over it, so pacing on that edge could stall; the
//! level cannot.
//!
//! What a profile can express is what the callers actually differ on. What
//! they all share is fixed here and not configurable: the budget, the default
//! interceptors, mDNS candidates off, RTCP multiplexed, and a bound on ICE
//! gathering.
//!
//! [`PeerStack::build`](crate::stack::PeerStack::build) registers no codec.
//! Media is not a capability of this crate, which is public: it names no codec,
//! track or sample type. A caller that needs its connections to carry more
//! builds the stack with its own [`EngineSource`](crate::stack::EngineSource)
//! and reaches the connection through
//! [`RtcPeer::peer_connection`](crate::stack::RtcPeer::peer_connection); this
//! crate never inspects what that caller registers or adds. Such a source also
//! wraps the connection's event handler
//! ([`EngineSource::events`](crate::stack::EngineSource::events)), so a stream
//! the remote sends and nothing consumes is counted
//! ([`RtcPeer::unhandled_remote_streams`](crate::stack::RtcPeer::unhandled_remote_streams))
//! and logged once, not dropped without a line.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use bytes::BytesMut;
use rtc::ice::mdns::MulticastDnsMode;
use rtc::ice::network_type::NetworkType;
use tokio::sync::{mpsc, watch};
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelState};
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCConfigurationBuilder, RTCIceCandidateInit, RTCIceCandidateType, RTCIceGatheringState,
    RTCIceServer, RTCPeerConnectionIceEvent, RTCPeerConnectionState, RTCRtcpMuxPolicy,
    RTCSessionDescription, Registry, SettingEngine, SettingEngineBuilder,
    register_default_interceptors,
};
use webrtc::runtime::{Runtime, TokioRuntime};

use super::budget::ControlPathBudget;
use super::gather_policy::{
    CandidateCounts, GatherExpect, GatherStep, gather_step, usable_interface,
};
use super::settings::ControlSettingEngine;
use super::trickle::{self, TrickledCandidate};

/// The most local candidates a connection records for trickling.
///
/// Gathering produces one per usable interface and server, a few dozen at
/// most; the measured VM gathered fifteen. Past this the rest are not recorded,
/// which is logged once, and the SDP still carries what was gathered before it
/// was sent.
const LOCAL_CANDIDATE_CAP: usize = 128;

/// How long ICE gathering may take before an offer or answer is refused.
///
/// The broker relays one offer and one answer, so the candidates have to be in
/// the SDP. A wait with no bound hung its caller with nothing to report when a
/// gatherer never finished; thirty seconds is the session's own connect bound,
/// and a host that cannot gather in that time is not going to connect either.
pub const GATHER_TIMEOUT: Duration = Duration::from_secs(30);

/// How many remote-opened channels wait to be accepted.
///
/// A session expects one. A peer that opens more than this before the first is
/// accepted is not doing anything this system serves, and the excess is closed
/// rather than queued.
const INCOMING_CHANNELS: usize = 4;

/// Which address families ICE gathers candidates on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressFamilies {
    /// IPv4 only.
    Ipv4,
    /// Both: a phone on the same IPv6 /64 is the most reliable direct pair.
    Ipv4AndIpv6,
}

/// Which local interfaces ICE may gather on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gathering {
    /// Every interface the host has.
    AllInterfaces,
    /// None at all: the shape a descriptor-exhausted host produces, without
    /// exhausting anything. For tests. The library binds no socket, so the
    /// connection is refused when it is built, by name, as it is on a host
    /// that has run out of descriptors.
    NoInterfaces,
}

/// ICE liveness timers, for a connection whose normal state is idle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IceTimeouts {
    /// Silence before the connection is reported disconnected.
    pub disconnected: Duration,
    /// Silence before it is reported failed.
    pub failed: Duration,
    /// How often an idle path is kept warm.
    pub keepalive: Duration,
}

/// What one kind of peer connection needs from the stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerProfile {
    /// The address families gathered.
    pub families: AddressFamilies,
    /// Offer the loopback candidate, for a same-host peer.
    pub loopback: bool,
    /// `None` keeps the library's timers.
    pub ice_timeouts: Option<IceTimeouts>,
    /// Which interfaces may be gathered on.
    pub gathering: Gathering,
}

/// One ICE server a peer connection may use.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IceServer {
    /// `stun:`/`turn:` URLs.
    pub urls: Vec<String>,
    /// Empty when the server needs none.
    pub username: String,
    /// Empty when the server needs none.
    pub credential: String,
}

/// A peer connection's state, as this system sees it.
///
/// The library's own state enum, renamed so callers do not import it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerState {
    /// Not yet reported by the library.
    Unspecified,
    /// Created, nothing negotiated.
    New,
    /// ICE or DTLS in progress.
    Connecting,
    /// Usable.
    Connected,
    /// Lost, and may come back.
    Disconnected,
    /// Lost for good.
    Failed,
    /// Closed by either end.
    Closed,
}

impl PeerState {
    /// The connection is over and will not recover.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Failed | Self::Closed)
    }
}

impl From<RTCPeerConnectionState> for PeerState {
    fn from(state: RTCPeerConnectionState) -> Self {
        match state {
            RTCPeerConnectionState::Unspecified => Self::Unspecified,
            RTCPeerConnectionState::New => Self::New,
            RTCPeerConnectionState::Connecting => Self::Connecting,
            RTCPeerConnectionState::Connected => Self::Connected,
            RTCPeerConnectionState::Disconnected => Self::Disconnected,
            RTCPeerConnectionState::Failed => Self::Failed,
            RTCPeerConnectionState::Closed => Self::Closed,
            // The enum is non-exhaustive. A state this code does not know is
            // not one it can act on, so it reads as not yet reported.
            _ => Self::Unspecified,
        }
    }
}

/// A data channel's state, as this system sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelState {
    /// Created or announced, not yet usable.
    Connecting,
    /// Usable.
    Open,
    /// Closing: nothing more will be accepted for sending.
    Closing,
    /// Closed by either end, or with its connection.
    Closed,
}

impl ChannelState {
    /// Nothing more can be sent.
    #[must_use]
    pub fn is_closing_or_closed(self) -> bool {
        matches!(self, Self::Closing | Self::Closed)
    }
}

impl From<RTCDataChannelState> for ChannelState {
    fn from(state: RTCDataChannelState) -> Self {
        match state {
            RTCDataChannelState::Connecting => Self::Connecting,
            RTCDataChannelState::Open => Self::Open,
            RTCDataChannelState::Closing => Self::Closing,
            RTCDataChannelState::Closed => Self::Closed,
            // Non-exhaustive. An unknown state is not a usable one: a caller
            // waiting for open times out by name rather than sending into it.
            _ => Self::Connecting,
        }
    }
}

/// What a channel does when its consumer falls behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overflow {
    /// Close the channel. For a channel whose consumer must keep up, where a
    /// growing backlog means something is wrong and the session should end
    /// by name rather than slow down.
    CloseChannel,
    /// Stop reading until the consumer catches up. The backlog stays in the
    /// transport, so a fast peer is slowed rather than dropped.
    Backpressure,
}

/// How inbound messages are queued between the transport and their consumer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InboundPolicy {
    /// Messages held for the consumer. Must be at least one.
    pub capacity: usize,
    /// What happens when they are not collected.
    pub overflow: Overflow,
}

/// How a connection's channels are fed and drained.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelPolicy {
    /// How inbound messages queue for their consumer.
    pub inbound: InboundPolicy,
    /// The most bytes a channel holds outstanding, handed to it and not yet
    /// acknowledged, before [`RtcChannel::room`] waits and a send blocks.
    /// Must be at least one. A single message larger than this is still sent
    /// once the channel is empty.
    pub send_mark: usize,
}

/// One inbound message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelMessage {
    /// Sent as text rather than binary.
    pub is_text: bool,
    /// The message, whole: one data-channel message is one of these.
    pub data: Vec<u8>,
}

/// Why a channel's inbox delivers nothing more.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InboxEnd {
    /// The channel closed, from either end or with its connection.
    Closed,
    /// The consumer fell behind a [`Overflow::CloseChannel`] channel, and this
    /// side closed it.
    Overflowed,
}

impl std::fmt::Display for InboxEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => f.write_str("the data channel closed"),
            Self::Overflowed => {
                f.write_str("the data channel was closed because its consumer fell behind the peer")
            }
        }
    }
}

/// What every handle on one channel shares.
struct ChannelHandle {
    channel: Arc<dyn DataChannel>,
    label: String,
    state: watch::Receiver<ChannelState>,
}

/// A data channel.
///
/// Cheap to clone. Its messages are not here: they go to the one
/// [`ChannelInbox`] handed out with it, so there is exactly one consumer.
#[derive(Clone)]
pub struct RtcChannel {
    handle: Arc<ChannelHandle>,
}

/// A handle on a channel that does not keep it alive.
///
/// For background work, such as a drain watch, that must end when every
/// [`RtcChannel`] on the channel has gone rather than outlive them. The
/// channel's own pump runs until the channel closes either way.
#[derive(Clone)]
pub struct WeakRtcChannel {
    handle: Weak<ChannelHandle>,
}

impl WeakRtcChannel {
    /// The channel, while something else still holds it.
    #[must_use]
    pub fn upgrade(&self) -> Option<RtcChannel> {
        self.handle.upgrade().map(|handle| RtcChannel { handle })
    }
}

/// The one consumer of a channel's messages.
pub struct ChannelInbox {
    messages: mpsc::Receiver<ChannelMessage>,
    state: watch::Receiver<ChannelState>,
    overflowed: Arc<AtomicBool>,
}

impl ChannelInbox {
    /// The next message, or why there will be no more.
    ///
    /// Messages that arrived before the channel closed are delivered first.
    pub async fn recv(&mut self) -> Result<ChannelMessage, InboxEnd> {
        let overflowed = Arc::clone(&self.overflowed);
        let end = move || {
            if overflowed.load(Ordering::Acquire) {
                InboxEnd::Overflowed
            } else {
                InboxEnd::Closed
            }
        };
        tokio::select! {
            biased;
            message = self.messages.recv() => message.ok_or_else(end),
            _closed = self.state.wait_for(|state| *state == ChannelState::Closed) => {
                // Drain what was queued before the close.
                self.messages.try_recv().map_err(|_| end())
            }
        }
    }
}

/// The task that drives one channel's `poll()` and publishes what it says.
///
/// It holds the channel, not a handle on it, so it runs until the channel
/// closes whether or not anyone still holds an [`RtcChannel`]: an unpolled
/// channel throttles its association. It ends when the channel closes, from
/// either end or with its connection, so it is not a leak.
struct ChannelPump {
    channel: Arc<dyn DataChannel>,
    label: String,
    state: watch::Sender<ChannelState>,
    messages: mpsc::Sender<ChannelMessage>,
    overflow: Overflow,
    overflowed: Arc<AtomicBool>,
    /// Set once nothing collects the inbox, so the drop is said once.
    abandoned: bool,
}

impl ChannelPump {
    async fn run(mut self) {
        while let Some(event) = self.channel.poll().await {
            match event {
                DataChannelEvent::OnOpen => {
                    self.state.send_replace(ChannelState::Open);
                }
                DataChannelEvent::OnClosing => {
                    self.state.send_replace(ChannelState::Closing);
                }
                DataChannelEvent::OnClose => break,
                DataChannelEvent::OnError => {
                    // The event carries no detail. Once per occurrence; an
                    // error event is not per message.
                    tracing::warn!(channel = %self.label, "data channel reported an error");
                }
                DataChannelEvent::OnMessage(message) => {
                    self.deliver(ChannelMessage {
                        is_text: message.is_string,
                        data: message.data.to_vec(),
                    })
                    .await;
                }
                // Buffered-amount edges: pacing is the send-buffer limit's,
                // through `room`, not these.
                _ => {}
            }
        }
        // `send_replace`: the state matters even with nobody subscribed.
        self.state.send_replace(ChannelState::Closed);
    }

    async fn deliver(&mut self, message: ChannelMessage) {
        let undelivered = match self.overflow {
            Overflow::Backpressure => self.messages.send(message).await.is_err(),
            Overflow::CloseChannel => match self.messages.try_send(message) {
                Ok(()) => false,
                Err(mpsc::error::TrySendError::Closed(_)) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    self.close_overflowed().await;
                    false
                }
            },
        };
        if undelivered && !self.abandoned {
            // The edge, once: the consumer dropped its inbox while the peer
            // kept sending. The channel is still drained, so the association
            // is not throttled behind it.
            self.abandoned = true;
            tracing::warn!(
                channel = %self.label,
                "dropping inbound messages: nothing collects this data channel's inbox"
            );
        }
    }

    async fn close_overflowed(&self) {
        if self.overflowed.swap(true, Ordering::AcqRel) {
            return;
        }
        // The edge, once; the inbox reports it by name.
        tracing::warn!(
            channel = %self.label,
            "closing data channel: its consumer fell behind the peer"
        );
        if let Err(error) = self.channel.close().await {
            tracing::warn!(
                channel = %self.label,
                %error,
                "closing an overflowed data channel failed"
            );
        }
    }
}

impl RtcChannel {
    /// Publish a library channel's events, for its one consumer, and start
    /// the pump that drives them.
    async fn wrap(
        channel: Arc<dyn DataChannel>,
        policy: InboundPolicy,
    ) -> Result<(Self, ChannelInbox), String> {
        let label = channel
            .label()
            .await
            .map_err(|error| format!("data channel gone before it was read: {error}"))?;
        let initial = channel
            .ready_state()
            .await
            .map_err(|error| format!("data channel {label:?} gone before it was read: {error}"))?;
        let (state_tx, state) = watch::channel(ChannelState::from(initial));
        let (messages_tx, messages) = mpsc::channel(policy.capacity);
        let overflowed = Arc::new(AtomicBool::new(false));
        tokio::spawn(
            ChannelPump {
                channel: Arc::clone(&channel),
                label: label.clone(),
                state: state_tx,
                messages: messages_tx,
                overflow: policy.overflow,
                overflowed: Arc::clone(&overflowed),
                abandoned: false,
            }
            .run(),
        );
        let inbox = ChannelInbox {
            messages,
            state: state.clone(),
            overflowed,
        };
        let handle = Arc::new(ChannelHandle {
            channel,
            label,
            state,
        });
        Ok((Self { handle }, inbox))
    }

    /// The channel's label.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.handle.label
    }

    /// A subscription to the channel's state.
    #[must_use]
    pub fn state(&self) -> watch::Receiver<ChannelState> {
        self.handle.state.clone()
    }

    /// The channel's state now.
    #[must_use]
    pub fn current_state(&self) -> ChannelState {
        *self.handle.state.borrow()
    }

    /// Wait until the channel is open, for at most `deadline`.
    ///
    /// # Errors
    /// When the deadline passes, or the channel closes first.
    pub async fn wait_open(&self, deadline: Duration) -> Result<(), String> {
        let mut state = self.state();
        let opened = tokio::time::timeout(
            deadline,
            state.wait_for(|state| *state == ChannelState::Open || state.is_closing_or_closed()),
        )
        .await
        .map_err(|_| {
            format!(
                "data channel {:?} did not open within {} ms",
                self.label(),
                deadline.as_millis()
            )
        })?
        .map_err(|_| {
            format!(
                "data channel {:?} was dropped before it opened",
                self.label()
            )
        })?;
        if *opened == ChannelState::Open {
            Ok(())
        } else {
            Err(format!(
                "data channel {:?} closed before it opened",
                self.label()
            ))
        }
    }

    /// Wait until the channel has closed, for at most `deadline`. `false` when
    /// it is still open at the deadline.
    pub async fn wait_closed(&self, deadline: Duration) -> bool {
        let mut state = self.state();
        matches!(
            tokio::time::timeout(
                deadline,
                state.wait_for(|state| *state == ChannelState::Closed)
            )
            .await,
            Ok(Ok(_)) | Ok(Err(_))
        )
    }

    /// Send one text message; the bytes the channel accepted.
    ///
    /// Waits first while the channel holds its connection's send mark.
    ///
    /// # Errors
    /// The library refusing the write, by its own message: a closing or
    /// closed channel is one.
    pub async fn send_text(&self, text: &str) -> Result<usize, String> {
        self.handle
            .channel
            .send_text(text)
            .await
            .map(|()| text.len())
            .map_err(|error| error.to_string())
    }

    /// Send one binary message; the bytes the channel accepted.
    ///
    /// Waits first while the channel holds its connection's send mark.
    ///
    /// # Errors
    /// The library refusing the write, by its own message: a closing or
    /// closed channel is one.
    pub async fn send_bytes(&self, data: &[u8]) -> Result<usize, String> {
        self.handle
            .channel
            .send(BytesMut::from(data))
            .await
            .map(|()| data.len())
            .map_err(|error| error.to_string())
    }

    /// Bytes handed to the channel and not yet acknowledged by the peer.
    ///
    /// # Errors
    /// The channel or its connection having gone, by the library's own
    /// message. A closed channel has no count, not a count of zero: what it
    /// still held when it closed was never delivered.
    pub async fn buffered(&self) -> Result<usize, String> {
        self.handle
            .channel
            .outstanding_bytes()
            .await
            .map_err(|error| error.to_string())
    }

    /// Wait until the channel holds less than its connection's send mark.
    ///
    /// Level triggered: it resolves at once when there is room already, so
    /// there is no edge to miss between reading [`Self::buffered`] and waiting.
    ///
    /// # Errors
    /// The channel or its connection closing, by the library's own message.
    pub async fn room(&self) -> Result<(), String> {
        self.handle
            .channel
            .writable()
            .await
            .map_err(|error| error.to_string())
    }

    /// Close the channel.
    ///
    /// # Errors
    /// The library refusing, by its own message.
    pub async fn close(&self) -> Result<(), String> {
        self.handle
            .channel
            .close()
            .await
            .map_err(|error| error.to_string())
    }

    /// A handle that does not keep the channel alive.
    #[must_use]
    pub fn downgrade(&self) -> WeakRtcChannel {
        WeakRtcChannel {
            handle: Arc::downgrade(&self.handle),
        }
    }
}

/// Channels the remote peer opens, in order.
///
/// Handed out once, with the connection. A peer that holds no
/// `IncomingChannels` (the offering side, which opens its own) has every
/// channel the remote opens closed, rather than left unread: an unread channel
/// is a way to put traffic on the connection that skips whatever the accepted
/// one checks, and it throttles the association.
pub struct IncomingChannels {
    channels: mpsc::Receiver<(RtcChannel, ChannelInbox)>,
}

impl IncomingChannels {
    /// The next channel the remote opens, or `None` when the connection is
    /// gone.
    pub async fn next(&mut self) -> Option<(RtcChannel, ChannelInbox)> {
        self.channels.recv().await
    }
}

/// How an offer is produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OfferGathering {
    /// Wait for ICE gathering, so the offer carries every candidate. A first
    /// offer, relayed by a broker with no trickle.
    Complete,
    /// Offer at once. A renegotiation on an established connection reuses its
    /// transport, so there is nothing new to gather.
    None,
}

/// Where a stack's connections get their media engine and interceptors.
///
/// The library's builder consumes both, so every connection asks for a fresh
/// pair. [`DataOnly`], which [`PeerStack::build`] uses, registers no codec. A
/// caller that needs its connections to carry anything else implements this
/// itself; the stack hands what it returns to the library and never inspects
/// it.
pub trait EngineSource: Send + Sync + std::fmt::Debug {
    /// A media engine and interceptor registry for one new connection.
    ///
    /// # Errors
    /// The library refusing a registration, by its own message.
    fn engines(&self) -> Result<(MediaEngine, Registry), String>;

    /// The one event handler a new connection is built with, given the
    /// stack's own.
    ///
    /// The library takes a single handler per connection. The stack's handles
    /// every event this crate publishes and nothing else, so a source whose
    /// engines let the remote send what this crate does not carry wraps it:
    /// the wrapper forwards EVERY event to `stack_events` and records each
    /// remote stream it does not consume on `unhandled`, which
    /// [`RtcPeer::unhandled_remote_streams`] reports. The default is the
    /// stack's handler alone, which is all [`DataOnly`] needs: with no codec
    /// registered, the remote has no stream to send.
    fn events(
        &self,
        stack_events: Arc<dyn PeerConnectionEventHandler>,
        _unhandled: UnhandledStreams,
    ) -> Arc<dyn PeerConnectionEventHandler> {
        stack_events
    }
}

/// Remote streams a connection received that nothing on this side consumes.
///
/// Counted, never silently dropped: the first one on a connection is logged,
/// the rest are counted (one line per connection however many arrive), and
/// [`RtcPeer::unhandled_remote_streams`] reads the count. Cheap to clone;
/// every clone is the same count.
#[derive(Clone, Debug, Default)]
pub struct UnhandledStreams(Arc<AtomicU64>);

impl UnhandledStreams {
    /// Record one stream the remote sent and this side ignores.
    pub fn record(&self) {
        let count = self.0.fetch_add(1, Ordering::Relaxed) + 1;
        if count == 1 {
            tracing::warn!(
                "ignoring a stream the remote sent: this side consumes none; \
                 later ones on this connection are counted, not logged"
            );
        }
    }

    /// How many have been recorded.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// The engines of a data-channel-only connection: the default interceptors and
/// no codec, so an offer carries none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DataOnly;

impl EngineSource for DataOnly {
    fn engines(&self) -> Result<(MediaEngine, Registry), String> {
        let mut media = MediaEngine::default();
        let registry = register_default_interceptors(Registry::new(), &mut media)
            .map_err(|error| format!("interceptors: {error}"))?;
        Ok((media, registry))
    }
}

/// The one event handler a connection gets, fixed when it is built.
///
/// Every method returns at once: they run on the connection's driver, so
/// anything that waits, such as reading an arriving channel's label, is
/// spawned.
struct PeerEvents {
    state: Arc<watch::Sender<PeerState>>,
    gathering: watch::Sender<RTCIceGatheringState>,
    /// Candidates gathered so far, by type, for [`RtcPeer::wait_gathered`].
    candidates: watch::Sender<CandidateCounts>,
    /// Every local candidate's attribute (`candidate:…`), in gathering order,
    /// for [`LateCandidates`]. Bounded by [`LOCAL_CANDIDATE_CAP`].
    local: watch::Sender<Vec<String>>,
    incoming: mpsc::Sender<(RtcChannel, ChannelInbox)>,
    inbound: InboundPolicy,
    refused: Arc<AtomicU64>,
}

impl PeerEvents {
    fn record_local(&self, event: &RTCPeerConnectionIceEvent) {
        let attribute = match event.candidate.to_json() {
            Ok(init) => init.candidate,
            Err(error) => {
                // Counted below all the same; only trickling loses it, and the
                // SDP still carries it if it arrived before the SDP was read.
                tracing::warn!(%error, "a gathered candidate could not be serialized for trickling");
                return;
            }
        };
        self.local.send_if_modified(|local| {
            if local.len() < LOCAL_CANDIDATE_CAP {
                local.push(attribute);
                return true;
            }
            if local.len() == LOCAL_CANDIDATE_CAP {
                tracing::warn!(
                    cap = LOCAL_CANDIDATE_CAP,
                    "gathering produced more candidates than are recorded for trickling; \
                     later ones reach the far side only if they are in the SDP"
                );
                // A sentinel past the cap so the warning is said once.
                local.push(String::new());
            }
            false
        });
    }
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for PeerEvents {
    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        // `send_replace`, not `send`: a state change matters even while
        // nobody is subscribed, and `send` fails with no receivers.
        self.state.send_replace(PeerState::from(state));
    }

    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        self.gathering.send_replace(state);
    }

    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        let typ = event.candidate.typ;
        self.candidates.send_modify(|counts| match typ {
            RTCIceCandidateType::Host => counts.host += 1,
            RTCIceCandidateType::Srflx => counts.srflx += 1,
            RTCIceCandidateType::Prflx => counts.prflx += 1,
            RTCIceCandidateType::Relay => counts.relay += 1,
            // `Unspecified`, or a type a later stack adds. Counting it as
            // nothing keeps it from satisfying an expectation it cannot meet.
            _ => {}
        });
        self.record_local(&event);
    }

    async fn on_data_channel(&self, channel: Arc<dyn DataChannel>) {
        let incoming = self.incoming.clone();
        let refused = Arc::clone(&self.refused);
        let inbound = self.inbound;
        tokio::spawn(async move {
            let wrapped = match RtcChannel::wrap(Arc::clone(&channel), inbound).await {
                Ok(wrapped) => wrapped,
                Err(error) => {
                    tracing::warn!(%error, "a data channel the remote opened could not be read");
                    return;
                }
            };
            let label = wrapped.0.label().to_owned();
            if incoming.try_send(wrapped).is_err() {
                let count = refused.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    channel = %label,
                    refused = count,
                    "closing a data channel the remote opened: nothing on this side accepts it"
                );
                if let Err(error) = channel.close().await {
                    tracing::warn!(channel = %label, %error, "closing a refused data channel failed");
                }
            }
        });
    }
}

/// The local candidates an early answer did not carry, for trickling.
///
/// Yields each candidate gathered after the answer was read, and ends when
/// gathering completes or the connection goes away. Gathering can run for
/// seconds when a STUN address never answers, so the sender bounds its wait
/// and stops when the session is bound; nothing after that needs a candidate.
pub struct LateCandidates {
    sdp: String,
    ufrag: String,
    mid: Option<String>,
    local: watch::Receiver<Vec<String>>,
    gathering: watch::Receiver<RTCIceGatheringState>,
    /// How far into `local` this feed has read.
    next: usize,
}

impl LateCandidates {
    /// The next candidate the answer did not carry, or `None` once gathering
    /// is over and every later candidate has been yielded.
    pub async fn next(&mut self) -> Option<TrickledCandidate> {
        // Bounded: each pass yields, consumes a recorded candidate, or waits
        // for a change, and gathering records at most LOCAL_CANDIDATE_CAP.
        loop {
            if let Some(candidate) = self.next_recorded() {
                return Some(candidate);
            }
            if *self.gathering.borrow_and_update() == RTCIceGatheringState::Complete {
                // One last read: the final candidate and `Complete` can land
                // between the read above and this check.
                return self.next_recorded();
            }
            tokio::select! {
                changed = self.local.changed() => if changed.is_err() { return None },
                changed = self.gathering.changed() => if changed.is_err() { return None },
            }
        }
    }

    fn next_recorded(&mut self) -> Option<TrickledCandidate> {
        let local = self.local.borrow_and_update();
        while let Some(attribute) = local.get(self.next) {
            self.next += 1;
            // The empty sentinel past the cap, and the ones the SDP has.
            if attribute.is_empty() || trickle::sdp_carries(&self.sdp, attribute) {
                continue;
            }
            return Some(TrickledCandidate {
                ufrag: self.ufrag.clone(),
                mid: self.mid.clone(),
                candidate: attribute.clone(),
            });
        }
        None
    }
}

/// A peer connection and the one subscription to each of its events.
///
/// Cheap to clone; every clone is the same connection.
#[derive(Clone)]
pub struct RtcPeer {
    connection: Arc<dyn PeerConnection>,
    /// Shared with the handler. `close` publishes `Closed` itself: the
    /// library stops its driver on close and may never report the state.
    state: Arc<watch::Sender<PeerState>>,
    gathering: watch::Receiver<RTCIceGatheringState>,
    candidates: watch::Receiver<CandidateCounts>,
    local: watch::Receiver<Vec<String>>,
    /// Which candidate types the ICE servers can produce.
    gather_expect: GatherExpect,
    inbound: InboundPolicy,
    /// Shared with the stack's [`EngineSource`] wrapper, if it has one.
    unhandled: UnhandledStreams,
}

impl RtcPeer {
    /// A subscription to the connection's state.
    #[must_use]
    pub fn state(&self) -> watch::Receiver<PeerState> {
        self.state.subscribe()
    }

    /// How many streams the remote sent on this connection that nothing on
    /// this side consumes. See [`UnhandledStreams`].
    #[must_use]
    pub fn unhandled_remote_streams(&self) -> u64 {
        self.unhandled.count()
    }

    /// Whether two handles are the same connection.
    #[must_use]
    pub fn same_connection(&self, other: &Self) -> bool {
        std::ptr::addr_eq(
            Arc::as_ptr(&self.connection),
            Arc::as_ptr(&other.connection),
        )
    }

    /// Open a channel to the remote.
    ///
    /// # Errors
    /// The library refusing, by its own message.
    pub async fn create_channel(&self, label: &str) -> Result<(RtcChannel, ChannelInbox), String> {
        let channel = self
            .connection
            .create_data_channel(label, None)
            .await
            .map_err(|error| format!("create data channel {label:?}: {error}"))?;
        RtcChannel::wrap(channel, self.inbound).await
    }

    /// Make an offer, apply it locally, and return its SDP.
    ///
    /// # Errors
    /// The library refusing a step, or gathering outlasting [`GATHER_TIMEOUT`].
    pub async fn offer(&self, gathering: OfferGathering) -> Result<String, String> {
        let offer = self
            .connection
            .create_offer(None)
            .await
            .map_err(|error| format!("create offer: {error}"))?;
        self.connection
            .set_local_description(offer)
            .await
            .map_err(|error| format!("set local offer: {error}"))?;
        if gathering == OfferGathering::Complete {
            self.wait_gathered().await?;
        }
        self.local_sdp("offer").await
    }

    /// Apply a remote offer, answer it, and return the answer's SDP once ICE
    /// has gathered.
    ///
    /// # Errors
    /// An SDP the library will not parse or apply, a refused step, or
    /// gathering outlasting [`GATHER_TIMEOUT`].
    pub async fn answer(&self, offer_sdp: &str) -> Result<String, String> {
        self.apply_offer_and_answer(offer_sdp).await?;
        self.wait_gathered().await?;
        self.local_sdp("answer").await
    }

    /// Answer an offer, trickling what gathers after the answer if the offer
    /// declares that its sender applies trickled candidates.
    ///
    /// With the declaration the answer is returned as soon as it carries a
    /// host candidate, and [`LateCandidates`] yields the rest; without it this
    /// is [`answer`](Self::answer), and the late feed is `None`. See
    /// [`super::trickle`] for why and for the negotiation.
    ///
    /// # Errors
    /// As [`answer`](Self::answer), and an answer with no `ice-ufrag`, which
    /// would leave the trickled candidates no generation to name.
    pub async fn answer_trickling(
        &self,
        offer_sdp: &str,
    ) -> Result<(String, Option<LateCandidates>), String> {
        if !trickle::declares_trickle(offer_sdp) {
            return Ok((self.answer(offer_sdp).await?, None));
        }
        self.apply_offer_and_answer(offer_sdp).await?;
        match tokio::time::timeout(GATHER_TIMEOUT, self.first_host()).await {
            Ok(result) => result?,
            Err(_) => {
                return Err(format!(
                    "ICE gathering produced no host candidate within {} s",
                    GATHER_TIMEOUT.as_secs()
                ));
            }
        }
        let sdp = self.local_sdp("answer").await?;
        let ufrag = trickle::ice_ufrag(&sdp)
            .ok_or("the answer has no ice-ufrag to trickle under")?
            .to_owned();
        let mid = sdp
            .lines()
            .find_map(|line| line.trim_end_matches('\r').strip_prefix("a=mid:"))
            .map(str::to_owned);
        let late = LateCandidates {
            sdp: sdp.clone(),
            ufrag,
            mid,
            local: self.local.clone(),
            gathering: self.gathering.clone(),
            next: 0,
        };
        Ok((sdp, Some(late)))
    }

    /// Wait for the first host candidate, or for gathering to end without one,
    /// which the caller's candidate count then reports.
    async fn first_host(&self) -> Result<(), String> {
        let mut gathering = self.gathering.clone();
        let mut candidates = self.candidates.clone();
        // Bounded by the caller's timeout; each pass consumes a change.
        loop {
            if candidates.borrow_and_update().host > 0
                || *gathering.borrow_and_update() == RTCIceGatheringState::Complete
            {
                return Ok(());
            }
            tokio::select! {
                changed = gathering.changed() => if changed.is_err() {
                    return Err("the connection went away during ICE gathering".to_owned());
                },
                changed = candidates.changed() => if changed.is_err() {
                    return Err("the connection went away during ICE gathering".to_owned());
                },
            }
        }
    }

    async fn apply_offer_and_answer(&self, offer_sdp: &str) -> Result<(), String> {
        let offer = RTCSessionDescription::offer(offer_sdp.to_owned())
            .map_err(|error| format!("offer SDP: {error}"))?;
        self.connection
            .set_remote_description(offer)
            .await
            .map_err(|error| format!("set remote offer: {error}"))?;
        let answer = self
            .connection
            .create_answer(None)
            .await
            .map_err(|error| format!("create answer: {error}"))?;
        self.connection
            .set_local_description(answer)
            .await
            .map_err(|error| format!("set local answer: {error}"))
    }

    /// Apply the remote's answer to this side's offer.
    ///
    /// # Errors
    /// An SDP the library will not parse or apply.
    pub async fn accept_answer(&self, answer_sdp: &str) -> Result<(), String> {
        let answer = RTCSessionDescription::answer(answer_sdp.to_owned())
            .map_err(|error| format!("answer SDP: {error}"))?;
        self.connection
            .set_remote_description(answer)
            .await
            .map_err(|error| format!("set remote answer: {error}"))
    }

    /// Apply a candidate the remote trickled after its description.
    ///
    /// # Errors
    /// No remote description yet, a candidate from another ICE generation
    /// (its ufrag is not the remote description's), or the library refusing it.
    pub async fn add_trickled(&self, candidate: &TrickledCandidate) -> Result<(), String> {
        let remote = self
            .connection
            .remote_description()
            .await
            .ok_or("a trickled candidate arrived before the remote description")?;
        let current = trickle::ice_ufrag(&remote.sdp)
            .ok_or("the remote description has no ice-ufrag to match a trickled candidate")?;
        if current != candidate.ufrag {
            return Err(format!(
                "a trickled candidate names ICE generation {:?}, not the current {current:?}",
                candidate.ufrag
            ));
        }
        self.connection
            .add_ice_candidate(RTCIceCandidateInit {
                candidate: candidate.candidate.clone(),
                sdp_mid: candidate.mid.clone(),
                sdp_mline_index: Some(0),
                username_fragment: Some(candidate.ufrag.clone()),
                url: None,
            })
            .await
            .map_err(|error| format!("add trickled candidate: {error}"))
    }

    /// Wait until the SDP carries enough candidates to send; see
    /// [`gather_policy`](super::gather_policy).
    ///
    /// Waiting for `Complete` also waited for every STUN request from an
    /// address that cannot reach the server to time out, 8.4 s. The wait now
    /// ends once every type the servers can produce is present plus a short
    /// settle, or at a cap, which is logged with the counts because it is the
    /// case where a route may be missing.
    async fn wait_gathered(&self) -> Result<(), String> {
        match tokio::time::timeout(GATHER_TIMEOUT, self.gathered_enough()).await {
            Ok(result) => result,
            Err(_) => Err(format!(
                "ICE gathering produced no candidate to send within {} s",
                GATHER_TIMEOUT.as_secs()
            )),
        }
    }

    async fn gathered_enough(&self) -> Result<(), String> {
        let started = tokio::time::Instant::now();
        let mut gathering = self.gathering.clone();
        let mut candidates = self.candidates.clone();
        let mut covered_at = None;
        // Bounded by the caller's timeout; each pass also consumes a change or
        // a wake, and gathering produces a few dozen at most.
        loop {
            let complete = *gathering.borrow_and_update() == RTCIceGatheringState::Complete;
            let counts = *candidates.borrow_and_update();
            let elapsed = started.elapsed();
            if covered_at.is_none() && counts.covers(self.gather_expect) {
                covered_at = Some(elapsed);
            }
            let wait = match gather_step(complete, counts, elapsed, covered_at) {
                GatherStep::Complete | GatherStep::Enough => return Ok(()),
                GatherStep::Capped => {
                    tracing::warn!(
                        elapsed_ms = elapsed.as_millis() as u64,
                        candidates = %counts.describe(),
                        expected_srflx = self.gather_expect.srflx,
                        expected_relay = self.gather_expect.relay,
                        "sending the SDP without a candidate type the ICE servers offer: \
                         it was not gathered in time"
                    );
                    return Ok(());
                }
                GatherStep::Wait(wait) => wait,
            };
            // The handler owns the senders, and the connection owns the
            // handler: a closed channel means the connection is gone.
            tokio::select! {
                changed = gathering.changed() => if changed.is_err() {
                    return Err("the connection went away during ICE gathering".to_owned());
                },
                changed = candidates.changed() => if changed.is_err() {
                    return Err("the connection went away during ICE gathering".to_owned());
                },
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    async fn local_sdp(&self, what: &str) -> Result<String, String> {
        self.connection
            .local_description()
            .await
            .map(|description| description.sdp)
            .ok_or_else(|| format!("no local {what} after applying one"))
    }

    /// The library's connection, for a caller that adds what this crate does
    /// not carry.
    ///
    /// Events still arrive only through this handle's subscriptions: the
    /// connection's one handler is the stack's (or the stack's wrapped by its
    /// [`EngineSource::events`]), fixed when it was built.
    #[must_use]
    pub fn peer_connection(&self) -> &Arc<dyn PeerConnection> {
        &self.connection
    }

    /// Close the connection.
    ///
    /// Dropping one does NOT release its ICE sockets; this stops the driver
    /// that owns them. Every subscriber sees [`PeerState::Closed`] once it
    /// returns `Ok`, whether or not the library reported it on the way out.
    ///
    /// # Errors
    /// The library refusing, by its own message. The state is then left as
    /// the library last reported it, since the connection may not be closed.
    pub async fn close(&self) -> Result<(), String> {
        self.connection
            .close()
            .await
            .map_err(|error| error.to_string())?;
        self.state.send_replace(PeerState::Closed);
        Ok(())
    }
}

/// Which SCTP packet size a stack's connections are built with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sizing {
    /// The control path budget: every production stack.
    ControlBudget,
    /// The library's own default, for the test that must fail without the
    /// budget. Absent from production builds altogether.
    #[cfg(any(test, feature = "library-test-support"))]
    LibraryDefault,
}

/// A built stack, from which peer connections are made.
///
/// Cheap to clone. Built only by [`Self::build`] and
/// [`Self::build_with_engines`], which are the only places that assemble one
/// for production code.
#[derive(Clone)]
pub struct PeerStack {
    profile: PeerProfile,
    budget: ControlPathBudget,
    engines: Arc<dyn EngineSource>,
    sizing: Sizing,
    runtime: Arc<dyn Runtime>,
}

impl std::fmt::Debug for PeerStack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerStack")
            .field("profile", &self.profile)
            .field("budget", &self.budget)
            .field("engines", &self.engines)
            .field("sizing", &self.sizing)
            .finish_non_exhaustive()
    }
}

impl PeerStack {
    /// Build a data-channel-only stack the profile describes, sized to the
    /// control path budget. No codec is registered, so an offer carries none.
    ///
    /// `Err` is a packet size the settings refuse, or the library refusing
    /// the interceptors; nothing here substitutes a default for either.
    pub fn build(profile: &PeerProfile) -> Result<Self, String> {
        Self::assemble(profile, Arc::new(DataOnly), Sizing::ControlBudget)
    }

    /// Build the stack a profile describes, with each connection's engines
    /// from `engines` instead of [`DataOnly`]. Sized to the same budget.
    ///
    /// `Err` is `engines` refusing, or the packet size.
    pub fn build_with_engines(
        profile: &PeerProfile,
        engines: Arc<dyn EngineSource>,
    ) -> Result<Self, String> {
        Self::assemble(profile, engines, Sizing::ControlBudget)
    }

    /// A data-channel stack at the library's own SCTP packet size, which is
    /// what every build before the budget sent.
    ///
    /// Only for the test that proves the budget is what carries frames over a
    /// constrained path: the same paths must stall at this size.
    #[cfg(any(test, feature = "library-test-support"))]
    #[doc(hidden)]
    pub fn build_at_library_packet_size(profile: &PeerProfile) -> Result<Self, String> {
        Self::assemble(profile, Arc::new(DataOnly), Sizing::LibraryDefault)
    }

    /// The same stack, with its connections' sockets and timers on `runtime`.
    ///
    /// Only for tests that have to see or shape the wire, such as a socket
    /// that drops datagrams over a path's MTU or counts what is still open.
    #[cfg(any(test, feature = "library-test-support"))]
    #[doc(hidden)]
    #[must_use]
    pub fn on_runtime(mut self, runtime: Arc<dyn Runtime>) -> Self {
        self.runtime = runtime;
        self
    }

    fn assemble(
        profile: &PeerProfile,
        engines: Arc<dyn EngineSource>,
        sizing: Sizing,
    ) -> Result<Self, String> {
        let stack = Self {
            profile: *profile,
            budget: ControlPathBudget::new(),
            engines,
            sizing,
            runtime: Arc::new(TokioRuntime),
        };
        // Every connection builds its own engines, since the library's builder
        // consumes them. Building one here refuses a stack that could never
        // make a connection, at the place it is configured.
        stack.engines()?;
        stack.setting_engine()?;
        Ok(stack)
    }

    /// The profile this stack was built from.
    #[must_use]
    pub fn profile(&self) -> PeerProfile {
        self.profile
    }

    /// The budget this stack's packets are sized to.
    #[must_use]
    pub fn budget(&self) -> ControlPathBudget {
        self.budget
    }

    fn engines(&self) -> Result<(MediaEngine, Registry), String> {
        self.engines.engines()
    }

    fn setting_engine(&self) -> Result<SettingEngine, String> {
        let profile = self.profile;
        let configure = move |settings: SettingEngineBuilder| {
            let settings = settings
                .with_multicast_dns_mode(MulticastDnsMode::Disabled)
                .with_network_types(network_types(profile.families))
                .with_include_loopback_candidate(profile.loopback);
            match profile.ice_timeouts {
                Some(timeouts) => settings.with_ice_timeouts(
                    Some(timeouts.disconnected),
                    Some(timeouts.failed),
                    Some(timeouts.keepalive),
                ),
                None => settings,
            }
        };
        match self.sizing {
            Sizing::ControlBudget => Ok(ControlSettingEngine::new()?
                .configure(configure)
                .into_setting_engine()),
            // control-budget-ok: the deliberately unbudgeted baseline the
            // path-MTU test must fail on, reachable only from test support.
            #[cfg(any(test, feature = "library-test-support"))]
            Sizing::LibraryDefault => Ok(configure(SettingEngineBuilder::new()).build()),
        }
    }

    /// A new peer connection using these ICE servers (none: host candidates
    /// only), with its events already published.
    ///
    /// `policy` is how every channel on it queues messages and how much each
    /// may hold unacknowledged. The channels the remote opens arrive on the
    /// [`IncomingChannels`]; a caller that will not accept any drops it, and
    /// they are closed.
    ///
    /// # Errors
    /// A zero inbound capacity or send mark, or the library refusing the
    /// connection.
    pub async fn new_peer_connection(
        &self,
        ice_servers: Vec<IceServer>,
        policy: ChannelPolicy,
    ) -> Result<(RtcPeer, IncomingChannels), String> {
        if policy.inbound.capacity == 0 {
            return Err("a data channel needs room for at least one inbound message".to_owned());
        }
        if policy.send_mark == 0 {
            return Err("a data channel needs a send mark of at least one byte".to_owned());
        }
        let (media, registry) = self.engines()?;
        let state = Arc::new(watch::Sender::new(PeerState::New));
        let (gathering_tx, gathering) = watch::channel(RTCIceGatheringState::New);
        let (candidates_tx, candidates) = watch::channel(CandidateCounts::default());
        let (local_tx, local) = watch::channel(Vec::new());
        let gather_expect = GatherExpect::from_urls(
            ice_servers
                .iter()
                .flat_map(|server| server.urls.iter().map(String::as_str)),
        );
        let (incoming, channels) = mpsc::channel(INCOMING_CHANNELS);
        let events = PeerEvents {
            state: Arc::clone(&state),
            gathering: gathering_tx,
            candidates: candidates_tx,
            local: local_tx,
            incoming,
            inbound: policy.inbound,
            refused: Arc::new(AtomicU64::new(0)),
        };
        let unhandled = UnhandledStreams::default();
        let handler = self.engines.events(Arc::new(events), unhandled.clone());
        let connection = PeerConnectionBuilder::new()
            .with_configuration(ice_configuration(ice_servers))
            .with_media_engine(media)
            .with_interceptor_registry(registry)
            .with_setting_engine(self.setting_engine()?)
            .with_runtime(Arc::clone(&self.runtime))
            // One byte over the mark, so a channel is writable at exactly "no
            // more than the mark outstanding" and the library's own blocking
            // send agrees with every pacer built on `room`.
            .with_data_channel_send_buffer_limit(policy.send_mark.saturating_add(1))
            .with_handler(handler)
            .with_udp_addrs(udp_addrs(&self.profile))
            .build()
            .await
            .map_err(|error| format!("the peer connection could not bind its sockets: {error}"))?;
        let peer = RtcPeer {
            connection: Arc::new(connection),
            state,
            gathering,
            candidates,
            local,
            gather_expect,
            inbound: policy.inbound,
            unhandled,
        };
        Ok((peer, IncomingChannels { channels }))
    }
}

/// The ICE configuration for these servers.
///
/// A server with no URLs is not "no STUN" but a malformed entry, after which
/// ICE produces no usable candidate and nothing says why; it is left out.
fn ice_configuration(servers: Vec<IceServer>) -> webrtc::peer_connection::RTCConfiguration {
    let servers = servers
        .into_iter()
        .filter(|server| !server.urls.is_empty())
        .map(|server| RTCIceServer {
            urls: server.urls,
            username: server.username,
            credential: server.credential,
        })
        .collect();
    RTCConfigurationBuilder::new()
        .with_ice_servers(servers)
        .with_rtcp_mux_policy(RTCRtcpMuxPolicy::Require)
        .build()
}

/// The local addresses a connection binds.
///
/// One per usable interface of the profile's families, enumerated here so
/// virtual ones are left out (see
/// [`usable_interface`]): the stack's
/// own wildcard expansion has no filter. On a host with Docker that expansion
/// bound every bridge, and with TURN configured each one allocated a relay:
/// 18 relays per session, until the server refused more with 486 Allocation
/// Quota Reached and sessions failed (t_acb801ed).
///
/// Loopback is added by name when the profile asks for it. No interfaces is
/// no addresses: nothing is bound and nothing gathered. If enumeration fails
/// or finds nothing usable, the wildcards are bound as before and that is
/// logged: a session over every interface is better than none.
fn udp_addrs(profile: &PeerProfile) -> Vec<String> {
    let interfaces = rtc::shared::ifaces::ifaces()
        .map(|found| {
            found
                .into_iter()
                .filter_map(|interface| Some((interface.name, interface.addr?.ip())))
                .collect()
        })
        .map_err(|error| error.to_string());
    udp_addrs_from(profile, interfaces)
}

fn udp_addrs_from(
    profile: &PeerProfile,
    interfaces: Result<Vec<(String, std::net::IpAddr)>, String>,
) -> Vec<String> {
    if profile.gathering == Gathering::NoInterfaces {
        return Vec::new();
    }
    let ipv6 = profile.families == AddressFamilies::Ipv4AndIpv6;
    let mut addrs: Vec<String> = match interfaces {
        Ok(interfaces) => {
            let mut addrs = Vec::new();
            let mut skipped = Vec::new();
            for (name, ip) in interfaces {
                if ip.is_ipv6() && !ipv6 {
                    continue;
                }
                // Loopback is never taken from the enumeration; it is named
                // below when the profile asks for it.
                if !usable_interface(&name, ip, false) {
                    if !ip.is_loopback() && !ip.is_unspecified() {
                        skipped.push(format!("{name} {ip}"));
                    }
                    continue;
                }
                let bind = std::net::SocketAddr::new(ip, 0).to_string();
                if !addrs.contains(&bind) {
                    addrs.push(bind);
                }
            }
            if !skipped.is_empty() {
                tracing::debug!(skipped = %skipped.join(", "), "not gathering on virtual interfaces");
            }
            if addrs.is_empty() {
                tracing::warn!("no usable network interface found; gathering on every interface");
            }
            addrs
        }
        Err(error) => {
            tracing::warn!(%error, "cannot enumerate network interfaces; gathering on every interface");
            Vec::new()
        }
    };
    if addrs.is_empty() {
        addrs.push("0.0.0.0:0".to_owned());
        if ipv6 {
            addrs.push("[::]:0".to_owned());
        }
    }
    if profile.loopback {
        addrs.push("127.0.0.1:0".to_owned());
    }
    addrs
}

fn network_types(families: AddressFamilies) -> Vec<NetworkType> {
    match families {
        AddressFamilies::Ipv4 => vec![NetworkType::Udp4],
        AddressFamilies::Ipv4AndIpv6 => vec![NetworkType::Udp4, NetworkType::Udp6],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::SCTP_PACKET_BYTES;
    use std::time::Instant;

    /// Binds sockets but never connects: offers are made without waiting for
    /// gathering, so nothing here needs the network to be reachable.
    fn profile() -> PeerProfile {
        PeerProfile {
            families: AddressFamilies::Ipv4,
            loopback: false,
            ice_timeouts: None,
            gathering: Gathering::AllInterfaces,
        }
    }

    fn no_interfaces() -> PeerProfile {
        PeerProfile {
            gathering: Gathering::NoInterfaces,
            ..profile()
        }
    }

    /// A host that can bind nothing gets a refused connection, at once and by
    /// name, not an empty answer thirty seconds later.
    #[tokio::test]
    async fn a_host_with_no_interfaces_is_refused_when_the_connection_is_built() {
        let stack = PeerStack::build(&no_interfaces()).expect("stack");
        let started = Instant::now();
        let refused = stack.new_peer_connection(Vec::new(), POLICY).await;
        let error = refused
            .err()
            .expect("a connection with no socket was built");
        assert!(error.contains("bind"), "unnamed refusal: {error}");
        assert!(started.elapsed() < Duration::from_secs(1), "slow refusal");
    }

    fn looped() -> PeerProfile {
        PeerProfile {
            families: AddressFamilies::Ipv4,
            loopback: true,
            ice_timeouts: None,
            gathering: Gathering::AllInterfaces,
        }
    }

    const INBOUND: InboundPolicy = InboundPolicy {
        capacity: 8,
        overflow: Overflow::Backpressure,
    };

    const POLICY: ChannelPolicy = ChannelPolicy {
        inbound: INBOUND,
        send_mark: 64 * 1024,
    };

    fn with_inbound(inbound: InboundPolicy) -> ChannelPolicy {
        ChannelPolicy { inbound, ..POLICY }
    }

    /// Engines from a caller, which this crate hands on without inspecting.
    #[derive(Debug)]
    struct Supplied(std::sync::atomic::AtomicUsize);

    impl EngineSource for Supplied {
        fn engines(&self) -> Result<(MediaEngine, Registry), String> {
            self.0.fetch_add(1, Ordering::Relaxed);
            DataOnly.engines()
        }
    }

    /// Every stack is sized to the one budget, whoever supplies its engines.
    #[test]
    fn every_stack_is_built_to_the_packet_budget() {
        let plain = PeerStack::build(&profile()).expect("stack");
        let supplied = PeerStack::build_with_engines(
            &profile(),
            Arc::new(Supplied(std::sync::atomic::AtomicUsize::new(0))),
        )
        .expect("stack");
        for stack in [plain, supplied] {
            assert_eq!(stack.budget().packet_bytes(), SCTP_PACKET_BYTES);
            assert_eq!(stack.profile(), profile());
        }
    }

    /// Each connection gets engines from the source the stack was built with,
    /// once at build (to refuse a stack that could never connect) and once
    /// per connection, since the library consumes them.
    #[tokio::test]
    async fn every_connection_takes_engines_from_the_stacks_source() {
        let source = Arc::new(Supplied(std::sync::atomic::AtomicUsize::new(0)));
        let stack =
            PeerStack::build_with_engines(&profile(), Arc::clone(&source) as _).expect("stack");
        assert_eq!(source.0.load(Ordering::Relaxed), 1, "build asks once");
        let (peer, _incoming) = stack
            .new_peer_connection(Vec::new(), POLICY)
            .await
            .expect("peer");
        assert_eq!(
            source.0.load(Ordering::Relaxed),
            2,
            "a connection asks again"
        );
        peer.close().await.expect("close");
    }

    /// A source that wraps the stack's handler, as one whose engines let the
    /// remote send streams must, and keeps the count it was handed.
    #[derive(Debug, Default)]
    struct Wrapping(std::sync::Mutex<Vec<UnhandledStreams>>);

    impl EngineSource for Wrapping {
        fn engines(&self) -> Result<(MediaEngine, Registry), String> {
            DataOnly.engines()
        }

        fn events(
            &self,
            stack_events: Arc<dyn PeerConnectionEventHandler>,
            unhandled: UnhandledStreams,
        ) -> Arc<dyn PeerConnectionEventHandler> {
            self.0.lock().expect("handles").push(unhandled);
            Arc::new(Forward(stack_events))
        }
    }

    /// Forwards every event but a remote stream, which this crate cannot name.
    struct Forward(Arc<dyn PeerConnectionEventHandler>);

    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for Forward {
        async fn on_negotiation_needed(&self) {
            self.0.on_negotiation_needed().await;
        }
        async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
            self.0.on_ice_candidate(event).await;
        }
        async fn on_ice_candidate_error(
            &self,
            event: webrtc::peer_connection::RTCPeerConnectionIceErrorEvent,
        ) {
            self.0.on_ice_candidate_error(event).await;
        }
        async fn on_signaling_state_change(
            &self,
            state: webrtc::peer_connection::RTCSignalingState,
        ) {
            self.0.on_signaling_state_change(state).await;
        }
        async fn on_ice_connection_state_change(
            &self,
            state: webrtc::peer_connection::RTCIceConnectionState,
        ) {
            self.0.on_ice_connection_state_change(state).await;
        }
        async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
            self.0.on_ice_gathering_state_change(state).await;
        }
        async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
            self.0.on_connection_state_change(state).await;
        }
        async fn on_data_channel(&self, channel: Arc<dyn DataChannel>) {
            self.0.on_data_channel(channel).await;
        }
    }

    /// What a source's wrapper records reaches the peer it was built for,
    /// and only that peer; a data-only peer reports none.
    #[tokio::test]
    async fn a_stream_nothing_consumes_is_counted_on_its_peer() {
        let source = Arc::new(Wrapping::default());
        let stack =
            PeerStack::build_with_engines(&profile(), Arc::clone(&source) as _).expect("stack");
        let (first, _a) = stack
            .new_peer_connection(Vec::new(), POLICY)
            .await
            .expect("first");
        let (second, _b) = stack
            .new_peer_connection(Vec::new(), POLICY)
            .await
            .expect("second");
        let handles = source.0.lock().expect("handles").clone();
        assert_eq!(handles.len(), 2, "each connection asks for its handler");
        handles[0].record();
        handles[0].record();
        assert_eq!(first.unhandled_remote_streams(), 2);
        assert_eq!(second.unhandled_remote_streams(), 0);
        let plain = PeerStack::build(&profile()).expect("stack");
        let (data_only, _c) = plain
            .new_peer_connection(Vec::new(), POLICY)
            .await
            .expect("peer");
        assert_eq!(data_only.unhandled_remote_streams(), 0);
        for peer in [first, second, data_only] {
            peer.close().await.expect("close");
        }
    }

    /// `build` registers nothing: an offer from it names no codec.
    #[tokio::test]
    async fn build_offers_no_codec() {
        let stack = PeerStack::build(&profile()).expect("stack");
        let (peer, _incoming) = stack
            .new_peer_connection(Vec::new(), POLICY)
            .await
            .expect("peer");
        let _channel = peer.create_channel("probe").await.expect("channel");
        let sdp = peer.offer(OfferGathering::None).await.expect("offer");
        peer.close().await.expect("close");
        assert!(
            !sdp.contains("m=video"),
            "a video section was offered:\n{sdp}"
        );
        assert!(
            !sdp.contains("m=audio"),
            "an audio section was offered:\n{sdp}"
        );
        assert!(!sdp.contains("a=rtpmap"), "a codec was offered:\n{sdp}");
    }

    /// Every subscriber sees the state, however many there are: the reason
    /// the handler is registered once, here.
    #[tokio::test]
    async fn every_subscriber_sees_the_peer_close() {
        let stack = PeerStack::build(&profile()).expect("stack");
        let (peer, _incoming) = stack
            .new_peer_connection(Vec::new(), POLICY)
            .await
            .expect("peer");
        let mut first = peer.state();
        let mut second = peer.state();
        peer.close().await.expect("close");
        let closed = |state: &PeerState| state.is_terminal();
        let wait = Duration::from_secs(5);
        tokio::time::timeout(wait, first.wait_for(closed))
            .await
            .expect("first subscriber saw the close")
            .expect("sender alive");
        tokio::time::timeout(wait, second.wait_for(closed))
            .await
            .expect("second subscriber saw the close")
            .expect("sender alive");
    }

    /// A zero-capacity inbox could never deliver anything; refused by name.
    #[tokio::test]
    async fn a_zero_inbound_capacity_is_refused() {
        let stack = PeerStack::build(&profile()).expect("stack");
        let refused = stack
            .new_peer_connection(
                Vec::new(),
                with_inbound(InboundPolicy {
                    capacity: 0,
                    overflow: Overflow::CloseChannel,
                }),
            )
            .await;
        assert!(refused.is_err(), "a zero-capacity inbox was accepted");
    }

    /// A zero send mark would block every send forever; refused by name.
    #[tokio::test]
    async fn a_zero_send_mark_is_refused() {
        let stack = PeerStack::build(&profile()).expect("stack");
        let refused = stack
            .new_peer_connection(
                Vec::new(),
                ChannelPolicy {
                    send_mark: 0,
                    ..POLICY
                },
            )
            .await;
        assert!(refused.is_err(), "a zero send mark was accepted");
    }

    /// Two loopback peers, connected: the offerer's channel and the
    /// answerer's accepted one, both open.
    async fn connected_pair(
        inbound: InboundPolicy,
    ) -> (
        RtcPeer,
        RtcPeer,
        (RtcChannel, ChannelInbox),
        (RtcChannel, ChannelInbox),
    ) {
        connected_pair_on(&PeerStack::build(&looped()).expect("stack"), inbound).await
    }

    async fn connected_pair_on(
        stack: &PeerStack,
        inbound: InboundPolicy,
    ) -> (
        RtcPeer,
        RtcPeer,
        (RtcChannel, ChannelInbox),
        (RtcChannel, ChannelInbox),
    ) {
        let (offerer, _none) = stack
            .new_peer_connection(Vec::new(), with_inbound(inbound))
            .await
            .expect("offerer");
        let (answerer, mut incoming) = stack
            .new_peer_connection(Vec::new(), with_inbound(inbound))
            .await
            .expect("answerer");
        let ours = offerer.create_channel("seam-test").await.expect("channel");
        let offer = offerer
            .offer(OfferGathering::Complete)
            .await
            .expect("offer");
        let answer = answerer.answer(&offer).await.expect("answer");
        offerer.accept_answer(&answer).await.expect("accept answer");
        let theirs = tokio::time::timeout(Duration::from_secs(20), incoming.next())
            .await
            .expect("the remote channel arrived")
            .expect("connection alive");
        let wait = Duration::from_secs(20);
        ours.0.wait_open(wait).await.expect("ours opened");
        theirs.0.wait_open(wait).await.expect("theirs opened");
        (offerer, answerer, ours, theirs)
    }

    /// Real loopback sockets: run with `cargo nextest run --profile
    /// needs_loopback_net`. The default profile leaves them out.
    mod needs_loopback_net {
        use super::*;

        async fn two_peers() -> (
            RtcPeer,
            RtcPeer,
            (RtcChannel, ChannelInbox),
            IncomingChannels,
        ) {
            let stack = PeerStack::build(&looped()).expect("stack");
            let (offerer, _none) = stack
                .new_peer_connection(Vec::new(), with_inbound(INBOUND))
                .await
                .expect("offerer");
            let (answerer, incoming) = stack
                .new_peer_connection(Vec::new(), with_inbound(INBOUND))
                .await
                .expect("answerer");
            let ours = offerer
                .create_channel("trickle-test")
                .await
                .expect("channel");
            (offerer, answerer, ours, incoming)
        }

        /// An offer that declares trickle gets an answer as soon as there is a
        /// host candidate, and the candidates after it, applied as trickled,
        /// still connect.
        #[tokio::test]
        async fn a_trickle_offer_gets_an_early_answer_and_its_late_candidates_apply() {
            let (offerer, answerer, ours, mut incoming) = two_peers().await;
            let offer = offerer
                .offer(OfferGathering::Complete)
                .await
                .expect("offer");
            let offer = trickle::declare_trickle(&offer).expect("declare");
            let (answer, late) = answerer.answer_trickling(&offer).await.expect("answer");
            assert!(
                answer.contains("a=candidate:"),
                "the early answer carries a host candidate"
            );
            let mut late = late.expect("a trickle offer gets a late feed");
            offerer.accept_answer(&answer).await.expect("accept answer");

            let drained = tokio::time::timeout(Duration::from_secs(20), async {
                let mut applied = 0usize;
                while let Some(candidate) = late.next().await {
                    assert!(!trickle::sdp_carries(&answer, &candidate.candidate));
                    let payload = candidate.to_payload().expect("payload");
                    let back = TrickledCandidate::from_payload(&payload).expect("parse");
                    offerer.add_trickled(&back).await.expect("apply");
                    applied += 1;
                }
                applied
            })
            .await
            .expect("the late feed ends when gathering completes");
            assert!(drained <= LOCAL_CANDIDATE_CAP);

            let theirs = tokio::time::timeout(Duration::from_secs(20), incoming.next())
                .await
                .expect("the remote channel arrived")
                .expect("connection alive");
            let wait = Duration::from_secs(20);
            ours.0.wait_open(wait).await.expect("ours opened");
            theirs.0.wait_open(wait).await.expect("theirs opened");
        }

        /// An app that predates trickle discards every signal but the answer,
        /// so an offer without the declaration gets everything in the answer.
        #[tokio::test]
        async fn an_offer_without_trickle_gets_no_late_feed() {
            let (offerer, answerer, _ours, _incoming) = two_peers().await;
            let offer = offerer
                .offer(OfferGathering::Complete)
                .await
                .expect("offer");
            let (_answer, late) = answerer.answer_trickling(&offer).await.expect("answer");
            assert!(late.is_none());
        }

        /// A source's wrapper sits between the library and the stack's
        /// handler; with it forwarding, the connection gathers, connects and
        /// opens channels as an unwrapped one does, and carries a message.
        #[tokio::test]
        async fn a_connection_whose_handler_is_wrapped_still_connects() {
            let stack = PeerStack::build_with_engines(&looped(), Arc::new(Wrapping::default()))
                .expect("stack");
            let (offerer, answerer, ours, mut theirs) = connected_pair_on(&stack, INBOUND).await;
            ours.0.send_text("through the wrapper").await.expect("send");
            let got = tokio::time::timeout(Duration::from_secs(20), theirs.1.recv())
                .await
                .expect("a message arrived")
                .expect("inbox open");
            assert_eq!(
                got,
                ChannelMessage {
                    is_text: true,
                    data: b"through the wrapper".to_vec(),
                }
            );
            assert_eq!(offerer.unhandled_remote_streams(), 0);
            assert_eq!(answerer.unhandled_remote_streams(), 0);
        }

        /// A candidate from an earlier ICE generation must not be applied to
        /// the current one.
        #[tokio::test]
        async fn a_trickled_candidate_from_another_generation_is_refused() {
            let (offerer, answerer, _ours, _incoming) = two_peers().await;
            let offer = offerer
                .offer(OfferGathering::Complete)
                .await
                .expect("offer");
            let answer = answerer.answer(&offer).await.expect("answer");
            offerer.accept_answer(&answer).await.expect("accept answer");
            let stale = TrickledCandidate {
                ufrag: "not-the-current-one".to_owned(),
                mid: Some("0".to_owned()),
                candidate: "candidate:1 1 udp 2130706431 127.0.0.1 9 typ host".to_owned(),
            };
            let refused = offerer.add_trickled(&stale).await.expect_err("refused");
            assert!(refused.contains("generation"), "{refused}");
        }

        /// The seam carries text and binary both ways, whole, labelled, in order,
        /// and reports the close to the inbox.
        #[tokio::test]
        async fn a_loopback_pair_carries_text_and_binary_and_reports_the_close() {
            let (offerer, answerer, (ours, mut ours_inbox), (theirs, mut theirs_inbox)) =
                connected_pair(INBOUND).await;
            assert_eq!(theirs.label(), "seam-test");

            ours.send_text("hello").await.expect("send text");
            ours.send_bytes(&[1, 2, 3]).await.expect("send bytes");
            let first = theirs_inbox.recv().await.expect("first");
            let second = theirs_inbox.recv().await.expect("second");
            assert_eq!(
                first,
                ChannelMessage {
                    is_text: true,
                    data: b"hello".to_vec()
                }
            );
            assert_eq!(
                second,
                ChannelMessage {
                    is_text: false,
                    data: vec![1, 2, 3]
                }
            );

            theirs.send_text("back").await.expect("reply");
            assert_eq!(
                ours_inbox.recv().await.expect("reply").data,
                b"back".to_vec()
            );

            ours.close().await.expect("close");
            assert!(
                theirs.wait_closed(Duration::from_secs(20)).await,
                "close reached the far side"
            );
            assert_eq!(theirs_inbox.recv().await, Err(InboxEnd::Closed));
            offerer.close().await.expect("close offerer");
            answerer.close().await.expect("close answerer");
        }

        /// A consumer that falls behind a `CloseChannel` channel ends it, and the
        /// inbox says so by name rather than as an ordinary close.
        #[tokio::test]
        async fn a_consumer_that_falls_behind_has_its_channel_closed_by_name() {
            let policy = InboundPolicy {
                capacity: 1,
                overflow: Overflow::CloseChannel,
            };
            let (offerer, answerer, (ours, _ours_inbox), (theirs, mut theirs_inbox)) =
                connected_pair(policy).await;
            for n in 0..16 {
                if ours.send_text(&format!("m{n}")).await.is_err() {
                    break;
                }
            }
            assert!(
                theirs.wait_closed(Duration::from_secs(20)).await,
                "the overflowed channel closed"
            );
            // The one message that fit is still delivered, then the reason.
            assert!(
                theirs_inbox.recv().await.is_ok(),
                "the queued message was dropped"
            );
            assert_eq!(theirs_inbox.recv().await, Err(InboxEnd::Overflowed));
            offerer.close().await.expect("close offerer");
            answerer.close().await.expect("close answerer");
        }
    }

    fn ip(text: &str) -> std::net::IpAddr {
        text.parse().expect("test address")
    }

    /// The Linux test listener's shape: one NIC, a VPN, Docker bridges.
    fn host_interfaces() -> Vec<(String, std::net::IpAddr)> {
        vec![
            ("lo".to_owned(), ip("127.0.0.1")),
            ("enp5s0".to_owned(), ip("192.168.202.88")),
            ("enp5s0".to_owned(), ip("2001:db8::88")),
            ("enp5s0".to_owned(), ip("fe80::1")),
            ("tailscale0".to_owned(), ip("100.64.0.7")),
            ("docker0".to_owned(), ip("172.17.0.1")),
            ("br-f65ee8825bf4".to_owned(), ip("172.18.0.1")),
            ("veth1234".to_owned(), ip("169.254.3.3")),
        ]
    }

    fn both_families() -> PeerProfile {
        PeerProfile {
            families: AddressFamilies::Ipv4AndIpv6,
            ..profile()
        }
    }

    /// Physical and VPN interfaces are bound one by one; bridges, link-local
    /// and loopback are not, so no relay is allocated from a Docker bridge.
    #[test]
    fn only_usable_interfaces_of_the_profiles_families_are_bound() {
        assert_eq!(
            udp_addrs_from(&profile(), Ok(host_interfaces())),
            vec!["192.168.202.88:0", "100.64.0.7:0"]
        );
        assert_eq!(
            udp_addrs_from(&both_families(), Ok(host_interfaces())),
            vec!["192.168.202.88:0", "[2001:db8::88]:0", "100.64.0.7:0"]
        );
    }

    /// No interfaces binds nothing; loopback is named when asked for.
    #[test]
    fn the_profile_decides_what_is_bound() {
        assert!(udp_addrs_from(&no_interfaces(), Ok(host_interfaces())).is_empty());
        assert_eq!(
            udp_addrs_from(&looped(), Ok(host_interfaces())),
            vec!["192.168.202.88:0", "100.64.0.7:0", "127.0.0.1:0"]
        );
    }

    /// Enumeration failing, or finding only virtual interfaces, falls back to
    /// the wildcards rather than binding nothing.
    #[test]
    fn without_a_usable_interface_the_wildcards_are_bound() {
        assert_eq!(
            udp_addrs_from(&both_families(), Err("no netlink".to_owned())),
            vec!["0.0.0.0:0", "[::]:0"]
        );
        let only_bridges = vec![("docker0".to_owned(), ip("172.17.0.1"))];
        assert_eq!(
            udp_addrs_from(&looped(), Ok(only_bridges)),
            vec!["0.0.0.0:0", "127.0.0.1:0"]
        );
    }

    #[test]
    fn families_map_to_the_candidate_network_types() {
        assert_eq!(
            network_types(AddressFamilies::Ipv4),
            vec![NetworkType::Udp4]
        );
        assert_eq!(
            network_types(AddressFamilies::Ipv4AndIpv6),
            vec![NetworkType::Udp4, NetworkType::Udp6]
        );
    }
}

/// What reaches the sockets, measured rather than inferred from the stack's
/// design: the two faults the 0.17 fork existed for are asserted here on the
/// registry's 0.21.
#[cfg(test)]
mod wire_tests {
    use std::future::Future;
    use std::io;
    use std::net::SocketAddr;
    use std::pin::Pin;
    use std::sync::atomic::AtomicUsize;
    use std::task::{Context, Poll};

    use webrtc::runtime::{
        AsyncInterval, AsyncTcpListener, AsyncTcpStream, AsyncUdpSocket, JoinHandle, RecvMeta,
        Transmit,
    };

    use super::*;
    use crate::budget::{CONTROL_FRAME_BYTES, DTLS_RECORD_OVERHEAD, SCTP_PACKET_BYTES};

    #[derive(Debug, Default)]
    struct WireLog {
        largest_datagram: AtomicUsize,
        live_sockets: AtomicUsize,
        sockets_ever: AtomicUsize,
    }

    /// Tokio, with every UDP socket wrapped to record what it sends.
    #[derive(Debug)]
    struct RecordingRuntime {
        log: Arc<WireLog>,
    }

    #[derive(Debug)]
    struct RecordingSocket {
        inner: Arc<dyn AsyncUdpSocket>,
        log: Arc<WireLog>,
    }

    impl Drop for RecordingSocket {
        fn drop(&mut self) {
            self.log.live_sockets.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl AsyncUdpSocket for RecordingSocket {
        fn local_addr(&self) -> io::Result<SocketAddr> {
            self.inner.local_addr()
        }

        fn poll_send(
            &self,
            cx: &mut Context<'_>,
            transmit: &Transmit<'_>,
        ) -> Poll<io::Result<usize>> {
            // With GSO one transmit is several datagrams of `segment_size`.
            let datagram = transmit
                .segment_size
                .unwrap_or(transmit.contents.len())
                .min(transmit.contents.len());
            let outcome = self.inner.poll_send(cx, transmit);
            if let Poll::Ready(Ok(_)) = outcome {
                self.log
                    .largest_datagram
                    .fetch_max(datagram, Ordering::SeqCst);
            }
            outcome
        }

        fn poll_recv(
            &self,
            cx: &mut Context<'_>,
            bufs: &mut [io::IoSliceMut<'_>],
            meta: &mut [RecvMeta],
        ) -> Poll<io::Result<usize>> {
            self.inner.poll_recv(cx, bufs, meta)
        }

        fn max_gso_segments(&self) -> usize {
            self.inner.max_gso_segments()
        }

        fn max_gro_segments(&self) -> usize {
            self.inner.max_gro_segments()
        }
    }

    impl Runtime for RecordingRuntime {
        fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) -> Box<dyn JoinHandle> {
            TokioRuntime.spawn(future)
        }

        fn wrap_udp_socket(
            &self,
            socket: std::net::UdpSocket,
        ) -> io::Result<Arc<dyn AsyncUdpSocket>> {
            let inner = TokioRuntime.wrap_udp_socket(socket)?;
            self.log.live_sockets.fetch_add(1, Ordering::SeqCst);
            self.log.sockets_ever.fetch_add(1, Ordering::SeqCst);
            Ok(Arc::new(RecordingSocket {
                inner,
                log: Arc::clone(&self.log),
            }))
        }

        fn wrap_tcp_listener(
            &self,
            listener: std::net::TcpListener,
        ) -> io::Result<Arc<dyn AsyncTcpListener>> {
            TokioRuntime.wrap_tcp_listener(listener)
        }

        fn connect_tcp<'a>(
            &'a self,
            remote_addr: SocketAddr,
        ) -> Pin<Box<dyn Future<Output = io::Result<Arc<dyn AsyncTcpStream>>> + Send + 'a>>
        {
            Box::pin(async move { TokioRuntime.connect_tcp(remote_addr).await })
        }

        fn resolve_host<'a>(
            &'a self,
            host: &'a str,
        ) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'a>> {
            Box::pin(async move { TokioRuntime.resolve_host(host).await })
        }

        fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
            TokioRuntime.sleep(duration)
        }

        fn interval(&self, period: Duration) -> Box<dyn AsyncInterval> {
            TokioRuntime.interval(period)
        }

        fn block_on(&self, future: Pin<Box<dyn Future<Output = ()> + '_>>) {
            TokioRuntime.block_on(future)
        }

        fn yield_now(&self) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
            TokioRuntime.yield_now()
        }

        fn name(&self) -> &'static str {
            "recording-tokio"
        }
    }

    const POLICY: ChannelPolicy = ChannelPolicy {
        inbound: InboundPolicy {
            capacity: 8,
            overflow: Overflow::Backpressure,
        },
        send_mark: 256 * 1024,
    };

    /// Two loopback peers on a recording runtime, their channel open.
    async fn recorded_pair() -> (
        RtcPeer,
        RtcPeer,
        (RtcChannel, ChannelInbox),
        (RtcChannel, ChannelInbox),
        Arc<WireLog>,
    ) {
        let log = Arc::new(WireLog::default());
        let profile = PeerProfile {
            families: AddressFamilies::Ipv4,
            loopback: true,
            ice_timeouts: None,
            gathering: Gathering::AllInterfaces,
        };
        let stack = PeerStack::build(&profile)
            .expect("stack")
            .on_runtime(Arc::new(RecordingRuntime {
                log: Arc::clone(&log),
            }));
        let (offerer, _none) = stack
            .new_peer_connection(Vec::new(), POLICY)
            .await
            .expect("offerer");
        let (answerer, mut incoming) = stack
            .new_peer_connection(Vec::new(), POLICY)
            .await
            .expect("answerer");
        let ours = offerer.create_channel("wire-test").await.expect("channel");
        let offer = offerer
            .offer(OfferGathering::Complete)
            .await
            .expect("offer");
        let answer = answerer.answer(&offer).await.expect("answer");
        offerer.accept_answer(&answer).await.expect("accept answer");
        let wait = Duration::from_secs(20);
        let theirs = tokio::time::timeout(wait, incoming.next())
            .await
            .expect("the remote channel arrived")
            .expect("connection alive");
        ours.0.wait_open(wait).await.expect("ours opened");
        theirs.0.wait_open(wait).await.expect("theirs opened");
        (offerer, answerer, ours, theirs, log)
    }

    /// Real loopback sockets: run with `cargo nextest run --profile
    /// needs_loopback_net`. The default profile leaves them out.
    mod needs_loopback_net {
        use super::*;

        /// Every datagram a frame produces fits the control budget.
        ///
        /// A 60 KB frame is one SCTP message of fifty-odd full-size packets, so
        /// the largest datagram seen IS a full-size SCTP packet in its DTLS
        /// record. It must not exceed the budget plus the record overhead, and it
        /// must reach the budget, or no full-size packet was measured. Measured
        /// after the channel opened: the DTLS handshake fragments its flights to
        /// its own MTU, which is not the SCTP budget.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn every_datagram_fits_the_control_budget() {
            let (offerer, answerer, (ours, _ours_inbox), (_theirs, mut theirs_inbox), log) =
                recorded_pair().await;
            log.largest_datagram.store(0, Ordering::SeqCst);

            let frame = "x".repeat(60 * 1024);
            assert!(frame.len() <= CONTROL_FRAME_BYTES);
            ours.send_text(&frame).await.expect("send");
            let got = tokio::time::timeout(Duration::from_secs(20), theirs_inbox.recv())
                .await
                .expect("frame within timeout")
                .expect("frame");
            assert_eq!(got.data.len(), frame.len());

            let largest = log.largest_datagram.load(Ordering::SeqCst);
            let ceiling = SCTP_PACKET_BYTES as usize + DTLS_RECORD_OVERHEAD;
            assert!(
                largest <= ceiling,
                "a {largest}-byte datagram left a socket; the budget allows {ceiling} \
             ({SCTP_PACKET_BYTES} SCTP + {DTLS_RECORD_OVERHEAD} DTLS)"
            );
            assert!(
                largest >= SCTP_PACKET_BYTES as usize,
                "the largest datagram was {largest} bytes, under the {SCTP_PACKET_BYTES}-byte \
             budget itself, so no full-size packet was measured"
            );
            offerer.close().await.expect("close offerer");
            answerer.close().await.expect("close answerer");
        }

        /// Closing both peers releases every socket they bound.
        ///
        /// The fault ferrosadb/webrtc#1 fixed on 0.17: a closed agent kept one
        /// socket per gathered candidate, and the listener ran out of descriptors
        /// in ten hours. Counted here, not assumed.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn closing_releases_every_socket() {
            let (offerer, answerer, ours, theirs, log) = recorded_pair().await;
            assert!(
                log.sockets_ever.load(Ordering::SeqCst) > 0,
                "the pair bound no sockets through the recording runtime"
            );
            offerer.close().await.expect("close offerer");
            answerer.close().await.expect("close answerer");
            drop((offerer, answerer, ours, theirs));

            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while log.live_sockets.load(Ordering::SeqCst) > 0 {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "{} of {} sockets still alive 10 s after both peers closed",
                    log.live_sockets.load(Ordering::SeqCst),
                    log.sockets_ever.load(Ordering::SeqCst)
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}
