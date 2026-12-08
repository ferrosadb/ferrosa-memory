#![allow(deprecated)]

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use jiff::Timestamp;
use clap::Parser;
use ferrosa_memory_core::config::FerrosaCqlConfig;
use ferrosa_memory_core::cql_storage::connect_session_to_configured_nodes;
use scylla::frame::response::result::{CqlValue, Row};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

const DEFAULT_EXPECTED_ENTITY_INDEXES: &[&str] = &[
    "idx_entity_by_id",
    "idx_entity_by_tenant",
    "idx_entity_context_snippet_fts",
    "idx_entity_embedding",
    "idx_entity_name_fts",
    "idx_entity_name_phonetic",
];

const EDGE_TABLES: &[&str] = &[
    "mentioned_in",
    "co_occurs_with",
    "folded_into",
    "supersedes",
    "typed_edges",
    "temporal_edges",
];

#[derive(Debug, Parser)]
#[command(about = "Fail-loud memory volume canary for Ferrosa Memory deployments")]
struct Args {
    #[arg(long, default_value = "127.0.0.1:19542")]
    cql_contact_point: String,

    #[arg(long, default_value = "agent_memory_test")]
    keyspace: String,

    #[arg(long, default_value = "")]
    cql_username: String,

    #[arg(long, default_value = "")]
    cql_password: String,

    #[arg(long, default_value_t = 1)]
    min_entities: u64,

    #[arg(long, default_value_t = 0)]
    min_edges: u64,

    /// Maximum allowed drop from the previous last-known-good count.
    #[arg(long, default_value_t = 0.20)]
    max_drop_fraction: f64,

    /// Persisted last-known-good state. Defaults under XDG state, outside the repo.
    #[arg(long)]
    state_file: Option<PathBuf>,

    /// Do not write last-known-good state after a successful run.
    #[arg(long)]
    no_state_update: bool,

    /// Optional MCP endpoint (/mcp). When set, get_stats is called and degraded stats are fatal.
    #[arg(long)]
    mcp_url: Option<String>,

    #[arg(long)]
    mcp_user: Option<String>,

    #[arg(long)]
    mcp_password: Option<String>,

    /// Comma-separated expected index names for entity_store.
    #[arg(long, value_delimiter = ',')]
    expected_entity_indexes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GuardState {
    recorded_at: jiff::Timestamp,
    entity_count: u64,
    node_count: u64,
    edge_count: u64,
}

#[derive(Debug, Clone, Serialize)]
struct ObservedCounts {
    entity_count: u64,
    node_count: u64,
    edge_count: u64,
}

#[derive(Debug, Clone, Serialize)]
struct GuardSummary {
    status: &'static str,
    keyspace: String,
    contact_points: Vec<String>,
    counts: Option<ObservedCounts>,
    min_entities: u64,
    min_edges: u64,
    max_drop_fraction: f64,
    indexes_checked: usize,
    duration_ms: u128,
    failures: Vec<String>,
}

#[tokio::main]
async fn main() {
    let started = Instant::now();
    let args = Args::parse();
    let contact_points = vec![args.cql_contact_point.clone()];

    match run(&args).await {
        Ok(counts) => {
            let summary = GuardSummary {
                status: "ok",
                keyspace: args.keyspace.clone(),
                contact_points,
                counts: Some(counts.clone()),
                min_entities: args.min_entities,
                min_edges: args.min_edges,
                max_drop_fraction: args.max_drop_fraction,
                indexes_checked: expected_indexes(&args).len(),
                duration_ms: started.elapsed().as_millis(),
                failures: vec![],
            };
            println!(
                "{}",
                serde_json::to_string(&summary).expect("summary serializes")
            );
            println!(
                "OK: entity_count={} edge_count={} keyspace={} indexes_checked={} duration_ms={}",
                counts.entity_count,
                counts.edge_count,
                args.keyspace,
                summary.indexes_checked,
                summary.duration_ms
            );
        }
        Err(failures) => {
            let summary = GuardSummary {
                status: "fail",
                keyspace: args.keyspace.clone(),
                contact_points,
                counts: failures.counts,
                min_entities: args.min_entities,
                min_edges: args.min_edges,
                max_drop_fraction: args.max_drop_fraction,
                indexes_checked: expected_indexes(&args).len(),
                duration_ms: started.elapsed().as_millis(),
                failures: failures.messages.clone(),
            };
            println!(
                "{}",
                serde_json::to_string(&summary).expect("summary serializes")
            );
            println!(
                "FAIL: memory volume guard found {} problem(s)",
                failures.messages.len()
            );
            for message in failures.messages {
                println!("- {message}");
            }
            std::process::exit(2);
        }
    }
}

#[derive(Debug)]
struct GuardFailure {
    counts: Option<ObservedCounts>,
    messages: Vec<String>,
}

async fn run(args: &Args) -> Result<ObservedCounts, GuardFailure> {
    let mut failures = Vec::new();
    let mut observed_counts = None;

    let config = FerrosaCqlConfig {
        contact_points: vec![args.cql_contact_point.clone()],
        keyspace: args.keyspace.clone(),
        replication_factor: 1,
        consistency: "LOCAL_QUORUM".to_string(),
        username: args.cql_username.clone(),
        password: args.cql_password.clone(),
        admin_username: None,
        admin_password: None,
        auth_enabled: None,
        tls_ca_path: None,
        tls_skip_hostname_verify: false,
    };

    let session =
        match connect_session_to_configured_nodes(&config, &args.cql_username, &args.cql_password)
            .await
        {
            Ok(session) => session,
            Err(err) => {
                return Err(GuardFailure {
                    counts: None,
                    messages: vec![format!("CQL connection failed: {err:#}")],
                });
            }
        };

    if let Some(url) = &args.mcp_url
        && let Err(err) = check_mcp_stats(args, url).await
    {
        failures.push(format!("MCP stats unhealthy: {err:#}"));
    }

    match read_counts(&session, &args.keyspace).await {
        Ok(counts) => {
            if counts.entity_count < args.min_entities {
                failures.push(format!(
                    "entity_count {} is below configured floor {}",
                    counts.entity_count, args.min_entities
                ));
            }
            if counts.edge_count < args.min_edges {
                failures.push(format!(
                    "edge_count {} is below configured floor {}",
                    counts.edge_count, args.min_edges
                ));
            }
            match read_state(args) {
                Ok(Some(previous)) => {
                    check_drop(
                        &mut failures,
                        "entity_count",
                        counts.entity_count,
                        previous.entity_count,
                        args.max_drop_fraction,
                    );
                    check_drop(
                        &mut failures,
                        "edge_count",
                        counts.edge_count,
                        previous.edge_count,
                        args.max_drop_fraction,
                    );
                }
                Ok(None) => {}
                Err(err) => failures.push(format!("state file could not be read: {err:#}")),
            }
            observed_counts = Some(counts);
        }
        Err(err) => failures.push(format!("count query failed: {err:#}")),
    }

    if let Err(err) = check_indexes(&session, args).await {
        failures.push(format!("index invariant failed: {err:#}"));
    }
    if let Err(err) = check_indexed_read(&session, &args.keyspace).await {
        failures.push(format!("indexed read failed: {err:#}"));
    }

    if failures.is_empty() {
        let counts = observed_counts.expect("counts are present when no failures occurred");
        if !args.no_state_update
            && let Err(err) = write_state(args, &counts)
        {
            return Err(GuardFailure {
                counts: Some(counts),
                messages: vec![format!("state file update failed: {err:#}")],
            });
        }
        Ok(counts)
    } else {
        Err(GuardFailure {
            counts: observed_counts,
            messages: failures,
        })
    }
}

fn check_drop(
    failures: &mut Vec<String>,
    label: &str,
    current: u64,
    previous: u64,
    max_drop_fraction: f64,
) {
    if previous == 0 {
        return;
    }
    let allowed_floor = (previous as f64 * (1.0 - max_drop_fraction)).floor() as u64;
    if current < allowed_floor {
        failures.push(format!(
            "{label} dropped from last-known-good {previous} to {current}, below allowed floor {allowed_floor} ({:.1}% max drop)",
            max_drop_fraction * 100.0
        ));
    }
}

async fn read_counts(
    session: &ferrosa_memory_core::cql_storage::CqlSession,
    keyspace: &str,
) -> anyhow::Result<ObservedCounts> {
    let entity_count = query_count(
        session,
        &format!("SELECT count(*) FROM {keyspace}.entity_store"),
    )
    .await?;
    let mut edge_count = 0_u64;
    for table in EDGE_TABLES {
        edge_count += query_count(session, &format!("SELECT count(*) FROM {keyspace}.{table}"))
            .await
            .unwrap_or(0);
    }
    Ok(ObservedCounts {
        entity_count,
        node_count: entity_count,
        edge_count,
    })
}

async fn query_count(
    session: &ferrosa_memory_core::cql_storage::CqlSession,
    query: &str,
) -> anyhow::Result<u64> {
    #[allow(deprecated)]
    let result = tokio::time::timeout(Duration::from_secs(20), session.query_unpaged(query, ()))
        .await
        .context("count query timed out")??;
    let rows = result.rows_or_empty();
    let row = rows.first().context("count query returned no rows")?;
    cql_u64(row, 0).context("count column was not numeric")
}

async fn check_indexes(
    session: &ferrosa_memory_core::cql_storage::CqlSession,
    args: &Args,
) -> anyhow::Result<()> {
    #[allow(deprecated)]
    let rows = match session
        .query_unpaged(
            "SELECT table_name, index_name FROM system_schema.indexes WHERE keyspace_name = ?",
            (args.keyspace.as_str(),),
        )
        .await
    {
        Ok(result) => result.rows_or_empty(),
        Err(filtered_err) => {
            #[allow(deprecated)]
            let result = session
                .query_unpaged(
                    "SELECT keyspace_name, table_name, index_name FROM system_schema.indexes",
                    (),
                )
                .await
                .with_context(|| {
                    format!("filtered system_schema.indexes query failed first: {filtered_err}")
                })?;
            result
                .rows_or_empty()
                .into_iter()
                .filter(|row| cql_string(row, 0).as_deref() == Some(args.keyspace.as_str()))
                .collect()
        }
    };
    if rows.is_empty() {
        bail!(
            "system_schema.indexes returned zero rows for keyspace {}",
            args.keyspace
        );
    }

    let mut entity_indexes = BTreeSet::new();
    for row in rows {
        let offset = if cql_string(&row, 0).as_deref() == Some(args.keyspace.as_str()) {
            1
        } else {
            0
        };
        let table = cql_string(&row, offset).unwrap_or_default();
        let index = cql_string(&row, offset + 1).unwrap_or_default();
        if table == "entity_store" {
            entity_indexes.insert(index);
        }
    }
    for expected in expected_indexes(args) {
        if !entity_indexes.contains(&expected) {
            bail!("entity_store missing expected index {expected}; present={entity_indexes:?}");
        }
    }
    Ok(())
}

async fn check_indexed_read(
    session: &ferrosa_memory_core::cql_storage::CqlSession,
    keyspace: &str,
) -> anyhow::Result<()> {
    #[allow(deprecated)]
    let seed_query = format!("SELECT entity_id FROM {keyspace}.entity_store LIMIT 1");
    let seed = session.query_unpaged(seed_query, ()).await?;
    let rows = seed.rows_or_empty();
    let Some(row) = rows.first() else {
        bail!("entity_store has no row to use as indexed-read canary");
    };
    let entity_id = cql_uuid(row, 0).context("seed entity_id was not a UUID")?;

    #[allow(deprecated)]
    let indexed_query =
        format!("SELECT entity_id FROM {keyspace}.entity_store WHERE entity_id = ? LIMIT 1");
    let indexed = session
        .query_unpaged(indexed_query, (entity_id,))
        .await
        .map_err(|err| {
            anyhow::anyhow!("entity_id secondary-index lookup refused or failed: {err}")
        })?;
    if indexed.rows_or_empty().is_empty() {
        bail!("entity_id secondary-index lookup returned no rows for canary entity {entity_id}");
    }
    Ok(())
}

async fn check_mcp_stats(args: &Args, url: &str) -> anyhow::Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?;
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "get_stats", "arguments": {}}
    });
    let mut request = client.post(url).json(&body);
    if let (Some(user), Some(password)) = (&args.mcp_user, &args.mcp_password) {
        request = request.basic_auth(user, Some(password));
    }
    let response: Value = request.send().await?.error_for_status()?.json().await?;
    if let Some(error) = response.get("error") {
        bail!("JSON-RPC error from get_stats: {error}");
    }
    let result = response.get("result").context("missing JSON-RPC result")?;
    let stats = extract_tool_json(result).unwrap_or(result);
    validate_stats_payload(stats)?;
    Ok(())
}

fn validate_stats_payload(stats: &Value) -> anyhow::Result<()> {
    if stats.get("counts_complete").and_then(Value::as_bool) == Some(false) {
        bail!("get_stats reported counts_complete=false: {stats}");
    }
    for status_key in [
        "entity_count_status",
        "node_count_status",
        "edge_count_status",
    ] {
        if let Some(status) = stats.get(status_key).and_then(Value::as_str) {
            let lower = status.to_ascii_lowercase();
            if lower.contains("not yet established")
                || lower.contains("unavailable")
                || lower.contains("degraded")
                || lower.contains("failed")
            {
                bail!("get_stats reported degraded {status_key}: {status}");
            }
        }
    }
    for count_key in ["entity_count", "node_count", "edge_count"] {
        if stats.get(count_key).and_then(Value::as_u64).is_none() {
            bail!("get_stats missing numeric {count_key}: {stats}");
        }
    }
    Ok(())
}

fn extract_tool_json(result: &Value) -> Option<&Value> {
    let text = result
        .get("content")?
        .as_array()?
        .iter()
        .find_map(|entry| entry.get("text").and_then(Value::as_str))?;
    serde_json::from_str::<Value>(text)
        .ok()
        .map(|v| Box::leak(Box::new(v)) as &Value)
}

fn expected_indexes(args: &Args) -> Vec<String> {
    if args.expected_entity_indexes.is_empty() {
        DEFAULT_EXPECTED_ENTITY_INDEXES
            .iter()
            .map(|s| s.to_string())
            .collect()
    } else {
        args.expected_entity_indexes.clone()
    }
}

fn state_path(args: &Args) -> anyhow::Result<PathBuf> {
    if let Some(path) = &args.state_file {
        return Ok(path.clone());
    }
    let base = dirs::state_dir()
        .or_else(dirs::home_dir)
        .context("could not determine state directory")?;
    Ok(base
        .join("ferrosa-memory")
        .join(format!("memory-volume-guard-{}.json", args.keyspace)))
}

fn read_state(args: &Args) -> anyhow::Result<Option<GuardState>> {
    let path = state_path(args)?;
    if !path.exists() {
        return Ok(None);
    }
    let content = fs::read_to_string(&path)
        .with_context(|| format!("reading state file {}", path.display()))?;
    Ok(Some(serde_json::from_str(&content)?))
}

fn write_state(args: &Args, counts: &ObservedCounts) -> anyhow::Result<()> {
    let path = state_path(args)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let state = GuardState {
        recorded_at: jiff::Timestamp::now(),
        entity_count: counts.entity_count,
        node_count: counts.node_count,
        edge_count: counts.edge_count,
    };
    fs::write(&path, serde_json::to_vec_pretty(&state)?)
        .with_context(|| format!("writing state file {}", path.display()))?;
    Ok(())
}

fn cql_u64(row: &Row, index: usize) -> Option<u64> {
    match row.columns.get(index)? {
        Some(CqlValue::BigInt(n)) => (*n).try_into().ok(),
        Some(CqlValue::Counter(n)) => n.0.try_into().ok(),
        Some(CqlValue::Int(n)) => (*n).try_into().ok(),
        _ => None,
    }
}

fn cql_string(row: &Row, index: usize) -> Option<String> {
    match row.columns.get(index)? {
        Some(CqlValue::Text(s)) | Some(CqlValue::Ascii(s)) => Some(s.clone()),
        _ => None,
    }
}

fn cql_uuid(row: &Row, index: usize) -> Option<Uuid> {
    match row.columns.get(index)? {
        Some(CqlValue::Uuid(id)) => Some(*id),
        Some(CqlValue::Timeuuid(id)) => Some(Uuid::from_bytes(*id.as_bytes())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_check_allows_small_drop_and_fails_large_drop() {
        let mut failures = Vec::new();
        check_drop(&mut failures, "entity_count", 90, 100, 0.20);
        assert!(failures.is_empty());
        check_drop(&mut failures, "entity_count", 70, 100, 0.20);
        assert_eq!(failures.len(), 1);
        assert!(failures[0].contains("dropped from last-known-good 100 to 70"));
    }

    #[test]
    fn default_expected_indexes_include_entity_store_canaries() {
        let args = Args::parse_from(["guard"]);
        let indexes = expected_indexes(&args);
        assert!(indexes.contains(&"idx_entity_by_id".to_string()));
        assert!(indexes.contains(&"idx_entity_context_snippet_fts".to_string()));
    }

    #[test]
    fn stats_payload_rejects_degraded_success_body() {
        let degraded = json!({
            "entity_count": 0,
            "node_count": 0,
            "edge_count": 0,
            "entity_count_status": "CQL connection not yet established, retrying in background..."
        });
        let err = validate_stats_payload(&degraded).unwrap_err().to_string();
        assert!(err.contains("degraded entity_count_status"));

        let incomplete = json!({
            "counts_complete": false,
            "entity_count": 0,
            "node_count": 0,
            "edge_count": 0
        });
        assert!(
            validate_stats_payload(&incomplete)
                .unwrap_err()
                .to_string()
                .contains("counts_complete=false")
        );
    }
}
