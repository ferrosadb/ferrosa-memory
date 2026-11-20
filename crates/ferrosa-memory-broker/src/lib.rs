//! Module: The runtime capability broker between Ferrosa Memory and the local
//! processes that offer it tools.
//! Correctness: Correct when a provider is admitted only by the same user,
//! under an enrolled key, offering only grants it may offer; when a call
//! reaches a provider only after the public policy permitted it; and when a
//! provider that dies, stalls, floods or replays costs its own callers a
//! prompt, named error and nothing else.
//! Last revised: 2026-11-19
//! Last changed: Created (harness-plugins D2/D3).
//!
//! # Why this exists
//!
//! ferrosa-memory is public and its commercial companions are not
//! (ferrosa-suite `specs/harness-plugins/decisions.md` D1–D3). A private
//! process therefore cannot be compiled into memory, and no stand-in for it
//! ships publicly. Instead it **registers capabilities at runtime**: it binds
//! a socket under `<prefix>/run/providers/`, and each memory MCP endpoint
//! connects, admits it under `<prefix>/config/broker.toml`, lists its tools
//! beside memory's own, and forwards the calls the policy permits. The
//! harness sees one MCP server.
//!
//! The design, threat model and FMEA are in ferrosa-suite
//! `specs/harness-plugins/broker/`. This crate is everything public about the
//! seam: [`wire`] is the protocol, [`policy`] both decisions, [`socket`] the
//! filesystem checks, [`broker`] the memory side and [`provider`] the
//! registrant side. `tests/conformance.rs` exercises the broker against a
//! fixture registrant; that fixture is test-only and never shipped.
//!
//! # Direction
//!
//! The provider is the one that listens. The memory endpoint a harness
//! launches is one process per harness session, so a socket owned by the
//! broker would admit one of them and refuse the rest. The rest of the
//! design is the usual local-socket shape: 0700 directory, 0600 socket, peer
//! uid checked on both sides, bounded frames, provider death visible at once.

pub mod broker;
pub mod identity;
pub mod policy;
pub mod policy_file;
pub mod provider;
pub mod socket;
pub mod wire;

pub use broker::{Broker, BrokerConfig, BrokerError, BrokeredTool};
pub use policy::{Caller, Grant, Policy};
pub use provider::{Handler, HandlerFuture, ProviderSpec, Serving, serve};
