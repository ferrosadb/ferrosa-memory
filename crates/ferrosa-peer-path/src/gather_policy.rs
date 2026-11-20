//! When an offer or answer has gathered enough ICE candidates to send.
//!
//! The broker relays one offer and one answer with no trickle, so the
//! candidates must be in the SDP. Waiting for gathering to report `Complete`
//! put them all there, but it also waited for every STUN binding request to
//! end. A local address that cannot reach the STUN server (a VPN `utun`, an
//! IPv6 socket asking an IPv4-only server, a simulator's bridge) ends only
//! when its transaction times out: 7 attempts at 300, 600, … 2100 ms, which is
//! 8400 ms. That came to 8422 ms of a 17451 ms connect measured in the
//! simulator (t_b1761f90).
//!
//! So the wait now ends when the SDP can already reach the far side by every
//! route the configured servers offer: at least one host candidate, plus a
//! server-reflexive one if a STUN server is configured, plus a relay if a
//! TURN server is. After that it waits [`SETTLE`] for sibling candidates from
//! the same round, which usually arrive within milliseconds of each other.
//! If a type never arrives, [`ENOUGH_CAP`] ends the wait with what there is,
//! provided there is a host candidate. Without any candidate it keeps waiting
//! until the caller's own timeout refuses the offer.
//!
//! Candidates that arrive after the SDP is taken are not sent. For the
//! unreachable addresses this exists to skip, nothing would have arrived.
//!
//! The app and the listener both follow this policy. It began in
//! ferrosa-mobile-core's `gather_policy`, which was measured in the simulator;
//! this is the shared copy, plain std with no WebRTC types, so either side can
//! take it. ferrosa-mobile moves to it once it is on main (t_acb801ed).

use std::time::Duration;

/// How long to wait for siblings once every expected type has a candidate.
pub const SETTLE: Duration = Duration::from_millis(150);

/// The longest wait for an expected type that has not arrived.
///
/// A reachable STUN server answers in one round trip, and a TURN allocation
/// takes two. Two seconds covers both on a slow cellular link, and is still a
/// quarter of the transaction timeout this replaces.
pub const ENOUGH_CAP: Duration = Duration::from_millis(2000);

/// Which candidate types the configured ICE servers can produce.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GatherExpect {
    /// A STUN server is configured, so a server-reflexive candidate can come.
    pub srflx: bool,
    /// A TURN server is configured, so a relay candidate can come.
    pub relay: bool,
}

impl GatherExpect {
    /// Read the expectation from ICE server URLs.
    ///
    /// `stun:` gives server-reflexive candidates. `turn:` and `turns:` give
    /// relays. Any other scheme gives nothing this policy waits for.
    pub fn from_urls<'a>(urls: impl IntoIterator<Item = &'a str>) -> Self {
        urls.into_iter().fold(Self::default(), |expect, url| {
            let url = url.trim().to_ascii_lowercase();
            Self {
                srflx: expect.srflx || url.starts_with("stun:") || url.starts_with("stuns:"),
                relay: expect.relay || url.starts_with("turn:") || url.starts_with("turns:"),
            }
        })
    }
}

/// Candidates gathered so far, by type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CandidateCounts {
    /// Local interface addresses.
    pub host: u32,
    /// Addresses a STUN server saw.
    pub srflx: u32,
    /// Addresses learned from a peer's connectivity checks.
    pub prflx: u32,
    /// TURN relay allocations.
    pub relay: u32,
}

impl CandidateCounts {
    /// Every type the servers can produce has at least one candidate.
    pub fn covers(&self, expect: GatherExpect) -> bool {
        self.host > 0 && (!expect.srflx || self.srflx > 0) && (!expect.relay || self.relay > 0)
    }

    /// `host 3 srflx 1 relay 1`: the same shape the shells log.
    pub fn describe(&self) -> String {
        let parts: Vec<String> = [
            ("host", self.host),
            ("srflx", self.srflx),
            ("prflx", self.prflx),
            ("relay", self.relay),
        ]
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(name, count)| format!("{name} {count}"))
        .collect();
        if parts.is_empty() {
            "no candidates".to_owned()
        } else {
            parts.join(" ")
        }
    }
}

/// What the wait does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GatherStep {
    /// Gathering finished on its own.
    Complete,
    /// Every expected type is present and the settle has passed.
    Enough,
    /// [`ENOUGH_CAP`] passed with a host candidate but an expected type
    /// missing. Sent anyway, and logged, because the far side may still be
    /// reachable directly.
    Capped,
    /// Keep waiting, at most this long before deciding again.
    Wait(Duration),
}

/// Decide whether the SDP is ready to send.
///
/// `covered_at` is when the counts first [covered](CandidateCounts::covers)
/// the expectation, measured from the start of gathering like `elapsed`. The
/// caller records it, so this function needs only the counts' host total.
pub fn gather_step(
    complete: bool,
    counts: CandidateCounts,
    elapsed: Duration,
    covered_at: Option<Duration>,
) -> GatherStep {
    if complete {
        return GatherStep::Complete;
    }
    if let Some(covered) = covered_at {
        let ready_at = covered + SETTLE;
        return if elapsed >= ready_at {
            GatherStep::Enough
        } else {
            GatherStep::Wait(ready_at - elapsed)
        };
    }
    if counts.host > 0 && elapsed >= ENOUGH_CAP {
        return GatherStep::Capped;
    }
    // Without a host candidate there is nothing to send, so the cap does not
    // apply; the caller's own timeout ends that wait.
    GatherStep::Wait(ENOUGH_CAP.saturating_sub(elapsed).max(SETTLE))
}

/// Interface name prefixes that never carry a control session.
///
/// Virtual bridges and peer-to-peer links: a Mac's `bridge100` (vmnet, the
/// tart VM network), Docker and Podman bridges, Apple's AWDL and low-latency
/// WLAN links, and tunnel pseudo-devices. A candidate on one is at best a pair
/// that never succeeds, and at worst the one selected: the simulator nominated
/// a relay allocated from `bridge100`, and the session died 10 s later when
/// that interface reported "Host is down" (t_b1761f90). ICE does not move off a
/// nominated pair, so the session was lost rather than rerouted.
///
/// `utun` is deliberately absent: a user VPN such as Tailscale may be the only
/// route to a home machine.
const VIRTUAL_INTERFACE_PREFIXES: [&str; 14] = [
    "bridge", "vmenet", "vmnet", "awdl", "llw", "anpi", "gif", "stf", "docker", "br-", "veth",
    "virbr", "podman", "cni",
];

/// Whether a local address may be bound for ICE candidates.
///
/// Loopback only when asked for, as the same-host tests and a simulator need.
/// Never unspecified or link-local: a peer cannot use either, and an IPv6
/// link-local is meaningless without the scope id a candidate does not carry.
pub fn usable_interface(name: &str, ip: std::net::IpAddr, allow_loopback: bool) -> bool {
    if ip.is_unspecified() || is_link_local(ip) {
        return false;
    }
    if ip.is_loopback() {
        return allow_loopback;
    }
    !VIRTUAL_INTERFACE_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn is_link_local(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_link_local(),
        std::net::IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> std::net::IpAddr {
        s.parse().expect("test address")
    }

    #[test]
    fn physical_wifi_and_cellular_interfaces_are_usable() {
        assert!(usable_interface("en0", ip("192.168.14.154"), false));
        assert!(usable_interface("pdp_ip0", ip("10.20.30.40"), false));
        assert!(usable_interface("en0", ip("2001:5a8:48c4:f101::1"), false));
    }

    /// The interface the simulator's dropped session was nominated on.
    #[test]
    fn a_vm_bridge_is_not_usable() {
        assert!(!usable_interface("bridge100", ip("192.168.64.1"), false));
        assert!(!usable_interface("docker0", ip("172.16.0.1"), false));
        assert!(!usable_interface(
            "br-f65ee8825bf4",
            ip("172.16.11.1"),
            false
        ));
        assert!(!usable_interface("awdl0", ip("2001:db8::1"), false));
    }

    #[test]
    fn a_vpn_tunnel_stays_usable() {
        assert!(usable_interface("utun4", ip("100.101.102.103"), false));
    }

    #[test]
    fn loopback_only_when_asked_and_never_link_local() {
        assert!(!usable_interface("lo0", ip("127.0.0.1"), false));
        assert!(usable_interface("lo0", ip("127.0.0.1"), true));
        assert!(!usable_interface("en0", ip("169.254.10.1"), true));
        assert!(!usable_interface("en0", ip("fe80::1"), true));
        assert!(!usable_interface("en0", ip("0.0.0.0"), true));
    }

    const BOTH: GatherExpect = GatherExpect {
        srflx: true,
        relay: true,
    };

    fn counts(host: u32, srflx: u32, relay: u32) -> CandidateCounts {
        CandidateCounts {
            host,
            srflx,
            prflx: 0,
            relay,
        }
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn complete_gathering_is_ready_whatever_the_counts() {
        assert_eq!(
            gather_step(true, CandidateCounts::default(), ms(5), None),
            GatherStep::Complete
        );
    }

    #[test]
    fn every_expected_type_present_waits_only_the_settle() {
        let have = counts(4, 1, 1);
        assert!(have.covers(BOTH));
        assert_eq!(
            gather_step(false, have, ms(300), Some(ms(250))),
            GatherStep::Wait(ms(100))
        );
        assert_eq!(
            gather_step(false, have, ms(400), Some(ms(250))),
            GatherStep::Enough
        );
    }

    #[test]
    fn a_missing_relay_holds_the_wait_until_the_cap() {
        let have = counts(4, 1, 0);
        assert!(!have.covers(BOTH));
        assert_eq!(
            gather_step(false, have, ms(1500), None),
            GatherStep::Wait(ms(500))
        );
        assert_eq!(
            gather_step(false, have, ENOUGH_CAP, None),
            GatherStep::Capped
        );
    }

    /// The case this module exists for: the old wait ran to 8400 ms.
    #[test]
    fn an_unreachable_stun_address_never_holds_the_offer_past_the_cap() {
        let have = counts(14, 0, 0);
        assert_eq!(gather_step(false, have, ms(8400), None), GatherStep::Capped);
        assert!(ENOUGH_CAP < ms(8400));
    }

    #[test]
    fn without_a_host_candidate_the_cap_does_not_send_an_empty_offer() {
        let step = gather_step(false, CandidateCounts::default(), ms(5000), None);
        assert_eq!(step, GatherStep::Wait(SETTLE));
    }

    #[test]
    fn with_no_servers_a_host_candidate_is_enough() {
        let none = GatherExpect::default();
        assert!(counts(1, 0, 0).covers(none));
        assert!(!CandidateCounts::default().covers(none));
    }

    #[test]
    fn server_urls_set_the_expectation() {
        assert_eq!(
            GatherExpect::from_urls(["stun:stun.example:3478"]),
            GatherExpect {
                srflx: true,
                relay: false
            }
        );
        assert_eq!(
            GatherExpect::from_urls([
                "TURN:relay.example:3478?transport=udp",
                "turns:relay.example:5349"
            ]),
            GatherExpect {
                srflx: false,
                relay: true
            }
        );
        assert_eq!(GatherExpect::from_urls(["stun:a", "turn:b"]), BOTH);
        assert_eq!(GatherExpect::from_urls([]), GatherExpect::default());
    }

    #[test]
    fn counts_describe_themselves_like_the_shell_log() {
        assert_eq!(counts(14, 2, 2).describe(), "host 14 srflx 2 relay 2");
        assert_eq!(CandidateCounts::default().describe(), "no candidates");
    }
}
