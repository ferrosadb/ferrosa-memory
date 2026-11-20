//! # ferrosa-memory-p2p
//!
//! The MaaS teacher/learner peer-to-peer transfer layer: how one memory system
//! hands another a selection of what it knows, end to end encrypted.
//!
//! - [`pack`] — MAAS-T-24: versioned [`pack::KnowledgePack`] schema + manifest,
//!   and the host-side ciphertext-only [`pack::PackRef`].
//! - [`pack_crypto`] — MAAS-T-33: end-to-end AEAD sealing/opening, fail-closed,
//!   with per-pack HKDF keys bound to teacher+learner fingerprints and unique
//!   per-chunk nonces.
//! - [`learner_ingest`] — MAAS-T-27: verify → atomic+idempotent apply →
//!   provenance + TTL.
//! - [`replication`] — MAAS-T-26: teacher-side selective pack build + emit
//!   (exact selection, no neighbour bleed, summary-first, provenance on build).
//! - [`peer_transport`] — MAAS-T-25: bounded, backpressured, cancellation-safe
//!   WebRTC pack transport over a [`peer_transport::DataChannel`] seam.
//!
//! ## T-29 seam
//!
//! Key derivation binds to **two [`ferrosa_memory_core::remote_identity::PublicKeyFingerprint`]
//! values** (teacher + learner). MAAS-T-29 (DTLS-vouched peer identity, in
//! ferrosa-dbaas) will supply those fingerprints through the existing
//! [`pack_crypto::derive_content_key`] / [`learner_ingest::ChannelAttestation`]
//! interfaces. The fingerprint binding is real today; only the *source* (DTLS
//! vouch) is deferred.

// Signing one HTTP request with a device identity. Module docs live in each
// file: an outer `///` here would be merged with them and resolve their
// intra-doc links from this crate root.
pub mod device_request;
pub mod ice_config;
pub mod learner_ingest;
pub mod learner_store;
pub mod pack;
pub mod pack_crypto;
pub mod peer_cli;
#[cfg(feature = "webrtc-transport")]
pub mod peer_session;
pub mod peer_transport;
pub mod principal;
pub mod replication;
// The signalling broker's client: offers, answers and trickled candidates
// between two devices the broker vouches for.
#[cfg(feature = "webrtc-transport")]
pub mod signaling_client;
