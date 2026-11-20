//! The one way to build settings for a connection that carries the control
//! channel.
//!
//! ## Why this is a type and not a comment
//!
//! Applying the packet budget used to be a convention: a function in
//! `ferrosa-memory-sync` with a doc comment that said *"every `SettingEngine`
//! that builds a peer connection carrying the control channel must pass through
//! here"*. There were ten places that built one, a second copy of the function
//! in the mobile core, and nothing that noticed when an eleventh went without.
//! One did: the listener was budgeted and the app was not, so a session was
//! admitted, showed no workers, and dropped.
//!
//! A convention that has to be read is not a guarantee.
//! [`ControlSettingEngine`](crate::settings::ControlSettingEngine)
//! is: its settings builder is private and it has no `Default`, so the only way to
//! obtain one is
//! [`ControlSettingEngine::new`](crate::settings::ControlSettingEngine::new),
//! which applies
//! [`SCTP_PACKET_BYTES`](crate::budget::SCTP_PACKET_BYTES) before handing
//! anything back. A caller that tries to
//! build the settings the old way does not compile:
//!
//! ```compile_fail
//! use ferrosa_peer_path::settings::ControlSettingEngine;
//! use webrtc::peer_connection::SettingEngineBuilder;
//!
//! // The bypass: a raw builder, fabricated outside this module.
//! let bypass = ControlSettingEngine { builder: SettingEngineBuilder::new() };
//! ```
//!
//! and the one way does:
//!
//! ```
//! use ferrosa_peer_path::settings::ControlSettingEngine;
//!
//! let settings = ControlSettingEngine::new().expect("the control path budget");
//! assert_eq!(u64::from(settings.budget().packet_bytes()), 1104);
//! let _engine = settings.into_setting_engine();
//! ```
//!
//! ## What this does not close
//!
//! `webrtc::peer_connection::SettingEngineBuilder` is public API of the WebRTC
//! crate, and `PeerConnectionBuilder::with_setting_engine` accepts what it
//! builds, so a caller that
//! never names any of this can still build an unbudgeted engine and a peer
//! connection around it. No type local to these repositories can revoke that.
//! What this type does is make *this* crate the only place the budget is
//! applied, so the eleventh site has to be written deliberately rather than
//! forgotten; the deliberately-written one is what a CI guard catches
//! (CB-3), because a type cannot.
//!
//! Correctness: correct when a control-carrying peer connection in these
//! repositories is built from settings that came out of
//! [`ControlSettingEngine::new`](crate::settings::ControlSettingEngine::new),
//! and when building one any other way within this crate's API is a compile
//! error.

use crate::budget::ControlPathBudget;
use webrtc::peer_connection::{SettingEngine, SettingEngineBuilder};

/// The smallest SCTP packet this crate will configure.
///
/// The stack itself raises anything under 32 bytes with a warning and accepts
/// the rest, so a budget arithmetic slip would ship as a peer that fragments
/// every frame into a handful of bytes. 508 is the IPv4 minimum reassembly size
/// less the IP and UDP headers: below it nothing is gained on any real path.
pub const SCTP_MIN_PACKET_BYTES: u32 = 508;

/// A settings builder sized to the control path budget.
///
/// Built only by [`Self::new`]: the builder inside is private and there is no
/// `Default`, so a caller cannot fabricate one, and a peer connection this crate
/// builds for the control channel is built from one of these or it is not built.
///
/// The remaining configuration is [`Self::configure`], and then
/// [`Self::into_setting_engine`] at the peer-connection builder.
pub struct ControlSettingEngine {
    /// Private on purpose: see the module docs. Nothing outside this module can
    /// construct this struct's fields.
    builder: SettingEngineBuilder,
    budget: ControlPathBudget,
}

/// Size every SCTP packet to `packet_bytes`, refusing one below
/// [`SCTP_MIN_PACKET_BYTES`].
fn sized(builder: SettingEngineBuilder, packet_bytes: u32) -> Result<SettingEngineBuilder, String> {
    if packet_bytes < SCTP_MIN_PACKET_BYTES {
        return Err(format!(
            "SCTP packet budget {packet_bytes} is under the {SCTP_MIN_PACKET_BYTES}-byte floor"
        ));
    }
    Ok(builder.with_sctp_mtu(packet_bytes))
}

impl ControlSettingEngine {
    /// The one way to build settings for a connection that carries the control
    /// channel.
    ///
    /// Applies the whole budget -- the packet size,
    /// [`SCTP_PACKET_BYTES`](crate::budget::SCTP_PACKET_BYTES), and the
    /// frame bound derived from it -- before returning. `Err` is a packet size
    /// under [`SCTP_MIN_PACKET_BYTES`], which is the one thing this cannot
    /// paper over.
    pub fn new() -> Result<Self, String> {
        let budget = ControlPathBudget::new();
        let builder = sized(SettingEngineBuilder::new(), budget.packet_bytes())?;
        Ok(Self { builder, budget })
    }

    /// The budget this engine was built to.
    #[must_use]
    pub fn budget(&self) -> ControlPathBudget {
        self.budget
    }

    /// Configure anything the budget does not fix: the mDNS mode, the candidate
    /// network types, loopback for a same-host test, the ICE timeouts.
    ///
    /// The closure is handed the builder AFTER the budget is applied, so
    /// nothing here can turn a budgeted engine into an unbudgeted one by order.
    /// It can still call `with_sctp_mtu` itself; that is a deliberate overwrite
    /// of a number this type owns, and it is exactly what the CI guard is keyed
    /// on.
    #[must_use]
    pub fn configure<F>(self, change: F) -> Self
    where
        F: FnOnce(SettingEngineBuilder) -> SettingEngineBuilder,
    {
        Self {
            builder: change(self.builder),
            budget: self.budget,
        }
    }

    /// The settings, to hand to `PeerConnectionBuilder::with_setting_engine`.
    #[must_use]
    pub fn into_setting_engine(self) -> SettingEngine {
        self.builder.build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::SCTP_PACKET_BYTES;

    /// I1. The settings a control-carrying connection is built from carry the
    /// budget: the constructor applies it, and refuses rather than returning an
    /// engine it could not size.
    #[test]
    fn the_factory_sizes_the_engine_to_the_packet_budget() {
        let settings = ControlSettingEngine::new().expect("the control path budget");
        assert_eq!(settings.budget().packet_bytes(), SCTP_PACKET_BYTES);
        // 1104, pinned as a literal: the derivation's own test asserts the
        // arithmetic, this one that the engine's budget IS that number.
        assert_eq!(settings.budget().packet_bytes(), 1104);
    }

    /// I2. One definition: the budget the factory applies is the one constant,
    /// not a copy, so both ends of a session and the frame bound beside it come
    /// from the same place.
    #[test]
    fn both_sides_size_from_the_one_definition() {
        assert_eq!(
            ControlSettingEngine::new().expect("budget").budget(),
            crate::budget::ControlPathBudget::new()
        );
    }

    /// The floor is the fork's, kept: a budget under it is refused by name, not
    /// raised quietly by the stack.
    #[test]
    fn a_packet_budget_under_the_floor_is_refused() {
        assert!(sized(SettingEngineBuilder::new(), SCTP_MIN_PACKET_BYTES - 1).is_err());
        assert!(sized(SettingEngineBuilder::new(), SCTP_MIN_PACKET_BYTES).is_ok());
    }

    /// I4. The frame budget is derived from the path budget in `budget`, and a
    /// frame can always express one full-size packet.
    #[test]
    fn the_frame_budget_is_derived_from_the_packet_budget() {
        let budget = ControlPathBudget::new();
        assert_eq!(budget.frame_bytes(), crate::budget::CONTROL_FRAME_BYTES);
        assert!(budget.frame_bytes() >= budget.packet_bytes() as usize);
    }
}
