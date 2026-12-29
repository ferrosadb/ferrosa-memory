//! LoCoMo retrieval harness: pinned source, sealed conversation split,
//! recall@k per category counted in source messages, paired bootstrap
//! comparison, and per-category floors for a gate.
//!
//! The answer track follows Cognee's published protocol ([`cognee`]): judged
//! binary accuracy over their 1,762-question scope. The retrieval track is the
//! gate.
//!
//! LoCoMo is licensed CC BY-NC 4.0. It is downloaded by whoever runs the
//! harness. No text of it may be added to this repository, also not in a test.

pub mod cognee;
pub mod dataset;
pub mod gate;
pub mod judged;
pub mod scoring;
pub mod server;
pub mod split;
pub mod stats;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What the cleanroom launcher records about the server under test. The
/// password stays in the state file; it is never copied into a manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CleanroomState {
    pub schema: String,
    pub mcp_url: String,
    pub username: String,
    pub password: String,
    pub tenant_id: uuid::Uuid,
    pub keyspace: String,
    pub dream_enabled: bool,
    /// When the server was last started; set by `cleanroom.py start`.
    #[serde(default)]
    pub started_at: Option<jiff::Timestamp>,
    pub memory: BinaryIdentity,
    pub ferrosa: BinaryIdentity,
    pub embedding: EmbeddingIdentity,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BinaryIdentity {
    pub git_sha: String,
    pub sha256: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingIdentity {
    pub provider: String,
    pub model: String,
    /// The provider's content digest for the model, e.g. Ollama's.
    pub digest: String,
    pub dimensions: u32,
}

/// Everything needed to reproduce a run, written next to its rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunManifest {
    pub schema: String,
    pub created_at: String,
    pub harness_git_sha: String,
    pub source_sha256: String,
    pub seal_sha256: String,
    pub split: String,
    pub arm: String,
    pub k: usize,
    pub concurrency: usize,
    pub server: BinaryIdentity,
    pub ferrosa: BinaryIdentity,
    pub embedding: EmbeddingIdentity,
    pub dream_enabled_on_server: bool,
    /// The exact `hybrid_search` arguments, minus the per-question query.
    pub search_args: Value,
    /// Dream checkpoint as observed per conversation before querying.
    pub dream_checkpoints: BTreeMap<String, Value>,
    pub namespaces: BTreeMap<String, uuid::Uuid>,
    pub evidence_anomalies: usize,
    pub questions: usize,
    pub errors: usize,
}

pub const MANIFEST_SCHEMA: &str = "ferrosa-locomo-run/v1";
pub const STATE_SCHEMA: &str = "ferrosa-locomo-cleanroom/v1";

/// Whether a local server in daily use may listen on `port`. The harness
/// refuses these; `cleanroom.py` reads the same file and never picks them.
fn is_live_port(port: u16) -> anyhow::Result<bool> {
    let ports: Vec<u16> = serde_json::from_str(include_str!("../../locomo/live-ports.json"))?;
    Ok(ports.contains(&port))
}

/// Load the cleanroom state and refuse anything that looks like a live
/// cluster or a state file written for another purpose.
pub fn load_state(path: &std::path::Path) -> anyhow::Result<CleanroomState> {
    use anyhow::{Context, ensure};
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let state: CleanroomState =
        serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    ensure!(
        state.schema == STATE_SCHEMA,
        "{}: unknown state schema {}",
        path.display(),
        state.schema
    );
    ensure!(
        state.keyspace.starts_with("fmem_bench_"),
        "keyspace {} is not a benchmark keyspace",
        state.keyspace
    );
    let url = reqwest::Url::parse(&state.mcp_url).context("state mcp_url")?;
    ensure!(
        matches!(url.host_str(), Some("127.0.0.1" | "localhost")),
        "the harness only drives a loopback cleanroom, not {}",
        state.mcp_url
    );
    if let Some(port) = url.port() {
        ensure!(!is_live_port(port)?, "refusing live port {port}");
    }
    Ok(state)
}

pub async fn connect(state: &CleanroomState) -> anyhow::Result<crate::mcp_client::HttpMcpClient> {
    use anyhow::Context;
    let mut client = crate::mcp_client::HttpMcpClient::new(&state.mcp_url)
        .with_basic_auth(state.username.clone(), state.password.clone());
    client.initialize().await.context("MCP initialize")?;
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_in_daily_use_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let load = |port: u16| {
            let state = serde_json::json!({
                "schema": STATE_SCHEMA, "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
                "username": "u", "password": "p", "tenant_id": uuid::Uuid::nil(),
                "keyspace": "fmem_bench_test", "dream_enabled": false,
                "memory": {"git_sha": "a", "sha256": "b", "version": "c"},
                "ferrosa": {"git_sha": "a", "sha256": "b", "version": "c"},
                "embedding": {"provider": "ollama", "url": "u", "model": "m", "digest": "d", "dimensions": 768},
            });
            std::fs::write(&path, state.to_string()).unwrap();
            load_state(&path)
        };
        for port in [9042, 18765, 19042] {
            let error = load(port).err().unwrap().to_string();
            assert!(error.contains("refusing live port"), "{error}");
        }
        load(50_123).unwrap();
    }
}
