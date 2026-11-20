//! Enrollment and remote-server configuration used by the `fmem` CLI.
//!
//! `fmem` (the binary in `main.rs`) was the only front end until the menu bar
//! agent needed the same behaviour with a menu instead of a terminal. Both now
//! drive these modules, so there is one definition of what a system is, where
//! its key lives, what an enrollment record means, and how the device
//! authorization grant is run.
//!
//! Duplicating any of that would be worse than it sounds: the enrollment record
//! and the key file must agree, the record's contract string is how a future
//! format change stays detectable, and a second implementation of the grant
//! would be a second place for "claimed success the server never confirmed" to
//! appear.
//!
//! Correctness: Correct when every front end shares one local system identity,
//! remote targets persist safely without credentials, and enrollment reports
//! only outcomes the server confirmed.
//! Last revised: 2026-10-15
//! Last changed: One server registry (local systems, enrollments, remotes) with a default and names.

// Fail-loud: an unwrap here is a panic in front of an operator, in a terminal or
// in a menu.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)
)]

pub mod auth;
pub mod broker;
pub mod device_auth;
pub mod doctor;
pub mod enrollment;
pub mod gateway;
pub mod gateway_mcp;
pub mod get_item;
pub mod harness;
pub mod helpers;
pub mod hook;
pub mod host;
pub mod mcp;
pub mod pack;
pub mod remote;
pub mod remote_credential;
pub mod repair;
pub mod review;
pub mod search;
pub mod selection;
pub mod servers;
pub mod settings;
pub mod share;
pub mod system;

/// The `User-Agent` every fmem request carries: `fmem/<crate version>`.
pub const USER_AGENT: &str = concat!("fmem/", env!("CARGO_PKG_VERSION"));

/// The one way fmem builds an HTTP client, so every request names itself.
///
/// A request without a `User-Agent` is refused at common edges before it
/// reaches a console or gateway (AWS WAF's `NoUserAgent_HEADER` rule answered
/// `fmem login` with an HTML 403 on console.ent.ferrosa.ai), and reqwest sends
/// none by default. Callers add their own timeout.
pub fn http_client() -> reqwest::ClientBuilder {
    reqwest::Client::builder().user_agent(USER_AGENT)
}
