//! A user: the OIDC identity a gateway attests for a controller device.
//!
//! Its own module, not part of the signalling client, because a host's
//! authority over its users reads it without linking WebRTC: the signalling
//! client is gated on `webrtc-transport`, and this type is not.

use serde::{Deserialize, Serialize};

/// A user: the OIDC identity the gateway attests for a controller device.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Principal {
    /// OIDC provider, compared case-insensitively (stored lowercase).
    pub provider: String,
    /// The provider's stable subject, compared exactly.
    pub subject: String,
}

impl Principal {
    /// The record key: `provider:subject`, provider lowercased.
    #[must_use]
    pub fn key(&self) -> String {
        format!("{}:{}", self.provider.to_ascii_lowercase(), self.subject)
    }

    /// Whether this is a usable identity: both parts non-empty and bounded.
    #[must_use]
    pub fn is_well_formed(&self) -> bool {
        let bounded = |value: &str| !value.trim().is_empty() && value.len() <= 1024;
        bounded(&self.provider) && bounded(&self.subject) && !self.provider.contains(':')
    }
}
