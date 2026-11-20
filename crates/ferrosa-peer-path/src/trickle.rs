//! Trickle ICE over the broker's `ice` signal.
//!
//! The broker relays one offer and one answer, and until now every candidate
//! had to be inside them. The listener's answer therefore waited for its TURN
//! allocation: measured on the tart VM (sim → VM, 2026-11-12), host candidates
//! were ready 11 ms after the offer arrived, server-reflexive at 36 ms, and the
//! relay at 190 ms, which is when the answer left. Every connect paid that
//! allocation, including the LAN ones that never use a relay.
//!
//! Trickle (RFC 8838) lets the answer leave with what it has and send the rest
//! after it. Both halves must agree. An offer that carries
//! `a=ferrosa-trickle:sdpfrag` declares that its sender applies candidates that
//! arrive as `ice` signals after the answer, and a listener only trickles to an
//! offer that says so. An app that predates this sends no such line and gets
//! the whole answer as before, which matters because that app also discards
//! any signal that is not the answer.
//!
//! The standard declaration, `a=ice-options:trickle` (RFC 8840 §4.1.1), cannot
//! serve. It says the sender's ICE agent can take late candidates, not that
//! anything carries them to it here, and libwebrtc puts it in every offer: the
//! shipped Android app declares it while its connector reads only the answer
//! off the broker. Keyed on it, the listener would answer that app early and
//! its late candidates would be dropped with no error. A receiver ignores an
//! attribute it does not know (RFC 8866 §5.13), so the private one is safe to
//! send to any listener.
//!
//! A trickled candidate travels as an `application/trickle-ice-sdpfrag` body
//! (RFC 8840 §9): the ICE username fragment, the media id, and the candidate
//! line. The fragment ties the candidate to one ICE generation, so a candidate
//! left over from before an ICE restart is refused rather than applied to the
//! wrong one.
//!
//! The binding hello signs the offer and the answer, not the trickled lines.
//! That is the same trust a candidate already had: what authenticates the far
//! end is the DTLS fingerprint inside the signed SDP. A forged candidate can at
//! most send a few integrity-protected STUN checks to an address that does not
//! answer them.
//!
//! Plain std: the app and the listener both build this, and neither should
//! need WebRTC to read the wire format.

/// The broker's limit on one `ice` signal (the gateway's `MAX_ICE_BYTES`).
pub const MAX_FRAGMENT_BYTES: usize = 1024;

/// The session attribute that declares trickle over the broker, and the one
/// payload format this module defines for it.
const TRICKLE_OPTION: &str = "a=ferrosa-trickle:sdpfrag";

/// Whether an SDP declares that its sender applies candidates trickled to it
/// over the broker, as [`TrickledCandidate`] payloads.
pub fn declares_trickle(sdp: &str) -> bool {
    sdp.lines()
        .filter_map(|line| {
            line.trim_end_matches('\r')
                .strip_prefix("a=ferrosa-trickle:")
        })
        .any(|value| value.split_whitespace().any(|format| format == "sdpfrag"))
}

/// The SDP with `a=ferrosa-trickle:sdpfrag` added at session level.
///
/// Placed before the first `a=` or `m=` line: session attributes follow the
/// `t=`, `r=`, `z=` and `k=` lines (RFC 8866 §5), so that position is legal
/// whatever else the session carries. Unchanged if it already declares trickle.
///
/// # Errors
/// An SDP with no `a=` or `m=` line, which no WebRTC offer is.
pub fn declare_trickle(sdp: &str) -> Result<String, String> {
    if declares_trickle(sdp) {
        return Ok(sdp.to_owned());
    }
    let mut out = String::with_capacity(sdp.len() + TRICKLE_OPTION.len() + 2);
    let mut placed = false;
    for line in sdp.split_inclusive('\n') {
        if !placed && (line.starts_with("a=") || line.starts_with("m=")) {
            out.push_str(TRICKLE_OPTION);
            out.push_str("\r\n");
            placed = true;
        }
        out.push_str(line);
    }
    if placed {
        Ok(out)
    } else {
        Err("the SDP has no attribute or media line to declare trickle before".to_owned())
    }
}

/// The ICE username fragment an SDP declares, if it declares one.
pub fn ice_ufrag(sdp: &str) -> Option<&str> {
    sdp.lines()
        .find_map(|line| line.trim_end_matches('\r').strip_prefix("a=ice-ufrag:"))
}

/// Whether the SDP already carries this candidate (`candidate:…`, no `a=`).
///
/// A candidate gathered just before the SDP was read is both in the SDP and in
/// the feed of late ones; sending it twice is harmless but wasteful, so the
/// sender skips it.
pub fn sdp_carries(sdp: &str, candidate: &str) -> bool {
    sdp.lines()
        .filter_map(|line| line.trim_end_matches('\r').strip_prefix("a="))
        .any(|value| value == candidate)
}

/// One trickled candidate: an RFC 8840 sdpfrag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrickledCandidate {
    /// The ICE generation's username fragment.
    pub ufrag: String,
    /// The media section's id, when the sender knows it.
    pub mid: Option<String>,
    /// The candidate attribute's value: `candidate:…`.
    pub candidate: String,
}

impl TrickledCandidate {
    /// The signal payload.
    ///
    /// # Errors
    /// A field that would break the line format, or a payload over
    /// [`MAX_FRAGMENT_BYTES`].
    pub fn to_payload(&self) -> Result<String, String> {
        let fields = [Some(&self.ufrag), self.mid.as_ref(), Some(&self.candidate)];
        if fields
            .iter()
            .flatten()
            .any(|field| field.is_empty() || field.contains(['\r', '\n']))
        {
            return Err("a trickled candidate's fields must be single, non-empty lines".to_owned());
        }
        if !self.candidate.starts_with("candidate:") {
            return Err(format!("{:?} is not a candidate attribute", self.candidate));
        }
        let mut payload = format!("a=ice-ufrag:{}\r\n", self.ufrag);
        if let Some(mid) = &self.mid {
            payload.push_str(&format!("a=mid:{mid}\r\n"));
        }
        payload.push_str(&format!("a={}\r\n", self.candidate));
        within_limit(payload)
    }

    /// Read a signal payload.
    ///
    /// # Errors
    /// Anything other than one ufrag, at most one mid, and one candidate.
    pub fn from_payload(payload: &str) -> Result<Self, String> {
        let payload = within_limit(payload.to_owned())?;
        let mut ufrag = None;
        let mut mid = None;
        let mut candidate = None;
        for line in payload.lines().map(|line| line.trim_end_matches('\r')) {
            let (slot, value) = if let Some(value) = line.strip_prefix("a=ice-ufrag:") {
                (&mut ufrag, value)
            } else if let Some(value) = line.strip_prefix("a=mid:") {
                (&mut mid, value)
            } else if let Some(value) = line.strip_prefix("a=") {
                if !value.starts_with("candidate:") {
                    return Err(format!("unexpected line in a trickled candidate: {line:?}"));
                }
                (&mut candidate, value)
            } else if line.is_empty() {
                continue;
            } else {
                return Err(format!("unexpected line in a trickled candidate: {line:?}"));
            };
            if value.is_empty() || slot.replace(value.to_owned()).is_some() {
                return Err(format!("a trickled candidate repeats or empties {line:?}"));
            }
        }
        Ok(Self {
            ufrag: ufrag.ok_or("a trickled candidate has no ice-ufrag")?,
            mid,
            candidate: candidate.ok_or("a trickled candidate has no candidate line")?,
        })
    }
}

fn within_limit(payload: String) -> Result<String, String> {
    if payload.len() > MAX_FRAGMENT_BYTES {
        return Err(format!(
            "a trickled candidate is {} bytes; the broker carries at most {MAX_FRAGMENT_BYTES}",
            payload.len()
        ));
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape webrtc-rs produces: session lines, then one data m-section.
    const OFFER: &str = "v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\na=fingerprint:sha-256 AA\r\na=group:BUNDLE 0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=ice-ufrag:hDAwPihI\r\na=ice-pwd:secretsecret\r\na=mid:0\r\na=candidate:1 1 udp 2130706431 192.168.64.2 57138 typ host\r\n";

    const RELAY: &str = "candidate:3070090210 1 udp 16777215 168.220.84.88 49191 typ relay raddr 192.168.14.154 rport 53836";

    #[test]
    fn an_offer_without_the_option_does_not_declare_trickle() {
        assert!(!declares_trickle(OFFER));
    }

    #[test]
    fn declaring_trickle_adds_one_session_line_before_the_first_attribute() {
        let declared = declare_trickle(OFFER).expect("declare");
        assert!(declares_trickle(&declared));
        assert!(declared.contains("t=0 0\r\na=ferrosa-trickle:sdpfrag\r\na=fingerprint"));
        assert_eq!(declared.len(), OFFER.len() + TRICKLE_OPTION.len() + 2);
        // Idempotent: a second declaration changes nothing.
        assert_eq!(declare_trickle(&declared).expect("again"), declared);
    }

    /// The shipped Android app's libwebrtc offer carries the STANDARD option,
    /// and its connector discards `ice` signals. It must not read as trickle.
    #[test]
    fn the_standard_ice_option_alone_is_not_a_declaration() {
        assert!(!declares_trickle(
            "v=0\r\nt=0 0\r\na=ice-options:trickle\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n"
        ));
    }

    #[test]
    fn a_later_format_beside_sdpfrag_counts_and_a_lookalike_does_not() {
        assert!(declares_trickle(
            "v=0\r\na=ferrosa-trickle:json sdpfrag\r\n"
        ));
        assert!(!declares_trickle("v=0\r\na=ferrosa-trickle:sdpfrag2\r\n"));
    }

    #[test]
    fn an_sdp_with_nowhere_to_declare_is_refused() {
        assert!(declare_trickle("v=0\r\nt=0 0\r\n").is_err());
    }

    #[test]
    fn the_ufrag_and_carried_candidates_are_read_from_the_sdp() {
        assert_eq!(ice_ufrag(OFFER), Some("hDAwPihI"));
        assert!(sdp_carries(
            OFFER,
            "candidate:1 1 udp 2130706431 192.168.64.2 57138 typ host"
        ));
        assert!(!sdp_carries(OFFER, RELAY));
    }

    fn relay() -> TrickledCandidate {
        TrickledCandidate {
            ufrag: "hDAwPihI".to_owned(),
            mid: Some("0".to_owned()),
            candidate: RELAY.to_owned(),
        }
    }

    #[test]
    fn a_candidate_round_trips_as_an_sdpfrag() {
        let payload = relay().to_payload().expect("payload");
        assert_eq!(
            payload,
            format!("a=ice-ufrag:hDAwPihI\r\na=mid:0\r\na={RELAY}\r\n")
        );
        assert_eq!(
            TrickledCandidate::from_payload(&payload).expect("parse"),
            relay()
        );
    }

    #[test]
    fn a_candidate_without_a_mid_round_trips() {
        let bare = TrickledCandidate {
            mid: None,
            ..relay()
        };
        let payload = bare.to_payload().expect("payload");
        assert_eq!(
            TrickledCandidate::from_payload(&payload).expect("parse"),
            bare
        );
    }

    #[test]
    fn a_fragment_missing_its_ufrag_or_candidate_is_refused() {
        assert!(TrickledCandidate::from_payload(&format!("a=mid:0\r\na={RELAY}\r\n")).is_err());
        assert!(TrickledCandidate::from_payload("a=ice-ufrag:x\r\na=mid:0\r\n").is_err());
    }

    #[test]
    fn a_fragment_with_two_candidates_or_an_unknown_line_is_refused() {
        let two = format!("a=ice-ufrag:x\r\na={RELAY}\r\na={RELAY}\r\n");
        assert!(TrickledCandidate::from_payload(&two).is_err());
        let odd = format!("a=ice-ufrag:x\r\nb=AS:30\r\na={RELAY}\r\n");
        assert!(TrickledCandidate::from_payload(&odd).is_err());
    }

    #[test]
    fn a_field_that_would_inject_a_line_is_refused() {
        let injected = TrickledCandidate {
            ufrag: "x\r\na=candidate:evil".to_owned(),
            ..relay()
        };
        assert!(injected.to_payload().is_err());
        let not_a_candidate = TrickledCandidate {
            candidate: "ice-pwd:x".to_owned(),
            ..relay()
        };
        assert!(not_a_candidate.to_payload().is_err());
    }

    #[test]
    fn a_payload_over_the_broker_limit_is_refused_both_ways() {
        let long = TrickledCandidate {
            candidate: format!("candidate:{}", "1".repeat(MAX_FRAGMENT_BYTES)),
            ..relay()
        };
        assert!(long.to_payload().is_err());
        let raw = format!(
            "a=ice-ufrag:x\r\na=candidate:{}\r\n",
            "1".repeat(MAX_FRAGMENT_BYTES)
        );
        assert!(TrickledCandidate::from_payload(&raw).is_err());
    }
}
