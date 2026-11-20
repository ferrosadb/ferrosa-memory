//! Module: Which ICE servers a session may use, and where they come from.
//!
//! Correctness: Correct when there is no compiled-in ICE server, when the
//! gateway is the only source, and when an empty advertisement is reported
//! rather than silently accepted.
//!
//! Last revised: 2026-09-03
//! Last changed: New.
//!
//! # Why there is no default
//!
//! This module exists because the default *was* `stun:stun.l.google.com:19302`,
//! compiled into two structs. Every peer's address was disclosed to a third
//! party we have no agreement with, on no SLA, and nothing in the product said
//! so. A compiled-in value is the wrong shape for this decision: it is
//! deployment configuration, and a wrong value is invisible precisely because
//! it works.
//!
//! # The gateway is the trust boundary, not a hostname list
//!
//! An earlier version of this module carried a hardcoded denylist of known
//! public STUN providers and refused them even when the gateway advertised
//! them. That does not generalize: this product is white-labeled, and a
//! self-hosted operator's gateway is *their* trust boundary. A denylist here
//! cannot know a self-hoster's own domains, and it second-guesses a choice
//! that belongs to the operator running the gateway. The client's own signing
//! key never leaves the device — the gateway holds only the corresponding
//! public key and fingerprint, used to verify what the client signs — so the
//! trust placed in the gateway here is exactly what TLS plus that signature
//! verification already grants it, nothing more. The one invariant that
//! survives white-labeling is: **the client contains no ICE server of its
//! own.** Whatever the authenticated gateway advertises is used as
//! configured; whatever it does not advertise is never substituted.

/// Why a session is gathering host candidates only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOnly {
    /// The gateway advertised an empty ICE server list.
    GatewayAdvertisedNone,
}

/// Which ICE servers a session will use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IceServers {
    /// Use these, in order. Every entry came from the gateway.
    Advertised(Vec<String>),
    /// No advertised ICE server. The session gathers host candidates only and
    /// will not traverse NAT.
    HostCandidatesOnly(HostOnly),
}

/// An advertisement this client refuses to act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IceConfigError {
    /// A URL whose scheme is not `stun:`. The direct control path is
    /// STUN-only; a relay is a separate, paid path and TURN URLs are rejected
    /// here regardless of what the gateway sends.
    UnsupportedScheme {
        /// The offending URL.
        url: String,
    },
}

/// Resolve what the gateway advertised into the ICE servers to use.
///
/// An empty advertisement is [`IceServers::HostCandidatesOnly`], not an error:
/// a LAN-local session works without STUN, and refusing to start would be
/// worse than a session that cannot cross a NAT. The caller must say so in the
/// log — that is the line an operator greps when a remote peer will not
/// connect, and it is also the line that says "the gateway has no STUN server
/// configured yet" during bring-up.
pub fn resolve_ice_servers(advertised: &[String]) -> Result<IceServers, IceConfigError> {
    if advertised.is_empty() {
        return Ok(IceServers::HostCandidatesOnly(
            HostOnly::GatewayAdvertisedNone,
        ));
    }
    for url in advertised {
        if !url.starts_with("stun:") {
            return Err(IceConfigError::UnsupportedScheme { url: url.clone() });
        }
    }
    Ok(IceServers::Advertised(advertised.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The gateway's own servers are used, in the order it sent them.
    #[test]
    fn gateway_advertised_servers_are_used_in_order() {
        let advertised = vec![
            "stun:stun.example-operator.net:3478".to_owned(),
            "stun:stun2.example-operator.net:3478".to_owned(),
        ];
        assert_eq!(
            resolve_ice_servers(&advertised),
            Ok(IceServers::Advertised(advertised.clone()))
        );
    }

    /// A self-hosted operator's own domain is not special-cased, denylisted,
    /// or second-guessed — this is the case a hardcoded host list could never
    /// generalize to.
    #[test]
    fn an_unfamiliar_self_hosted_domain_is_accepted_unmodified() {
        let advertised = vec!["stun:stun.some-self-hoster.example:3478".to_owned()];
        assert_eq!(
            resolve_ice_servers(&advertised),
            Ok(IceServers::Advertised(advertised))
        );
    }

    /// The state this deployment is actually in until a STUN server exists.
    /// It must be a named outcome the caller can log, not an empty vector that
    /// looks like success.
    #[test]
    fn an_empty_advertisement_is_host_candidates_only_and_says_why() {
        assert_eq!(
            resolve_ice_servers(&[]),
            Ok(IceServers::HostCandidatesOnly(
                HostOnly::GatewayAdvertisedNone
            ))
        );
    }

    /// The direct control path is STUN-only; TURN is a relay and a separate,
    /// paid path — refused even if the gateway sends it.
    #[test]
    fn a_non_stun_scheme_is_refused_even_from_the_gateway() {
        for url in [
            "turn:relay.example-operator.net:3478",
            "https://example.com",
        ] {
            assert!(
                matches!(
                    resolve_ice_servers(&[url.to_owned()]),
                    Err(IceConfigError::UnsupportedScheme { .. })
                ),
                "{url} was accepted"
            );
        }
    }

    /// One bad entry refuses the whole advertisement rather than silently
    /// dropping it — a partial ICE server list is a configuration bug on the
    /// gateway side, worth surfacing rather than working around.
    #[test]
    fn one_unsupported_entry_refuses_the_whole_list() {
        let advertised = vec![
            "stun:stun.example-operator.net:3478".to_owned(),
            "turn:relay.example-operator.net:3478".to_owned(),
        ];
        assert!(matches!(
            resolve_ice_servers(&advertised),
            Err(IceConfigError::UnsupportedScheme { .. })
        ));
    }
}
