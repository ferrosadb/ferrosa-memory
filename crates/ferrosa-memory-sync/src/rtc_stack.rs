//! The one place in this crate that names the WebRTC library's
//! peer-connection and data-channel types.
//!
//! A caller says what its connection needs, as a [`PeerProfile`], and holds an
//! [`RtcPeer`] and its [`RtcChannel`]s rather than the library's connection, so
//! moving the library is a change to this file rather than to every caller.
//!
//! webrtc 0.21 delivers a connection's events through ONE handler fixed when it
//! is built, and a data channel's through a `poll()` that must be driven: an
//! unpolled channel throttles the association every other channel shares. So
//! every channel handed out here has its own pump, and every event a caller
//! needs is published on a channel or a watch: the peer's state, the channels
//! the remote opens, each channel's state and messages.
//!
//! Send pacing is the library's own send-buffer limit. A connection is built
//! with a send mark; a channel's outstanding bytes (handed to it and not yet
//! acknowledged) are held to it, and [`RtcChannel::room`] waits, level
//! triggered, until they are under it.
//!
//! Data channels only. No codec is registered, so an offer carries none: media
//! is not a capability of this crate.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use bytes::BytesMut;
use rtc::ice::mdns::MulticastDnsMode;
use rtc::ice::network_type::NetworkType;
use tokio::sync::{mpsc, watch};
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelState};
use webrtc::media_stream::track_remote::TrackRemote;
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCConfigurationBuilder, RTCIceGatheringState, RTCIceServer, RTCPeerConnectionState,
    RTCRtcpMuxPolicy, RTCSessionDescription, Registry, SettingEngine, SettingEngineBuilder,
    register_default_interceptors,
};
use webrtc::runtime::TokioRuntime;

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

/// The one event handler a connection gets, fixed when it is built.
///
/// Every method returns at once: they run on the connection's driver, so
/// anything that waits, such as reading an arriving channel's label, is
/// spawned.
struct PeerEvents {
    state: Arc<watch::Sender<PeerState>>,
    gathering: watch::Sender<RTCIceGatheringState>,
    incoming: mpsc::Sender<(RtcChannel, ChannelInbox)>,
    inbound: InboundPolicy,
    refused: Arc<AtomicU64>,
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

    async fn on_track(&self, _track: Arc<dyn TrackRemote>) {
        // Nothing in this crate receives media. A peer that sends a track
        // anyway is told about once per track.
        tracing::warn!("ignoring a media track the remote sent: this side receives none");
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
    inbound: InboundPolicy,
}

impl RtcPeer {
    /// A subscription to the connection's state.
    #[must_use]
    pub fn state(&self) -> watch::Receiver<PeerState> {
        self.state.subscribe()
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
            .map_err(|error| format!("set local answer: {error}"))?;
        self.wait_gathered().await?;
        self.local_sdp("answer").await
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

    async fn wait_gathered(&self) -> Result<(), String> {
        let mut gathering = self.gathering.clone();
        match tokio::time::timeout(
            GATHER_TIMEOUT,
            gathering.wait_for(|state| *state == RTCIceGatheringState::Complete),
        )
        .await
        {
            Ok(Ok(_)) => Ok(()),
            // The handler owns the sender, and the connection owns the
            // handler: the connection is gone.
            Ok(Err(_)) => Err("the connection went away during ICE gathering".to_owned()),
            Err(_) => Err(format!(
                "ICE gathering did not complete within {} s",
                GATHER_TIMEOUT.as_secs()
            )),
        }
    }

    async fn local_sdp(&self, what: &str) -> Result<String, String> {
        self.connection
            .local_description()
            .await
            .map(|description| description.sdp)
            .ok_or_else(|| format!("no local {what} after applying one"))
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

/// A built stack, from which peer connections are made. Cheap to clone.
#[derive(Clone, Debug)]
pub struct PeerStack {
    profile: PeerProfile,
}

impl PeerStack {
    /// Build a data-channel-only stack the profile describes.
    ///
    /// # Errors
    /// The library refusing the interceptors; nothing substitutes a default.
    pub fn build(profile: &PeerProfile) -> Result<Self, String> {
        let stack = Self { profile: *profile };
        // Every connection builds its own engines, since the library's builder
        // consumes them. Building one here refuses a stack that could never
        // make a connection, at the place it is configured.
        stack.engines()?;
        Ok(stack)
    }

    /// The profile this stack was built from.
    #[must_use]
    pub fn profile(&self) -> PeerProfile {
        self.profile
    }

    fn engines(&self) -> Result<(MediaEngine, Registry), String> {
        let mut media = MediaEngine::default();
        let registry = register_default_interceptors(Registry::new(), &mut media)
            .map_err(|error| format!("interceptors: {error}"))?;
        Ok((media, registry))
    }

    fn setting_engine(&self) -> SettingEngine {
        let profile = self.profile;
        let settings = SettingEngineBuilder::new()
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
        .build()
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
        let (incoming, channels) = mpsc::channel(INCOMING_CHANNELS);
        let events = PeerEvents {
            state: Arc::clone(&state),
            gathering: gathering_tx,
            incoming,
            inbound: policy.inbound,
            refused: Arc::new(AtomicU64::new(0)),
        };
        let connection = PeerConnectionBuilder::new()
            .with_configuration(ice_configuration(ice_servers))
            .with_media_engine(media)
            .with_interceptor_registry(registry)
            .with_setting_engine(self.setting_engine())
            .with_runtime(Arc::new(TokioRuntime))
            // One byte over the mark, so a channel is writable at exactly "no
            // more than the mark outstanding" and the library's own blocking
            // send agrees with every pacer built on `room`.
            .with_data_channel_send_buffer_limit(policy.send_mark.saturating_add(1))
            .with_handler(Arc::new(events))
            .with_udp_addrs(udp_addrs(&self.profile))
            .build()
            .await
            .map_err(|error| format!("the peer connection could not bind its sockets: {error}"))?;
        let peer = RtcPeer {
            connection: Arc::new(connection),
            state,
            gathering,
            inbound: policy.inbound,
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
/// A wildcard means every interface of its family, one socket each, with
/// loopback and link-local skipped, so loopback is added by name when the
/// profile asks for it. No interfaces is no addresses: nothing is bound and
/// nothing gathered.
fn udp_addrs(profile: &PeerProfile) -> Vec<String> {
    if profile.gathering == Gathering::NoInterfaces {
        return Vec::new();
    }
    let mut addrs = vec!["0.0.0.0:0".to_owned()];
    if profile.families == AddressFamilies::Ipv4AndIpv6 {
        addrs.push("[::]:0".to_owned());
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
    use std::time::Instant;

    use super::*;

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

    fn looped() -> PeerProfile {
        PeerProfile {
            loopback: true,
            ..profile()
        }
    }

    const POLICY: ChannelPolicy = ChannelPolicy {
        inbound: InboundPolicy {
            capacity: 8,
            overflow: Overflow::Backpressure,
        },
        send_mark: 64 * 1024,
    };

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

    /// An offer from the data-only stack names no codec.
    #[tokio::test]
    async fn an_offer_carries_a_data_channel_and_no_codec() {
        let stack = PeerStack::build(&profile()).expect("stack");
        let (peer, _incoming) = stack
            .new_peer_connection(Vec::new(), POLICY)
            .await
            .expect("peer");
        let _channel = peer.create_channel("probe").await.expect("channel");
        let sdp = peer.offer(OfferGathering::None).await.expect("offer");
        peer.close().await.expect("close");
        assert!(sdp.contains("m=application"), "no data section:\n{sdp}");
        assert!(
            !sdp.contains("m=video") && !sdp.contains("m=audio"),
            "media offered:\n{sdp}"
        );
    }

    /// A zero-capacity inbox could never deliver anything; refused by name.
    #[tokio::test]
    async fn a_zero_inbound_capacity_is_refused() {
        let stack = PeerStack::build(&profile()).expect("stack");
        let policy = ChannelPolicy {
            inbound: InboundPolicy {
                capacity: 0,
                overflow: Overflow::CloseChannel,
            },
            ..POLICY
        };
        let refused = stack.new_peer_connection(Vec::new(), policy).await;
        assert!(refused.is_err(), "a zero-capacity inbox was accepted");
    }

    /// A zero send mark would block every send forever; refused by name.
    #[tokio::test]
    async fn a_zero_send_mark_is_refused() {
        let stack = PeerStack::build(&profile()).expect("stack");
        let policy = ChannelPolicy {
            send_mark: 0,
            ..POLICY
        };
        let refused = stack.new_peer_connection(Vec::new(), policy).await;
        assert!(refused.is_err(), "a zero send mark was accepted");
    }

    /// No interfaces binds nothing; loopback is named, since a wildcard never
    /// yields it; IPv6 only when the profile asks.
    #[test]
    fn the_profile_decides_what_is_bound() {
        assert!(udp_addrs(&no_interfaces()).is_empty());
        assert_eq!(udp_addrs(&looped()), vec!["0.0.0.0:0", "127.0.0.1:0"]);
        let both = PeerProfile {
            families: AddressFamilies::Ipv4AndIpv6,
            ..profile()
        };
        assert_eq!(udp_addrs(&both), vec!["0.0.0.0:0", "[::]:0"]);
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
