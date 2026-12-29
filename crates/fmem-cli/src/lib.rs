//! What the `fmem` binary is made of: which memory servers this host knows, how
//! to call one, the agent hooks, and the checks and repairs of a local install.
//!
//! Correctness: Correct when every command chooses its memory server the same
//! way, remote targets persist without credentials, and a failure is reported
//! rather than hidden.

// Fail-loud: an unwrap here is a panic in front of an operator.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)
)]

pub mod agents;
pub mod doctor;
pub mod get_item;
pub mod harness;
pub mod helpers;
pub mod hook;
pub mod mcp;
pub mod monitor;
pub mod remote;
pub mod remote_credential;
pub mod repair;
pub mod review;
pub mod search;
pub mod servers;
pub mod settings;
pub mod system;

/// The `User-Agent` every fmem request carries: `fmem/<crate version>`.
pub const USER_AGENT: &str = concat!("fmem/", env!("CARGO_PKG_VERSION"));

/// The one way fmem builds an HTTP client, so every request names itself.
///
/// A request without a `User-Agent` is refused by common web application
/// firewalls (AWS WAF's `NoUserAgent_HEADER` rule answers it with an HTML 403)
/// before it reaches a remote memory server, and reqwest sends none by default.
/// Callers add their own timeout.
pub fn http_client() -> reqwest::ClientBuilder {
    reqwest::Client::builder().user_agent(USER_AGENT)
}
