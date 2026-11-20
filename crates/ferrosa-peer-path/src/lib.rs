//! # ferrosa-peer-path
//!
//! The WebRTC data path every Ferrosa peer connection is built on: what one
//! datagram may cost, how a channel that has stopped draining is noticed, and
//! the one way to build the stack a data-channel connection comes from.
//!
//! Memory's peer-to-peer pack transfer and the control channel both take these
//! numbers from here, so no two ends of a session can be built to different
//! budgets. The crate carries data channels only. It registers no codec and
//! names no media type; a caller that needs more supplies its own engines
//! through [`stack::EngineSource`] and reaches the connection through
//! [`stack::RtcPeer::peer_connection`].
//!
//! ## Why the budget is set, not discovered
//!
//! The control channel is an ordered, reliable SCTP stream over DTLS over UDP.
//! webrtc-rs does no path MTU discovery: SCTP cuts every message into packets of
//! one fixed size and never adapts. A path that silently drops datagrams above
//! its limit (a black hole: mobile carriers routinely filter the ICMP that
//! would announce it) and is narrower than one full-size packet does not lose a
//! message. It stalls the WHOLE channel behind the first full-size packet,
//! forever, with no error on either side. So the packet size has to fit the
//! narrowest path we intend to work on, before anything is sent.
//!
//! ## The derivation
//!
//! | step | bytes |
//! |---|---|
//! | IPv6 minimum link MTU, which every conforming path carries | 1280 |
//! | less the IPv6 (40) and UDP (8) headers | 1232 |
//! | 464XLAT: the CLAT maps IPv4 onto IPv6, +20 bytes per packet, so an IPv4 datagram's UDP payload on a 1280-byte IPv6 path is the same | 1232 |
//! | less a safety margin for encapsulation nobody announced | -32 |
//! | = `UDP_PAYLOAD_BUDGET`, everything inside the UDP header | **1200** |
//! | less the worst TURN framing webrtc-rs sends (a Send indication) | -59 |
//! | less DTLS 1.2 AES-128-GCM record overhead | -37 |
//! | = `SCTP_PACKET_BYTES`, what SCTP may put in one packet | **1104** |
//!
//! The webrtc-rs default is 1191, which is 1228 bytes after DTLS: it fits a bare
//! 1280-byte path by four bytes and nothing layered on top of it. A TURN relay
//! alone takes it to 1287.

/// The one way to build settings for a connection that carries the control
/// channel.
///
/// `SettingEngine` is WebRTC's type, so unlike the numbers above this is behind
/// the optional `setting-engine` feature.
#[cfg(feature = "setting-engine")]
pub mod settings;

/// The one way to build the WebRTC stack those settings go into, so callers
/// say what a connection needs and never name the library's builders. Same
/// feature, same reason.
#[cfg(feature = "setting-engine")]
pub mod stack;

// When an offer or answer has gathered enough candidates to send, and which
// local interfaces may carry a session. Plain std, so not behind the feature.
// A plain comment, not `///`: an outer doc here is merged with the module's own
// `//!` docs and rustdoc then resolves their intra-doc links (`SETTLE`,
// `ENOUGH_CAP`) from this parent scope, where they do not exist.
pub mod gather_policy;

// Trickle ICE over the broker's `ice` signal: how it is negotiated and the
// one wire format both sides read. Plain std, so not behind the feature.
pub mod trickle;

/// The byte budget, derived above.
pub mod budget {
    /// IPv6's minimum link MTU (RFC 8200 §5).
    pub const IPV6_MINIMUM_MTU: usize = 1280;

    /// The largest UDP payload every conforming path carries unfragmented:
    /// the IPv6 minimum less 40 bytes of IPv6 header and 8 of UDP.
    ///
    /// Also the 464XLAT limit. The CLAT rewrites a 20-byte IPv4 header into a
    /// 40-byte IPv6 one, so on a 1280-byte IPv6 path the IPv4 packet may be
    /// 1260 bytes, and its UDP payload is again 1232.
    pub const PATH_FLOOR_UDP_PAYLOAD: usize = IPV6_MINIMUM_MTU - 40 - 8;

    /// Held back from the floor for encapsulation that is not announced: a
    /// carrier tunnel, a VPN the phone did not mention, a second NAT64 hop.
    pub const MARGIN: usize = 32;

    /// Everything a control-channel datagram may carry inside its UDP header,
    /// TURN framing included.
    pub const UDP_PAYLOAD_BUDGET: usize = PATH_FLOOR_UDP_PAYLOAD - MARGIN;

    /// The worst TURN framing webrtc-rs puts around one DTLS record.
    ///
    /// Until a channel binding is ready, `turn::client::relay_conn` sends a
    /// Send indication: STUN header 20, DATA attribute header 4 plus up to 3
    /// bytes of padding, XOR-PEER-ADDRESS 24 for an IPv6 peer, FINGERPRINT 8.
    /// A bound channel costs 4 (ChannelData) plus padding, far less.
    pub const TURN_SEND_INDICATION_OVERHEAD: usize = 20 + 4 + 3 + 24 + 8;

    /// DTLS 1.2 record overhead for the suite webrtc-rs negotiates with itself,
    /// TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256: a 13-byte record header, an
    /// 8-byte explicit nonce and a 16-byte tag.
    ///
    /// AES-256-CBC-SHA, the second preference, costs up to 65 (IV 16, MAC 20,
    /// padding up to 16). At this packet size that still fits the path floor
    /// through a TURN Send indication (1104 + 65 + 59 = 1228), only without the
    /// margin.
    pub const DTLS_RECORD_OVERHEAD: usize = 13 + 8 + 16;

    /// The largest SCTP packet the control channel sends, handed to
    /// `SettingEngine::set_sctp_mtu` on both ends.
    pub const SCTP_PACKET_BYTES: u32 =
        (UDP_PAYLOAD_BUDGET - TURN_SEND_INDICATION_OVERHEAD - DTLS_RECORD_OVERHEAD) as u32;

    /// webrtc-sctp's own packet size when none is configured, kept to name
    /// what the budget replaced.
    pub const WEBRTC_SCTP_DEFAULT_PACKET_BYTES: u32 = 1191;

    /// The largest control message either end sends or accepts. SCTP carries
    /// it in as many packets as it takes; this bounds what one reassembly may
    /// hold.
    ///
    /// One byte under 64 KiB, not 64 KiB. SCTP advertises and accepts a 65536
    /// byte message (the SDP default `max-message-size`, RFC 8841 §6.1), but
    /// webrtc-rs reads each message into a `u16::MAX` buffer: a 65536-byte
    /// message fails that read and CLOSES the receiver's channel. Measured on
    /// 2026-09-23 by `tests/control_frame_path_mtu.rs`.
    pub const MAX_MESSAGE_BYTES: usize = u16::MAX as usize;

    /// The largest complete control frame either end sends or accepts, DERIVED
    /// here beside the packet budget so the two cannot disagree.
    ///
    /// A frame is not a packet: SCTP cuts a frame into as many packets as it
    /// takes, so the frame bound is what one reassembly may hold and the packet
    /// bound is what one datagram may carry. What they must agree on is that a
    /// full-size packet is expressible at all -- a frame bound below the packet
    /// bound is a channel that cannot send one packet.
    ///
    /// It is derived, not supplied. A caller used to be able to hand
    /// `validate_config` any `usize` in range, which is how the frame and packet
    /// budgets could be two numbers that drifted apart.
    pub const CONTROL_FRAME_BYTES: usize = MAX_MESSAGE_BYTES;

    /// The frame bound can always express one full-size packet. This is the
    /// "cannot disagree" of the two budgets, checked where both are defined and
    /// therefore at compile time rather than at the seam that used to check it
    /// at run time.
    const _: () = assert!(CONTROL_FRAME_BYTES >= SCTP_PACKET_BYTES as usize);

    /// How many SCTP packets one piece of a chunked frame may span.
    ///
    /// The frame bound is what a message MAY be, not a size to cut to: a
    /// 65,535-byte message is sixty packets the ordered channel delivers whole,
    /// and a liveness ping queued behind it waits that long. Four packets is a
    /// hiccup on a cellular uplink.
    pub const CHUNK_PACKETS: usize = 4;

    /// The size one piece of a chunked frame is cut to, envelope included:
    /// [`CHUNK_PACKETS`] full packets. Both ends cut to this number.
    pub const CHUNK_MESSAGE_BYTES: usize = SCTP_PACKET_BYTES as usize * CHUNK_PACKETS;

    /// The most a sender lets the channel hold before it waits for it to drain.
    ///
    /// Four pieces. `buffered_amount` falls only as the peer acknowledges, so
    /// this caps throughput at about `SEND_HIGH_WATER_BYTES / RTT` -- 700 kbit/s
    /// at a 200 ms cellular round trip -- while bounding how long anything
    /// queued behind a burst waits.
    pub const SEND_HIGH_WATER_BYTES: usize = 4 * CHUNK_MESSAGE_BYTES;

    /// How long a send waits for a channel over [`SEND_HIGH_WATER_BYTES`] to
    /// drain before it fails by name.
    ///
    /// The drain watch's own stall threshold: nothing acknowledged for this
    /// long is several failed SCTP retransmissions, not a slow link. One piece
    /// draining in this time needs only ~7 kbit/s.
    pub const SEND_DRAIN_LIMIT: std::time::Duration = super::drain::STALL_AFTER;

    /// The most pieces a peer that declared nothing more joins into one
    /// message: every listener and app that shipped chunking caps at 512.
    ///
    /// A sender facing such a peer grows its pieces (never past
    /// [`CONTROL_FRAME_BYTES`]) rather than exceed it or refuse a payload the
    /// peer can take.
    pub const LEGACY_MAX_CHUNKS_PER_MESSAGE: usize = 512;

    /// The most pieces this build joins into one message, declared to the
    /// peer so it can keep [`CHUNK_MESSAGE_BYTES`] pieces for any payload up to
    /// the 4 MiB reassembly cap (~1,350 pieces).
    pub const MAX_CHUNKS_PER_MESSAGE: usize = 2048;

    const _: () = assert!(CHUNK_MESSAGE_BYTES <= CONTROL_FRAME_BYTES);
    const _: () = assert!(MAX_CHUNKS_PER_MESSAGE >= LEGACY_MAX_CHUNKS_PER_MESSAGE);

    /// The two sizes of one control path, taken together.
    ///
    /// One value rather than two: a caller cannot hand a session a frame limit
    /// that disagrees with the packet budget, because a caller cannot hand a
    /// frame limit at all. `ControlSessionConfig` no longer has one to set.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ControlPathBudget {
        packet_bytes: u32,
        frame_bytes: usize,
    }

    impl ControlPathBudget {
        /// The one budget a control-carrying connection's settings are built to.
        #[must_use]
        pub const fn new() -> Self {
            Self {
                packet_bytes: SCTP_PACKET_BYTES,
                frame_bytes: CONTROL_FRAME_BYTES,
            }
        }

        /// The largest SCTP packet this peer sends on the control channel.
        #[must_use]
        pub const fn packet_bytes(&self) -> u32 {
            self.packet_bytes
        }

        /// The largest complete control frame either end sends or accepts.
        #[must_use]
        pub const fn frame_bytes(&self) -> usize {
            self.frame_bytes
        }
    }

    impl Default for ControlPathBudget {
        fn default() -> Self {
            Self::new()
        }
    }
}

pub mod drain {
    //! Noticing a control channel that has stopped draining.
    //!
    //! The one symptom of a path-MTU black hole that either sender can see:
    //! bytes go in, SCTP never gets them acknowledged, and the channel's
    //! buffered amount stops falling. Everything else looks healthy -- ICE is
    //! connected, small packets still cross, nothing errors.
    //!
    //! Pure and clock-free (the caller passes elapsed time) so the edges can be
    //! tested without a network and without waiting.

    use std::time::Duration;

    /// How long bytes may sit unacknowledged before the channel is reported as
    /// no longer draining. SCTP's first retransmission timeout is 1s and its
    /// backoff doubles, so five seconds is several retransmissions that all
    /// failed, not one slow acknowledgement.
    pub const STALL_AFTER: Duration = Duration::from_secs(5);

    /// How long a stall lasts before the session is reported degraded: the
    /// point at which the operator should be told, because it is not going to
    /// clear by itself.
    pub const DEGRADED_AFTER: Duration = Duration::from_secs(15);

    /// How often a caller should sample. Edges are at whole-second resolution,
    /// which is all the thresholds need.
    pub const SAMPLE_EVERY: Duration = Duration::from_secs(1);

    /// What the channel is doing, as far as the sender can tell.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum DrainHealth {
        /// Nothing is waiting, or what is waiting is being acknowledged.
        Flowing,
        /// Bytes have waited `STALL_AFTER` without any being acknowledged.
        Stalled,
        /// A stall has lasted `DEGRADED_AFTER`: show it to the operator.
        Degraded,
    }

    impl DrainHealth {
        /// The wire and log name.
        #[must_use]
        pub const fn as_str(self) -> &'static str {
            match self {
                Self::Flowing => "flowing",
                Self::Stalled => "stalled",
                Self::Degraded => "degraded",
            }
        }
    }

    /// A change in [`DrainHealth`]. Only changes are reported, never a
    /// steady state, so a stall that lasts an hour is three log lines.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum DrainEdge {
        /// Nothing drained for `waited` with `buffered` bytes queued.
        StoppedDraining {
            /// Bytes queued and unacknowledged.
            buffered: u64,
            /// How long since anything was acknowledged.
            waited: Duration,
        },
        /// The stall reached `DEGRADED_AFTER`.
        Degraded {
            /// Bytes queued and unacknowledged.
            buffered: u64,
            /// How long since anything was acknowledged.
            waited: Duration,
        },
        /// Bytes are being acknowledged again.
        Recovered {
            /// How long nothing had been acknowledged.
            stalled_for: Duration,
        },
    }

    impl DrainEdge {
        /// The operator-facing line for this edge.
        #[must_use]
        pub fn describe(&self) -> String {
            match self {
                Self::StoppedDraining { buffered, waited } => format!(
                    "control channel stopped draining: {buffered} bytes buffered for {}s",
                    waited.as_secs()
                ),
                Self::Degraded { buffered, waited } => format!(
                    "control channel stalled: {buffered} bytes buffered for {}s; likely network MTU",
                    waited.as_secs()
                ),
                Self::Recovered { stalled_for } => {
                    format!("control channel recovered after {}s", stalled_for.as_secs())
                }
            }
        }
    }

    /// Tracks one channel's drain progress from periodic samples.
    #[derive(Debug, Clone)]
    pub struct DrainWatch {
        health: DrainHealth,
        drained: u64,
        last_progress: Duration,
    }

    impl Default for DrainWatch {
        fn default() -> Self {
            Self::new()
        }
    }

    impl DrainWatch {
        /// A watch that starts flowing at elapsed time zero.
        #[must_use]
        pub const fn new() -> Self {
            Self {
                health: DrainHealth::Flowing,
                drained: 0,
                last_progress: Duration::ZERO,
            }
        }

        /// Current health.
        #[must_use]
        pub const fn health(&self) -> DrainHealth {
            self.health
        }

        /// Record one sample.
        ///
        /// `now` is monotonic time since the watch began. `sent` is every
        /// application byte ever handed to the channel; `buffered` is what the
        /// channel still holds unacknowledged. Their difference is what has
        /// drained, which only grows while the path works -- unlike `buffered`
        /// alone, which a sender outpacing a healthy slow link also makes grow.
        pub fn observe(&mut self, now: Duration, sent: u64, buffered: u64) -> Option<DrainEdge> {
            let drained = sent.saturating_sub(buffered);
            let progressed = drained > self.drained || buffered == 0;
            self.drained = self.drained.max(drained);
            if progressed {
                let stalled_for = now.saturating_sub(self.last_progress);
                self.last_progress = now;
                if self.health == DrainHealth::Flowing {
                    return None;
                }
                self.health = DrainHealth::Flowing;
                return Some(DrainEdge::Recovered { stalled_for });
            }
            let waited = now.saturating_sub(self.last_progress);
            match self.health {
                DrainHealth::Flowing if waited >= STALL_AFTER => {
                    self.health = DrainHealth::Stalled;
                    Some(DrainEdge::StoppedDraining { buffered, waited })
                }
                DrainHealth::Stalled if waited >= DEGRADED_AFTER => {
                    self.health = DrainHealth::Degraded;
                    Some(DrainEdge::Degraded { buffered, waited })
                }
                _ => None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::budget::*;
    use super::drain::*;
    use std::time::Duration;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn the_budget_is_the_derivation_in_the_module_docs() {
        assert_eq!(PATH_FLOOR_UDP_PAYLOAD, 1232);
        assert_eq!(UDP_PAYLOAD_BUDGET, 1200);
        assert_eq!(TURN_SEND_INDICATION_OVERHEAD, 59);
        assert_eq!(DTLS_RECORD_OVERHEAD, 37);
        assert_eq!(SCTP_PACKET_BYTES, 1104);
    }

    #[test]
    fn the_chunk_and_send_numbers_are_pinned() {
        // Literals on purpose: the phone holds a copy pinned equal to these,
        // and a number that moved here without moving there is two ends cut
        // to different sizes.
        assert_eq!(CHUNK_MESSAGE_BYTES, 4416);
        assert_eq!(SEND_HIGH_WATER_BYTES, 17_664);
        assert_eq!(SEND_DRAIN_LIMIT, secs(5));
        assert_eq!(LEGACY_MAX_CHUNKS_PER_MESSAGE, 512);
        assert_eq!(MAX_CHUNKS_PER_MESSAGE, 2048);
    }

    #[test]
    fn the_worst_datagram_fits_the_path_floor_and_the_default_does_not() {
        let worst =
            |sctp: u32| sctp as usize + DTLS_RECORD_OVERHEAD + TURN_SEND_INDICATION_OVERHEAD;
        assert!(worst(SCTP_PACKET_BYTES) <= UDP_PAYLOAD_BUDGET);
        // Even under the slower CBC suite, the floor still holds.
        assert!(
            SCTP_PACKET_BYTES as usize + 65 + TURN_SEND_INDICATION_OVERHEAD
                <= PATH_FLOOR_UDP_PAYLOAD
        );
        assert!(
            worst(WEBRTC_SCTP_DEFAULT_PACKET_BYTES) > PATH_FLOOR_UDP_PAYLOAD,
            "if the default fit, the budget would not be needed"
        );
    }

    #[test]
    fn an_idle_channel_never_stalls() {
        let mut watch = DrainWatch::new();
        for t in 0..120 {
            assert_eq!(watch.observe(secs(t), 5_000, 0), None);
        }
        assert_eq!(watch.health(), DrainHealth::Flowing);
    }

    #[test]
    fn a_slow_link_behind_a_fast_sender_is_not_a_stall() {
        // Buffered grows every sample, but bytes are still being acknowledged.
        let mut watch = DrainWatch::new();
        for t in 0..60u64 {
            let sent = t * 10_000;
            let drained = t * 1_000;
            assert_eq!(
                watch.observe(secs(t), sent, sent - drained),
                None,
                "at {t}s"
            );
        }
    }

    #[test]
    fn a_stall_reports_three_edges_in_its_whole_life() {
        let mut watch = DrainWatch::new();
        assert_eq!(watch.observe(secs(0), 100, 0), None);
        let mut edges = Vec::new();
        // 4000 bytes go in and nothing is ever acknowledged for 60s.
        for t in 1..=60 {
            edges.extend(watch.observe(secs(t), 4_100, 4_000));
        }
        // Then the path clears.
        edges.extend(watch.observe(secs(61), 4_100, 0));
        edges.extend(watch.observe(secs(62), 4_100, 0));
        assert_eq!(
            edges,
            vec![
                DrainEdge::StoppedDraining {
                    buffered: 4_000,
                    waited: STALL_AFTER
                },
                DrainEdge::Degraded {
                    buffered: 4_000,
                    waited: DEGRADED_AFTER
                },
                DrainEdge::Recovered {
                    stalled_for: secs(61)
                },
            ]
        );
        assert_eq!(watch.health(), DrainHealth::Flowing);
    }

    #[test]
    fn partial_progress_ends_a_stall() {
        let mut watch = DrainWatch::new();
        for t in 0..=5 {
            watch.observe(secs(t), 9_000, 9_000);
        }
        assert_eq!(watch.health(), DrainHealth::Stalled);
        assert_eq!(
            watch.observe(secs(6), 9_000, 8_000),
            Some(DrainEdge::Recovered {
                stalled_for: secs(6)
            })
        );
    }

    #[test]
    fn the_edge_lines_say_what_the_operator_needs() {
        let stalled = DrainEdge::StoppedDraining {
            buffered: 1169,
            waited: secs(5),
        }
        .describe();
        assert_eq!(
            stalled,
            "control channel stopped draining: 1169 bytes buffered for 5s"
        );
        let degraded = DrainEdge::Degraded {
            buffered: 1169,
            waited: secs(15),
        }
        .describe();
        assert!(degraded.contains("likely network MTU"), "{degraded}");
        let recovered = DrainEdge::Recovered {
            stalled_for: secs(20),
        }
        .describe();
        assert_eq!(recovered, "control channel recovered after 20s");
    }
}
