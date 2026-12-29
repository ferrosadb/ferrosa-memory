//! # ferrosa-memory-core
//!
//! Shared library for the Ferrosa Memory MCP system. Contains configuration,
//! metrics, authentication, storage traits, and tool implementations that are
//! shared between the MCP server and the batch job.
//!
//! ## Module layout
//!
//! - [`config`] — TOML configuration parsing (`ferrosa-memory.toml`)
//! - [`metrics`] — Prometheus counters and histograms for observability
//! - [`auth`] — Tenant authentication and context extraction
//! - [`storage`] — Storage trait abstraction over CQL
//! - [`embedding`] — HTTP client for embedding endpoints (Ollama, etc.)
//! - [`memo`] — Memoization cache tool handlers
//! - [`plan`] — Plan state tool handlers
//! - [`types`] — Shared domain types

//! # ferrosa-memory-core
//!
//! Shared library for the Ferrosa Memory MCP system.

// The `search` tool schema is one `json!` literal deeper than the default 128.
#![recursion_limit = "256"]

pub mod artifact;
pub mod audit;
pub mod auth;
pub mod batch;
pub mod capabilities;
pub mod chains;
pub mod compression;
pub mod concept;
pub mod confidence;
pub mod config;
pub mod content_address;
mod context_lookup;
pub mod context_segment;
pub mod contradiction;
mod conversation;
pub mod cql_storage;

// CQL `timestamp` column helpers. The scylla driver converts `chrono` and
// `time` but no jiff type, so every crate that reads or binds a `timestamp`
// column goes through these rather than re-deriving epoch millis locally.
pub use cql_storage::{FromCqlTimestamp, cql_ts, cql_ts_value, cql_ts_value_opt};
pub mod datalog;
pub mod datalog_filter_expr;
pub mod debug_stop;
pub mod dedup;
pub mod derived_copies;
pub mod discovery;
pub mod dispatch;
pub mod doctor_bundle;
pub mod document_chunking;
pub mod dream;
pub mod dream_embedding;
pub mod dream_pipeline;
pub mod edge_count_cache;
pub mod embedding;
pub mod enhanced_security;
pub mod enrich;
pub mod entity;
pub mod entity_extraction;
pub mod entity_multihop;
pub mod entity_name_index;
pub mod expert_system;
pub(crate) mod extracted_names;
pub mod feedback;
pub mod fold;
pub mod folder_monitor;
pub mod forget;
pub mod fts_score_support;
pub mod fulltext_guard;
pub mod graph;
pub mod graph_write;
pub mod http;
pub mod hybrid_search;
pub mod importance;
pub mod intention;
pub mod item_locator;
pub mod knowledge;
pub mod knowledge_lifecycle;
pub mod legacy_sessions;
pub mod local_tenant;
pub mod mcp_cli;
pub mod memo;
pub mod metrics;
pub mod migration;
pub mod migration_backfill;
pub mod migration_backfill_cql;
pub mod models;
pub mod ner;
pub mod ner_proposal;
pub mod node_auth;
pub mod ontology;
pub mod ontology_discovery;
pub mod ontology_reasoning;
pub mod pagerank;
pub mod plan;
pub mod poll_backoff;
pub mod ports;
pub mod promotion;
pub mod quota;
pub mod readiness;
pub mod reconcile;
pub mod recursive_explore;
pub mod remote_identity;
pub mod remotes;
pub mod repair;
pub mod router;
pub mod rule_palette;
pub mod rules_view;
pub mod same_fact;
pub mod scope;
pub mod scope_move;
pub mod search_fanout;
pub mod search_tuning;
pub mod secret_patterns;
#[cfg(test)]
mod security_tests;
pub mod session;
pub mod session_scan;
pub mod session_task;
pub mod settings;
pub mod shared_copies;
pub mod sharing;
pub mod skill;
pub mod smart_ingest;
pub mod speculative;
pub mod spreading;
pub mod startup_retry;
pub mod stats_cache;
pub mod stats_health;
pub mod storage;
pub mod system_describe;
pub mod tag_access;
pub mod tag_catalog;
pub mod task_board_search;
pub mod telemetry;
pub mod temporal;
pub mod tenant_provision;
pub mod tenant_registry;
pub mod test_cluster;
#[cfg(test)]
mod test_log;
pub mod tier_store;
pub mod tiers;
pub mod transport;
pub mod turn_chain;
pub mod types;
pub mod vector;
pub mod viz;
pub mod viz_session;
pub mod warmth;
