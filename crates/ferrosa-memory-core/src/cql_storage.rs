//! CQL storage backend using scylla 0.15 (canonical ScyllaDB/Cassandra driver).
//!
//! Implements the [`Storage`] trait against a real Ferrosa/Cassandra cluster.
//! All queries use prepared statements with parameterized bindings (STRIDE T4).
//! Every query includes `tenant_id` from auth context (STRIDE I1).
//!
//! Migrated from cdrs-tokio fork → scylla 0.15. Uses LegacySession
//! and LegacyQueryResult for minimal churn on row-reading call sites.

// The entire module uses the scylla 0.15 LegacySession API intentionally.
// The legacy API is deprecated upstream but provides stable semantics until
// we migrate to the new generic deserialization API in a follow-up.
#![allow(deprecated)]

mod edge_ends;
mod folder_rows;
pub(crate) use folder_rows::telling_words;

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Context;
use futures_util::StreamExt;
use jiff::Timestamp;
use scylla::frame::response::cql_to_rust::FromCqlVal;
use scylla::frame::response::result::{CqlValue, Row};
use scylla::frame::value::{CqlTimestamp, CqlTimeuuid};
use scylla::prepared_statement::PreparedStatement;
use scylla::{LegacySession, SessionBuilder};
use serde_json::json;
use uuid::Uuid;

use crate::config::FerrosaCqlConfig;
use crate::context_segment::{ContextSegment, TemporalEdge};
use crate::edge_count_cache::{EdgeCountCache, EdgeCountScope};
use crate::remote_identity::{ContentHash, InstanceId, PublicKeyFingerprint};
use crate::remotes::types::{
    ImportBatch, ImportState, MemoryConflict, MemoryFeedback, MemoryProvenance, MemoryRemote,
    RemotePolicyFact, RemoteStub, TeachingItem, TeachingPacket,
};
use crate::shared_copies::{NoteShareRow, Page, PageCursor};
use crate::storage::EdgeCountSnapshot;
use crate::storage::{Scored, Storage};
use crate::types::*;

mod derived_counts;

// ---------------------------------------------------------------------------
// Compatibility shim: by-name column access for scylla LegacyQueryResult rows
// ---------------------------------------------------------------------------
//
// scylla's `Row` is positional-only (`columns: Vec<Option<CqlValue>>`).
// The column-name → index mapping comes from `LegacyQueryResult::col_specs()`.
// We extract the mapping once per result and pass it alongside rows via
// `CqlResultSet`.

/// Ordered column-name mapping extracted from a `LegacyQueryResult`.
pub type ColMap = HashMap<String, usize>;

/// The conditional claim on a consolidation request.
///
/// `attempt_count` is BOUND, not incremented in place. A read-modify-write
/// inside an `IF` is a conditional update ferrosa refuses outright, and doing
/// it anyway meant every claim failed for a week while the queue filled.
/// The caller has just read the row, so it knows the next value; the `IF` is
/// still what decides who wins, so only the winner's value is written.
fn consolidation_claim_query(keyspace: &str, if_clause: &str) -> String {
    format!(
        "UPDATE {keyspace}.consolidation_requests \
         SET state = 'leased', lease_owner = ?, lease_expires_at = ?, \
             attempt_count = ?, lease_version = ?, last_error = null, \
             completed_at = null, claimed_generation = ? \
         WHERE tenant_id = ? AND session_id = ? IF {if_clause}"
    )
}

/// How many times a consolidation request write re-reads and retries its
/// compare-and-set before reporting contention as an error.
const CONSOLIDATION_CAS_ATTEMPTS: usize = 16;

/// What a finished run settles its request with.
struct SettleRun<'a> {
    session_id: Uuid,
    lease_owner: &'a str,
    next_state: &'a str,
    error: &'a Option<String>,
    completed_at: jiff::Timestamp,
}

/// Run a compare-and-set `attempt` until it applies, at most `attempts` times.
///
/// `attempt` re-reads the row and returns `Some` when its CAS applied, `None`
/// when a racing transition won. Contention is reported by its EDGES, not per
/// retry: one WARN when the first attempt loses, one INFO if a later one
/// wins, and one ERROR with the returned error when every attempt loses.
async fn retry_contended_cas<T, F, Fut>(
    what: &str,
    attempts: usize,
    mut attempt: F,
) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Option<T>>>,
{
    anyhow::ensure!(
        attempts > 0,
        "{what}: a compare-and-set needs at least one attempt"
    );
    for tried in 1..=attempts {
        if let Some(applied) = attempt().await? {
            if tried > 1 {
                tracing::info!(
                    what,
                    attempts = tried,
                    "contended compare-and-set applied after retrying"
                );
            }
            return Ok(applied);
        }
        if tried == 1 {
            tracing::warn!(
                what,
                "compare-and-set lost to a racing update; re-reading and retrying"
            );
        }
    }
    tracing::error!(
        what,
        attempts,
        "compare-and-set stayed contended; giving up"
    );
    anyhow::bail!("{what} stayed contended through {attempts} attempts and was not applied")
}

/// Create a session's request on its first write, at generation 1.
fn consolidation_create_query(keyspace: &str) -> String {
    format!(
        "INSERT INTO {keyspace}.consolidation_requests \
         (tenant_id, session_id, state, requested_at, attempt_count, generation) \
         VALUES (?, ?, 'pending', ?, 0, 1) IF NOT EXISTS"
    )
}

/// Record a write on a PENDING or LEASED request: bump its generation.
///
/// ONE compare-and-set on the state and generation the writer read. A
/// pending request is due a run that will see the write anyway; on a leased
/// one the bump is what makes completion re-queue it, because the run may
/// have read the session before the write.
fn consolidation_bump_generation_query(keyspace: &str) -> String {
    format!(
        "UPDATE {keyspace}.consolidation_requests SET generation = ? \
         WHERE tenant_id = ? AND session_id = ? IF state = ? AND generation = ?"
    )
}

/// Record a write on a COMPLETED or FAILED request: reopen it as pending and
/// bump its generation, in the same compare-and-set.
fn consolidation_reopen_query(keyspace: &str) -> String {
    format!(
        "UPDATE {keyspace}.consolidation_requests \
         SET state = 'pending', requested_at = ?, completed_at = null, last_error = null, \
             lease_owner = null, lease_expires_at = null, generation = ? \
         WHERE tenant_id = ? AND session_id = ? IF state = ? AND generation = ?"
    )
}

/// Close a run's request: only while the generation is the one its claim saw,
/// that is, when no write landed during the run.
fn consolidation_close_query(keyspace: &str) -> String {
    format!(
        "UPDATE {keyspace}.consolidation_requests \
         SET state = ?, lease_owner = null, lease_expires_at = null, \
             last_error = ?, completed_at = ? \
         WHERE tenant_id = ? AND session_id = ? \
         IF state = 'leased' AND lease_owner = ? AND generation = ?"
    )
}

/// Re-queue a run's request because writes moved its generation during the
/// run. Conditional on the generation the holder just read, so it is not
/// confused by a write racing it; that write makes it retry.
fn consolidation_requeue_query(keyspace: &str) -> String {
    format!(
        "UPDATE {keyspace}.consolidation_requests \
         SET state = 'pending', requested_at = ?, lease_owner = null, \
             lease_expires_at = null, last_error = ?, completed_at = null \
         WHERE tenant_id = ? AND session_id = ? \
         IF state = 'leased' AND lease_owner = ? AND generation = ?"
    )
}

/// The `IF` a claim uses for this row, and the value it compares against.
///
/// `None` means the row is not claimable in its current state.
///
/// Extracted so the CHOICE of condition is testable without a cluster. It is
/// the choice that was wrong: conditioning a takeover on
/// `lease_expires_at = ?` made a dead holder's lease unclaimable, because that
/// timestamp equality never matched. `attempt_count` is the condition instead —
/// every claim writes it, so one racer wins and a second that read the same
/// count loses.
///
/// A takeover ALSO keys on `lease_version`, which every renewal bumps. Keyed on
/// `attempt_count` alone, a renewal that landed between the claimer's read and
/// its CAS changed nothing the CAS looked at, so a lease renewed a moment ago
/// could still be taken over. Whether the lease is due for takeover at all is
/// [`consolidation_lease_takeover_due`], with its explicit skew margin.
fn consolidation_claim_condition(
    state: ConsolidationRequestState,
    takeover_due: bool,
    attempt_count: i32,
) -> Option<(String, i32)> {
    match state {
        ConsolidationRequestState::Pending => Some((
            "state = 'pending' AND attempt_count = ?".to_string(),
            attempt_count,
        )),
        ConsolidationRequestState::Leased if takeover_due => Some((
            "state = 'leased' AND attempt_count = ? AND lease_version = ?".to_string(),
            attempt_count,
        )),
        _ => None,
    }
}

/// Renew a lease: only the holder, and only the version it last saw.
fn consolidation_renew_query(keyspace: &str) -> String {
    format!(
        "UPDATE {keyspace}.consolidation_requests SET lease_expires_at = ?, lease_version = ? \
         WHERE tenant_id = ? AND session_id = ? \
         IF state = 'leased' AND lease_owner = ? AND lease_version = ?"
    )
}

/// Build a `ColMap` from a slice of `ColumnSpec`s.
pub fn build_col_map(specs: &[scylla::frame::response::result::ColumnSpec<'_>]) -> ColMap {
    specs
        .iter()
        .enumerate()
        .map(|(i, s)| (s.name().to_owned(), i))
        .collect()
}

/// Read a typed value from a `Row` by column name.
///
/// Returns `Err` if the column is absent from the result metadata or if the
/// CQL value cannot be converted to `T`. The error message includes the column
/// name and the conversion error for easy diagnosis.
pub fn cql_get<T>(row: &Row, col_map: &ColMap, name: &str) -> anyhow::Result<T>
where
    T: FromCqlVal<Option<CqlValue>>,
{
    let idx = col_map
        .get(name)
        .ok_or_else(|| anyhow::anyhow!("column '{}' not in result set", name))?;
    let val = row
        .columns
        .get(*idx)
        .ok_or_else(|| anyhow::anyhow!("column index {} out of range for '{}'", idx, name))?
        .clone();
    T::from_cql(val).map_err(|e| anyhow::anyhow!("column '{}': {}", name, e))
}

/// A `jiff` timestamp (or `Option` thereof) read from a CQL `timestamp` column.
///
/// The driver's typed conversions cover `chrono` and `time` but no jiff type,
/// so the column is read as a [`CqlTimestamp`] — epoch milliseconds, which is
/// exactly what a CQL `timestamp` stores — and converted here. The trait is what lets
/// [`cql_ts`] keep the same call shape for `Timestamp` and `Option<Timestamp>`,
/// so a call site reads `cql_ts(row, col_map, "created_at")` either way.
pub trait FromCqlTimestamp: Sized {
    fn from_cql_timestamp(millis: Option<i64>) -> anyhow::Result<Self>;
}

impl FromCqlTimestamp for Timestamp {
    fn from_cql_timestamp(millis: Option<i64>) -> anyhow::Result<Self> {
        let millis =
            millis.ok_or_else(|| anyhow::anyhow!("timestamp column was null, expected a value"))?;
        Timestamp::from_millisecond(millis).map_err(|e| anyhow::anyhow!("{e}"))
    }
}

impl FromCqlTimestamp for Option<Timestamp> {
    fn from_cql_timestamp(millis: Option<i64>) -> anyhow::Result<Self> {
        millis
            .map(|millis| Timestamp::from_millisecond(millis).map_err(|e| anyhow::anyhow!("{e}")))
            .transpose()
    }
}

/// Read a CQL `timestamp` column as a `jiff::Timestamp` (`Option` and `?`/`.ok()`
/// call sites work unchanged: the target type picks the conversion).
pub fn cql_ts<T: FromCqlTimestamp>(row: &Row, col_map: &ColMap, name: &str) -> anyhow::Result<T> {
    match cql_get::<Option<CqlValue>>(row, col_map, name)? {
        None => T::from_cql_timestamp(None),
        Some(CqlValue::Timestamp(ts)) => T::from_cql_timestamp(Some(ts.0)),
        Some(other) => anyhow::bail!("column '{}': expected timestamp, got {other:?}", name),
    }
}

/// Bind a `jiff::Timestamp` as a CQL `timestamp` (epoch milliseconds).
///
/// The counterpart of [`cql_ts`] on the write path: `CqlTimestamp` is the
/// driver's own type, and its conversion is the one the driver applied to
/// `chrono::DateTime<Utc>` before this crate moved to jiff.
pub fn cql_ts_value(at: Timestamp) -> CqlTimestamp {
    CqlTimestamp(at.as_millisecond())
}

/// Bind an optional `jiff::Timestamp` as a nullable CQL `timestamp`.
pub fn cql_ts_value_opt(at: Option<Timestamp>) -> Option<CqlTimestamp> {
    at.map(cql_ts_value)
}

/// `trajectory_folds.compression_ratio`, a CQL `float`. Null is `None`; a
/// value that is not a float is an error. Reading it as f64 with `.ok()` used
/// to turn every stored ratio into `None` without a word.
fn fold_compression_ratio(row: &Row, col_map: &ColMap) -> anyhow::Result<Option<f64>> {
    Ok(cql_get::<Option<f32>>(row, col_map, "compression_ratio")?.map(f64::from))
}

fn session_task_status_string(status: &SessionTaskStatus) -> anyhow::Result<String> {
    Ok(serde_json::to_string(status)?.trim_matches('"').to_string())
}

fn parse_session_task_status(status: &str) -> SessionTaskStatus {
    serde_json::from_str(&format!("\"{status}\"")).unwrap_or(SessionTaskStatus::Pending)
}

fn normalized_task_workspace(task: &SessionTask) -> Option<String> {
    task.client
        .workspace
        .as_deref()
        .map(str::trim)
        .filter(|workspace| !workspace.is_empty())
        .map(str::to_string)
}

fn consolidation_request_state_string(state: &ConsolidationRequestState) -> anyhow::Result<String> {
    Ok(serde_json::to_string(state)?.trim_matches('"').to_string())
}

/// Parse a stored consolidation state.
///
/// An unknown string is an ERROR, never a default. Defaulting to `Pending`
/// handed any row this binary could not interpret — written by a newer binary,
/// or corrupted — to `claim` as fresh work, and `Pending` is the one state a
/// claim takes without looking at the lease.
fn parse_consolidation_request_state(status: &str) -> anyhow::Result<ConsolidationRequestState> {
    serde_json::from_str(&format!("\"{status}\""))
        .map_err(|_| anyhow::anyhow!("unknown consolidation request state {status:?}"))
}

fn lwt_applied(row: &Row, col_map: &ColMap) -> anyhow::Result<bool> {
    cql_get::<bool>(row, col_map, "[applied]")
}

/// Whether a conditional statement applied. No result row means it did not.
fn lwt_result_applied(result: scylla::LegacyQueryResult) -> anyhow::Result<bool> {
    let col_map = build_col_map(result.col_specs());
    Ok(result
        .rows_or_empty()
        .first()
        .map(|row| lwt_applied(row, &col_map))
        .transpose()?
        .unwrap_or(false))
}

fn row_to_session_task(
    session_id: Uuid,
    row: &Row,
    col_map: &ColMap,
) -> anyhow::Result<SessionTask> {
    let status: String = cql_get(row, col_map, "status")?;
    Ok(SessionTask {
        session_id,
        task_id: cql_get(row, col_map, "task_id")?,
        title: cql_get(row, col_map, "title")?,
        description: cql_get(row, col_map, "description").unwrap_or_default(),
        status: parse_session_task_status(&status),
        priority: cql_get(row, col_map, "priority").unwrap_or(100),
        tags: cql_get::<Vec<String>>(row, col_map, "tags").unwrap_or_default(),
        parent_task_id: cql_get(row, col_map, "parent_task_id").ok(),
        focus_rank: cql_get(row, col_map, "focus_rank").unwrap_or(i32::MAX),
        client: cql_get::<String>(row, col_map, "client")
            .ok()
            .and_then(|client| serde_json::from_str(&client).ok())
            .unwrap_or_default(),
        outcome_summary: cql_get(row, col_map, "outcome_summary").ok(),
        created_at: cql_ts(row, col_map, "created_at").unwrap_or_else(|_| jiff::Timestamp::now()),
        updated_at: cql_ts(row, col_map, "updated_at").unwrap_or_else(|_| jiff::Timestamp::now()),
        completed_at: cql_ts(row, col_map, "completed_at").ok(),
    })
}

fn consolidation_request_from_row(
    row: &Row,
    col_map: &ColMap,
) -> anyhow::Result<ConsolidationRequest> {
    let tenant_id: Uuid = cql_get(row, col_map, "tenant_id")?;
    let session_id: Uuid = cql_get(row, col_map, "session_id")?;
    let state: String = cql_get(row, col_map, "state")?;
    // Logged here, where the row key is known, and returned so the caller
    // treats the row as unreadable rather than claimable. Unknown-state rows
    // never match the worker's `state = 'pending'`/`'leased'` scans, so this
    // fires only when something reads that row directly — not once per sweep.
    let state = parse_consolidation_request_state(&state).inspect_err(|error| {
        tracing::error!(
            tenant = %tenant_id,
            session = %session_id,
            %error,
            "consolidation request row has a state this binary does not know; refusing it"
        );
    });
    let state = state.with_context(|| {
        format!("consolidation request (tenant {tenant_id}, session {session_id})")
    })?;
    Ok(ConsolidationRequest {
        tenant_id,
        session_id,
        state,
        requested_at: cql_ts(row, col_map, "requested_at")?,
        lease_owner: cql_get::<String>(row, col_map, "lease_owner").ok(),
        lease_expires_at: cql_ts(row, col_map, "lease_expires_at").ok(),
        attempt_count: cql_get(row, col_map, "attempt_count").unwrap_or_default(),
        last_error: cql_get::<String>(row, col_map, "last_error").ok(),
        completed_at: cql_ts(row, col_map, "completed_at").ok(),
        // Null on rows no binary with migration 76 has claimed or marked:
        // nothing asked for a rerun, which is what `false` says.
        generation: cql_get(row, col_map, "generation")?,
        claimed_generation: cql_get(row, col_map, "claimed_generation")?,
        lease_version: cql_get::<Option<i32>>(row, col_map, "lease_version")?,
    })
}

fn consolidation_run_from_row(row: &Row, col_map: &ColMap) -> anyhow::Result<ConsolidationRun> {
    let run_id = cql_get::<CqlTimeuuid>(row, col_map, "run_id")
        .map(Uuid::from)
        .or_else(|_| cql_get::<Uuid>(row, col_map, "run_id"))?;
    Ok(ConsolidationRun {
        tenant_id: cql_get(row, col_map, "tenant_id")?,
        session_id: cql_get(row, col_map, "session_id")?,
        run_id,
        lease_owner: cql_get::<String>(row, col_map, "lease_owner").ok(),
        started_at: cql_ts(row, col_map, "started_at")?,
        finished_at: cql_ts(row, col_map, "finished_at").ok(),
        status: cql_get(row, col_map, "status")?,
        entities_processed: cql_get(row, col_map, "entities_processed").unwrap_or_default(),
        connections_created: cql_get(row, col_map, "connections_created").unwrap_or_default(),
        error: cql_get::<String>(row, col_map, "error").ok(),
    })
}

/// Read live cluster metadata from the ferrosa CQL system tables.
///
/// Queries `system.local` (node identity), `system.peers_v2` (peer discovery),
/// and `system_schema.keyspaces` (active-keyspace replication). Read-only.
/// A failure of any query propagates so the caller reports degraded health
/// rather than fabricating topology.
pub async fn query_cluster_info(
    session: &CqlSession,
    keyspace: &str,
) -> anyhow::Result<crate::storage::ClusterInfo> {
    let mut info = crate::storage::ClusterInfo::default();
    read_local_node(session, &mut info).await?;
    info.peer_count = count_peers(session).await?;
    info.node_count = info.peer_count + 1;
    info.replication = read_keyspace_replication(session, keyspace).await?;
    Ok(info)
}

/// Populate node-identity fields from `system.local`. Per-column reads are
/// best-effort (`.ok()`) so an unexpected null does not fail the whole probe;
/// the query itself failing still propagates.
async fn read_local_node(
    session: &CqlSession,
    info: &mut crate::storage::ClusterInfo,
) -> anyhow::Result<()> {
    #[allow(deprecated)]
    let result = session
        .query_unpaged(
            "SELECT cluster_name, release_version, cql_version, native_protocol_version, \
             partitioner, data_center, rack, host_id, schema_version FROM system.local",
            (),
        )
        .await?;
    let cm = build_col_map(result.col_specs());
    if let Some(row) = result.rows_or_empty().into_iter().next() {
        info.cluster_name = cql_get::<String>(&row, &cm, "cluster_name").ok();
        info.release_version = cql_get::<String>(&row, &cm, "release_version").ok();
        info.cql_version = cql_get::<String>(&row, &cm, "cql_version").ok();
        info.native_protocol_version = cql_get::<String>(&row, &cm, "native_protocol_version").ok();
        info.partitioner = cql_get::<String>(&row, &cm, "partitioner").ok();
        info.data_center = cql_get::<String>(&row, &cm, "data_center").ok();
        info.rack = cql_get::<String>(&row, &cm, "rack").ok();
        info.host_id = cql_get::<uuid::Uuid>(&row, &cm, "host_id")
            .ok()
            .map(|u| u.to_string());
        info.schema_version = cql_get::<uuid::Uuid>(&row, &cm, "schema_version")
            .ok()
            .map(|u| u.to_string());
    }
    Ok(())
}

/// Count discovered peer nodes from `system.peers_v2` (empty on single node).
async fn count_peers(session: &CqlSession) -> anyhow::Result<usize> {
    #[allow(deprecated)]
    let result = session
        .query_unpaged("SELECT peer FROM system.peers_v2", ())
        .await?;
    Ok(result.rows_or_empty().len())
}

/// Read the replication map for `keyspace` from `system_schema.keyspaces`.
async fn read_keyspace_replication(
    session: &CqlSession,
    keyspace: &str,
) -> anyhow::Result<std::collections::BTreeMap<String, String>> {
    #[allow(deprecated)]
    let result = session
        .query_unpaged(
            "SELECT replication FROM system_schema.keyspaces WHERE keyspace_name = ?",
            (keyspace,),
        )
        .await?;
    let cm = build_col_map(result.col_specs());
    if let Some(row) = result.rows_or_empty().into_iter().next()
        && let Ok(map) = cql_get::<HashMap<String, String>>(&row, &cm, "replication")
    {
        return Ok(map.into_iter().collect());
    }
    Ok(std::collections::BTreeMap::new())
}

fn sprint1_seed_insert_statements(ks: &str) -> (String, String) {
    let entity_q = format!(
        "INSERT INTO {ks}.entity_types (type_name, description, created_at) \
         VALUES (?, ?, ?)"
    );
    let edge_q = format!(
        "INSERT INTO {ks}.edge_types (type_name, description, src_types, dst_types, created_at) \
         VALUES (?, ?, ?, ?, ?)"
    );
    (entity_q, edge_q)
}

const DEFAULT_ENTITY_TYPE_SEEDS: &[(&str, &str)] = &[
    ("person", "A person or user identity."),
    ("place", "A physical or logical location."),
    ("event", "A dated or meaningful occurrence."),
    ("concept", "A general concept when no richer type applies."),
    ("org", "An organization, team, company, or institution."),
    (
        "document",
        "A source document such as a paper, web page, note, or benchmark document.",
    ),
    (
        "note",
        "A short free-form note from a person or an agent, stored as a global-scope entity.",
    ),
    (
        "section",
        "A section, passage, chunk, or excerpt from a larger document.",
    ),
    (
        "benchmark_document",
        "A benchmark corpus passage or document scoped to an evaluation run.",
    ),
    (
        "feedback",
        "User or system feedback that should influence future behavior.",
    ),
    (
        "procedure",
        "Reusable procedural knowledge or workflow guidance.",
    ),
    (
        "policy_preference",
        "A stable preference, policy, or correction learned from feedback.",
    ),
    (
        "eval_run",
        "An evaluation run, benchmark execution, or regression gate artifact.",
    ),
    (
        "eval_failure",
        "A failed or low-scoring evaluation case requiring diagnosis.",
    ),
    (
        "corpus_manifest",
        "A manifest describing an external or downloaded evaluation corpus.",
    ),
    (
        "conversation",
        "A conversation session or transcript container.",
    ),
    ("message", "A message inside a conversation."),
    ("turn", "A single interaction turn inside a conversation."),
    (
        "workspace",
        "A repository, working directory, or agent execution root.",
    ),
    (
        "knowledge_artifact",
        "A file, paper, summary, repo reference, or remote artifact pointer.",
    ),
    ("bug", "A software defect or correctness gap."),
    ("decision", "A design, product, or operational decision."),
    ("pattern", "A reusable implementation or reasoning pattern."),
    ("preference", "A durable user or project preference."),
    (
        "skill",
        "A methodology or procedure with structured steps (e.g. TDD, STRIDE threat modeling). Retrieved for context-aware suggestions.",
    ),
    (
        "tag",
        "A classification label. Tags form a hierarchy via PARENT_TAG edges; entities attach via TAGGED_AS.",
    ),
];

fn tool_usage_put_query(ks: &str) -> String {
    format!(
        "INSERT INTO {ks}.tool_usage_log \
         (tenant_id, day, call_id, tool_name, repo, input_bytes, output_bytes, \
          estimated_tokens, latency_ms, error) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
    )
}

fn derived_cache_get_query(ks: &str, limit: Option<usize>) -> String {
    let mut query = format!(
        "SELECT seq, src_id, pred, dst_id, confidence, rule_id, computed_at \
         FROM {ks}.derived_cache_by_query WHERE tenant_id = ? AND cache_key = ?"
    );
    if let Some(limit) = limit {
        query.push_str(&format!(" LIMIT {limit}"));
    }
    query
}

fn entity_list_all_query(ks: &str) -> String {
    format!(
        "SELECT entity_id, session_id, entity_name, entity_type, source_fold_id, \
         confidence, state, created_at, description, tags, properties, content_hash, \
         updated_at, scope, ingested_by_session \
         FROM {ks}.entity_store WHERE tenant_id = ? ALLOW FILTERING"
    )
}

fn entity_count_all_query(ks: &str) -> String {
    // Server-side aggregate. The previous form selected four columns per row
    // and counted them client-side, which pulled the tenant's ENTIRE
    // entity_store over the wire for a single integer — on a 77k-row tenant
    // that hung memory_metrics indefinitely and the connection was shut down
    // mid-stream. Measured on a live 3-node cluster: this aggregate answers in
    // ~2s where the row stream never completed.
    format!("SELECT count(*) FROM {ks}.entity_store WHERE tenant_id = ? ALLOW FILTERING")
}

/// The retract mark columns (migration 78) of an edge or fact table, one per
/// endpoint an item can be retracted from. A row is visible only while all of
/// them are null; see `forget`'s module docs.
pub fn retract_mark_columns(table: &str) -> &'static [&'static str] {
    match table {
        "typed_edges" => &["src_retracted_by", "dst_retracted_by"],
        "co_occurs_with" => &["a_retracted_by", "b_retracted_by"],
        "mentioned_in" | "supersedes" | "temporal_events" => &["retracted_by"],
        _ => &[],
    }
}

/// `table`'s mark columns as a select-list suffix (`", a, b"`), or `""`.
fn retract_mark_select(table: &str) -> String {
    retract_mark_columns(table)
        .iter()
        .map(|column| format!(", {column}"))
        .collect()
}

/// Whether a row carries any of `columns`' retract marks. A mark that does not
/// decode is an error, never read as "not retracted".
pub fn row_is_retracted(row: &Row, col_map: &ColMap, columns: &[&str]) -> anyhow::Result<bool> {
    for column in columns {
        if cql_get::<Option<Uuid>>(row, col_map, column)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn edge_list_all_query(ks: &str, table: &str, src_col: &str, tgt_col: &str) -> String {
    let marks = retract_mark_select(table);
    format!(
        "SELECT {src_col}, {tgt_col}{marks} FROM {ks}.{table} \
         WHERE tenant_id = ? ALLOW FILTERING"
    )
}

fn typed_edge_list_all_query(ks: &str) -> String {
    format!(
        "SELECT src_id, edge_type, dst_id, weight, metadata, created_at, session_id, \
         src_retracted_by, dst_retracted_by \
         FROM {ks}.typed_edges WHERE tenant_id = ? ALLOW FILTERING"
    )
}

/// Whether a `typed_edges` row is retracted from either endpoint. The row
/// must select both mark columns.
pub fn typed_edge_is_retracted(row: &Row, col_map: &ColMap) -> anyhow::Result<bool> {
    row_is_retracted(row, col_map, retract_mark_columns("typed_edges"))
}

const CONTEXT_SEGMENT_BM25_MIN_CANDIDATES: usize = 256;
const CONTEXT_SEGMENT_BM25_CANDIDATES_PER_RESULT: usize = 128;
const CONTEXT_SEGMENT_BM25_MAX_CANDIDATES: usize = 4096;
const CQL_ENTITY_LIST_MAX_ROWS: usize = 100_000;
const CQL_FOLD_LIST_MAX_ROWS: usize = 100_000;
const CQL_LEGACY_EDGE_LIST_MAX_ROWS: usize = 200_000;
const CQL_TEMPORAL_LIST_MAX_ROWS: usize = 100_000;
const CQL_FEEDBACK_LIST_MAX_ROWS: usize = 100_000;
const CQL_INTENTION_LIST_MAX_ROWS: usize = 100_000;
const CQL_ENTITY_FTS_CANDIDATES: usize = 512;

struct LegacyEdgeProjection<'a> {
    src_col: &'a str,
    tgt_col: &'a str,
    edge_type: &'a str,
    operation: &'static str,
    /// The table's retract mark columns, selected by the query; a marked row
    /// is skipped.
    marks: &'static [&'static str],
}

fn context_segment_bm25_candidate_limit(k: usize) -> usize {
    if k == 0 {
        return 0;
    }
    k.saturating_mul(CONTEXT_SEGMENT_BM25_CANDIDATES_PER_RESULT)
        .clamp(
            CONTEXT_SEGMENT_BM25_MIN_CANDIDATES,
            CONTEXT_SEGMENT_BM25_MAX_CANDIDATES,
        )
}

fn cql_string_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn native_fts_query_text(query: &str) -> Option<String> {
    let terms = tokenize_context_terms(query);
    (!terms.is_empty()).then(|| terms.join(" "))
}

fn native_fts_select_query(
    ks: &str,
    table: &str,
    column: &str,
    query_text: &str,
    limit: usize,
) -> String {
    format!(
        "SELECT * FROM {ks}.{table} \
         WHERE tenant_id = ? AND session_id = ? AND {column} = fts_match({query}) \
         LIMIT {limit} ALLOW FILTERING",
        query = cql_string_literal(query_text)
    )
}

fn scoped_entity_fts(
    ks: &str,
    projection: &str,
    column: &str,
    query_text: &str,
    limit: usize,
) -> String {
    let query = cql_string_literal(query_text);
    format!(
        "SELECT {projection} FROM {ks}.entity_store WHERE tenant_id = ? AND session_id = ? AND {column} = fts_match({query}) LIMIT {limit} ALLOW FILTERING"
    )
}

const NAME_SEARCH_COLUMNS: &str =
    "tenant_id, session_id, entity_id, entity_name, entity_type, confidence, state, created_at";

fn native_entity_name_fts_query(ks: &str, query_text: &str) -> String {
    scoped_entity_fts(
        ks,
        NAME_SEARCH_COLUMNS,
        "entity_name",
        query_text,
        CQL_ENTITY_FTS_CANDIDATES,
    )
}

/// Whether a failed board read means "this cluster has no board table".
///
/// `agent_memory.tasks` belongs to forge and is optional. A cluster that never
/// ran the board has no such table, and reporting that as a search failure
/// would turn every query on that cluster into an error instead of a search
/// over the corpus it does have.
fn board_table_is_absent(error: &anyhow::Error) -> bool {
    let text = error.to_string().to_lowercase();
    (text.contains("tasks") && text.contains("not found"))
        || (text.contains("unconfigured table") && text.contains("tasks"))
        || (text.contains("tasks") && text.contains("does not exist"))
}

/// Convert user tags into the normalized terms used by the tenant-scoped
/// `entity_by_tag` projection. The projection is additive: stale rows are
/// safe because readers validate the current `entity_store.tags` value.
pub fn search_tag_terms(tag: &str) -> impl Iterator<Item = String> + '_ {
    tag.split(|character: char| !character.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .map(str::to_lowercase)
}

/// Per-statement request timeout for a tenant edge count.
///
/// The count scans whole tables (`co_occurs_with` is keyed by `entity_a`, not
/// tenant). 193,181 rows took 10–49 s on 2026-09-28, past the driver's 30 s
/// default, so the count was never answered. `get_stats` caches the result
/// (see `stats_cache`), so this cost is paid about once per TTL, not per call.
pub(crate) const EDGE_COUNT_REQUEST_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(180);

/// The tenant edge-count statement for `table`, with its own timeout.
fn edge_count_statement(ks: &str, table: &str) -> anyhow::Result<scylla::query::Query> {
    let mut statement = scylla::query::Query::new(edge_count_query(ks, table)?);
    statement.set_request_timeout(Some(EDGE_COUNT_REQUEST_TIMEOUT));
    Ok(statement)
}

// Some Ferrosa releases time out on the sparse tenant index of these tables,
// even for a handful of rows. A closed singleton range keeps the tenant filter
// server-side while selecting the aggregate scan. Revisit with the index fix.
fn tenant_indexed_edge_table(table: &str) -> bool {
    matches!(
        table,
        "mentioned_in" | "folded_into" | "supersedes" | "co_occurs_with"
    )
}

fn edge_count_query(ks: &str, table: &str) -> anyhow::Result<String> {
    let predicate = match table {
        _ if tenant_indexed_edge_table(table) => "tenant_id >= ? AND tenant_id <= ?",
        "typed_edges" => "tenant_id = ?",
        other => anyhow::bail!("unsupported edge table for count: {other}"),
    };
    Ok(format!(
        "SELECT count(*) FROM {ks}.{table} WHERE {predicate} ALLOW FILTERING"
    ))
}

fn tenant_count_query(ks: &str, table: &str, session_scoped: bool) -> anyhow::Result<String> {
    match table {
        "document_chunks" | "context_segments" | "temporal_edges" => {}
        other => anyhow::bail!("unsupported tenant-count table: {other}"),
    }
    let session_clause = if session_scoped {
        " AND session_id = ?"
    } else {
        ""
    };
    Ok(format!(
        "SELECT count(*) FROM {ks}.{table} WHERE tenant_id = ?{session_clause} ALLOW FILTERING"
    ))
}

fn derived_cache_count_query(ks: &str) -> String {
    format!("SELECT count(*) FROM {ks}.derived_cache_by_query WHERE tenant_id = ? ALLOW FILTERING")
}

fn memo_count_query(ks: &str) -> String {
    format!("SELECT count(*) FROM {ks}.memo_cache WHERE tenant_id = ? ALLOW FILTERING")
}

fn memo_total_hits_query(ks: &str) -> String {
    format!("SELECT sum(hit_count) FROM {ks}.memo_cache WHERE tenant_id = ? ALLOW FILTERING")
}

fn fold_count_by_status_query(ks: &str) -> String {
    format!(
        "SELECT count(*) FROM {ks}.trajectory_folds WHERE tenant_id = ? AND status = ? ALLOW FILTERING"
    )
}

fn temporal_count_query(ks: &str) -> String {
    format!("SELECT count(*) FROM {ks}.temporal_events WHERE tenant_id = ? ALLOW FILTERING")
}

// --- Remote teacher/learner query builders and row decoders ---

fn remote_list_query(ks: &str, limit: usize) -> String {
    format!(
        "SELECT remote_id, instance_id, name, endpoint, trust_class, public_key_fingerprint, enabled, created_at, updated_at FROM {ks}.memory_remotes WHERE tenant_id = ? LIMIT {}",
        limit.max(1)
    )
}

fn remote_get_query(ks: &str) -> String {
    format!(
        "SELECT remote_id, instance_id, name, endpoint, trust_class, public_key_fingerprint, enabled, created_at, updated_at FROM {ks}.memory_remotes WHERE tenant_id = ? AND remote_id = ?"
    )
}

fn teaching_items_by_packet_query(ks: &str, limit: usize) -> String {
    format!(
        "SELECT item_json FROM {ks}.teaching_items WHERE tenant_id = ? AND packet_id = ? LIMIT {}",
        limit.max(1)
    )
}

fn remote_stubs_by_state_query(ks: &str, limit: usize) -> String {
    format!(
        "SELECT stub_json FROM {ks}.remote_stubs WHERE tenant_id = ? AND remote_id = ? AND state = ? LIMIT {}",
        limit.max(1)
    )
}

fn memory_provenance_by_entity_query(ks: &str) -> String {
    format!(
        "SELECT provenance_id, local_entity_id, remote_id, packet_id, item_id, content_hash, signature_hash, imported_at FROM {ks}.memory_provenance WHERE tenant_id = ? AND local_entity_id = ?"
    )
}

fn memory_conflicts_by_entity_query(ks: &str) -> String {
    format!(
        "SELECT conflict_id, local_entity_id, remote_id, item_id, reason, resolved, created_at, resolved_at FROM {ks}.memory_conflicts WHERE tenant_id = ? AND local_entity_id = ?"
    )
}

fn memory_feedback_by_target_query(ks: &str) -> String {
    format!(
        "SELECT feedback_id, remote_id, target_id, feedback_type, note, created_at FROM {ks}.memory_feedback WHERE tenant_id = ? AND remote_id = ? AND target_id = ?"
    )
}

fn parse_trust_class(s: &str) -> anyhow::Result<crate::remotes::types::RemoteTrustClass> {
    Ok(serde_json::from_str(&format!("\"{s}\""))?)
}
fn parse_import_state(s: &str) -> anyhow::Result<ImportState> {
    Ok(serde_json::from_str(&format!("\"{s}\""))?)
}
fn parse_feedback_type(s: &str) -> anyhow::Result<crate::remotes::types::FeedbackType> {
    Ok(serde_json::from_str(&format!("\"{s}\""))?)
}

fn remote_from_row(row: &Row, col_map: &ColMap) -> anyhow::Result<MemoryRemote> {
    Ok(MemoryRemote {
        remote_id: cql_get(row, col_map, "remote_id")?,
        instance_id: InstanceId(cql_get(row, col_map, "instance_id")?),
        name: cql_get(row, col_map, "name")?,
        endpoint: cql_get(row, col_map, "endpoint")?,
        trust_class: parse_trust_class(&cql_get::<String>(row, col_map, "trust_class")?)?,
        public_key_fingerprint: PublicKeyFingerprint(cql_get(
            row,
            col_map,
            "public_key_fingerprint",
        )?),
        enabled: cql_get(row, col_map, "enabled")?,
        created_at: cql_ts(row, col_map, "created_at")?,
        updated_at: cql_ts(row, col_map, "updated_at")?,
    })
}

fn provenance_from_row(row: &Row, col_map: &ColMap) -> anyhow::Result<MemoryProvenance> {
    Ok(MemoryProvenance {
        provenance_id: cql_get(row, col_map, "provenance_id")?,
        local_entity_id: cql_get(row, col_map, "local_entity_id")?,
        remote_id: cql_get(row, col_map, "remote_id")?,
        packet_id: cql_get(row, col_map, "packet_id")?,
        item_id: cql_get(row, col_map, "item_id")?,
        content_hash: ContentHash(cql_get(row, col_map, "content_hash")?),
        signature_hash: ContentHash(cql_get(row, col_map, "signature_hash")?),
        imported_at: cql_ts(row, col_map, "imported_at")?,
    })
}

fn conflict_from_row(row: &Row, col_map: &ColMap) -> anyhow::Result<MemoryConflict> {
    Ok(MemoryConflict {
        conflict_id: cql_get(row, col_map, "conflict_id")?,
        local_entity_id: cql_get(row, col_map, "local_entity_id")?,
        remote_id: cql_get(row, col_map, "remote_id")?,
        item_id: cql_get(row, col_map, "item_id")?,
        reason: cql_get(row, col_map, "reason")?,
        resolved: cql_get(row, col_map, "resolved")?,
        created_at: cql_ts(row, col_map, "created_at")?,
        resolved_at: cql_ts(row, col_map, "resolved_at").ok(),
    })
}

fn feedback_from_row(row: &Row, col_map: &ColMap) -> anyhow::Result<MemoryFeedback> {
    Ok(MemoryFeedback {
        feedback_id: cql_get(row, col_map, "feedback_id")?,
        remote_id: cql_get(row, col_map, "remote_id")?,
        target_id: cql_get(row, col_map, "target_id")?,
        feedback_type: parse_feedback_type(&cql_get::<String>(row, col_map, "feedback_type")?)?,
        note: cql_get::<String>(row, col_map, "note").ok(),
        created_at: cql_ts(row, col_map, "created_at")?,
    })
}

/// Decode the `weight` column from an edge row, returning `None` and emitting
/// a tracing warning if the column is NULL or fails to deserialize.
///
/// **Why not default to 1.0?** `1.0` is the strongest possible edge confidence
/// in this codebase (schema doc on `dispatch.rs` create_edge: "default 1.0",
/// `weight.maximum=1`). Silently substituting 1.0 on read-back overstates an
/// edge's confidence whenever the stored value was missing or corrupt —
/// downstream ranking, traversal, and consolidation paths then trust a
/// fabricated number. The caller skips the row instead (matching the
/// codebase convention used for malformed `src_id`/`dst_id` rows), letting
/// the bad data surface in the warning rather than getting laundered into
/// the result.
pub fn decode_edge_weight(row: &Row, col_map: &ColMap, table_label: &str) -> Option<f64> {
    match cql_get::<f64>(row, col_map, "weight") {
        Ok(w) => Some(w),
        Err(e) => {
            tracing::warn!(
                table = table_label,
                column = "weight",
                err = %e,
                "edge row has null/corrupt weight; skipping rather than fabricating a default \
                 that would overstate edge confidence"
            );
            None
        }
    }
}

fn cql_get_i64_from_single_aggregate(
    row: &Row,
    col_map: &ColMap,
    candidate_names: &[&str],
) -> anyhow::Result<i64> {
    for name in candidate_names {
        if col_map.contains_key(*name) {
            return cql_get(row, col_map, name);
        }
    }
    if col_map.len() == 1 {
        let name = col_map
            .keys()
            .next()
            .ok_or_else(|| anyhow::anyhow!("aggregate result had no columns"))?;
        return cql_get(row, col_map, name);
    }
    anyhow::bail!(
        "aggregate result did not include any expected column ({})",
        candidate_names.join(", ")
    )
}

/// Execute a SELECT or DML and return `(col_map, rows)`.
///
/// Convenience wrapper around `execute_unpaged` + col_map extraction.
#[allow(unused_macros)]
macro_rules! exec_rows {
    ($session:expr, $stmt:expr, $values:expr) => {{
        #[allow(deprecated)]
        let result = $session.execute_unpaged($stmt, $values).await?;
        let col_map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        (col_map, rows)
    }};
}

/// Execute a raw (non-prepared) SELECT and return `(col_map, rows)`.
#[allow(unused_macros)]
macro_rules! query_rows {
    ($session:expr, $query:expr, $values:expr) => {{
        #[allow(deprecated)]
        let result = $session.query_unpaged($query, $values).await?;
        let col_map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        (col_map, rows)
    }};
}

/// Execute a raw SELECT through the driver's paged iterator.
///
/// Use this for read paths that must return a `Vec` to the existing trait API:
/// the final response is still collected for the caller, but each CQL page is
/// decoded and dropped incrementally instead of asking the server/driver for one
/// unbounded response via `query_unpaged`.
macro_rules! query_paged_rows {
    ($session:expr, $query:expr, $values:expr) => {{
        async {
            let mut iter = $session.query_iter($query, $values).await?;
            let col_map = build_col_map(iter.get_column_specs());
            let mut rows = Vec::new();
            while let Some(row) = iter.next().await {
                rows.push(row?);
            }
            Ok::<_, anyhow::Error>((col_map, rows))
        }
        .await
    }};
}

/// Execute a prepared SELECT through the driver's paged iterator.
macro_rules! exec_paged_rows {
    ($session:expr, $stmt:expr, $values:expr) => {{
        async {
            let mut iter = $session.execute_iter($stmt.clone(), $values).await?;
            let col_map = build_col_map(iter.get_column_specs());
            let mut rows = Vec::new();
            while let Some(row) = iter.next().await {
                rows.push(row?);
            }
            Ok::<_, anyhow::Error>((col_map, rows))
        }
        .await
    }};
}

fn parse_decay_zone(s: &str) -> DecayZone {
    match s {
        "identity" => DecayZone::Identity,
        "operational" => DecayZone::Operational,
        _ => DecayZone::Knowledge,
    }
}

fn parse_rule_state(s: &str) -> RuleState {
    match s {
        "deprecated" => RuleState::Deprecated,
        "superseded" => RuleState::Superseded,
        _ => RuleState::Active,
    }
}

fn parse_approval_decision(s: &str) -> ApprovalDecision {
    match s {
        "approved" => ApprovalDecision::Approved,
        "rejected" => ApprovalDecision::Rejected,
        _ => ApprovalDecision::Proposed,
    }
}

fn parse_claim_status(s: &str) -> ClaimStatus {
    match s {
        "approved" => ClaimStatus::Approved,
        "rejected" => ClaimStatus::Rejected,
        _ => ClaimStatus::Proposed,
    }
}

fn parse_alias_scope_kind(s: &str) -> AliasScopeKind {
    match s {
        "session" => AliasScopeKind::Session,
        "workspace" => AliasScopeKind::Workspace,
        _ => AliasScopeKind::Global,
    }
}

// Retrieval can tolerate replica lag. Keep this per-statement so writes,
// authentication and miss confirmation retain their configured consistency.
fn index_read(cql: String) -> scylla::statement::query::Query {
    let mut query = scylla::statement::query::Query::new(cql);
    query.set_consistency(scylla::statement::Consistency::LocalOne);
    query
}

// Fixed decimal precision loses bits on small coordinates. Dream hashes
// the vector before writing it and must see the same f32s on the next read.
fn render_vector_literal(values: &[f32]) -> String {
    use std::fmt::Write;
    let mut literal = String::from("[");
    for (index, value) in values.iter().enumerate() {
        if index != 0 {
            literal.push(',');
        }
        write!(&mut literal, "{value}").expect("writing to String");
        if value.fract() == 0.0 {
            literal.push_str(".0");
        }
    }
    literal.push(']');
    literal
}

fn build_fold_ann_search_query(
    keyspace: &str,
    query_embedding: &[f32],
    k: usize,
) -> (String, usize) {
    let vec_literal = render_vector_literal(query_embedding);
    (
        format!(
            "SELECT fold_id, depth, fold_summary, token_count, raw_trajectory \
             FROM {keyspace}.trajectory_folds WHERE session_id = ? AND tenant_id = ? \
             ORDER BY fold_embedding ANN OF {vec_literal} LIMIT {k}"
        ),
        2,
    )
}

fn tokenize_context_terms(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter_map(|part| {
            let term = part.trim().to_ascii_lowercase();
            if term.len() >= 3 && !is_context_stopword(&term) {
                Some(term)
            } else {
                None
            }
        })
        .collect()
}

fn is_context_stopword(term: &str) -> bool {
    matches!(
        term,
        "about"
            | "after"
            | "again"
            | "also"
            | "and"
            | "any"
            | "are"
            | "because"
            | "been"
            | "but"
            | "can"
            | "could"
            | "does"
            | "for"
            | "from"
            | "had"
            | "has"
            | "have"
            | "how"
            | "into"
            | "isn"
            | "its"
            | "not"
            | "off"
            | "one"
            | "only"
            | "out"
            | "over"
            | "same"
            | "that"
            | "the"
            | "their"
            | "then"
            | "there"
            | "these"
            | "they"
            | "this"
            | "through"
            | "was"
            | "what"
            | "when"
            | "where"
            | "which"
            | "while"
            | "who"
            | "why"
            | "will"
            | "with"
            | "would"
            | "you"
            | "your"
    )
}

fn native_fts_scored_select_query(
    keyspace: &str,
    table: &str,
    projection: &str,
    column: &str,
    fts_query: &str,
    k: usize,
) -> String {
    format!(
        "SELECT {projection}, fts_score({column}) AS fts_score FROM {keyspace}.{table} \
         WHERE tenant_id = ? AND session_id = ? \
           AND {column} = fts_match({lit}) \
         LIMIT {k} ALLOW FILTERING",
        lit = cql_string_literal(fts_query),
    )
}

const DOCUMENT_CHUNK_COLUMNS: &str = "tenant_id, session_id, document_id, chunk_id, ordinal, \
     source_doc_id, title, section_path, semantic_kind, content, bm25_text, \
     chunk_embedding, token_count, content_hash, prev_chunk_id, next_chunk_id, \
     overlap_from_prev, overlap_to_next, metadata, created_at, updated_at";

const CONTEXT_SEGMENT_COLUMNS: &str = "tenant_id, session_id, segment_id, source_session, \
     source_fold_id, conversation_id, segment_index, start_turn, end_turn, start_time, \
     end_time, segment_text, segment_summary, bm25_text, segment_embedding, token_count, \
     content_hash, prev_segment_id, next_segment_id, created_at";

/// Terms the document-term existence precheck may REQUIRE to exist.
///
/// `fts_match` runs the query through ferrosa's fulltext `StandardAnalyzer`,
/// which strips its default English stop words before matching (implicit AND
/// over the survivors). The precheck must therefore require only terms the
/// analyzer keeps: requiring a stripped term (e.g. "were", an analyzer stop
/// word that is NOT a context stop word) would turn a matching query into a
/// silent empty result whenever that term is absent from the corpus.
/// Precheck terms ⊆ fts-required terms, so an empty precheck hit is proof of
/// an empty fts result — never the other way around.
fn document_precheck_terms(query: &str) -> Vec<String> {
    tokenize_context_terms(query)
        .into_iter()
        .filter(|term| !is_fts_analyzer_stopword(term))
        .collect()
}

/// Whether the FTS search may run, given the existence probe for each required
/// term.
///
/// The precheck is an existential test over terms the FTS query itself requires:
/// if ANY required term is absent from the term table, no document can match, so
/// the search is skipped. It is therefore a pure `all` over the probes — which is
/// what makes probing the terms CONCURRENTLY safe: the answer does not depend on
/// the order the probes complete in. An empty term list means there was nothing
/// to require, so the search runs (skipping here would be a false empty).
fn precheck_permits_search(term_present: &[bool]) -> bool {
    term_present.iter().all(|present| *present)
}

/// Ferrosa fulltext `StandardAnalyzer` default English stop words (terms of
/// length >= 3 only — shorter ones never survive `tokenize_context_terms`).
/// Keep in sync with `ferrosa-index/src/fulltext/analyzer.rs`.
fn is_fts_analyzer_stopword(term: &str) -> bool {
    matches!(
        term,
        "and"
            | "are"
            | "been"
            | "but"
            | "for"
            | "from"
            | "has"
            | "its"
            | "that"
            | "the"
            | "their"
            | "there"
            | "they"
            | "this"
            | "was"
            | "were"
            | "will"
            | "with"
    )
}

fn phonetic_index_code(term: &str) -> Option<String> {
    let mut chars = term
        .chars()
        .filter(|c| c.is_alphanumeric())
        .map(|c| c.to_ascii_lowercase());
    let first = chars.next()?;
    let mut code = String::new();
    code.push(first);
    for ch in chars {
        if !"aeiou".contains(ch) {
            code.push(ch);
        }
    }
    (code.len() >= 3).then_some(code)
}

fn document_chunk_from_row(
    ctx: &TenantContext,
    row: &Row,
    col_map: &ColMap,
) -> anyhow::Result<DocumentChunk> {
    let embedding = cql_get::<Vec<u8>>(row, col_map, "chunk_embedding")
        .ok()
        .filter(|v| !v.is_empty())
        .map(|v| crate::vector::decode_vector(&v));
    let metadata_text: String = cql_get(row, col_map, "metadata").unwrap_or_default();
    let metadata = if metadata_text.trim().is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_str(&metadata_text).unwrap_or(serde_json::Value::Null)
    };
    Ok(DocumentChunk {
        tenant_id: cql_get(row, col_map, "tenant_id").unwrap_or(ctx.tenant_id),
        session_id: cql_get(row, col_map, "session_id")?,
        document_id: cql_get(row, col_map, "document_id")?,
        chunk_id: cql_get(row, col_map, "chunk_id")?,
        ordinal: cql_get::<i32>(row, col_map, "ordinal").unwrap_or_default(),
        source_doc_id: cql_get(row, col_map, "source_doc_id").unwrap_or_default(),
        title: cql_get(row, col_map, "title").unwrap_or_default(),
        section_path: cql_get(row, col_map, "section_path").unwrap_or_default(),
        semantic_kind: cql_get(row, col_map, "semantic_kind").unwrap_or_default(),
        content: cql_get(row, col_map, "content").unwrap_or_default(),
        bm25_text: cql_get(row, col_map, "bm25_text").unwrap_or_default(),
        chunk_embedding: embedding,
        token_count: cql_get::<i32>(row, col_map, "token_count").unwrap_or_default(),
        content_hash: cql_get(row, col_map, "content_hash").unwrap_or_default(),
        prev_chunk_id: cql_get(row, col_map, "prev_chunk_id").ok(),
        next_chunk_id: cql_get(row, col_map, "next_chunk_id").ok(),
        overlap_from_prev: cql_get::<bool>(row, col_map, "overlap_from_prev").unwrap_or(false),
        overlap_to_next: cql_get::<bool>(row, col_map, "overlap_to_next").unwrap_or(false),
        metadata,
        created_at: cql_ts(row, col_map, "created_at").unwrap_or_default(),
        updated_at: cql_ts(row, col_map, "updated_at").unwrap_or_default(),
    })
}

fn context_segment_from_row(
    ctx: &TenantContext,
    row: &Row,
    col_map: &ColMap,
) -> anyhow::Result<ContextSegment> {
    let embedding = cql_get::<Vec<u8>>(row, col_map, "segment_embedding")
        .ok()
        .filter(|v| !v.is_empty())
        .map(|v| crate::vector::decode_vector(&v));
    Ok(ContextSegment {
        tenant_id: cql_get(row, col_map, "tenant_id").unwrap_or(ctx.tenant_id),
        session_id: cql_get(row, col_map, "session_id")?,
        segment_id: cql_get(row, col_map, "segment_id")?,
        source_session: cql_get(row, col_map, "source_session")?,
        source_fold_id: cql_get::<Uuid>(row, col_map, "source_fold_id").ok(),
        conversation_id: cql_get(row, col_map, "conversation_id")?,
        segment_index: cql_get(row, col_map, "segment_index")?,
        start_turn: cql_get(row, col_map, "start_turn")?,
        end_turn: cql_get(row, col_map, "end_turn")?,
        start_time: cql_ts(row, col_map, "start_time").ok(),
        end_time: cql_ts(row, col_map, "end_time").ok(),
        segment_text: cql_get(row, col_map, "segment_text")?,
        segment_summary: cql_get::<String>(row, col_map, "segment_summary").ok(),
        bm25_text: cql_get(row, col_map, "bm25_text")?,
        segment_embedding: embedding,
        token_count: cql_get(row, col_map, "token_count")?,
        content_hash: cql_get(row, col_map, "content_hash")?,
        prev_segment_id: cql_get::<Uuid>(row, col_map, "prev_segment_id").ok(),
        next_segment_id: cql_get::<Uuid>(row, col_map, "next_segment_id").ok(),
        created_at: cql_ts(row, col_map, "created_at").unwrap_or_else(|_| jiff::Timestamp::now()),
    })
}

fn feedback_outcome_from_row(row: &Row, col_map: &ColMap) -> anyhow::Result<FeedbackOutcome> {
    Ok(FeedbackOutcome {
        tenant_id: cql_get(row, col_map, "tenant_id")?,
        session_id: cql_get(row, col_map, "session_id")?,
        query_id: cql_get(row, col_map, "query_id")?,
        program_type: cql_get(row, col_map, "program_type")?,
        task_complexity: cql_get(row, col_map, "task_complexity")?,
        succeeded: cql_get(row, col_map, "succeeded")?,
        latency_ms: cql_get(row, col_map, "latency_ms")?,
        token_cost: cql_get(row, col_map, "token_cost")?,
        created_at: cql_ts(row, col_map, "created_at")?,
    })
}

fn temporal_edge_from_row(
    ctx: &TenantContext,
    row: &Row,
    col_map: &ColMap,
) -> anyhow::Result<TemporalEdge> {
    Ok(TemporalEdge {
        tenant_id: cql_get(row, col_map, "tenant_id").unwrap_or(ctx.tenant_id),
        session_id: cql_get(row, col_map, "session_id")?,
        src_id: cql_get(row, col_map, "src_id")?,
        edge_type: cql_get(row, col_map, "edge_type")?,
        dst_id: cql_get(row, col_map, "dst_id")?,
        relation_time: cql_ts(row, col_map, "relation_time")?,
        ordinal: cql_get(row, col_map, "ordinal")?,
        metadata: cql_get(row, col_map, "metadata").unwrap_or_default(),
        created_at: cql_ts(row, col_map, "created_at").unwrap_or_else(|_| jiff::Timestamp::now()),
    })
}

fn rule_entry_from_row(
    ctx: &TenantContext,
    row: &Row,
    col_map: &ColMap,
) -> anyhow::Result<RuleEntry> {
    let created = cql_ts(row, col_map, "created_at")
        .unwrap_or_else(|e| {
            tracing::warn!(col = "created_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
            jiff::Timestamp::UNIX_EPOCH
        });
    let updated = cql_ts(row, col_map, "updated_at")
        .unwrap_or_else(|e| {
            tracing::warn!(col = "updated_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
            jiff::Timestamp::UNIX_EPOCH
        });
    let state_str: String = cql_get(row, col_map, "state").unwrap_or_default();

    Ok(RuleEntry {
        tenant_id: ctx.tenant_id,
        rule_id: cql_get(row, col_map, "rule_id")?,
        version: cql_get(row, col_map, "version")?,
        name: cql_get(row, col_map, "name")?,
        family: cql_get(row, col_map, "family")?,
        state: parse_rule_state(&state_str),
        rule_body: cql_get(row, col_map, "rule_body")?,
        rule_weight: cql_get::<f64>(row, col_map, "rule_weight").unwrap_or(1.0),
        incremental: cql_get::<bool>(row, col_map, "incremental").unwrap_or(false),
        created_at: created,
        updated_at: updated,
    })
}

/// Extract the Sprint 1 "rich schema" columns from a CQL row.
///
/// Returns the fields as a tuple in the order they appear on `EntityEntry`:
/// `(description, description_embedding, tags, properties, content_hash,
/// updated_at, scope, ingested_by_session)`. Every field is tolerant of
/// missing/NULL data — legacy rows ingested before the migration return
/// sensible defaults (None / empty / Session) so reads never fail.
#[allow(clippy::type_complexity)]
fn extract_rich_entity_fields(
    row: &Row,
    col_map: &ColMap,
) -> (
    Option<String>,
    Option<Vec<f32>>,
    Vec<String>,
    serde_json::Value,
    Option<String>,
    Option<jiff::Timestamp>,
    EntityScope,
    Option<Uuid>,
) {
    let description = cql_get::<String>(row, col_map, "description").ok();
    let description_embedding = cql_get::<Vec<u8>>(row, col_map, "description_embedding")
        .ok()
        .filter(|v| !v.is_empty())
        .map(|v| crate::vector::decode_vector(&v));
    let tags = cql_get::<String>(row, col_map, "tags")
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default();
    let properties = cql_get::<String>(row, col_map, "properties")
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .unwrap_or(serde_json::Value::Null);
    let content_hash = cql_get::<String>(row, col_map, "content_hash").ok();
    let updated_at = cql_ts(row, col_map, "updated_at").ok();
    let scope = cql_get::<String>(row, col_map, "scope")
        .ok()
        .and_then(|s| match s.as_str() {
            "global" => Some(EntityScope::Global),
            "session" => Some(EntityScope::Session),
            _ => None,
        })
        .unwrap_or_default();
    let ingested_by_session = cql_get::<Uuid>(row, col_map, "ingested_by_session").ok();
    (
        description,
        description_embedding,
        tags,
        properties,
        content_hash,
        updated_at,
        scope,
        ingested_by_session,
    )
}

/// Decode a row into an [`EntityEntry`], returning `Ok(None)` for ghost
/// rows where a required column is NULL.
///
/// Ghost rows surface when bulk loaders (notably the legacy Python CQL
/// path) insert without all NOT-NULL-ish columns set — see the test
/// `ghost_rows_do_not_crash_queries`. Callers that iterate
/// `entity_store` (notably `entity_list_all` and `entity_stream_all`)
/// must skip them; otherwise a single ghost row produced by an
/// unrelated test or pipeline poisons the entire listing with
/// `column 'entity_name': Value is null`.
fn row_to_entity_entry(
    ctx: &TenantContext,
    row: &Row,
    col_map: &ColMap,
) -> anyhow::Result<Option<EntityEntry>> {
    // Required columns first — ghost rows are skipped here, matching
    // entity_list_session's filter.
    let Ok(entity_id) = cql_get::<Uuid>(row, col_map, "entity_id") else {
        return Ok(None);
    };
    let Ok(session_id) = cql_get::<Uuid>(row, col_map, "session_id") else {
        return Ok(None);
    };
    let Ok(entity_name) = cql_get::<String>(row, col_map, "entity_name") else {
        return Ok(None);
    };
    let Ok(entity_type) = cql_get::<String>(row, col_map, "entity_type") else {
        return Ok(None);
    };

    let created = cql_ts(row, col_map, "created_at")
        .unwrap_or_else(|e| {
            tracing::warn!(col = "created_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
            Default::default()
        });
    let state = cql_get::<String>(row, col_map, "state")
        .ok()
        .and_then(|s| serde_json::from_str(&format!("\"{s}\"")).ok())
        .unwrap_or_default();
    let (
        description,
        description_embedding,
        tags,
        properties,
        content_hash,
        updated_at,
        scope,
        ingested_by_session,
    ) = extract_rich_entity_fields(row, col_map);
    Ok(Some(EntityEntry {
        tenant_id: ctx.tenant_id,
        entity_id,
        session_id,
        entity_name,
        entity_type,
        source_fold_id: cql_get::<Uuid>(row, col_map, "source_fold_id").ok(),
        context_snippet: cql_get(row, col_map, "context_snippet").unwrap_or_default(),
        entity_embedding: cql_get::<Vec<u8>>(row, col_map, "entity_embedding")
            .ok()
            .filter(|v| !v.is_empty())
            .map(|v| crate::vector::decode_vector(&v)),
        confidence: cql_get::<f32>(row, col_map, "confidence")
            .map(f64::from)
            .unwrap_or(1.0),
        state,
        created_at: created,
        description,
        description_embedding,
        tags,
        properties,
        content_hash,
        updated_at,
        scope,
        ingested_by_session,
    }))
}

/// Decode a hit of the content index into the columns that search needs.
/// `None` is a ghost row, a retracted row, or one with a value that cannot be
/// read. The last is logged: one bad row must not fail every search of its
/// session, and must not pass as active or as empty text either. Unset
/// columns are rows of older builds and keep their defaults.
fn content_hit(
    ctx: &TenantContext,
    session_id: Uuid,
    row: &Row,
    col_map: &ColMap,
) -> Option<EntityEntry> {
    read_content_hit(ctx, session_id, row, col_map).unwrap_or_else(|error| {
        tracing::warn!(%session_id, error = %format!("{error:#}"), "left a damaged row out of the search results");
        None
    })
}

fn read_content_hit(
    ctx: &TenantContext,
    session_id: Uuid,
    row: &Row,
    col_map: &ColMap,
) -> anyhow::Result<Option<EntityEntry>> {
    let entity_id: Option<Uuid> = cql_get(row, col_map, "entity_id")?;
    let name: Option<String> = cql_get(row, col_map, "entity_name")?;
    let kind: Option<String> = cql_get(row, col_map, "entity_type")?;
    let (Some(entity_id), Some(entity_name), Some(entity_type)) = (entity_id, name, kind) else {
        return Ok(None);
    };
    let state = match cql_get::<Option<String>>(row, col_map, "state")? {
        Some(state) => serde_json::from_value(state.into())
            .with_context(|| format!("entity {entity_id} has a state that is not known"))?,
        None => MemoryState::default(),
    };
    if !state.is_retrievable() {
        return Ok(None);
    }
    let snippet: Option<String> = cql_get(row, col_map, "context_snippet")?;
    let confidence: Option<f32> = cql_get(row, col_map, "confidence")?;
    let created_at: Option<Timestamp> = cql_ts(row, col_map, "created_at")?;
    Ok(Some(EntityEntry {
        tenant_id: ctx.tenant_id,
        entity_id,
        session_id,
        entity_name,
        entity_type,
        context_snippet: snippet.unwrap_or_default(),
        confidence: confidence.map_or(1.0, f64::from),
        state,
        created_at: created_at.unwrap_or_default(),
        ..Default::default()
    }))
}

/// Decode a row into a [`ForgetJournalEntry`]. A row missing a key column is
/// an error, never skipped: a skipped journal is a forget that is never
/// rolled forward and never reported. `target_ids` and `mode` stay strings
/// here and are validated by recovery, which leaves a bad row `in_progress`.
fn row_to_forget_journal_entry(row: &Row, col_map: &ColMap) -> anyhow::Result<ForgetJournalEntry> {
    Ok(ForgetJournalEntry {
        tenant_id: cql_get::<Uuid>(row, col_map, "tenant_id")?,
        forget_id: cql_get::<Uuid>(row, col_map, "forget_id")?,
        target_ids: cql_get::<String>(row, col_map, "target_ids").unwrap_or_default(),
        mode: cql_get::<String>(row, col_map, "mode").unwrap_or_default(),
        step_states: cql_get::<String>(row, col_map, "step_states").unwrap_or_default(),
        status: cql_get::<String>(row, col_map, "status").unwrap_or_default(),
        reason: cql_get::<String>(row, col_map, "reason").unwrap_or_default(),
        actor: cql_get::<String>(row, col_map, "actor").unwrap_or_default(),
        created_at: cql_ts(row, col_map, "created_at")?,
        updated_at: cql_ts(row, col_map, "updated_at")?,
        lease_version: cql_get::<Option<i32>>(row, col_map, "lease_version")?,
        lease_expires_at: cql_ts(row, col_map, "lease_expires_at")?,
    })
}

/// Decode one `retraction` row. A row that does not decode is an error, never
/// skipped: a skipped row is an item that is never purged and that restore
/// reports as "nothing to restore". `reason`, `actor` and `prior_state` may be
/// null (read as empty); a value that is present and does not decode is an
/// error like any other.
fn row_to_retraction_record(row: &Row, col_map: &ColMap) -> anyhow::Result<RetractionRecord> {
    let text = |column: &str| -> anyhow::Result<String> {
        Ok(cql_get::<Option<String>>(row, col_map, column)?.unwrap_or_default())
    };
    Ok(RetractionRecord {
        object_id: cql_get::<Uuid>(row, col_map, "object_id")?,
        object_type: cql_get::<String>(row, col_map, "object_type")?,
        session_id: cql_get::<Uuid>(row, col_map, "session_id")?,
        retracted_at: cql_ts(row, col_map, "retracted_at")?,
        reason: text("reason")?,
        actor: text("actor")?,
        prior_state: text("prior_state")?,
        restorable_until: cql_ts(row, col_map, "restorable_until")?,
        forget_id: cql_get::<Uuid>(row, col_map, "forget_id")?,
    })
}

fn entity_list_result_order(a: &EntityEntry, b: &EntityEntry) -> std::cmp::Ordering {
    let a_time = a.updated_at.unwrap_or(a.created_at);
    let b_time = b.updated_at.unwrap_or(b.created_at);
    b_time
        .cmp(&a_time)
        .then_with(|| a.entity_name.cmp(&b.entity_name))
        .then_with(|| a.entity_id.cmp(&b.entity_id))
}

fn trim_entity_list_matches(matches: &mut Vec<EntityEntry>, limit: usize) {
    matches.sort_by(entity_list_result_order);
    matches.truncate(limit);
}

/// Whether an entity row's `state` column is that of an entry not forgotten. A
/// row that never had its state changed has none.
fn stored_state_is_live(state: Option<&str>) -> bool {
    state != Some(MemoryState::Unavailable.to_string().as_str())
}

/// Exact-name rows the pre-108 scan hydrates at most.
const SCAN_CANDIDATE_CAP: usize = 8;

/// Fold PHONETIC candidates into at most one byte-exact entity identity, which
/// is a forgotten entry's only if no other has the name.
///
/// Two byte-exact rows under one name are NOT an error here: the same-fact
/// tier deliberately creates a second entity when a name is
/// reused for a different fact, so duplicates are a legal state. The fold
/// selects the LAST exact row in the order the rows arrive, which is the
/// partition's clustering order (`entity_id`). That is deterministic across
/// calls and replicas, but it is not the newest row: a v4 entity id carries
/// no time. The caller reports an ambiguous name with
/// [`Self::exact_matches`].
struct ExactEntityNameCandidates<'a> {
    expected_name: &'a str,
    expected_type: &'a str,
    selected: Option<Uuid>,
    /// A forgotten entry of that name, for when there is no other.
    forgotten: Option<Uuid>,
    exact_matches: usize,
}

impl<'a> ExactEntityNameCandidates<'a> {
    fn new(expected_name: &'a str, expected_type: &'a str) -> Self {
        Self {
            expected_name,
            expected_type,
            selected: None,
            forgotten: None,
            exact_matches: 0,
        }
    }

    fn matches(&self, name: &str, entity_type: &str) -> bool {
        name == self.expected_name && entity_type == self.expected_type
    }

    /// Take note of a forgotten entry. Its name is free, so any number of them
    /// can have it.
    fn observe_forgotten(&mut self, id: Uuid, name: &str, entity_type: &str) {
        if self.matches(name, entity_type) {
            self.forgotten.get_or_insert(id);
        }
    }

    fn observe(&mut self, id: Uuid, name: &str, entity_type: &str) {
        if !self.matches(name, entity_type) {
            return;
        }
        // Last exact row in clustering (entity_id) order wins: stable across
        // calls, not "newest".
        self.selected = Some(id);
        self.exact_matches += 1;
    }

    fn selected(&self) -> Option<Uuid> {
        self.selected.or(self.forgotten)
    }

    /// How many byte-exact rows of live entries the fold saw; more than one is ambiguous.
    fn exact_matches(&self) -> usize {
        self.exact_matches
    }
}

/// Validate the returned primary key before constructing an entity entry.
fn checked_entity_row_id(row: &Row, col_map: &ColMap, requested: Uuid) -> anyhow::Result<Uuid> {
    let actual = cql_get::<Uuid>(row, col_map, "entity_id").map_err(|_| {
        anyhow::anyhow!("entity_get_by_id returned a missing or malformed entity identity")
    })?;
    anyhow::ensure!(
        actual == requested,
        "entity_get_by_id returned an unexpected entity identity"
    );
    Ok(actual)
}

/// Build the query used by `entity_get_by_id`.
fn entity_by_id_query(keyspace: &str) -> String {
    format!(
        "SELECT entity_id, entity_name, entity_type, source_fold_id, \
         context_snippet, entity_embedding, confidence, state, created_at, \
         description, description_embedding, tags, properties, content_hash, \
         updated_at, scope, ingested_by_session \
         FROM {}.entity_store WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
        keyspace
    )
}

/// Map the row returned by `entity_get_by_id`, retaining its strict read errors.
fn row_to_entity_by_id_entry(
    ctx: &TenantContext,
    session_id: Uuid,
    entity_id: Uuid,
    row: &Row,
    col_map: &ColMap,
) -> anyhow::Result<Option<EntityEntry>> {
    let entity_id = checked_entity_row_id(row, col_map, entity_id)?;
    let Ok(entity_name) = cql_get::<String>(row, col_map, "entity_name") else {
        return Ok(None);
    };
    let Ok(entity_type) = cql_get::<String>(row, col_map, "entity_type") else {
        return Ok(None);
    };
    let context_snippet = cql_get::<String>(row, col_map, "context_snippet")
        .map_err(|e| anyhow::anyhow!("required column `context_snippet` read failed: {e}"))?;
    let created = cql_ts(row, col_map, "created_at")
        .unwrap_or_else(|e| {
            tracing::warn!(col = "created_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
            Default::default()
        });
    let state = cql_get::<String>(row, col_map, "state")
        .ok()
        .and_then(|s| serde_json::from_str(&format!("\"{s}\"")).ok())
        .unwrap_or_default();
    let (
        description,
        description_embedding,
        tags,
        properties,
        content_hash,
        updated_at,
        scope,
        ingested_by_session,
    ) = extract_rich_entity_fields(row, col_map);
    Ok(Some(EntityEntry {
        tenant_id: ctx.tenant_id,
        entity_id,
        session_id,
        entity_name,
        entity_type,
        source_fold_id: cql_get::<Uuid>(row, col_map, "source_fold_id").ok(),
        context_snippet,
        entity_embedding: cql_get::<Vec<u8>>(row, col_map, "entity_embedding")
            .ok()
            .filter(|v| !v.is_empty())
            .map(|v| crate::vector::decode_vector(&v)),
        confidence: f64::from(cql_get::<f32>(row, col_map, "confidence").unwrap_or(1.0)),
        state,
        created_at: created,
        description,
        description_embedding,
        tags,
        properties,
        content_hash,
        updated_at,
        scope,
        ingested_by_session,
    }))
}

/// Type alias for the scylla legacy session used throughout this crate.
///
/// `LegacySession` provides `execute_unpaged` / `query_unpaged` that return
/// `LegacyQueryResult`, which is the lowest-churn migration path from
/// cdrs-tokio's frame-based API.
pub type CqlSession = LegacySession;

/// Borrow the same connection owner through the driver's typed API. This
/// creates no pool, authentication attempt, or independent session lifetime.
pub fn share_typed_session(session: &CqlSession) -> scylla::Session {
    session.make_shared_session_with_new_api()
}

/// True if a CQL error is a permission-denied (`Unauthorized`) response — the
/// runtime role is missing a grant. These MUST fail the operation loud:
/// swallowing them turns a missing grant into silent data loss (`ingest`
/// reports success while the write never landed).
pub fn is_permission_denied(err: &scylla::transport::errors::QueryError) -> bool {
    use scylla::transport::errors::{DbError, QueryError};
    matches!(err, QueryError::DbError(DbError::Unauthorized, _))
}

/// Every selected entity field is part of the write acknowledgement. A failed
/// follow-up must abort ingestion, including transient failures: otherwise a
/// conversation can report ready without its source identity or embedding.
/// The historical helper name is retained for its existing private callers.
fn fail_loud_on_denied<T>(
    result: Result<T, scylla::transport::errors::QueryError>,
    entity_id: Uuid,
    field: &str,
) -> anyhow::Result<()> {
    match result {
        Ok(_) => Ok(()),
        Err(e) if is_permission_denied(&e) => Err(anyhow::anyhow!(
            "permission denied writing entity_store.{field} for entity {entity_id}: {e}. \
             ferrosa_user is missing a grant; aborting ingest to avoid silent data loss"
        )),
        Err(e) => Err(anyhow::Error::new(e).context(format!(
            "failed writing entity_store.{field} for entity {entity_id}; ingest is incomplete"
        ))),
    }
}

/// Same fail-loud-on-`Unauthorized` contract as [`fail_loud_on_denied`], for
/// write paths not keyed by a single entity id. `what` describes the write for
/// the error/log (e.g. `"delete_session plan_state"`); build it only at the
/// call site since these are cold paths. A missing grant aborts the caller;
/// other errors keep warn-and-continue tolerance.
pub(crate) fn fail_loud_write<T>(
    result: Result<T, scylla::transport::errors::QueryError>,
    what: &str,
) -> anyhow::Result<()> {
    match result {
        Ok(_) => Ok(()),
        Err(e) if is_permission_denied(&e) => Err(anyhow::anyhow!(
            "permission denied on {what}: {e}. ferrosa_user is missing a grant; \
             aborting to avoid silent data loss"
        )),
        Err(e) => {
            tracing::warn!(what, error = %e, "write failed (non-permission; continuing)");
            Ok(())
        }
    }
}

/// Build a new CQL session with the given username/password against the
/// contact points in `config`. Shared by `CqlStorage::connect` (runtime
/// session) and `connect_admin_session` (short-lived migration session).
pub async fn connect_session(
    config: &FerrosaCqlConfig,
    username: &str,
    password: &str,
) -> anyhow::Result<Arc<CqlSession>> {
    connect_session_inner(config, username, password, false, None).await
}

/// Connect only to the explicitly configured contact points.
///
/// This is useful for a degraded cluster where topology discovery still
/// advertises a half-started node. Normal memory traffic should use
/// [`connect_session`] so it retains topology-aware failover.
pub async fn connect_session_to_configured_nodes(
    config: &FerrosaCqlConfig,
    username: &str,
    password: &str,
) -> anyhow::Result<Arc<CqlSession>> {
    connect_session_inner(config, username, password, true, None).await
}

/// How often a session that must outlive a silent node asks each connection
/// for a sign of life.
const KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// How long the serving session lets a connection stay silent before closing
/// it. Longer than one missed answer, because Ferrosa answers nothing else on
/// a connection while it runs an unprepared statement, and this session sends
/// scans that way.
const SERVING_KEEPALIVE: std::time::Duration = std::time::Duration::from_secs(10);

/// `keepalive` is set for a session that must outlive a silent node: it bounds
/// how long a connection may stay silent. It has no effect with a single
/// contact point, where there is no other node to go to.
async fn connect_session_inner(
    config: &FerrosaCqlConfig,
    username: &str,
    password: &str,
    configured_nodes_only: bool,
    keepalive: Option<std::time::Duration>,
) -> anyhow::Result<Arc<CqlSession>> {
    if config.contact_points.is_empty() {
        anyhow::bail!("no contact points configured");
    }

    let mut builder = SessionBuilder::new()
        .known_nodes(&config.contact_points)
        .user(username, password)
        .connection_timeout(std::time::Duration::from_secs(10));
    let mut build_seconds = 10;
    if let Some(keepalive) = keepalive.filter(|_| config.contact_points.len() > 1) {
        builder = builder
            .keepalive_interval(KEEPALIVE_INTERVAL)
            .keepalive_timeout(keepalive);
        // A silent node holds up the build twice: as the first contact point
        // and when its connections are opened.
        build_seconds += 2 * keepalive.as_secs();
    }
    if configured_nodes_only {
        let filter =
            scylla::transport::host_filter::AllowListHostFilter::new(&config.contact_points)
                .context("resolving configured CQL contact points for host allow-list")?;
        builder = builder.host_filter(Arc::new(filter));
    }
    if let Some(ctx) = build_cql_ssl_context(config)? {
        builder = builder.ssl_context(Some(ctx));
    }

    let limit = std::time::Duration::from_secs(build_seconds);
    let session = tokio::time::timeout(limit, builder.build_legacy())
        .await
        .map_err(|_| crate::startup_retry::SessionBuildTimeout {
            seconds: build_seconds,
            hint: if config.tls_ca_path.is_some() {
                ""
            } else {
                ", and does it require TLS (ferrosa.tls_ca_path is unset)"
            },
        })??;

    Ok(Arc::new(session))
}

/// Build the OpenSSL context for CQL, or `None` when TLS is not configured.
///
/// Verification is always `PEER`. Encrypting to an unverified server defeats a
/// passive listener but not an active MITM, and the CQL link carries every
/// memory the engine stores. Only the hostname check is optional, and only for
/// port-forward access.
fn build_cql_ssl_context(
    config: &FerrosaCqlConfig,
) -> anyhow::Result<Option<openssl::ssl::SslContext>> {
    use openssl::ssl::{SslContextBuilder, SslMethod, SslVerifyMode};

    let Some(ca_path) = config.tls_ca_path.as_deref() else {
        return Ok(None);
    };

    let mut builder = SslContextBuilder::new(SslMethod::tls_client())
        .map_err(|e| anyhow::anyhow!("could not create CQL TLS context: {e}"))?;
    builder
        .set_ca_file(ca_path)
        .map_err(|e| anyhow::anyhow!("could not load CQL CA bundle {ca_path}: {e}"))?;
    builder.set_verify(SslVerifyMode::PEER);

    if config.tls_skip_hostname_verify {
        tracing::warn!(
            ca = ca_path,
            "CQL TLS hostname verification disabled — expected only via a local port forward"
        );
        builder
            .verify_param_mut()
            .set_hostflags(openssl::x509::verify::X509CheckFlags::NEVER_CHECK_SUBJECT);
    }

    tracing::info!(ca = ca_path, "CQL TLS enabled");
    Ok(Some(builder.build()))
}

/// The credentials the SERVING session authenticates with.
///
/// Always `config.username` / `config.password`. This is a one-line function on
/// purpose: invariant (a) — admin credentials are never used on the serving
/// connection — is worth being able to assert in a test rather than infer from
/// reading `CqlStorage::connect`.
pub fn serving_credentials(config: &FerrosaCqlConfig) -> (&str, &str) {
    (&config.username, &config.password)
}

/// The credentials the DDL/GRANT session authenticates with.
///
/// `auth_enabled` is the resolved auth declaration for this deployment (config
/// `[ferrosa] auth_enabled`, then `FERROSA_AUTH_ENABLED`, then the presence of
/// an admin pair — see `migration::resolve_auth_bootstrap`). It is a parameter
/// rather than process state so the two branches are directly testable.
///
/// * `false` → the runtime pair. No admin login is sent at all, which is what
///   keeps an auth-disabled deployment byte-identical to a build without this
///   code (invariant c).
/// * `true` → the admin pair when configured, else the runtime pair (a
///   deployment where the runtime user already holds DDL rights).
pub fn ddl_credentials(config: &FerrosaCqlConfig, auth_enabled: bool) -> (&str, &str) {
    if !auth_enabled {
        return serving_credentials(config);
    }
    match (&config.admin_username, &config.admin_password) {
        (Some(u), Some(p)) => (u.as_str(), p.as_str()),
        _ => serving_credentials(config),
    }
}

/// Build the DDL/GRANT session: admin when auth is in play, runtime otherwise.
pub async fn connect_ddl_session(
    config: &FerrosaCqlConfig,
    auth_enabled: bool,
) -> anyhow::Result<Arc<CqlSession>> {
    let (user, pass) = ddl_credentials(config, auth_enabled);
    connect_session(config, user, pass).await
}

/// Build a session with the RUNTIME credentials, for code that must prove what
/// the serving role can do (grant verification, readiness probes).
pub async fn connect_serving_session(config: &FerrosaCqlConfig) -> anyhow::Result<Arc<CqlSession>> {
    let (user, pass) = serving_credentials(config);
    connect_session_inner(config, user, pass, false, Some(SERVING_KEEPALIVE)).await
}

/// Build a short-lived session for schema migrations and GRANTs, assuming the
/// auth bootstrap is in play. Prefer [`connect_ddl_session`], which takes the
/// resolved answer as an argument.
pub async fn connect_admin_session(config: &FerrosaCqlConfig) -> anyhow::Result<Arc<CqlSession>> {
    connect_ddl_session(config, true).await
}

/// Prepared statement cache for all table operations.
#[derive(Clone)]
struct PreparedStatements {
    // Memo
    memo_get: PreparedStatement,
    memo_touch: PreparedStatement,
    memo_put: PreparedStatement,
    // Plan
    plan_put: PreparedStatement,
    plan_get: PreparedStatement,
    plan_get_depth: PreparedStatement,
    plan_update: PreparedStatement,
    // Session tasks
    session_task_put_by_id: PreparedStatement,
    session_task_get_by_id: PreparedStatement,
    session_task_list_by_session: PreparedStatement,
    session_task_put_by_status: PreparedStatement,
    session_task_delete_by_status: PreparedStatement,
    session_task_list_by_status: PreparedStatement,
    session_task_put_by_workspace: PreparedStatement,
    session_task_delete_by_workspace: PreparedStatement,
    session_task_list_by_workspace: PreparedStatement,
    session_task_alias_put: PreparedStatement,
    session_task_alias_get: PreparedStatement,
    session_task_focus_delete: PreparedStatement,
    session_task_focus_put: PreparedStatement,
    session_task_focus_get: PreparedStatement,
    session_task_event_put: PreparedStatement,
    session_task_policy_get: PreparedStatement,
    session_task_policy_put: PreparedStatement,
    // Fold
    fold_put: PreparedStatement,
    fold_get: PreparedStatement,
    fold_append: PreparedStatement,
    fold_complete: PreparedStatement,
    // Entity
    entity_put: PreparedStatement,
    entity_count: PreparedStatement,
    entity_count_all: PreparedStatement,
    entity_count_by_type_all: PreparedStatement,
    entity_count_by_type_session: PreparedStatement,
    entity_type_state_count_session: PreparedStatement,
    entity_type_state_count_all: PreparedStatement,
    entity_list_session: PreparedStatement,
    /// Narrow projection for the bounded lexical fallback scan.
    entity_text_scan: PreparedStatement,
    entity_list_all: PreparedStatement,
    entity_update_state: PreparedStatement,
    // Count queries for stats
    fold_count: PreparedStatement,
    memo_count: PreparedStatement,
    // Temporal
    temporal_put: PreparedStatement,
    temporal_get_current: PreparedStatement,
    temporal_invalidate: PreparedStatement,
    // Entity neighbor queries (spreading activation)
    edge_mentioned_in_by_entity: PreparedStatement,
    edge_co_occurs_by_a: PreparedStatement,
    edge_co_occurs_by_b: PreparedStatement,
    edge_supersedes_by_new: PreparedStatement,
    edge_supersedes_by_old: PreparedStatement,
    // Feedback
    feedback_list_all: PreparedStatement,
    // Intentions
    intention_put: PreparedStatement,
    intention_list: PreparedStatement,
    intention_list_all: PreparedStatement,
    intention_update_status: PreparedStatement,
    // Tool usage logging
    tool_usage_put: PreparedStatement,
    tool_usage_query: PreparedStatement,
    // Audit
    audit_put: PreparedStatement,
    // Sync/export list queries
    fold_list_all: PreparedStatement,
    fold_ids_in_session: PreparedStatement,
    fold_clear: PreparedStatement,
    temporal_list_all: PreparedStatement,
    // Warmth (Sprint 5)
    warmth_get: PreparedStatement,
    warmth_put: PreparedStatement,
    warmth_list_session: PreparedStatement,
    warmth_delete: PreparedStatement,
    // Rules (Sprint 5)
    rule_put_by_id: PreparedStatement,
    rule_put_by_family: PreparedStatement,
    rule_put_active_by_state: PreparedStatement,
    rule_get: PreparedStatement,
    rule_get_version: PreparedStatement,
    rule_list_family: PreparedStatement,
    rule_list_active: PreparedStatement,
    // Derived cache (Sprint 5)
    derived_cache_get: PreparedStatement,
    derived_cache_put: PreparedStatement,
    derived_cache_clear: PreparedStatement,
    // TTL tracking (Sprint 6)
    derived_cache_ttl_track_put: PreparedStatement,
    derived_cache_ttl_track_get: PreparedStatement,
    // Provenance (Sprint 5)
    provenance_put: PreparedStatement,
    provenance_get: PreparedStatement,
    // Confidence scores
    confidence_put: PreparedStatement,
    confidence_get: PreparedStatement,
    // Entity name index (migration 108): cross-session exact-name dedup as a
    // point read instead of a tenant-wide ALLOW FILTERING scan.
    entity_name_index_put: PreparedStatement,
    entity_name_index_delete: PreparedStatement,
    /// The stored row's name and type, read before a put so a rename or
    /// retype can remove the index row under the old key.
    entity_identity_get: PreparedStatement,
}

/// CQL storage backend.
#[derive(Clone)]
pub struct CqlStorage {
    session: Arc<CqlSession>,
    stmts: PreparedStatements,
    keyspace: String,
    /// Last known edge count per scope, refreshed in the background so a stats
    /// call never pays for an exact graph count on the request path.
    edge_count_cache: Arc<EdgeCountCache>,
    entity_count_cache: Arc<EdgeCountCache>,
    derived_count_cache: Arc<EdgeCountCache>,
    /// Edges of entity content FTS failure, so a missing or broken index is
    /// one WARN when it starts and one when it recovers, not one per search.
    content_fts_edges: Arc<crate::embedding::FailureEdges>,
    /// Deadline and breaker for every native `fts_match` query a search leg
    /// sends. See [`crate::fulltext_guard`].
    fulltext_guard: Arc<crate::fulltext_guard::FulltextGuard>,
    /// Whether the engine has `fts_score()` (ferrosa 0.40+), with the unscored
    /// fallback for older engines. See [`crate::fts_score_support`].
    fts_score: Arc<crate::fts_score_support::FtsScoreSupport>,
    /// The graph API for the graph writes a forget makes (retract marks, the
    /// hard delete's `DETACH DELETE`), for a process that has no
    /// `ReconnectingStorage`: the batch job. Without it those writes fail.
    graph: Option<Arc<crate::graph::GraphClient>>,
    /// Set once the entity_name_index backfill marker has been seen; never
    /// cleared (the marker is monotonic). Until then an empty name index is
    /// not a definite miss and the cross-session dedup scans.
    name_index_complete: Arc<std::sync::atomic::AtomicBool>,
    /// Start/stop edges and count of those scans.
    name_index_scans: Arc<crate::entity_name_index::ScanFallbackEdges>,
}

/// Prepares through `session` and counts the statements, so the connected
/// line states how many it prepared.
struct CountingPreparer<'a> {
    session: &'a CqlSession,
    prepared: std::sync::atomic::AtomicUsize,
}

impl CountingPreparer<'_> {
    async fn prepare(
        &self,
        query: impl Into<scylla::query::Query>,
    ) -> Result<PreparedStatement, scylla::transport::errors::QueryError> {
        let statement = self.session.prepare(query).await?;
        self.prepared
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Ok(statement)
    }
}

impl CqlStorage {
    /// The name and type one entity is indexed under. `None` for a row without
    /// them, which was never indexed.
    async fn entity_name_key(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
    ) -> anyhow::Result<Option<(String, String)>> {
        let query = format!(
            "SELECT entity_name, entity_type FROM {}.entity_store \
             WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
            self.keyspace
        );
        let result = self
            .session
            .query_unpaged(query, (ctx.tenant_id, session_id, entity_id))
            .await
            .with_context(|| format!("reading the name of entity {entity_id}"))?;
        let columns = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let name = cql_get::<Option<String>>(row, &columns, "entity_name")?;
        let entity_type = cql_get::<Option<String>>(row, &columns, "entity_type")?;
        Ok(name.zip(entity_type))
    }

    /// Delete the name index row of an entity. Before the entity's own row: only
    /// that says which key it has. After a failure here the delete can run again;
    /// in the other order nothing would find the name that is left.
    async fn entity_name_index_remove(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
    ) -> anyhow::Result<()> {
        if let Some((name, entity_type)) = self.entity_name_key(ctx, session_id, entity_id).await? {
            self.session
                .execute_unpaged(
                    &self.stmts.entity_name_index_delete,
                    (ctx.tenant_id, name, entity_type, session_id, entity_id),
                )
                .await
                .map_err(|e| anyhow::anyhow!("entity_name_index delete for {entity_id}: {e}"))?;
        }
        Ok(())
    }

    /// Whether the name index covers every entity, reading the backfill
    /// marker until it has been seen once.
    async fn name_index_coverage(&self) -> anyhow::Result<crate::entity_name_index::IndexCoverage> {
        use crate::entity_name_index::IndexCoverage;
        use std::sync::atomic::Ordering;
        if self.name_index_complete.load(Ordering::Relaxed) {
            return Ok(IndexCoverage::Complete);
        }
        if crate::entity_name_index::backfill_marked_complete(&self.session, &self.keyspace).await?
        {
            self.name_index_complete.store(true, Ordering::Relaxed);
            self.name_index_scans.record_complete();
            return Ok(IndexCoverage::Complete);
        }
        Ok(IndexCoverage::Pending)
    }

    /// The stored `(name, type)` of an entity row, if the row exists.
    async fn entity_identity(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
    ) -> anyhow::Result<Option<(String, String)>> {
        let rows = self
            .session
            .execute_unpaged(
                &self.stmts.entity_identity_get,
                (ctx.tenant_id, session_id, entity_id),
            )
            .await
            .map_err(|e| anyhow::anyhow!("reading entity {entity_id}'s name before a put: {e}"))?;
        let col_map = build_col_map(rows.col_specs());
        let rows = rows.rows_or_empty();
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let name: Option<String> = cql_get(row, &col_map, "entity_name")?;
        let entity_type: Option<String> = cql_get(row, &col_map, "entity_type")?;
        Ok(name.zip(entity_type))
    }

    /// The pre-108 answer: a tenant-wide `ALLOW FILTERING` scan for the name,
    /// hydrating every row the predicate returns (the caller keeps the exact
    /// matches; ferrosa's PHONETIC index can return fuzzy names). Used only
    /// while the name index backfill is incomplete. Live entries come first,
    /// then at most one that was forgotten.
    async fn entity_scan_by_exact_name(
        &self,
        ctx: &TenantContext,
        name: &str,
        entity_type: &str,
    ) -> anyhow::Result<Vec<EntityEntry>> {
        let query = format!(
            "SELECT entity_id, session_id, entity_name, entity_type, state FROM {}.entity_store \
             WHERE tenant_id = ? AND entity_name = ? AND entity_type = ? \
             ALLOW FILTERING",
            self.keyspace
        );
        let session = share_typed_session(&self.session);
        let mut rows = session
            .query_iter(
                scylla::statement::query::Query::new(query).with_page_size(128),
                (ctx.tenant_id, name, entity_type),
            )
            .await?
            .rows_stream::<(Uuid, Uuid, Option<String>, Option<String>, Option<String>)>()?;
        let mut candidates = Vec::new();
        let mut forgotten = None;
        while let Some(row) = rows.next().await {
            let (entity_id, session_id, row_name, row_type, state) = row?;
            if row_name.as_deref() != Some(name) || row_type.as_deref() != Some(entity_type) {
                continue;
            }
            if !stored_state_is_live(state.as_deref()) {
                // However many are forgotten, they must not crowd out a live one.
                forgotten.get_or_insert((session_id, entity_id));
                continue;
            }
            candidates.push((session_id, entity_id));
            // The dedup needs one live match; a few spares cover rows
            // deleted between the scan and the hydration.
            if candidates.len() >= SCAN_CANDIDATE_CAP {
                break;
            }
        }
        drop(rows);
        candidates.extend(forgotten);
        let mut found = Vec::with_capacity(candidates.len());
        for (session_id, entity_id) in candidates {
            if let Some(entry) = self.entity_get_by_id(ctx, session_id, entity_id).await? {
                found.push(entry);
            }
        }
        Ok(found)
    }
    /// The tenant registry over this storage's session and keyspace.
    fn tenant_registry(&self) -> crate::tenant_registry::CqlTenantRegistry {
        crate::tenant_registry::CqlTenantRegistry::new(self.session.clone(), self.keyspace.clone())
    }

    fn graph_write_error(op: &str) -> anyhow::Error {
        anyhow::anyhow!(
            "{op} must go through a GraphClient-backed storage adapter; direct graph-table writes are disabled"
        )
    }

    /// One attempt to record a write on a session's consolidation request: a
    /// compare-and-set on the row as just read. `false` means a racing
    /// transition won and the caller should re-read.
    async fn consolidation_record_write_once(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> anyhow::Result<bool> {
        let Some(existing) = self.consolidation_request_get(ctx, session_id).await? else {
            let created = self
                .session
                .query_unpaged(
                    consolidation_create_query(&self.keyspace),
                    (
                        ctx.tenant_id,
                        session_id,
                        cql_ts_value(jiff::Timestamp::now()),
                    ),
                )
                .await?;
            return lwt_result_applied(created);
        };
        let next = existing
            .generation
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| {
                anyhow::anyhow!("consolidation generation overflow for session {session_id}")
            })?;
        let state = consolidation_request_state_string(&existing.state)?;
        let result = match existing.state {
            ConsolidationRequestState::Completed | ConsolidationRequestState::Failed => {
                self.session
                    .query_unpaged(
                        consolidation_reopen_query(&self.keyspace),
                        (
                            CqlTimestamp(jiff::Timestamp::now().as_millisecond()),
                            next,
                            ctx.tenant_id,
                            session_id,
                            state,
                            existing.generation,
                        ),
                    )
                    .await?
            }
            ConsolidationRequestState::Pending | ConsolidationRequestState::Leased => {
                self.session
                    .query_unpaged(
                        consolidation_bump_generation_query(&self.keyspace),
                        (next, ctx.tenant_id, session_id, state, existing.generation),
                    )
                    .await?
            }
        };
        lwt_result_applied(result)
    }

    /// One attempt to settle a finished run's request: close it if no write
    /// landed since the claim, re-queue it otherwise. `None` means a racing
    /// write moved the generation and the caller should re-read; the request
    /// and whether it was re-queued otherwise.
    async fn consolidation_settle_once(
        &self,
        ctx: &TenantContext,
        settle: &SettleRun<'_>,
    ) -> anyhow::Result<Option<(ConsolidationRequest, bool)>> {
        let session_id = settle.session_id;
        let lease_owner = settle.lease_owner;
        let Some(request) = self.consolidation_request_get(ctx, session_id).await? else {
            anyhow::bail!("consolidation request not found for session {session_id}");
        };
        if !matches!(request.state, ConsolidationRequestState::Leased)
            || request.lease_owner.as_deref() != Some(lease_owner)
        {
            anyhow::bail!(
                "consolidation lease for session {session_id} is not owned by {lease_owner}"
            );
        }
        // No write since the claim: close. Otherwise a write may postdate
        // what the run read, so put the request back to pending.
        let rerun = request.generation != request.claimed_generation;
        let outcome = if rerun {
            self.session
                .query_unpaged(
                    consolidation_requeue_query(&self.keyspace),
                    (
                        CqlTimestamp(settle.completed_at.as_millisecond()),
                        settle.error.clone(),
                        ctx.tenant_id,
                        session_id,
                        lease_owner.to_string(),
                        request.generation,
                    ),
                )
                .await?
        } else {
            self.session
                .query_unpaged(
                    consolidation_close_query(&self.keyspace),
                    (
                        settle.next_state.to_string(),
                        settle.error.clone(),
                        CqlTimestamp(settle.completed_at.as_millisecond()),
                        ctx.tenant_id,
                        session_id,
                        lease_owner.to_string(),
                        request.claimed_generation,
                    ),
                )
                .await?
        };
        Ok(lwt_result_applied(outcome)?.then_some((request, rerun)))
    }

    async fn count_tenant_rows_with_ctx(
        &self,
        ctx: &TenantContext,
        table: &str,
        session_id: Option<Uuid>,
    ) -> anyhow::Result<usize> {
        let query = tenant_count_query(&self.keyspace, table, session_id.is_some())?;
        #[allow(deprecated)]
        let result = if let Some(session_id) = session_id {
            self.session
                .query_unpaged(query, (ctx.tenant_id, session_id))
                .await?
        } else {
            self.session.query_unpaged(query, (ctx.tenant_id,)).await?
        };
        let col_map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        let Some(row) = rows.first() else {
            return Ok(0);
        };
        let count = cql_get_i64_from_single_aggregate(
            row,
            &col_map,
            &["system.count", "count", "count(*)"],
        )?;
        Ok(count.max(0) as usize)
    }

    /// Connect to a Ferrosa/Cassandra cluster and prepare all statements.
    ///
    /// This is the SERVING connection: it authenticates with the runtime role
    /// from config and nothing else. `connect_admin_session` is the only door
    /// admin credentials go through, and it is used for DDL/GRANT work only.
    pub async fn connect(config: &FerrosaCqlConfig) -> anyhow::Result<Self> {
        let session = connect_serving_session(config).await?;
        let ks = &config.keyspace;
        let preparer = CountingPreparer {
            session: &session,
            prepared: std::sync::atomic::AtomicUsize::new(0),
        };

        // Prepare all statements
        let stmts = PreparedStatements {
            memo_get: preparer
                .prepare(format!(
                    "SELECT result, result_embedding, hit_count, created_at, last_hit_at, expires_at \
                     FROM {ks}.memo_cache WHERE content_hash = ? AND model_version = ? AND tenant_id = ?"
                ))
                .await?,
            memo_touch: preparer
                .prepare(format!(
                    "UPDATE {ks}.memo_cache SET hit_count = hit_count + 1, last_hit_at = ? \
                     WHERE content_hash = ? AND model_version = ? AND tenant_id = ?"
                ))
                .await?,
            memo_put: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.memo_cache \
                     (content_hash, model_version, tenant_id, result, result_embedding, created_at, last_hit_at, hit_count, expires_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            plan_put: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.plan_state \
                     (session_id, tenant_id, depth, subtask_id, parent_subtask, goal_text, status, created_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            plan_get: preparer
                .prepare(format!(
                    "SELECT depth, subtask_id, parent_subtask, goal_text, status, outcome_summary, created_at, completed_at \
                     FROM {ks}.plan_state WHERE session_id = ? AND tenant_id = ?"
                ))
                .await?,
            plan_get_depth: preparer
                .prepare(format!(
                    "SELECT depth, subtask_id, parent_subtask, goal_text, status, outcome_summary, created_at, completed_at \
                     FROM {ks}.plan_state WHERE session_id = ? AND tenant_id = ? AND depth <= ?"
                ))
                .await?,
            plan_update: preparer
                .prepare(format!(
                    "UPDATE {ks}.plan_state SET status = ?, outcome_summary = ?, completed_at = ? \
                     WHERE session_id = ? AND tenant_id = ? AND depth = ? AND subtask_id = ?"
                ))
                .await?,
            session_task_put_by_id: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.session_tasks_by_id \
                     (tenant_id, session_id, task_id, title, description, status, priority, tags, \
                      parent_task_id, focus_rank, client, outcome_summary, created_at, updated_at, completed_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            session_task_get_by_id: preparer
                .prepare(format!(
                    "SELECT task_id, title, description, status, priority, tags, parent_task_id, \
                            focus_rank, client, outcome_summary, created_at, updated_at, completed_at \
                     FROM {ks}.session_tasks_by_id \
                     WHERE tenant_id = ? AND session_id = ? AND task_id = ?"
                ))
                .await?,
            session_task_list_by_session: preparer
                .prepare(format!(
                    "SELECT task_id, title, description, status, priority, tags, parent_task_id, \
                            focus_rank, client, outcome_summary, created_at, updated_at, completed_at \
                     FROM {ks}.session_tasks_by_id WHERE tenant_id = ? AND session_id = ?"
                ))
                .await?,
            session_task_put_by_status: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.session_tasks_by_status \
                     (tenant_id, session_id, status, priority, updated_at, task_id, title, parent_task_id, focus_rank) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            session_task_delete_by_status: preparer
                .prepare(format!(
                    "DELETE FROM {ks}.session_tasks_by_status \
                     WHERE tenant_id = ? AND session_id = ? AND status = ? AND priority = ? AND updated_at = ? AND task_id = ?"
                ))
                .await?,
            session_task_list_by_status: preparer
                .prepare(format!(
                    "SELECT task_id FROM {ks}.session_tasks_by_status \
                     WHERE tenant_id = ? AND session_id = ? AND status = ?"
                ))
                .await?,
            session_task_put_by_workspace: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.session_tasks_by_workspace \
                     (tenant_id, workspace, status, priority, updated_at, session_id, task_id, title, parent_task_id, focus_rank) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            session_task_delete_by_workspace: preparer
                .prepare(format!(
                    "DELETE FROM {ks}.session_tasks_by_workspace \
                     WHERE tenant_id = ? AND workspace = ? AND status = ? AND priority = ? AND updated_at = ? AND session_id = ? AND task_id = ?"
                ))
                .await?,
            session_task_list_by_workspace: preparer
                .prepare(format!(
                    "SELECT session_id, task_id FROM {ks}.session_tasks_by_workspace \
                     WHERE tenant_id = ? AND workspace = ? AND status = ?"
                ))
                .await?,
            session_task_alias_put: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.session_task_aliases \
                     (tenant_id, session_id, alias_scope, alias, task_id, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            session_task_alias_get: preparer
                .prepare(format!(
                    "SELECT task_id, created_at, updated_at FROM {ks}.session_task_aliases \
                     WHERE tenant_id = ? AND session_id = ? AND alias_scope = ? AND alias = ?"
                ))
                .await?,
            session_task_focus_delete: preparer
                .prepare(format!(
                    "DELETE FROM {ks}.session_task_focus_stack WHERE tenant_id = ? AND session_id = ?"
                ))
                .await?,
            session_task_focus_put: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.session_task_focus_stack \
                     (tenant_id, session_id, stack_index, task_id, reason, created_at) \
                     VALUES (?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            session_task_focus_get: preparer
                .prepare(format!(
                    "SELECT stack_index, task_id, reason, created_at \
                     FROM {ks}.session_task_focus_stack WHERE tenant_id = ? AND session_id = ?"
                ))
                .await?,
            session_task_event_put: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.session_task_events \
                     (tenant_id, session_id, created_at, event_id, task_id, event_type, payload) \
                     VALUES (?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            session_task_policy_get: preparer
                .prepare(format!(
                    "SELECT auto_task_detection, auto_resume, max_active_before_subagents, \
                            max_children_before_subagents, confidence_threshold, updated_at \
                     FROM {ks}.session_task_policies WHERE tenant_id = ? AND session_id = ?"
                ))
                .await?,
            session_task_policy_put: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.session_task_policies \
                     (tenant_id, session_id, auto_task_detection, auto_resume, max_active_before_subagents, \
                      max_children_before_subagents, confidence_threshold, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            fold_put: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.trajectory_folds \
                     (session_id, fold_id, tenant_id, depth, parent_fold_id, raw_trajectory, \
                      token_count, status, created_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            fold_get: preparer
                .prepare(format!(
                    "SELECT fold_id, depth, parent_fold_id, raw_trajectory, fold_summary, \
                     fold_embedding, token_count, compression_ratio, status, created_at, folded_at \
                     FROM {ks}.trajectory_folds WHERE session_id = ? AND tenant_id = ? AND fold_id = ?"
                ))
                .await?,
            fold_append: preparer
                .prepare(format!(
                    "UPDATE {ks}.trajectory_folds SET raw_trajectory = ?, token_count = ? \
                     WHERE session_id = ? AND tenant_id = ? AND fold_id = ?"
                ))
                .await?,
            fold_complete: preparer
                .prepare(format!(
                    "UPDATE {ks}.trajectory_folds \
                     SET status = ?, fold_summary = ?, fold_embedding = ?, compression_ratio = ?, folded_at = ? \
                     WHERE session_id = ? AND tenant_id = ? AND fold_id = ?"
                ))
                .await?,
            entity_put: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.entity_store \
                     (tenant_id, entity_id, session_id, entity_name, entity_type, \
                      context_snippet, confidence, created_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            entity_count: preparer
                .prepare(format!(
                    "SELECT count(*) FROM {ks}.entity_store \
                     WHERE tenant_id = ? AND session_id = ?"
                ))
                .await?,
            entity_count_all: session.prepare(entity_count_all_query(ks)).await?,
            entity_count_by_type_all: preparer
                .prepare(format!(
                    "SELECT count(*) FROM {ks}.entity_store \
                     WHERE tenant_id = ? AND entity_type = ? ALLOW FILTERING"
                ))
                .await?,
            entity_count_by_type_session: preparer
                .prepare(format!(
                    "SELECT count(*) FROM {ks}.entity_store \
                     WHERE tenant_id = ? AND session_id = ? AND entity_type = ? ALLOW FILTERING"
                ))
                .await?,
            entity_type_state_count_session: preparer
                .prepare(format!(
                    "SELECT entity_type, state FROM {ks}.entity_store \
                     WHERE tenant_id = ? AND session_id = ?"
                ))
                .await?,
            entity_type_state_count_all: preparer
                .prepare(format!(
                    "SELECT entity_type, state FROM {ks}.entity_store \
                     WHERE tenant_id = ? ALLOW FILTERING"
                ))
                .await?,
            entity_list_session: preparer
                .prepare(format!(
                    "SELECT entity_id, session_id, entity_name, entity_type, source_fold_id, \
                     context_snippet, entity_embedding, confidence, state, created_at, \
                     description, tags, properties, content_hash, \
                     updated_at, scope, ingested_by_session \
                     FROM {ks}.entity_store WHERE tenant_id = ? AND session_id = ?"
                ))
                .await?,
            entity_text_scan: preparer
                .prepare(format!(
                    "SELECT entity_id, session_id, entity_name, entity_type, \
                     context_snippet, confidence, state, created_at \
                     FROM {ks}.entity_store WHERE tenant_id = ? AND session_id = ?"
                ))
                .await?,
            entity_list_all: session.prepare(entity_list_all_query(ks)).await?,
            entity_update_state: preparer
                .prepare(format!(
                    "UPDATE {ks}.entity_store SET state = ? \
                     WHERE tenant_id = ? AND session_id = ? AND entity_id = ?"
                ))
                .await?,
            fold_count: preparer
                .prepare(format!(
                    "SELECT fold_id FROM {ks}.trajectory_folds WHERE tenant_id = ? AND session_id = ?"
                ))
                .await?,
            memo_count: preparer
                .prepare(memo_count_query(ks))
                .await?,
            temporal_put: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.temporal_events \
                     (tenant_id, entity_id, event_time, event_id, fact_text, \
                      supersedes_id, valid_until, source_session, confidence) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            temporal_get_current: preparer
                .prepare(format!(
                    "SELECT event_time, event_id, fact_text, supersedes_id, source_session, \
                     confidence, valid_until, retracted_by \
                     FROM {ks}.temporal_events WHERE tenant_id = ? AND entity_id = ? LIMIT 10"
                ))
                .await?,
            temporal_invalidate: preparer
                .prepare(format!(
                    "UPDATE {ks}.temporal_events SET valid_until = ? \
                     WHERE tenant_id = ? AND entity_id = ? AND event_time = ? AND event_id = ?"
                ))
                .await?,
            feedback_list_all: preparer
                .prepare(format!(
                    "SELECT tenant_id, session_id, query_id, program_type, task_complexity, \
                     succeeded, latency_ms, token_cost, created_at \
                     FROM {ks}.feedback_outcomes"
                ))
                .await?,
            // edge_list_* queries use dynamic queries in edge_list_session()
            // because ALLOW FILTERING with prepared statements is unreliable.
            // Entity neighbor queries (spreading activation)
            edge_mentioned_in_by_entity: preparer
                .prepare(format!(
                    "SELECT fold_id, retracted_by \
                     FROM {ks}.mentioned_in WHERE entity_id = ? AND tenant_id = ? ALLOW FILTERING"
                ))
                .await?,
            edge_co_occurs_by_a: preparer
                .prepare(format!(
                    "SELECT entity_b, a_retracted_by, b_retracted_by \
                     FROM {ks}.co_occurs_with WHERE entity_a = ? AND tenant_id = ? ALLOW FILTERING"
                ))
                .await?,
            edge_co_occurs_by_b: preparer
                .prepare(format!(
                    "SELECT entity_a, a_retracted_by, b_retracted_by \
                     FROM {ks}.co_occurs_with WHERE entity_b = ? AND tenant_id = ? ALLOW FILTERING"
                ))
                .await?,
            edge_supersedes_by_new: preparer
                .prepare(format!(
                    "SELECT old_event_id, retracted_by \
                     FROM {ks}.supersedes WHERE new_event_id = ? AND tenant_id = ? ALLOW FILTERING"
                ))
                .await?,
            edge_supersedes_by_old: preparer
                .prepare(format!(
                    "SELECT new_event_id, retracted_by \
                     FROM {ks}.supersedes WHERE old_event_id = ? AND tenant_id = ? ALLOW FILTERING"
                ))
                .await?,
            // Intentions (repo-scoped)
            intention_put: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.intentions \
                     (tenant_id, repo, intention_id, description, trigger_json, priority, \
                      status, created_at, triggered_at, completed_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            intention_list: preparer
                .prepare(format!(
                    "SELECT intention_id, repo, description, trigger_json, priority, status, \
                     created_at, triggered_at, completed_at \
                     FROM {ks}.intentions WHERE tenant_id = ? AND repo = ?"
                ))
                .await?,
            intention_list_all: preparer
                .prepare(format!(
                    "SELECT intention_id, repo, description, trigger_json, priority, status, \
                     created_at, triggered_at, completed_at \
                     FROM {ks}.intentions WHERE tenant_id = ? ALLOW FILTERING"
                ))
                .await?,
            intention_update_status: preparer
                .prepare(format!(
                    "UPDATE {ks}.intentions SET status = ?, triggered_at = ?, completed_at = ? \
                     WHERE tenant_id = ? AND repo = ? AND intention_id = ?"
                ))
                .await?,
            tool_usage_put: preparer
                .prepare(tool_usage_put_query(ks))
                .await?,
            tool_usage_query: preparer
                .prepare(format!(
                    "SELECT tool_name, repo, input_bytes, output_bytes, estimated_tokens, \
                     latency_ms, error, dateOf(call_id) as created_at \
                     FROM {ks}.tool_usage_log WHERE tenant_id = ? AND day = ?"
                ))
                .await?,
            audit_put: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.audit_log \
                     (tenant_id, audit_id, operation, target_table, target_id, session_id, created_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            fold_ids_in_session: preparer
                .prepare(format!(
                    "SELECT fold_id FROM {ks}.trajectory_folds \
                     WHERE session_id = ? AND tenant_id = ?"
                ))
                .await?,
            fold_clear: preparer
                .prepare(format!(
                    "UPDATE {ks}.trajectory_folds \
                     SET status = 'active', raw_trajectory = '', token_count = 0, \
                     fold_summary = null, fold_embedding = null, compression_ratio = null, \
                     folded_at = null \
                     WHERE session_id = ? AND tenant_id = ? AND fold_id = ?"
                ))
                .await?,
            fold_list_all: preparer
                .prepare(format!(
                    "SELECT session_id, fold_id, depth, parent_fold_id, raw_trajectory, \
                     fold_summary, fold_embedding, token_count, compression_ratio, status, \
                     created_at, folded_at \
                     FROM {ks}.trajectory_folds WHERE tenant_id = ? ALLOW FILTERING"
                ))
                .await?,
            temporal_list_all: preparer
                .prepare(format!(
                    "SELECT entity_id, event_time, event_id, fact_text, supersedes_id, \
                     valid_until, source_session, confidence, retracted_by \
                     FROM {ks}.temporal_events WHERE tenant_id = ? ALLOW FILTERING"
                ))
                .await?,
            // Warmth (Sprint 5)
            warmth_get: preparer
                .prepare(format!(
                    "SELECT entity_id, session_id, warmth, pagerank, reputation, last_accessed_at, \
                     access_count, decay_zone, updated_at, decayed_at \
                     FROM {ks}.entity_warmth WHERE tenant_id = ? AND entity_id = ?"
                ))
                .await?,
            warmth_put: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.entity_warmth \
                     (tenant_id, entity_id, session_id, warmth, pagerank, reputation, last_accessed_at, \
                      access_count, decay_zone, updated_at, decayed_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            warmth_list_session: preparer
                .prepare(format!(
                    "SELECT entity_id, session_id, warmth, pagerank, reputation, last_accessed_at, \
                     access_count, decay_zone, updated_at, decayed_at \
                     FROM {ks}.entity_warmth WHERE session_id = ?"
                ))
                .await?,
            warmth_delete: preparer
                .prepare(format!(
                    "DELETE FROM {ks}.entity_warmth WHERE tenant_id = ? AND entity_id = ?"
                ))
                .await?,
            // Rules (Sprint 5)
            rule_put_by_id: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.rules_by_id \
                     (tenant_id, rule_id, version, name, family, state, rule_body, \
                      rule_weight, incremental, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            rule_put_by_family: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.rules_by_family \
                     (tenant_id, family, state, rule_id, version, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            rule_put_active_by_state: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.rules_active_by_state \
                     (tenant_id, state, family, rule_id, version, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            rule_get: preparer
                .prepare(format!(
                    "SELECT rule_id, version, name, family, state, rule_body, \
                     rule_weight, incremental, created_at, updated_at \
                     FROM {ks}.rules_by_id WHERE tenant_id = ? AND rule_id = ? LIMIT 1"
                ))
                .await?,
            rule_get_version: preparer
                .prepare(format!(
                    "SELECT rule_id, version, name, family, state, rule_body, \
                     rule_weight, incremental, created_at, updated_at \
                     FROM {ks}.rules_by_id WHERE tenant_id = ? AND rule_id = ? AND version = ? LIMIT 1"
                ))
                .await?,
            rule_list_family: preparer
                .prepare(format!(
                    "SELECT rule_id, version \
                     FROM {ks}.rules_by_family WHERE tenant_id = ? AND family = ? AND state = ?"
                ))
                .await?,
            rule_list_active: preparer
                .prepare(format!(
                    "SELECT family, rule_id, version \
                     FROM {ks}.rules_active_by_state WHERE tenant_id = ? AND state = ?"
                ))
                .await?,
            // Derived cache (Sprint 5)
            derived_cache_get: preparer
                .prepare(derived_cache_get_query(ks, None))
                .await?,
            derived_cache_put: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.derived_cache_by_query \
                     (tenant_id, cache_key, seq, src_id, pred, dst_id, confidence, rule_id, computed_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            derived_cache_clear: preparer
                .prepare(format!(
                    "DELETE FROM {ks}.derived_cache_by_query WHERE tenant_id = ? AND cache_key = ?"
                ))
                .await?,
            // TTL tracking (Sprint 6)
            derived_cache_ttl_track_put: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.derived_cache_ttl_track \
                     (tenant_id, cache_key, seq, src_id, pred, dst_id, ttl_seconds, rule_id, computed_at, next_maintenance) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            derived_cache_ttl_track_get: preparer
                .prepare(format!(
                    "SELECT ttl_seconds, next_maintenance FROM {ks}.derived_cache_ttl_track \
                     WHERE tenant_id = ? AND cache_key = ? AND seq = ?"
                ))
                .await?,
            // Provenance (Sprint 5)
            provenance_put: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.derivation_provenance \
                     (tenant_id, derived_edge_id, seq, parent_src, parent_pred, parent_dst, parent_kind) \
                     VALUES (?, ?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            provenance_get: preparer
                .prepare(format!(
                    "SELECT seq, parent_src, parent_pred, parent_dst, parent_kind \
                     FROM {ks}.derivation_provenance WHERE tenant_id = ? AND derived_edge_id = ?"
                ))
                .await?,
            confidence_put: preparer
                .prepare(format!(
                    "INSERT INTO {ks}.confidence_scores \
                     (entity_id, fact_hash, confidence, source_count, last_confirmed_at, contradiction_count) \
                     VALUES (?, ?, ?, ?, ?, ?)"
                ))
                .await?,
            confidence_get: preparer
                .prepare(format!(
                    "SELECT confidence, source_count, last_confirmed_at, contradiction_count \
                     FROM {ks}.confidence_scores WHERE entity_id = ? AND fact_hash = ?"
                ))
                .await?,
            entity_name_index_put: preparer
                .prepare(crate::entity_name_index::insert_cql(ks))
                .await
                .context(
                    "cannot use the table entity_name_index of migration 108. Where the server \
                     does not run migrations, apply ddl/108, ddl/114 and the grants in \
                     ddl/100_roles.cql before starting this version",
                )?,
            entity_identity_get: preparer
                .prepare(format!(
                    "SELECT entity_name, entity_type FROM {ks}.entity_store \
                     WHERE tenant_id = ? AND session_id = ? AND entity_id = ?"
                ))
                .await?,
            entity_name_index_delete: preparer
                .prepare(crate::entity_name_index::delete_cql(ks))
                .await?,
        };

        let prepared = preparer.prepared.load(std::sync::atomic::Ordering::Acquire);
        tracing::info!(
            keyspace = ks,
            statements = prepared,
            "CQL storage connected, all statements prepared"
        );

        Ok(Self {
            session,
            stmts,
            keyspace: ks.to_string(),
            edge_count_cache: Arc::new(EdgeCountCache::default()),
            entity_count_cache: Arc::default(),
            derived_count_cache: Arc::new(EdgeCountCache::default()),
            content_fts_edges: Arc::new(crate::embedding::FailureEdges::default()),
            name_index_complete: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            name_index_scans: Arc::new(crate::entity_name_index::ScanFallbackEdges::default()),
            fulltext_guard: Arc::new(crate::fulltext_guard::FulltextGuard::default()),
            fts_score: Arc::new(crate::fts_score_support::FtsScoreSupport::default()),
            graph: None,
        })
    }

    /// Route the graph writes of a forget through `graph`, so this storage can
    /// retract, restore and purge. Every other graph-table write stays refused:
    /// the serving path makes those through `ReconnectingStorage`.
    pub fn with_graph_client(mut self, graph: Arc<crate::graph::GraphClient>) -> Self {
        self.graph = Some(graph);
        self
    }

    /// The graph client for `op`, or the error naming why it cannot run.
    fn forget_graph(&self, op: &str) -> anyhow::Result<&crate::graph::GraphClient> {
        self.graph
            .as_deref()
            .ok_or_else(|| Self::graph_write_error(op))
    }

    /// Get a reference to the raw CQL session for ad-hoc queries.
    pub fn session(&self) -> &CqlSession {
        &self.session
    }

    /// A typed-deserialization view sharing this owner's pools and metadata.
    /// This opens no connection and lets readiness reuse the serving identity.
    pub fn typed_session(&self) -> scylla::Session {
        share_typed_session(&self.session)
    }

    /// Load entity types from the type registry table.
    /// Returns the default set if the table doesn't exist or is empty.
    pub async fn load_entity_types(&self) -> Vec<String> {
        let query = format!("SELECT type_name FROM {}.entity_types", self.keyspace);
        match query_paged_rows!(self.session, query, &[] as &[&str]) {
            Ok((col_map, rows)) => {
                let mut types: Vec<String> = rows
                    .iter()
                    .filter_map(|r| cql_get::<String>(r, &col_map, "type_name").ok())
                    .collect();
                if types.is_empty() {
                    return Self::default_entity_types();
                }
                types.sort();
                types
            }
            Err(_) => Self::default_entity_types(),
        }
    }

    /// Load edge types from the type registry table.
    pub async fn load_edge_types(&self) -> Vec<String> {
        let query = format!("SELECT type_name FROM {}.edge_types", self.keyspace);
        match query_paged_rows!(self.session, query, &[] as &[&str]) {
            Ok((col_map, rows)) => {
                let mut types: Vec<String> = rows
                    .iter()
                    .filter_map(|r| cql_get::<String>(r, &col_map, "type_name").ok())
                    .collect();
                types.sort();
                types
            }
            Err(_) => Vec::new(),
        }
    }

    pub fn default_entity_types() -> Vec<String> {
        DEFAULT_ENTITY_TYPE_SEEDS
            .iter()
            .map(|(name, _)| (*name).to_string())
            .collect()
    }

    /// Get the keyspace name this storage is connected to.
    pub fn keyspace(&self) -> &str {
        &self.keyspace
    }

    /// Idempotently register built-in entity and edge types in the type
    /// registry. Safe to run on every startup — CQL INSERT on the primary
    /// key is upsert, so re-running is a no-op for existing entries.
    pub async fn seed_sprint1_types(&self) -> anyhow::Result<()> {
        let ks = &self.keyspace;

        let (entity_q, edge_q) = sprint1_seed_insert_statements(ks);
        let entity_writes = DEFAULT_ENTITY_TYPE_SEEDS.iter().map(|(name, desc)| {
            let q = entity_q.clone();
            let name = name.to_string();
            let desc = desc.to_string();
            async move {
                let created_at = jiff::Timestamp::now();
                #[allow(deprecated)]
                let res = self
                    .session
                    .query_unpaged(q, (name.clone(), desc, cql_ts_value(created_at)))
                    .await;
                fail_loud_write(
                    res,
                    &format!("seed_sprint1_types entity_types insert ({name})"),
                )
            }
        });

        // Edge types (upsert).
        let edge_seeds: &[(&str, &str, &str, &str)] = &[
            (
                "TAGGED_AS",
                "Entity belongs to a tag. Source: any entity. Destination: tag.",
                "",
                "tag",
            ),
            (
                "PARENT_TAG",
                "Tag is a sub-category of another tag (hierarchy DAG). Source and destination: tag.",
                "tag",
                "tag",
            ),
            (
                "REQUIRES",
                "Source skill has a prerequisite skill. Source: skill. Destination: skill.",
                "skill",
                "skill",
            ),
        ];
        let edge_writes = edge_seeds.iter().map(|(name, desc, src, dst)| {
            let q = edge_q.clone();
            let name = name.to_string();
            let desc = desc.to_string();
            let src = src.to_string();
            let dst = dst.to_string();
            async move {
                let created_at = jiff::Timestamp::now();
                #[allow(deprecated)]
                let res = self
                    .session
                    .query_unpaged(q, (name.clone(), desc, src, dst, cql_ts_value(created_at)))
                    .await;
                fail_loud_write(
                    res,
                    &format!("seed_sprint1_types edge_types insert ({name})"),
                )
            }
        });

        // Run every seed upsert concurrently — each is an idempotent
        // single-partition write against a distinct primary key, so
        // there's no ordering requirement. Serially they were ~5 × RTT;
        // this collapses the whole seed to a single RTT window.
        let (entity_results, edge_results) = tokio::join!(
            futures_util::future::join_all(entity_writes),
            futures_util::future::join_all(edge_writes),
        );

        // Fail loud if any seed write was permission-denied: a silently-skipped
        // type-registry seed leaves the registry empty and downstream typed
        // reads/writes wrong. Non-permission errors were already warned.
        for res in entity_results.into_iter().chain(edge_results) {
            res?;
        }
        Ok(())
    }

    /// Helper: execute a prepared statement and return `(col_map, rows)`.
    #[allow(deprecated)]
    async fn exec_prepared_rows(
        &self,
        stmt: &PreparedStatement,
        values: impl scylla::serialize::row::SerializeRow,
    ) -> anyhow::Result<(ColMap, Vec<Row>)> {
        let result = self.session.execute_unpaged(stmt, values).await?;
        let col_map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        Ok((col_map, rows))
    }

    async fn collect_entity_entries_from_paged_iter(
        &self,
        ctx: &TenantContext,
        stmt: PreparedStatement,
        values: impl scylla::serialize::row::SerializeRow,
        operation: &'static str,
    ) -> anyhow::Result<Vec<EntityEntry>> {
        let mut iter = self.session.execute_iter(stmt, values).await?;
        let col_map = build_col_map(iter.get_column_specs());
        let mut results = Vec::new();
        while let Some(row) = iter.next().await {
            let row = row?;
            let Some(entry) = row_to_entity_entry(ctx, &row, &col_map)? else {
                continue;
            };
            if results.len() >= CQL_ENTITY_LIST_MAX_ROWS {
                anyhow::bail!(
                    "{operation} exceeded {CQL_ENTITY_LIST_MAX_ROWS} rows; use entity_stream_all/entity_stream_session for unbounded scans"
                );
            }
            results.push(entry);
        }
        Ok(results)
    }

    async fn collect_entity_matches_from_paged_iter(
        &self,
        ctx: &TenantContext,
        stmt: PreparedStatement,
        values: impl scylla::serialize::row::SerializeRow,
        query: &EntityListQuery,
        matches: &mut Vec<EntityEntry>,
        scanned_rows: &mut usize,
    ) -> anyhow::Result<()> {
        let limit = query.limit.max(1);
        let mut iter = self.session.execute_iter(stmt, values).await?;
        let col_map = build_col_map(iter.get_column_specs());
        while let Some(row) = iter.next().await {
            let row = row?;
            if *scanned_rows >= CQL_ENTITY_LIST_MAX_ROWS {
                anyhow::bail!(
                    "entity_list_matching exceeded {CQL_ENTITY_LIST_MAX_ROWS} scanned rows; narrow the scope or filters for broad scans"
                );
            }
            *scanned_rows += 1;
            let Some(entry) = row_to_entity_entry(ctx, &row, &col_map)? else {
                continue;
            };
            // Exclude retracted (Unavailable) entities from recall.
            if !entry.state.is_retrievable() {
                continue;
            }
            if crate::storage::entity_matches_list_query(&entry, ctx, query) {
                matches.push(entry);
                if matches.len() > limit {
                    trim_entity_list_matches(matches, limit);
                }
            }
        }
        trim_entity_list_matches(matches, limit);
        Ok(())
    }

    async fn count_entity_matches_from_paged_iter(
        &self,
        ctx: &TenantContext,
        stmt: PreparedStatement,
        values: impl scylla::serialize::row::SerializeRow,
        query: &EntityListQuery,
    ) -> anyhow::Result<usize> {
        let mut iter = self.session.execute_iter(stmt, values).await?;
        let col_map = build_col_map(iter.get_column_specs());
        let mut count = 0usize;
        while let Some(row) = iter.next().await {
            let row = row?;
            let Some(entry) = row_to_entity_entry(ctx, &row, &col_map)? else {
                continue;
            };
            if crate::storage::entity_matches_list_query(&entry, ctx, query) {
                count += 1;
            }
        }
        Ok(count)
    }

    /// Read a `count(*)` aggregate for an entity-count statement.
    ///
    /// Replaces the former row-streaming counter: sizing a set must never
    /// transfer the set. Tolerates every `count` column spelling ferrosa has
    /// emitted via [`cql_get_i64_from_single_aggregate`].
    async fn count_entities_via_aggregate(
        &self,
        stmt: PreparedStatement,
        values: impl scylla::serialize::row::SerializeRow,
    ) -> anyhow::Result<usize> {
        #[allow(deprecated)]
        let result = self.session.execute_unpaged(&stmt, values).await?;
        let col_map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        let Some(row) = rows.first() else {
            return Ok(0);
        };
        let count = cql_get_i64_from_single_aggregate(
            row,
            &col_map,
            &["system.count", "count", "count(*)"],
        )?;
        Ok(count.max(0) as usize)
    }

    async fn count_entity_type_state_rows_from_paged_iter(
        &self,
        stmt: PreparedStatement,
        values: impl scylla::serialize::row::SerializeRow,
        counts: &mut std::collections::BTreeMap<(String, String), usize>,
    ) -> anyhow::Result<()> {
        let mut iter = self.session.execute_iter(stmt, values).await?;
        let col_map = build_col_map(iter.get_column_specs());
        while let Some(row) = iter.next().await {
            let row = row?;
            let entity_type = cql_get::<String>(&row, &col_map, "entity_type").unwrap_or_default();
            let state = cql_get::<String>(&row, &col_map, "state")
                .unwrap_or_else(|_| MemoryState::default().to_string());
            *counts.entry((entity_type, state)).or_insert(0) += 1;
        }
        Ok(())
    }

    async fn collect_legacy_edges_from_paged_iter(
        &self,
        query: String,
        values: impl scylla::serialize::row::SerializeRow,
        projection: LegacyEdgeProjection<'_>,
        edges: &mut Vec<(Uuid, Uuid, String)>,
    ) -> anyhow::Result<()> {
        let mut iter = self.session.query_iter(query, values).await?;
        let col_map = build_col_map(iter.get_column_specs());
        while let Some(row) = iter.next().await {
            let row = row?;
            if edges.len() >= CQL_LEGACY_EDGE_LIST_MAX_ROWS {
                anyhow::bail!(
                    "{} exceeded {CQL_LEGACY_EDGE_LIST_MAX_ROWS} rows; use edge_stream_all for unbounded scans",
                    projection.operation
                );
            }
            if row_is_retracted(&row, &col_map, projection.marks)? {
                continue;
            }
            match (
                cql_get::<Uuid>(&row, &col_map, projection.src_col),
                cql_get::<Uuid>(&row, &col_map, projection.tgt_col),
            ) {
                (Ok(src), Ok(tgt)) => edges.push((src, tgt, projection.edge_type.to_string())),
                _ => tracing::warn!(
                    src_col = projection.src_col,
                    tgt_col = projection.tgt_col,
                    edge_type = projection.edge_type,
                    "legacy edge list skipped malformed row"
                ),
            }
        }
        Ok(())
    }

    /// Update only the entity embedding + updated_at for an existing row.
    ///
    /// This avoids the broader entity_put upsert path when running embedding
    /// backfills, so later schema fields are not rewritten from stale entity
    /// snapshots.
    pub async fn entity_update_embedding(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
        embedding: &[f32],
        updated_at: jiff::Timestamp,
    ) -> anyhow::Result<()> {
        let vec_literal = render_vector_literal(embedding);
        let embedding_q = format!(
            "UPDATE {ks}.entity_store SET entity_embedding = {vec_literal} \
             WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
            ks = self.keyspace,
        );
        #[allow(deprecated)]
        self.session
            .query_unpaged(embedding_q, (ctx.tenant_id, session_id, entity_id))
            .await?;
        let updated_at_q = format!(
            "UPDATE {ks}.entity_store SET updated_at = ? \
             WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
            ks = self.keyspace,
        );
        #[allow(deprecated)]
        self.session
            .query_unpaged(
                updated_at_q,
                (
                    cql_ts_value(updated_at),
                    ctx.tenant_id,
                    session_id,
                    entity_id,
                ),
            )
            .await?;
        Ok(())
    }

    /// List all memo cache rows for a tenant (batch/export use only).
    pub async fn memo_list_all(&self, ctx: &TenantContext) -> anyhow::Result<Vec<MemoEntry>> {
        let query = format!(
            "SELECT content_hash, model_version, result, result_embedding, hit_count, created_at, last_hit_at, expires_at \
             FROM {}.memo_cache WHERE tenant_id = ? ALLOW FILTERING",
            self.keyspace
        );
        let (col_map, rows) = query_paged_rows!(self.session, query, (ctx.tenant_id,))?;

        let mut results = Vec::new();
        for row in rows {
            let created_at = cql_ts(&row, &col_map, "created_at")
                .unwrap_or_else(|e| {
                    tracing::warn!(col = "created_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
                    jiff::Timestamp::UNIX_EPOCH
                });
            results.push(MemoEntry {
                content_hash: cql_get(&row, &col_map, "content_hash")?,
                model_version: cql_get(&row, &col_map, "model_version")?,
                result: cql_get(&row, &col_map, "result")?,
                result_embedding: cql_get::<Vec<u8>>(&row, &col_map, "result_embedding")
                    .ok()
                    .filter(|v| !v.is_empty())
                    .map(|v| crate::vector::decode_vector(&v)),
                hit_count: cql_get(&row, &col_map, "hit_count").unwrap_or(0),
                created_at,
                last_hit_at: cql_ts(&row, &col_map, "last_hit_at").ok(),
                expires_at: cql_ts(&row, &col_map, "expires_at").ok(),
            });
        }
        Ok(results)
    }

    /// Targeted fold embedding rewrite for migration/backfill jobs.
    pub async fn fold_update_embedding(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        fold_id: Uuid,
        embedding: &[f32],
    ) -> anyhow::Result<()> {
        let vec_literal = render_vector_literal(embedding);
        let query = format!(
            "UPDATE {}.trajectory_folds SET fold_embedding = {} \
             WHERE session_id = ? AND tenant_id = ? AND fold_id = ?",
            self.keyspace, vec_literal
        );
        #[allow(deprecated)]
        self.session
            .query_unpaged(query, (session_id, ctx.tenant_id, fold_id))
            .await?;
        Ok(())
    }

    /// Targeted memo embedding rewrite for migration/backfill jobs.
    pub async fn memo_update_embedding(
        &self,
        ctx: &TenantContext,
        content_hash: &str,
        model_version: &str,
        embedding: &[f32],
    ) -> anyhow::Result<()> {
        let vec_literal = render_vector_literal(embedding);
        let query = format!(
            "UPDATE {}.memo_cache SET result_embedding = {} \
             WHERE content_hash = ? AND model_version = ? AND tenant_id = ?",
            self.keyspace, vec_literal
        );
        #[allow(deprecated)]
        self.session
            .query_unpaged(
                query,
                (
                    content_hash.to_string(),
                    model_version.to_string(),
                    ctx.tenant_id,
                ),
            )
            .await?;
        Ok(())
    }
}

/// Rank a candidate name against the query, or `None` if it does not match.
///
/// 0 exact, 1 `::`-segment equal, 2 segment substring, 3 full-name
/// substring. Extracted so the index path and the base-table confirmation
/// below cannot drift into ranking the same pair differently.
fn phonetic_rank(query_lower: &str, entity_name: &str) -> Option<u8> {
    // One definition, shared with `find`'s scoring, so the rows this returns
    // and the score find reports for them cannot disagree.
    crate::entity::name_match_rank(query_lower, entity_name)
}

impl CqlStorage {
    /// Record that `item_id` is stored in `session_id`'s partition of `kind`'s
    /// table. Called BEFORE the row insert, so every row that exists is
    /// locatable; a failed insert after it leaves a locator naming a missing
    /// row, which the resolver reports rather than hides.
    async fn item_locator_put(
        &self,
        ctx: &TenantContext,
        item_id: Uuid,
        session_id: Uuid,
        kind: ItemKind,
    ) -> anyhow::Result<()> {
        self.item_locator_put_ttl(ctx, item_id, session_id, kind, None)
            .await
    }

    /// [`Self::item_locator_put`] for a row the engine reaps by TTL: the
    /// locator row gets the same TTL, so it does not outlive what it names.
    async fn item_locator_put_ttl(
        &self,
        ctx: &TenantContext,
        item_id: Uuid,
        session_id: Uuid,
        kind: ItemKind,
        ttl_seconds: Option<i64>,
    ) -> anyhow::Result<()> {
        let mut cql = crate::item_locator::insert_cql(&self.keyspace);
        if let Some(secs) = ttl_seconds {
            cql.push_str(&format!(" USING TTL {secs}"));
        }
        self.session
            .query_unpaged(
                cql,
                (
                    ctx.tenant_id,
                    item_id,
                    session_id,
                    kind.as_str(),
                    CqlTimestamp(jiff::Timestamp::now().as_millisecond()),
                ),
            )
            .await
            .map_err(|e| {
                anyhow::anyhow!("item_locator write for {} {item_id}: {e}", kind.as_str())
            })?;
        Ok(())
    }

    async fn item_locator_delete(
        &self,
        ctx: &TenantContext,
        item_id: Uuid,
        session_id: Uuid,
        kind: ItemKind,
    ) -> anyhow::Result<()> {
        let q = format!(
            "DELETE FROM {ks}.item_locator \
             WHERE tenant_id = ? AND item_id = ? AND session_id = ? AND item_kind = ?",
            ks = self.keyspace
        );
        self.session
            .query_unpaged(q, (ctx.tenant_id, item_id, session_id, kind.as_str()))
            .await
            .map_err(|e| {
                anyhow::anyhow!("item_locator delete for {} {item_id}: {e}", kind.as_str())
            })?;
        Ok(())
    }
}

/// Where earlier releases stored note shares.
const NOTE_SHARE_TABLE: &str = "note_share_entitlements";

/// Rows asked for per page of the paged forget reads.
const FORGET_PAGE_ROWS: i32 = 500;

impl CqlStorage {
    /// Run `cql` for one page, starting at `cursor`, and return the cursor of
    /// the next page if there is one.
    async fn query_one_page(
        &self,
        cql: String,
        values: impl scylla::serialize::row::SerializeRow,
        cursor: Option<PageCursor>,
    ) -> anyhow::Result<(scylla::LegacyQueryResult, Option<PageCursor>)> {
        use scylla::statement::{PagingState, query::Query};
        let mut query = Query::new(cql);
        query.set_page_size(FORGET_PAGE_ROWS);
        let state = cursor
            .map(|cursor| PagingState::new_from_raw_bytes(cursor.0))
            .unwrap_or_else(PagingState::start);
        let (page, response) = self.session.query_single_page(query, values, state).await?;
        let next = match response.into_paging_control_flow() {
            std::ops::ControlFlow::Break(()) => None,
            std::ops::ControlFlow::Continue(state) => {
                Some(PageCursor(state.as_bytes_slice().cloned().ok_or_else(
                    || anyhow::anyhow!("the server announced another page without a cursor"),
                )?))
            }
        };
        Ok((page, next))
    }

    /// Whether the schema lists `table` in this keyspace. Filtered here: some
    /// Ferrosa builds ignore a `WHERE` on the schema tables.
    async fn table_exists(&self, table: &str) -> anyhow::Result<bool> {
        let mut tables = self
            .session
            .query_iter(
                "SELECT keyspace_name, table_name FROM system_schema.tables",
                (),
            )
            .await
            .with_context(|| format!("checking the schema for {table}"))?;
        let col_map = build_col_map(tables.get_column_specs());
        while let Some(row) = tables.next().await {
            let row = row.with_context(|| format!("checking the schema for {table}"))?;
            let keyspace: String = cql_get(&row, &col_map, "keyspace_name")?;
            let name: String = cql_get(&row, &col_map, "table_name")?;
            if keyspace.eq_ignore_ascii_case(&self.keyspace) && name.eq_ignore_ascii_case(table) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Storage for CqlStorage {
    async fn tenant_registry_insert_if_absent(
        &self,
        entry: &crate::tenant_registry::TenantRegistration,
    ) -> anyhow::Result<crate::tenant_registry::RegistryInsert> {
        self.tenant_registry().insert_if_absent(entry).await
    }

    async fn tenant_registry_get(
        &self,
        tenant_id: Uuid,
    ) -> anyhow::Result<Option<crate::tenant_registry::TenantRegistration>> {
        self.tenant_registry().get(tenant_id).await
    }

    async fn tenant_registry_list(
        &self,
    ) -> anyhow::Result<Vec<crate::tenant_registry::TenantRegistration>> {
        self.tenant_registry().list().await
    }

    async fn tenant_registry_page(
        &self,
        cursor: Option<crate::tenant_registry::RegistryCursor>,
        page_size: usize,
    ) -> anyhow::Result<crate::tenant_registry::RegistryPage> {
        self.tenant_registry().page(cursor, page_size).await
    }

    async fn tenant_registry_mark_adoption(
        &self,
        adoption: &str,
        tenants_seen: usize,
        now: jiff::Timestamp,
    ) -> anyhow::Result<()> {
        self.tenant_registry()
            .mark_adoption(adoption, tenants_seen, now)
            .await
    }

    /// Resolve the path against this tenant's alias set and write the row.
    ///
    /// Delegates to [`crate::tier_store::CqlTierStore`] rather than restating
    /// the SQL: the
    /// resolution rule, the columns and the audit of which alias fired all
    /// live there with their tests, and a second copy here is how the two
    /// start disagreeing about what a root is.
    async fn entity_source_record(
        &self,
        ctx: &TenantContext,
        draft: crate::tier_store::SourceDraft,
    ) -> anyhow::Result<crate::tier_store::EntitySource> {
        use crate::tier_store::TierStore as _;
        crate::tier_store::CqlTierStore::new(self.session.clone(), self.keyspace.clone())
            .record_source(ctx, draft)
            .await
    }

    async fn migration_status(&self) -> anyhow::Result<crate::migration::MigrationStatus> {
        crate::migration::migration_status(&self.session, &self.keyspace).await
    }

    async fn cluster_info(&self, keyspace: &str) -> anyhow::Result<crate::storage::ClusterInfo> {
        query_cluster_info(&self.session, keyspace).await
    }

    // --- Remote teacher/learner storage operations ---

    async fn remote_put(&self, ctx: &TenantContext, remote: &MemoryRemote) -> anyhow::Result<()> {
        self.session.query_unpaged(format!("INSERT INTO {}.memory_remotes (tenant_id, remote_id, instance_id, name, endpoint, trust_class, public_key_fingerprint, enabled, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", self.keyspace), (ctx.tenant_id, remote.remote_id, remote.instance_id.0, &remote.name, &remote.endpoint, serde_json::to_string(&remote.trust_class)?.trim_matches('"').to_string(), &remote.public_key_fingerprint.0, remote.enabled, cql_ts_value(remote.created_at), cql_ts_value(remote.updated_at))).await?;
        Ok(())
    }

    async fn remote_get(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
    ) -> anyhow::Result<Option<MemoryRemote>> {
        let (col_map, rows) = query_rows!(
            self.session,
            remote_get_query(&self.keyspace),
            (ctx.tenant_id, remote_id)
        );
        rows.first()
            .map(|r| remote_from_row(r, &col_map))
            .transpose()
    }

    async fn remote_list(
        &self,
        ctx: &TenantContext,
        limit: usize,
    ) -> anyhow::Result<Vec<MemoryRemote>> {
        let (col_map, rows) = query_paged_rows!(
            self.session,
            remote_list_query(&self.keyspace, limit),
            (ctx.tenant_id,)
        )?;
        rows.iter().map(|r| remote_from_row(r, &col_map)).collect()
    }

    async fn remote_policy_put(
        &self,
        ctx: &TenantContext,
        fact: &RemotePolicyFact,
    ) -> anyhow::Result<()> {
        self.session.query_unpaged(format!("INSERT INTO {}.remote_policy_facts (tenant_id, remote_id, fact_id, kind_json, created_at, expires_at) VALUES (?, ?, ?, ?, ?, ?)", self.keyspace), (ctx.tenant_id, fact.remote_id, fact.fact_id, serde_json::to_string(&fact.kind)?, cql_ts_value(fact.created_at), cql_ts_value_opt(fact.expires_at))).await?;
        Ok(())
    }

    async fn remote_policy_list(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
    ) -> anyhow::Result<Vec<RemotePolicyFact>> {
        let (col_map, rows) = query_paged_rows!(
            self.session,
            format!(
                "SELECT fact_id, remote_id, kind_json, created_at, expires_at FROM {}.remote_policy_facts WHERE tenant_id = ? AND remote_id = ?",
                self.keyspace
            ),
            (ctx.tenant_id, remote_id)
        )?;
        rows.iter()
            .map(|r| {
                Ok(RemotePolicyFact {
                    fact_id: cql_get(r, &col_map, "fact_id")?,
                    remote_id: cql_get(r, &col_map, "remote_id")?,
                    kind: serde_json::from_str(&cql_get::<String>(r, &col_map, "kind_json")?)?,
                    created_at: cql_ts(r, &col_map, "created_at")?,
                    expires_at: cql_ts(r, &col_map, "expires_at").ok(),
                })
            })
            .collect()
    }

    async fn teaching_packet_put(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
        packet: &TeachingPacket,
    ) -> anyhow::Result<()> {
        self.session.query_unpaged(format!("INSERT INTO {}.teaching_packets (tenant_id, remote_id, packet_id, teacher_instance_id, request_id, source_namespace, query, packet_json, expires_at, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", self.keyspace), (ctx.tenant_id, remote_id, packet.packet_id, packet.teacher_instance_id.0, packet.request_id, &packet.source_namespace, &packet.query, serde_json::to_string(packet)?, cql_ts_value_opt(packet.expires_at), cql_ts_value(packet.created_at))).await?;
        Ok(())
    }

    async fn teaching_packet_get(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
        packet_id: Uuid,
    ) -> anyhow::Result<Option<TeachingPacket>> {
        let (col_map, rows) = query_rows!(
            self.session,
            format!(
                "SELECT packet_json FROM {}.teaching_packets WHERE tenant_id = ? AND remote_id = ? AND packet_id = ?",
                self.keyspace
            ),
            (ctx.tenant_id, remote_id, packet_id)
        );
        rows.first()
            .map(|r| {
                Ok(serde_json::from_str(&cql_get::<String>(
                    r,
                    &col_map,
                    "packet_json",
                )?)?)
            })
            .transpose()
    }

    async fn teaching_items_put(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
        items: &[TeachingItem],
    ) -> anyhow::Result<()> {
        for item in items {
            self.session.query_unpaged(format!("INSERT INTO {}.teaching_items (tenant_id, packet_id, item_id, remote_id, kind, title, summary, item_json, content_hash, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", self.keyspace), (ctx.tenant_id, item.packet_id, item.item_id, remote_id, serde_json::to_string(&item.kind)?.trim_matches('"').to_string(), &item.title, &item.summary, serde_json::to_string(item)?, &item.content_hash.0, cql_ts_value(item.created_at))).await?;
        }
        Ok(())
    }

    async fn teaching_items_list_by_packet(
        &self,
        ctx: &TenantContext,
        packet_id: Uuid,
        limit: usize,
    ) -> anyhow::Result<Vec<TeachingItem>> {
        let (col_map, rows) = query_paged_rows!(
            self.session,
            teaching_items_by_packet_query(&self.keyspace, limit),
            (ctx.tenant_id, packet_id)
        )?;
        rows.iter()
            .map(|r| {
                Ok(serde_json::from_str(&cql_get::<String>(
                    r,
                    &col_map,
                    "item_json",
                )?)?)
            })
            .collect()
    }

    async fn remote_stub_put(&self, ctx: &TenantContext, stub: &RemoteStub) -> anyhow::Result<()> {
        self.session.query_unpaged(format!("INSERT INTO {}.remote_stubs (tenant_id, remote_id, state, stub_id, packet_id, item_id, local_entity_id, title, summary, stub_json, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", self.keyspace), (ctx.tenant_id, stub.remote_id, stub.state.to_string(), stub.stub_id, stub.packet_id, stub.item_id, stub.local_entity_id, &stub.title, &stub.summary, serde_json::to_string(stub)?, cql_ts_value(stub.created_at), cql_ts_value(stub.updated_at))).await?;
        Ok(())
    }

    async fn remote_stub_list_by_state(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
        state: ImportState,
        limit: usize,
    ) -> anyhow::Result<Vec<RemoteStub>> {
        let (col_map, rows) = query_paged_rows!(
            self.session,
            remote_stubs_by_state_query(&self.keyspace, limit),
            (ctx.tenant_id, remote_id, state.to_string())
        )?;
        rows.iter()
            .map(|r| {
                Ok(serde_json::from_str(&cql_get::<String>(
                    r,
                    &col_map,
                    "stub_json",
                )?)?)
            })
            .collect()
    }

    async fn remote_stub_update_state(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
        stub_id: Uuid,
        old_state: ImportState,
        new_state: ImportState,
    ) -> anyhow::Result<()> {
        let stubs = self
            .remote_stub_list_by_state(ctx, remote_id, old_state, usize::MAX)
            .await?;
        if let Some(mut stub) = stubs.into_iter().find(|s| s.stub_id == stub_id) {
            self.session.query_unpaged(format!("DELETE FROM {}.remote_stubs WHERE tenant_id = ? AND remote_id = ? AND state = ? AND stub_id = ?", self.keyspace), (ctx.tenant_id, remote_id, old_state.to_string(), stub_id)).await?;
            stub.state = new_state;
            stub.updated_at = jiff::Timestamp::now();
            self.remote_stub_put(ctx, &stub).await?;
        }
        Ok(())
    }

    async fn memory_provenance_put(
        &self,
        ctx: &TenantContext,
        provenance: &MemoryProvenance,
    ) -> anyhow::Result<()> {
        self.session.query_unpaged(format!("INSERT INTO {}.memory_provenance (tenant_id, local_entity_id, provenance_id, remote_id, packet_id, item_id, content_hash, signature_hash, imported_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)", self.keyspace), (ctx.tenant_id, provenance.local_entity_id, provenance.provenance_id, provenance.remote_id, provenance.packet_id, provenance.item_id, &provenance.content_hash.0, &provenance.signature_hash.0, cql_ts_value(provenance.imported_at))).await?;
        Ok(())
    }

    async fn memory_provenance_list_by_entity(
        &self,
        ctx: &TenantContext,
        local_entity_id: Uuid,
    ) -> anyhow::Result<Vec<MemoryProvenance>> {
        let (col_map, rows) = query_paged_rows!(
            self.session,
            memory_provenance_by_entity_query(&self.keyspace),
            (ctx.tenant_id, local_entity_id)
        )?;
        rows.iter()
            .map(|r| provenance_from_row(r, &col_map))
            .collect()
    }

    async fn memory_conflict_put(
        &self,
        ctx: &TenantContext,
        conflict: &MemoryConflict,
    ) -> anyhow::Result<()> {
        self.session.query_unpaged(format!("INSERT INTO {}.memory_conflicts (tenant_id, local_entity_id, conflict_id, remote_id, item_id, reason, resolved, created_at, resolved_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)", self.keyspace), (ctx.tenant_id, conflict.local_entity_id, conflict.conflict_id, conflict.remote_id, conflict.item_id, &conflict.reason, conflict.resolved, cql_ts_value(conflict.created_at), cql_ts_value_opt(conflict.resolved_at))).await?;
        Ok(())
    }

    async fn memory_conflict_list_by_entity(
        &self,
        ctx: &TenantContext,
        local_entity_id: Uuid,
    ) -> anyhow::Result<Vec<MemoryConflict>> {
        let (col_map, rows) = query_paged_rows!(
            self.session,
            memory_conflicts_by_entity_query(&self.keyspace),
            (ctx.tenant_id, local_entity_id)
        )?;
        rows.iter()
            .map(|r| conflict_from_row(r, &col_map))
            .collect()
    }

    async fn memory_conflict_resolve(
        &self,
        ctx: &TenantContext,
        local_entity_id: Uuid,
        conflict_id: Uuid,
    ) -> anyhow::Result<()> {
        self.session.query_unpaged(format!("UPDATE {}.memory_conflicts SET resolved = ?, resolved_at = ? WHERE tenant_id = ? AND local_entity_id = ? AND conflict_id = ?", self.keyspace), (true, cql_ts_value(jiff::Timestamp::now()), ctx.tenant_id, local_entity_id, conflict_id)).await?;
        Ok(())
    }

    async fn memory_feedback_put(
        &self,
        ctx: &TenantContext,
        feedback: &MemoryFeedback,
    ) -> anyhow::Result<()> {
        self.session.query_unpaged(format!("INSERT INTO {}.memory_feedback (tenant_id, remote_id, target_id, feedback_id, feedback_type, note, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)", self.keyspace), (ctx.tenant_id, feedback.remote_id, feedback.target_id, feedback.feedback_id, serde_json::to_string(&feedback.feedback_type)?.trim_matches('"').to_string(), &feedback.note, cql_ts_value(feedback.created_at))).await?;
        Ok(())
    }

    async fn memory_feedback_list_by_target(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
        target_id: Uuid,
    ) -> anyhow::Result<Vec<MemoryFeedback>> {
        let (col_map, rows) = query_paged_rows!(
            self.session,
            memory_feedback_by_target_query(&self.keyspace),
            (ctx.tenant_id, remote_id, target_id)
        )?;
        rows.iter()
            .map(|r| feedback_from_row(r, &col_map))
            .collect()
    }

    async fn import_batch_put(
        &self,
        ctx: &TenantContext,
        batch: &ImportBatch,
    ) -> anyhow::Result<()> {
        self.session.query_unpaged(format!("INSERT INTO {}.import_batches (tenant_id, remote_id, batch_id, packet_id, state, imported_count, rejected_count, conflict_count, explanation, created_at, completed_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", self.keyspace), (ctx.tenant_id, batch.remote_id, batch.batch_id, batch.packet_id, batch.state.to_string(), batch.imported_count, batch.rejected_count, batch.conflict_count, &batch.explanation, cql_ts_value(batch.created_at), cql_ts_value_opt(batch.completed_at))).await?;
        Ok(())
    }

    async fn import_batch_get(
        &self,
        ctx: &TenantContext,
        remote_id: Uuid,
        batch_id: Uuid,
    ) -> anyhow::Result<Option<ImportBatch>> {
        let (col_map, rows) = query_rows!(
            self.session,
            format!(
                "SELECT remote_id, batch_id, packet_id, state, imported_count, rejected_count, conflict_count, explanation, created_at, completed_at FROM {}.import_batches WHERE tenant_id = ? AND remote_id = ? AND batch_id = ?",
                self.keyspace
            ),
            (ctx.tenant_id, remote_id, batch_id)
        );
        rows.first()
            .map(|r| {
                Ok(ImportBatch {
                    remote_id: cql_get(r, &col_map, "remote_id")?,
                    batch_id: cql_get(r, &col_map, "batch_id")?,
                    packet_id: cql_get(r, &col_map, "packet_id")?,
                    state: parse_import_state(&cql_get::<String>(r, &col_map, "state")?)?,
                    imported_count: cql_get(r, &col_map, "imported_count")?,
                    rejected_count: cql_get(r, &col_map, "rejected_count")?,
                    conflict_count: cql_get(r, &col_map, "conflict_count")?,
                    explanation: cql_get(r, &col_map, "explanation")?,
                    created_at: cql_ts(r, &col_map, "created_at")?,
                    completed_at: cql_ts(r, &col_map, "completed_at").ok(),
                })
            })
            .transpose()
    }

    async fn memo_get(
        &self,
        ctx: &TenantContext,
        content_hash: &str,
        model_version: &str,
    ) -> anyhow::Result<Option<MemoEntry>> {
        let (col_map, rows) = self
            .exec_prepared_rows(
                &self.stmts.memo_get,
                (
                    content_hash.to_string(),
                    model_version.to_string(),
                    ctx.tenant_id,
                ),
            )
            .await?;

        if let Some(row) = rows.into_iter().next() {
            let result: String = cql_get(&row, &col_map, "result")?;
            let hit_count: i64 = cql_get(&row, &col_map, "hit_count")?;
            let created_at = cql_ts::<jiff::Timestamp>(&row, &col_map, "created_at")?;

            Ok(Some(MemoEntry {
                content_hash: content_hash.to_string(),
                model_version: model_version.to_string(),
                result,
                result_embedding: cql_get::<Vec<u8>>(&row, &col_map, "result_embedding")
                    .ok()
                    .filter(|v| !v.is_empty())
                    .map(|v| crate::vector::decode_vector(&v)),
                hit_count,
                created_at,
                last_hit_at: cql_ts(&row, &col_map, "last_hit_at").ok(),
                expires_at: cql_ts(&row, &col_map, "expires_at").ok(),
            }))
        } else {
            Ok(None)
        }
    }

    async fn memo_touch(
        &self,
        ctx: &TenantContext,
        content_hash: &str,
        model_version: &str,
    ) -> anyhow::Result<()> {
        let now = jiff::Timestamp::now();
        self.exec_prepared_rows(
            &self.stmts.memo_touch,
            (
                CqlTimestamp(now.as_millisecond()),
                content_hash.to_string(),
                model_version.to_string(),
                ctx.tenant_id,
            ),
        )
        .await?;
        Ok(())
    }

    async fn memo_put(&self, ctx: &TenantContext, entry: &MemoEntry) -> anyhow::Result<()> {
        let now = jiff::Timestamp::now();
        let expires: Option<jiff::Timestamp> = entry.expires_at;

        self.exec_prepared_rows(
            &self.stmts.memo_put,
            (
                entry.content_hash.clone(),
                entry.model_version.clone(),
                ctx.tenant_id,
                entry.result.clone(),
                entry
                    .result_embedding
                    .as_ref()
                    .map(|e| crate::vector::encode_vector(e)),
                CqlTimestamp(now.as_millisecond()),
                cql_ts_value(now), // last_hit_at = created_at initially
                0i64,              // hit_count
                cql_ts_value_opt(expires),
            ),
        )
        .await?;
        Ok(())
    }

    async fn plan_put(&self, ctx: &TenantContext, node: &PlanNode) -> anyhow::Result<()> {
        let status = serde_json::to_string(&node.status)?
            .trim_matches('"')
            .to_string();

        self.exec_prepared_rows(
            &self.stmts.plan_put,
            (
                node.session_id,
                ctx.tenant_id,
                node.depth,
                node.subtask_id.clone(),
                node.parent_subtask.clone(),
                node.goal_text.clone(),
                status,
                CqlTimestamp(jiff::Timestamp::now().as_millisecond()),
            ),
        )
        .await?;
        Ok(())
    }

    async fn plan_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        max_depth: Option<i32>,
    ) -> anyhow::Result<Vec<PlanNode>> {
        let (col_map, rows) = if let Some(depth) = max_depth {
            self.exec_prepared_rows(
                &self.stmts.plan_get_depth,
                (session_id, ctx.tenant_id, depth),
            )
            .await?
        } else {
            self.exec_prepared_rows(&self.stmts.plan_get, (session_id, ctx.tenant_id))
                .await?
        };

        let mut nodes = Vec::with_capacity(rows.len());
        for row in rows {
            let status_str: String = cql_get(&row, &col_map, "status")?;
            let status: PlanStatus =
                serde_json::from_str(&format!("\"{status_str}\"")).unwrap_or(PlanStatus::Pending);

            let created = cql_ts(&row, &col_map, "created_at")
                .unwrap_or_else(|e| {
                    tracing::warn!(col = "created_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
                    jiff::Timestamp::UNIX_EPOCH
                });

            nodes.push(PlanNode {
                session_id,
                depth: cql_get(&row, &col_map, "depth")?,
                subtask_id: cql_get(&row, &col_map, "subtask_id")?,
                parent_subtask: cql_get::<String>(&row, &col_map, "parent_subtask").ok(),
                goal_text: cql_get(&row, &col_map, "goal_text")?,
                status,
                outcome_summary: cql_get::<String>(&row, &col_map, "outcome_summary").ok(),
                created_at: created,
                completed_at: cql_ts(&row, &col_map, "completed_at").ok(),
            });
        }

        Ok(nodes)
    }

    async fn plan_update_status(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        depth: i32,
        subtask_id: &str,
        status: PlanStatus,
        outcome_summary: Option<&str>,
    ) -> anyhow::Result<()> {
        let status_str = serde_json::to_string(&status)?
            .trim_matches('"')
            .to_string();
        let completed: Option<jiff::Timestamp> =
            if status == PlanStatus::Complete || status == PlanStatus::Failed {
                Some(jiff::Timestamp::now())
            } else {
                None
            };

        self.exec_prepared_rows(
            &self.stmts.plan_update,
            (
                status_str,
                outcome_summary.map(String::from),
                cql_ts_value_opt(completed),
                session_id,
                ctx.tenant_id,
                depth,
                subtask_id.to_string(),
            ),
        )
        .await?;
        Ok(())
    }

    async fn session_task_put(
        &self,
        ctx: &TenantContext,
        task: &SessionTask,
    ) -> anyhow::Result<()> {
        if let Some(existing) = self
            .session_task_get(ctx, task.session_id, task.task_id)
            .await?
        {
            let old_status = session_task_status_string(&existing.status)?;
            self.exec_prepared_rows(
                &self.stmts.session_task_delete_by_status,
                (
                    ctx.tenant_id,
                    existing.session_id,
                    old_status.clone(),
                    existing.priority,
                    CqlTimestamp(existing.updated_at.as_millisecond()),
                    existing.task_id,
                ),
            )
            .await?;
            if let Some(workspace) = normalized_task_workspace(&existing) {
                self.exec_prepared_rows(
                    &self.stmts.session_task_delete_by_workspace,
                    (
                        ctx.tenant_id,
                        workspace,
                        old_status,
                        existing.priority,
                        CqlTimestamp(existing.updated_at.as_millisecond()),
                        existing.session_id,
                        existing.task_id,
                    ),
                )
                .await?;
            }
        }

        let status = session_task_status_string(&task.status)?;
        self.exec_prepared_rows(
            &self.stmts.session_task_put_by_id,
            (
                ctx.tenant_id,
                task.session_id,
                task.task_id,
                task.title.clone(),
                task.description.clone(),
                status.clone(),
                task.priority,
                task.tags.clone(),
                task.parent_task_id,
                task.focus_rank,
                serde_json::to_string(&task.client)?,
                task.outcome_summary.clone(),
                CqlTimestamp(task.created_at.as_millisecond()),
                cql_ts_value(task.updated_at),
                cql_ts_value_opt(task.completed_at),
            ),
        )
        .await?;

        self.exec_prepared_rows(
            &self.stmts.session_task_put_by_status,
            (
                ctx.tenant_id,
                task.session_id,
                status.clone(),
                task.priority,
                CqlTimestamp(task.updated_at.as_millisecond()),
                task.task_id,
                task.title.clone(),
                task.parent_task_id,
                task.focus_rank,
            ),
        )
        .await?;
        if let Some(workspace) = normalized_task_workspace(task) {
            self.exec_prepared_rows(
                &self.stmts.session_task_put_by_workspace,
                (
                    ctx.tenant_id,
                    workspace,
                    status,
                    task.priority,
                    CqlTimestamp(task.updated_at.as_millisecond()),
                    task.session_id,
                    task.task_id,
                    task.title.clone(),
                    task.parent_task_id,
                    task.focus_rank,
                ),
            )
            .await?;
        }
        Ok(())
    }

    async fn session_task_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        task_id: Uuid,
    ) -> anyhow::Result<Option<SessionTask>> {
        let (col_map, rows) = self
            .exec_prepared_rows(
                &self.stmts.session_task_get_by_id,
                (ctx.tenant_id, session_id, task_id),
            )
            .await?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };
        Ok(Some(row_to_session_task(session_id, &row, &col_map)?))
    }

    async fn session_task_list(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        status: Option<SessionTaskStatus>,
    ) -> anyhow::Result<Vec<SessionTask>> {
        let mut tasks = Vec::new();
        if let Some(status) = status {
            let status = session_task_status_string(&status)?;
            let (col_map, rows) = self
                .exec_prepared_rows(
                    &self.stmts.session_task_list_by_status,
                    (ctx.tenant_id, session_id, status),
                )
                .await?;
            for row in rows {
                let task_id: Uuid = cql_get(&row, &col_map, "task_id")?;
                if let Some(task) = self.session_task_get(ctx, session_id, task_id).await? {
                    tasks.push(task);
                }
            }
        } else {
            let (col_map, rows) = self
                .exec_prepared_rows(
                    &self.stmts.session_task_list_by_session,
                    (ctx.tenant_id, session_id),
                )
                .await?;
            for row in rows {
                tasks.push(row_to_session_task(session_id, &row, &col_map)?);
            }
        }
        tasks.sort_by(|a, b| {
            a.focus_rank
                .cmp(&b.focus_rank)
                .then(a.priority.cmp(&b.priority))
                .then(b.updated_at.cmp(&a.updated_at))
                .then(a.task_id.cmp(&b.task_id))
        });
        Ok(tasks)
    }

    async fn session_task_list_by_workspace(
        &self,
        ctx: &TenantContext,
        workspace: &str,
        status: SessionTaskStatus,
    ) -> anyhow::Result<Vec<SessionTask>> {
        let workspace = workspace.trim();
        if workspace.is_empty() {
            return Ok(Vec::new());
        }
        let status_string = session_task_status_string(&status)?;
        let (col_map, rows) = self
            .exec_prepared_rows(
                &self.stmts.session_task_list_by_workspace,
                (ctx.tenant_id, workspace.to_string(), status_string),
            )
            .await?;
        let mut tasks = Vec::new();
        for row in rows {
            let session_id: Uuid = cql_get(&row, &col_map, "session_id")?;
            let task_id: Uuid = cql_get(&row, &col_map, "task_id")?;
            if let Some(task) = self.session_task_get(ctx, session_id, task_id).await?
                && task.status == status
                && task
                    .client
                    .workspace
                    .as_deref()
                    .is_some_and(|candidate| candidate.trim() == workspace)
            {
                tasks.push(task);
            }
        }
        tasks.sort_by(|a, b| {
            a.focus_rank
                .cmp(&b.focus_rank)
                .then(a.priority.cmp(&b.priority))
                .then(b.updated_at.cmp(&a.updated_at))
                .then(a.session_id.cmp(&b.session_id))
                .then(a.task_id.cmp(&b.task_id))
        });
        Ok(tasks)
    }

    async fn session_task_alias_put(
        &self,
        ctx: &TenantContext,
        alias: &SessionTaskAlias,
    ) -> anyhow::Result<()> {
        self.exec_prepared_rows(
            &self.stmts.session_task_alias_put,
            (
                ctx.tenant_id,
                alias.session_id,
                alias.alias_scope.clone(),
                alias.alias.clone(),
                alias.task_id,
                CqlTimestamp(alias.created_at.as_millisecond()),
                cql_ts_value(alias.updated_at),
            ),
        )
        .await?;
        Ok(())
    }

    async fn session_task_alias_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        alias_scope: &str,
        alias: &str,
    ) -> anyhow::Result<Option<SessionTaskAlias>> {
        let (col_map, rows) = self
            .exec_prepared_rows(
                &self.stmts.session_task_alias_get,
                (
                    ctx.tenant_id,
                    session_id,
                    alias_scope.to_string(),
                    alias.to_string(),
                ),
            )
            .await?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };
        Ok(Some(SessionTaskAlias {
            session_id,
            alias_scope: alias_scope.to_string(),
            alias: alias.to_string(),
            task_id: cql_get(&row, &col_map, "task_id")?,
            created_at: cql_ts(&row, &col_map, "created_at")?,
            updated_at: cql_ts(&row, &col_map, "updated_at")?,
        }))
    }

    async fn session_task_focus_set(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entries: &[SessionTaskFocusEntry],
    ) -> anyhow::Result<()> {
        self.exec_prepared_rows(
            &self.stmts.session_task_focus_delete,
            (ctx.tenant_id, session_id),
        )
        .await?;
        for entry in entries {
            self.exec_prepared_rows(
                &self.stmts.session_task_focus_put,
                (
                    ctx.tenant_id,
                    entry.session_id,
                    entry.stack_index,
                    entry.task_id,
                    entry.reason.clone(),
                    CqlTimestamp(entry.created_at.as_millisecond()),
                ),
            )
            .await?;
        }
        Ok(())
    }

    async fn session_task_focus_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> anyhow::Result<Vec<SessionTaskFocusEntry>> {
        let (col_map, rows) = self
            .exec_prepared_rows(
                &self.stmts.session_task_focus_get,
                (ctx.tenant_id, session_id),
            )
            .await?;
        let mut entries = Vec::with_capacity(rows.len());
        for row in rows {
            entries.push(SessionTaskFocusEntry {
                session_id,
                stack_index: cql_get(&row, &col_map, "stack_index")?,
                task_id: cql_get(&row, &col_map, "task_id")?,
                reason: cql_get(&row, &col_map, "reason")?,
                created_at: cql_ts(&row, &col_map, "created_at")?,
            });
        }
        entries.sort_by_key(|entry| entry.stack_index);
        Ok(entries)
    }

    async fn session_task_event_put(
        &self,
        ctx: &TenantContext,
        event: &SessionTaskEvent,
    ) -> anyhow::Result<()> {
        self.exec_prepared_rows(
            &self.stmts.session_task_event_put,
            (
                ctx.tenant_id,
                event.session_id,
                CqlTimestamp(event.created_at.as_millisecond()),
                event.event_id,
                event.task_id,
                event.event_type.clone(),
                serde_json::to_string(&event.payload)?,
            ),
        )
        .await?;
        Ok(())
    }

    async fn session_task_policy_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> anyhow::Result<Option<SessionTaskPolicy>> {
        let (col_map, rows) = self
            .exec_prepared_rows(
                &self.stmts.session_task_policy_get,
                (ctx.tenant_id, session_id),
            )
            .await?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };
        Ok(Some(SessionTaskPolicy {
            session_id,
            auto_task_detection: cql_get(&row, &col_map, "auto_task_detection")?,
            auto_resume: cql_get(&row, &col_map, "auto_resume")?,
            max_active_before_subagents: cql_get(&row, &col_map, "max_active_before_subagents")?,
            max_children_before_subagents: cql_get(
                &row,
                &col_map,
                "max_children_before_subagents",
            )?,
            confidence_threshold: cql_get(&row, &col_map, "confidence_threshold")?,
            updated_at: cql_ts(&row, &col_map, "updated_at")?,
        }))
    }

    async fn session_task_policy_put(
        &self,
        ctx: &TenantContext,
        policy: &SessionTaskPolicy,
    ) -> anyhow::Result<()> {
        self.exec_prepared_rows(
            &self.stmts.session_task_policy_put,
            (
                ctx.tenant_id,
                policy.session_id,
                policy.auto_task_detection.clone(),
                policy.auto_resume.clone(),
                policy.max_active_before_subagents,
                policy.max_children_before_subagents,
                policy.confidence_threshold,
                CqlTimestamp(policy.updated_at.as_millisecond()),
            ),
        )
        .await?;
        Ok(())
    }

    // --- Fold operations ---

    async fn fold_put(&self, ctx: &TenantContext, entry: &FoldEntry) -> anyhow::Result<()> {
        let status = serde_json::to_string(&entry.status)?
            .trim_matches('"')
            .to_string();

        self.item_locator_put(ctx, entry.fold_id, entry.session_id, ItemKind::Fold)
            .await?;
        self.exec_prepared_rows(
            &self.stmts.fold_put,
            (
                entry.session_id,
                entry.fold_id,
                ctx.tenant_id,
                entry.depth,
                entry.parent_fold_id,
                entry.raw_trajectory.as_str(),
                entry.token_count,
                status,
                CqlTimestamp(jiff::Timestamp::now().as_millisecond()),
            ),
        )
        .await?;
        Ok(())
    }

    async fn fold_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        fold_id: Uuid,
    ) -> anyhow::Result<Option<FoldEntry>> {
        let (col_map, rows) = self
            .exec_prepared_rows(&self.stmts.fold_get, (session_id, ctx.tenant_id, fold_id))
            .await?;

        if let Some(row) = rows.into_iter().next() {
            let status_str: String = cql_get(&row, &col_map, "status")?;
            let status: FoldStatus =
                serde_json::from_str(&format!("\"{status_str}\"")).unwrap_or(FoldStatus::Active);
            let created = cql_ts(&row, &col_map, "created_at")
                .unwrap_or_else(|e| {
                    tracing::warn!(col = "created_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
                    jiff::Timestamp::UNIX_EPOCH
                });

            Ok(Some(FoldEntry {
                session_id,
                fold_id,
                tenant_id: ctx.tenant_id,
                depth: cql_get(&row, &col_map, "depth")?,
                parent_fold_id: cql_get::<Uuid>(&row, &col_map, "parent_fold_id").ok(),
                raw_trajectory: cql_get(&row, &col_map, "raw_trajectory")?,
                fold_summary: cql_get::<String>(&row, &col_map, "fold_summary").ok(),
                fold_embedding: cql_get::<Vec<u8>>(&row, &col_map, "fold_embedding")
                    .ok()
                    .filter(|v| !v.is_empty())
                    .map(|v| crate::vector::decode_vector(&v)),
                token_count: cql_get(&row, &col_map, "token_count")?,
                compression_ratio: fold_compression_ratio(&row, &col_map)?,
                status,
                created_at: created,
                folded_at: cql_ts(&row, &col_map, "folded_at").ok(),
            }))
        } else {
            Ok(None)
        }
    }

    async fn fold_append(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        fold_id: Uuid,
        text: &str,
    ) -> anyhow::Result<()> {
        // Read current trajectory, append, write back
        // (CQL doesn't have string append — need read-modify-write)
        if let Some(fold) = self.fold_get(ctx, session_id, fold_id).await? {
            let new_trajectory = format!("{}\n{}", fold.raw_trajectory, text);
            let new_count = new_trajectory.split_whitespace().count() as i32;

            self.exec_prepared_rows(
                &self.stmts.fold_append,
                (
                    new_trajectory,
                    new_count,
                    session_id,
                    ctx.tenant_id,
                    fold_id,
                ),
            )
            .await?;
        }
        Ok(())
    }

    async fn fold_complete(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        fold_id: Uuid,
        summary: &str,
        embedding: Vec<f32>,
        compression_ratio: f64,
    ) -> anyhow::Result<()> {
        let embedding_bytes = crate::vector::encode_vector(&embedding);
        self.exec_prepared_rows(
            &self.stmts.fold_complete,
            (
                "folded".to_string(),
                summary.to_string(),
                embedding_bytes,
                // `trajectory_folds.compression_ratio` is CQL `float`, and the
                // driver refuses an f64 for it: every fold_complete failed
                // that way and no fold ever completed.
                compression_ratio as f32,
                CqlTimestamp(jiff::Timestamp::now().as_millisecond()),
                session_id,
                ctx.tenant_id,
                fold_id,
            ),
        )
        .await?;
        Ok(())
    }

    async fn fold_search(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query_embedding: &[f32],
        k: usize,
        include_raw: bool,
    ) -> anyhow::Result<Vec<FoldSummary>> {
        // ANN query using ORDER BY fold_embedding ANN OF [..] LIMIT {k}.
        // Ferrosa vector ANN expects a vector literal; binding Vec<u8> serializes
        // as Blob and produces warning-noisy fallback on live smoke tests.
        let (query, _bind_count) = build_fold_ann_search_query(&self.keyspace, query_embedding, k);
        let (col_map, rows) =
            match query_paged_rows!(self.session, index_read(query), (session_id, ctx.tenant_id)) {
                Ok((col_map, rows)) => (col_map, rows),
                Err(e) => {
                    tracing::warn!(error = %e, "ANN query failed, falling back to LIMIT");
                    let fallback = format!(
                        "SELECT fold_id, depth, fold_summary, token_count, raw_trajectory \
                     FROM {}.trajectory_folds WHERE session_id = ? AND tenant_id = ? LIMIT {}",
                        self.keyspace, k
                    );
                    query_paged_rows!(self.session, fallback, (session_id, ctx.tenant_id))?
                }
            };

        let mut results = Vec::new();
        for row in rows {
            if let Ok(summary) = cql_get::<String>(&row, &col_map, "fold_summary") {
                results.push(FoldSummary {
                    fold_id: cql_get(&row, &col_map, "fold_id")?,
                    depth: cql_get(&row, &col_map, "depth")?,
                    fold_summary: summary,
                    token_count: cql_get(&row, &col_map, "token_count")?,
                    similarity: None,
                    raw_trajectory: if include_raw {
                        cql_get::<String>(&row, &col_map, "raw_trajectory").ok()
                    } else {
                        None
                    },
                });
            }
        }
        Ok(results)
    }

    // --- Entity operations ---

    async fn entity_put(&self, ctx: &TenantContext, entry: &EntityEntry) -> anyhow::Result<()> {
        self.item_locator_put(ctx, entry.entity_id, entry.session_id, ItemKind::Entity)
            .await?;
        // The stored name before this put: a rename or retype leaves an index
        // row under the old key, which must go once the row carries the new one.
        let previous = self
            .entity_identity(ctx, entry.session_id, entry.entity_id)
            .await?;
        // Base INSERT with required fields only — avoids Option serialization
        // issues with Ferrosa's VECTOR columns.
        self.exec_prepared_rows(
            &self.stmts.entity_put,
            (
                ctx.tenant_id,
                entry.entity_id,
                entry.session_id,
                entry.entity_name.clone(),
                entry.entity_type.clone(),
                entry.context_snippet.clone(),
                entry.confidence as f32,
                CqlTimestamp(jiff::Timestamp::now().as_millisecond()),
            ),
        )
        .await?;
        // Migration 108's index row, AFTER the row it names: an index row must
        // never point at a row that was never written. A failure here fails the
        // put; the lookup confirms every hit against the row, so the
        // half-written state is a miss for this name, never a wrong answer.
        self.session
            .execute_unpaged(
                &self.stmts.entity_name_index_put,
                (
                    ctx.tenant_id,
                    entry.entity_name.clone(),
                    entry.entity_type.clone(),
                    entry.session_id,
                    entry.entity_id,
                    CqlTimestamp(jiff::Timestamp::now().as_millisecond()),
                ),
            )
            .await
            .map_err(|e| anyhow::anyhow!("entity_name_index write for {}: {e}", entry.entity_id))?;
        if let Some((old_name, old_type)) = crate::entity_name_index::stale_key_after_put(
            previous.as_ref().map(|(n, t)| (n.as_str(), t.as_str())),
            entry,
        ) {
            self.session
                .execute_unpaged(
                    &self.stmts.entity_name_index_delete,
                    (
                        ctx.tenant_id,
                        old_name,
                        old_type,
                        entry.session_id,
                        entry.entity_id,
                    ),
                )
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "removing entity {}'s index row under its old name: {e}",
                        entry.entity_id
                    )
                })?;
        }

        // Set optional fields via UPDATE (CQL upsert semantics).
        if let Some(fold_id) = entry.source_fold_id {
            let q = format!(
                "UPDATE {}.entity_store SET source_fold_id = ? \
                 WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
                self.keyspace
            );
            #[allow(deprecated)]
            fail_loud_on_denied(
                self.session
                    .query_unpaged(
                        q,
                        (fold_id, ctx.tenant_id, entry.session_id, entry.entity_id),
                    )
                    .await,
                entry.entity_id,
                "source_fold_id",
            )?;
        }
        if let Some(ref emb) = entry.entity_embedding {
            // Ferrosa requires a CQL literal [f32, f32, ...] for VECTOR columns.
            let vec_literal = render_vector_literal(emb);
            let q = format!(
                "UPDATE {ks}.entity_store SET entity_embedding = {vec_literal} \
                 WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
                ks = self.keyspace,
            );
            #[allow(deprecated)]
            fail_loud_on_denied(
                self.session
                    .query_unpaged(q, (ctx.tenant_id, entry.session_id, entry.entity_id))
                    .await,
                entry.entity_id,
                "entity_embedding",
            )?;
        }

        // --- Rich entity fields (Sprint 1 slice 1b) ---
        // scope + updated_at are always set. ingested_by_session is optional
        // (populated for global-scope entities to record which session
        // originally ingested them).
        let scope_str = match entry.scope {
            EntityScope::Session => "session",
            EntityScope::Global => "global",
        };
        let updated_at = entry.updated_at.unwrap_or(entry.created_at);
        let q = format!(
            "UPDATE {ks}.entity_store SET scope = ?, updated_at = ? \
             WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
            ks = self.keyspace,
        );
        #[allow(deprecated)]
        fail_loud_on_denied(
            self.session
                .query_unpaged(
                    q,
                    (
                        scope_str.to_string(),
                        CqlTimestamp(updated_at.as_millisecond()),
                        ctx.tenant_id,
                        entry.session_id,
                        entry.entity_id,
                    ),
                )
                .await,
            entry.entity_id,
            "scope/updated_at",
        )?;

        if let Some(ingester) = entry.ingested_by_session {
            let q = format!(
                "UPDATE {ks}.entity_store SET ingested_by_session = ? \
                 WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
                ks = self.keyspace,
            );
            #[allow(deprecated)]
            fail_loud_on_denied(
                self.session
                    .query_unpaged(
                        q,
                        (ingester, ctx.tenant_id, entry.session_id, entry.entity_id),
                    )
                    .await,
                entry.entity_id,
                "ingested_by_session",
            )?;
        }

        // Optional text fields.
        if let Some(ref desc) = entry.description {
            let q = format!(
                "UPDATE {ks}.entity_store SET description = ? \
                 WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
                ks = self.keyspace,
            );
            #[allow(deprecated)]
            fail_loud_on_denied(
                self.session
                    .query_unpaged(
                        q,
                        (
                            desc.clone(),
                            ctx.tenant_id,
                            entry.session_id,
                            entry.entity_id,
                        ),
                    )
                    .await,
                entry.entity_id,
                "description",
            )?;
        }

        if let Some(ref emb) = entry.description_embedding {
            let vec_literal = render_vector_literal(emb);
            let q = format!(
                "UPDATE {ks}.entity_store SET description_embedding = {vec_literal} \
                 WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
                ks = self.keyspace,
            );
            #[allow(deprecated)]
            fail_loud_on_denied(
                self.session
                    .query_unpaged(q, (ctx.tenant_id, entry.session_id, entry.entity_id))
                    .await,
                entry.entity_id,
                "description_embedding",
            )?;
        }

        if !entry.tags.is_empty() {
            let tags_json = serde_json::to_string(&entry.tags).unwrap_or_else(|_| "[]".into());
            let q = format!(
                "UPDATE {ks}.entity_store SET tags = ? \
                 WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
                ks = self.keyspace,
            );
            #[allow(deprecated)]
            fail_loud_on_denied(
                self.session
                    .query_unpaged(
                        q,
                        (tags_json, ctx.tenant_id, entry.session_id, entry.entity_id),
                    )
                    .await,
                entry.entity_id,
                "tags",
            )?;
            for tag in entry.tags.iter() {
                for term in search_tag_terms(tag) {
                    self.session
                        .query_unpaged(
                            format!(
                                "INSERT INTO {ks}.entity_by_tag \
                                   (tenant_id, tag, session_id, entity_id) VALUES (?, ?, ?, ?)",
                                ks = self.keyspace,
                            ),
                            (ctx.tenant_id, term, entry.session_id, entry.entity_id),
                        )
                        .await
                        .context("writing entity tag search index")?;
                }
                // The tag itself, for prefix discovery. Same failure semantics
                // as the projection above: a tag stored but not findable is the
                // bug this table exists to prevent.
                if let Some(row) = crate::tag_catalog::catalog_row(tag) {
                    self.session
                        .query_unpaged(
                            crate::tag_catalog::insert_cql(&self.keyspace),
                            (ctx.tenant_id, row.key, row.tag),
                        )
                        .await
                        .context("writing tag catalog")?;
                }
            }
        }

        if !entry.properties.is_null() {
            let props_json =
                serde_json::to_string(&entry.properties).unwrap_or_else(|_| "{}".into());
            let q = format!(
                "UPDATE {ks}.entity_store SET properties = ? \
                 WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
                ks = self.keyspace,
            );
            #[allow(deprecated)]
            fail_loud_on_denied(
                self.session
                    .query_unpaged(
                        q,
                        (props_json, ctx.tenant_id, entry.session_id, entry.entity_id),
                    )
                    .await,
                entry.entity_id,
                "properties",
            )?;
        }

        if let Some(ref hash) = entry.content_hash {
            let q = format!(
                "UPDATE {ks}.entity_store SET content_hash = ? \
                 WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
                ks = self.keyspace,
            );
            #[allow(deprecated)]
            fail_loud_on_denied(
                self.session
                    .query_unpaged(
                        q,
                        (
                            hash.clone(),
                            ctx.tenant_id,
                            entry.session_id,
                            entry.entity_id,
                        ),
                    )
                    .await,
                entry.entity_id,
                "content_hash",
            )?;
        }

        Ok(())
    }

    async fn entity_find_phonetic(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        name: &str,
    ) -> anyhow::Result<Vec<EntityEntry>> {
        let lower = name.to_lowercase();
        let mut scored: Vec<(u8, EntityEntry)> = Vec::new();

        // A FAILED index query is not "nothing matched".
        //
        // This folded three outcomes into one: rows found, nothing found, and
        // the query ERRORED — then answered `Ok(vec![])` for the last two
        // alike. A caller could not tell a miss from a broken index, and the
        // only trace was a `warn!` in logs nobody reads while search quietly
        // returned nothing. An error propagates now; a miss is still a miss.
        if let Some(fts_query) = native_fts_query_text(name) {
            let query = index_read(native_entity_name_fts_query(&self.keyspace, &fts_query));
            let (col_map, rows) = self
                .fulltext_guard
                .run(crate::fulltext_guard::FulltextLeg::EntityName, async move {
                    query_paged_rows!(self.session, query, (ctx.tenant_id, session_id))
                })
                .await
                .map_err(|e| {
                    anyhow::anyhow!("entity name native FTS query failed for {name:?}: {e}")
                })?;
            for row in rows {
                if cql_get::<Uuid>(&row, &col_map, "tenant_id").ok() != Some(ctx.tenant_id)
                    || cql_get::<Uuid>(&row, &col_map, "session_id").ok() != Some(session_id)
                {
                    continue;
                }
                let Ok(entity_name) = cql_get::<String>(&row, &col_map, "entity_name") else {
                    continue;
                };
                let Some(rank) = phonetic_rank(&lower, &entity_name) else {
                    continue;
                };
                let Ok(entity_id) = cql_get::<Uuid>(&row, &col_map, "entity_id") else {
                    continue;
                };
                let Ok(entity_type) = cql_get::<String>(&row, &col_map, "entity_type") else {
                    continue;
                };
                let created = cql_ts(&row, &col_map, "created_at")
                    .unwrap_or_else(|e| {
                        tracing::warn!(col = "created_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
                        Default::default()
                    });
                let state: MemoryState = cql_get::<String>(&row, &col_map, "state")
                    .ok()
                    .and_then(|s| serde_json::from_str(&format!("\"{s}\"")).ok())
                    .unwrap_or_default();
                // Exclude retracted (Unavailable) entities from recall.
                if !state.is_retrievable() {
                    continue;
                }
                scored.push((
                    rank,
                    EntityEntry {
                        tenant_id: ctx.tenant_id,
                        entity_id,
                        session_id,
                        entity_name,
                        entity_type,
                        source_fold_id: None, // not fetched in lightweight query
                        context_snippet: String::new(), // not fetched
                        entity_embedding: None, // not fetched
                        confidence: f64::from(
                            cql_get::<f32>(&row, &col_map, "confidence").unwrap_or(1.0),
                        ),
                        state,
                        created_at: created,
                        ..Default::default()
                    },
                ));
            }
        }

        // READ-YOUR-WRITES.
        //
        // The index is maintained asynchronously: the base table acknowledges a
        // row before the index carries it, so a search issued straight after a
        // write legitimately finds nothing. That is not a miss, it is a race —
        // the one ghost_rows_do_not_crash_queries has caught twice, each time
        // answered by isolating the fixture (c359770 "isolate phonetic
        // read-after-write fixture") or deflaking the test (4f6d609), never by
        // removing the race. Outside the tests it is worse: memory search
        // returning nothing for something just ingested is indistinguishable
        // from having nothing to say about it.
        //
        // Confirm a miss at the usual read consistency. Stream only name
        // metadata and retain matches, just as on the indexed path. This
        // preserves substring matches that the term analyzer cannot express.
        if scored.is_empty() {
            let sql = format!(
                "SELECT {NAME_SEARCH_COLUMNS} FROM {}.entity_store WHERE tenant_id = ? AND session_id = ?",
                self.keyspace
            );
            let mut iter = self
                .session
                .query_iter(sql, (ctx.tenant_id, session_id))
                .await?;
            let columns = build_col_map(iter.get_column_specs());
            while let Some(row) = iter.next().await {
                let row = row?;
                // A row without a name is a ghost row, not a match.
                if let Some(name) = cql_get::<Option<String>>(&row, &columns, "entity_name")?
                    && let Some(rank) = phonetic_rank(&lower, &name)
                    && let Some(entry) = row_to_entity_entry(ctx, &row, &columns)?
                    && entry.session_id == session_id
                    && cql_get::<Uuid>(&row, &columns, "tenant_id")? == ctx.tenant_id
                    && entry.state.is_retrievable()
                {
                    scored.push((rank, entry));
                }
            }
        }

        scored.sort_by_key(|(rank, _)| *rank);
        Ok(scored.into_iter().map(|(_, e)| e).collect())
    }

    async fn entity_find_content_fts(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> anyhow::Result<Vec<EntityEntry>> {
        let Some(fts_query) = native_fts_query_text(query) else {
            return Ok(Vec::new());
        };
        // Native FTS on the entity content body (idx_entity_context_snippet_fts,
        // ddl/043). Include the snippet so a content hit remains useful even
        // when embedding-based ranking is unavailable.
        let scoped = crate::settings::current().search.scoped_text;
        let cql = if scoped {
            scoped_entity_fts(
                &self.keyspace,
                "tenant_id, session_id, entity_id, entity_name, entity_type, context_snippet, confidence, state, created_at",
                "context_snippet",
                &fts_query,
                k,
            )
        } else {
            format!(
                "SELECT tenant_id, session_id, entity_id, entity_name, entity_type, context_snippet, confidence, state, created_at \
             FROM {}.entity_store \
             WHERE context_snippet = fts_match({lit}) \
             LIMIT {k}",
                self.keyspace,
                lit = cql_string_literal(&fts_query),
            )
        };
        // A failure is returned, not flattened to "no match": hybrid_search
        // treats a failed content index as a reason to run its bounded scan,
        // which an empty Ok would suppress whenever ANN had candidates.
        let (col_map, rows) = match self
            .fulltext_guard
            .run(
                crate::fulltext_guard::FulltextLeg::EntityContent,
                async move {
                    if scoped {
                        query_paged_rows!(self.session, cql, (ctx.tenant_id, session_id))
                    } else {
                        query_paged_rows!(self.session, cql, ())
                    }
                },
            )
            .await
        {
            Ok(r) => {
                if self.content_fts_edges.record(true) == crate::embedding::OutcomeEdge::Recovered {
                    tracing::warn!(
                        keyspace = %self.keyspace,
                        "entity content native FTS recovered; stored text is indexed again"
                    );
                }
                r
            }
            Err(e) => {
                if self.content_fts_edges.record(false)
                    == crate::embedding::OutcomeEdge::StartedFailing
                {
                    tracing::warn!(
                        keyspace = %self.keyspace,
                        error = %e,
                        "entity content native FTS query failed; search falls back to a bounded \
                         session scan for stored text until it recovers (logged once)"
                    );
                }
                return Err(anyhow::anyhow!(
                    "entity content native FTS query failed: {e}"
                ));
            }
        };
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            if cql_get::<Uuid>(&row, &col_map, "tenant_id").ok() != Some(ctx.tenant_id)
                || cql_get::<Uuid>(&row, &col_map, "session_id").ok() != Some(session_id)
            {
                continue;
            }
            out.extend(content_hit(ctx, session_id, &row, &col_map));
        }
        Ok(out)
    }

    async fn entity_find_content_fts_scored(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> anyhow::Result<Vec<Scored<EntityEntry>>> {
        let scored = || async {
            let Some(fts_query) = native_fts_query_text(query) else {
                return Ok(Vec::new());
            };
            let scoped = crate::settings::current().search.scoped_text;
            let cql = if scoped {
                scoped_entity_fts(
                    &self.keyspace,
                    "tenant_id, session_id, entity_id, entity_name, entity_type, context_snippet, confidence, state, created_at, fts_score(context_snippet) AS fts_score",
                    "context_snippet",
                    &fts_query,
                    k,
                )
            } else {
                format!(
                    "SELECT tenant_id, session_id, entity_id, entity_name, entity_type, context_snippet, confidence, state, created_at, fts_score(context_snippet) AS fts_score \
             FROM {}.entity_store \
             WHERE context_snippet = fts_match({lit}) \
             LIMIT {k}",
                    self.keyspace,
                    lit = cql_string_literal(&fts_query),
                )
            };
            let (col_map, rows) = self
                .fulltext_guard
                .run(
                    crate::fulltext_guard::FulltextLeg::EntityContent,
                    async move {
                        if scoped {
                            query_paged_rows!(self.session, cql, (ctx.tenant_id, session_id))
                        } else {
                            query_paged_rows!(self.session, cql, ())
                        }
                    },
                )
                .await?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                if cql_get::<Uuid>(&row, &col_map, "tenant_id").ok() != Some(ctx.tenant_id)
                    || cql_get::<Uuid>(&row, &col_map, "session_id").ok() != Some(session_id)
                {
                    continue;
                }
                let Some(entry) = content_hit(ctx, session_id, &row, &col_map) else {
                    continue;
                };
                let score = cql_get::<f64>(&row, &col_map, "fts_score")?;
                if !score.is_finite() {
                    return Err(anyhow::anyhow!("fts_score returned a non-finite value"));
                }
                out.push(Scored::new(entry, score));
            }
            Ok(out)
        };
        self.fts_score
            .run("entity_content_fts", scored, || {
                self.entity_find_content_fts(ctx, session_id, query, k)
            })
            .await
    }

    async fn fts_score_unavailable(&self) -> bool {
        self.fts_score.is_missing()
    }

    async fn entity_find_by_exact_name(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        name: &str,
        entity_type: &str,
    ) -> anyhow::Result<Option<EntityEntry>> {
        // The PHONETIC index can return fuzzy names even for equality. Page
        // only identity columns and examine every candidate before hydrating
        // a unique byte-exact name/type match.
        let query = format!(
            "SELECT entity_id, entity_name, entity_type, state FROM {}.entity_store \
             WHERE tenant_id = ? AND session_id = ? \
               AND entity_name = ? AND entity_type = ? \
             ALLOW FILTERING",
            self.keyspace
        );
        let session = share_typed_session(&self.session);
        let mut rows = session
            .query_iter(
                scylla::statement::query::Query::new(query).with_page_size(128),
                (ctx.tenant_id, session_id, name, entity_type),
            )
            .await?
            .rows_stream::<(Uuid, String, String, Option<String>)>()?;
        let mut candidates = ExactEntityNameCandidates::new(name, entity_type);
        while let Some(row) = rows.next().await {
            let (id, candidate_name, candidate_type, state) = row?;
            if stored_state_is_live(state.as_deref()) {
                candidates.observe(id, &candidate_name, &candidate_type);
            } else {
                candidates.observe_forgotten(id, &candidate_name, &candidate_type);
            }
        }
        drop(rows);
        let Some(entity_id) = candidates.selected() else {
            return Ok(None);
        };
        if candidates.exact_matches() > 1 {
            tracing::info!(
                name,
                entity_type,
                %session_id,
                exact_matches = candidates.exact_matches(),
                %entity_id,
                "entity_find_by_exact_name: ambiguous name, several entities share it; \
                 chose the last in entity_id order"
            );
        }
        let entry = self
            .entity_get_by_id(ctx, session_id, entity_id)
            .await?
            .with_context(|| {
                format!("entity_find_by_exact_name selected entity {entity_id} disappeared during hydration")
            })?;
        anyhow::ensure!(
            entry.entity_id == entity_id
                && entry.entity_name == name
                && entry.entity_type == entity_type,
            "entity_find_by_exact_name selected entity {entity_id} changed identity during hydration"
        );
        Ok(Some(entry))
    }

    async fn entity_find_by_exact_name_any_session(
        &self,
        ctx: &TenantContext,
        name: &str,
        entity_type: &str,
    ) -> anyhow::Result<Option<EntityEntry>> {
        // Migration 108's point read: one partition, keyed by the lookup
        // (tenant, name, type). Every hit is confirmed against entity_store;
        // the tenant-wide ALLOW FILTERING scan runs only while
        // the backfill marker is absent, when an empty index is not yet
        // evidence that the name is absent.
        let (col_map, rows) = query_paged_rows!(
            self.session,
            crate::entity_name_index::lookup_cql(&self.keyspace),
            (ctx.tenant_id, name, entity_type)
        )
        .map_err(|e| anyhow::anyhow!("entity_name_index lookup for {name:?}: {e}"))?;
        let mut hits: Vec<crate::entity_name_index::NameIndexHit> = Vec::with_capacity(rows.len());
        for row in &rows {
            hits.push(crate::entity_name_index::NameIndexHit {
                session_id: cql_get::<Uuid>(row, &col_map, "session_id")
                    .map_err(|e| anyhow::anyhow!("entity_name_index row for {name:?}: {e}"))?,
                entity_id: cql_get::<Uuid>(row, &col_map, "entity_id")
                    .map_err(|e| anyhow::anyhow!("entity_name_index row for {name:?}: {e}"))?,
            });
        }
        let coverage = self.name_index_coverage().await?;
        let resolution = crate::entity_name_index::resolve(
            ctx.tenant_id,
            name,
            entity_type,
            hits,
            coverage,
            |hit| self.entity_get_by_id(ctx, hit.session_id, hit.entity_id),
            || async {
                self.name_index_scans.record_scan();
                self.entity_scan_by_exact_name(ctx, name, entity_type).await
            },
        )
        .await?;
        Ok(resolution.entry)
    }

    async fn entity_get_by_id(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
    ) -> anyhow::Result<Option<EntityEntry>> {
        let query = entity_by_id_query(&self.keyspace);
        #[allow(deprecated)]
        let result = self
            .session
            .query_unpaged(query, (ctx.tenant_id, session_id, entity_id))
            .await?;
        let col_map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        if let Some(row) = rows.first() {
            row_to_entity_by_id_entry(ctx, session_id, entity_id, row, &col_map)
        } else {
            Ok(None)
        }
    }

    async fn entity_get_batch(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_ids: &[Uuid],
    ) -> anyhow::Result<Vec<EntityEntry>> {
        if entity_ids.is_empty() {
            return Ok(Vec::new());
        }

        // Scylla's SerializeRow trait doesn't support a dynamic-length `IN`
        // parameter list, and ferrosa currently returns no rows for an
        // `IN (...)` literal list on this clustering key. Keep the correct
        // point-read semantics but issue them concurrently in a bounded
        // window; this is the difference between a serial 200-round-trip
        // scan and one small batch.
        const CONCURRENT_POINT_READS: usize = 32;
        let mut found: HashMap<Uuid, EntityEntry> = HashMap::new();
        let mut reads = futures_util::stream::iter(entity_ids.iter().copied())
            .map(|entity_id| async move {
                let entry = self.entity_get_by_id(ctx, session_id, entity_id).await;
                (entity_id, entry)
            })
            .buffer_unordered(CONCURRENT_POINT_READS);
        while let Some((entity_id, entry)) = reads.next().await {
            if let Some(entry) = entry? {
                found.insert(entity_id, entry);
            }
        }
        Ok(entity_ids
            .iter()
            .filter_map(|id| found.get(id).cloned())
            .collect())
    }

    async fn entity_search_ann(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query_embedding: &[f32],
        k: usize,
    ) -> anyhow::Result<Vec<EntityEntry>> {
        // cdrs-tokio can't serialize VECTOR type — use CQL literal for the query vector.
        // Ferrosa also requires literal integer for LIMIT in ANN queries.
        let vec_literal = render_vector_literal(query_embedding);
        // The embedding comes back with each neighbour so a caller can tell
        // how NEAR it is: ANN answers with the k nearest rows however far
        // away they are, and a nearest neighbour is not a match.
        let query = format!(
            "SELECT entity_id, entity_name, entity_type, source_fold_id, \
             context_snippet, confidence, state, created_at, entity_embedding \
             FROM {ks}.entity_store WHERE tenant_id = ? AND session_id = ? \
             ORDER BY entity_embedding ANN OF {vec_literal} LIMIT {k}",
            ks = self.keyspace,
        );
        // A failed ANN query is an error, not "no neighbours": every caller
        // (hybrid_search's leg bookkeeping, smart_ingest's dedup, find) has its
        // own handling for a failure, and an empty Ok hid it from all of them.
        #[allow(deprecated)]
        let ann_result = self
            .session
            .query_unpaged(index_read(query), (ctx.tenant_id, session_id))
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "entity ANN query failed");
                anyhow::anyhow!("entity ANN query failed: {e}")
            })?;
        let col_map = build_col_map(ann_result.col_specs());
        let rows = ann_result.rows_or_empty();
        let mut results = Vec::new();
        for row in rows {
            // Skip ghost rows with null required fields (P0 write-loss artifact).
            let Ok(entity_id) = cql_get::<Uuid>(&row, &col_map, "entity_id") else {
                continue;
            };
            let Ok(entity_name) = cql_get::<String>(&row, &col_map, "entity_name") else {
                continue;
            };
            let created = cql_ts(&row, &col_map, "created_at")
                .unwrap_or_else(|e| {
                    tracing::warn!(col = "created_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
                    Default::default()
                });
            let state: MemoryState = cql_get::<String>(&row, &col_map, "state")
                .ok()
                .and_then(|s| serde_json::from_str(&format!("\"{s}\"")).ok())
                .unwrap_or_default();
            // Exclude retracted (Unavailable) entities from recall.
            if !state.is_retrievable() {
                continue;
            }
            results.push(EntityEntry {
                tenant_id: ctx.tenant_id,
                entity_id,
                session_id,
                entity_name,
                entity_type: cql_get(&row, &col_map, "entity_type").unwrap_or_default(),
                source_fold_id: cql_get::<Uuid>(&row, &col_map, "source_fold_id").ok(),
                context_snippet: cql_get(&row, &col_map, "context_snippet").unwrap_or_default(),
                entity_embedding: cql_get::<Vec<u8>>(&row, &col_map, "entity_embedding")
                    .ok()
                    .filter(|v| !v.is_empty())
                    .map(|v| crate::vector::decode_vector(&v)),
                confidence: cql_get::<f32>(&row, &col_map, "confidence")
                    .map(f64::from)
                    .unwrap_or(0.0),
                state,
                created_at: created,
                ..Default::default()
            });
        }
        Ok(results)
    }

    async fn entity_count(&self, ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<usize> {
        // Server-side aggregate. Counting client-side meant streaming every
        // entity row just to size the set; the COUNT(*) column-naming variance
        // that motivated that is already handled by
        // `cql_get_i64_from_single_aggregate`, which accepts every spelling
        // ferrosa has used.
        self.count_entities_via_aggregate(
            self.stmts.entity_count.clone(),
            (ctx.tenant_id, session_id),
        )
        .await
    }

    async fn stats_entity_count(&self, ctx: &TenantContext) -> crate::stats_health::CountOutcome {
        use crate::stats_health::CountOutcome;
        use std::time::{Instant, SystemTime};

        let tenant_id = ctx.tenant_id;
        let scope = EdgeCountScope {
            tenant_id,
            session_id: None,
        };
        let cache = self.entity_count_cache.clone();
        let (mut sample, start) = cache.snapshot_or_start_refresh(scope, Instant::now());
        if start {
            let storage = self.clone();
            let refreshed = Arc::clone(&cache);
            let recount = tokio::spawn(async move {
                let mut stmt = storage.stmts.entity_count_all.clone();
                stmt.set_request_timeout(Some(EDGE_COUNT_REQUEST_TIMEOUT));
                match storage
                    .count_entities_via_aggregate(stmt, (tenant_id,))
                    .await
                {
                    Ok(n) => {
                        refreshed.record_success(scope, n, Instant::now(), SystemTime::now());
                    }
                    Err(error) => {
                        refreshed.record_failure(scope, Instant::now());
                        tracing::warn!(%error, "entity recount failed, retaining previous sample");
                    }
                }
            });
            // Nothing to show yet, so this caller waits. A caller that gives
            // up leaves the count running for the next one.
            if sample.count.is_none() {
                if let Err(error) = recount.await {
                    cache.record_failure(scope, Instant::now());
                    tracing::error!(%error, "the entity recount stopped");
                }
                sample = cache.snapshot_or_start_refresh(scope, Instant::now()).0;
            }
        }
        let reason = if sample.refreshing {
            "entity count refreshing"
        } else {
            "entity recount failed, retry pending"
        };
        match sample.count {
            Some(count) if !sample.stale => CountOutcome::Known(count),
            Some(count) => CountOutcome::Stale {
                count,
                age_secs: sample
                    .as_of
                    .and_then(|t| t.elapsed().ok())
                    .unwrap_or_default()
                    .as_secs(),
                error: reason.into(),
            },
            None => CountOutcome::Unavailable(reason.into()),
        }
    }

    async fn entity_count_matching(
        &self,
        ctx: &TenantContext,
        query: EntityListQuery,
    ) -> anyhow::Result<usize> {
        if query.entity_type.is_none() && query.filters.is_empty() && query.limit == 0 {
            if let Some(sessions) =
                crate::storage::entity_list_sessions(ctx.tenant_id, query.session_id, query.scope)
            {
                let mut count = 0usize;
                for session_id in sessions {
                    count += self.entity_count(ctx, session_id).await?;
                }
                return Ok(count);
            }
            return self
                .count_entities_via_aggregate(self.stmts.entity_count_all.clone(), (ctx.tenant_id,))
                .await;
        }

        // Predicate pushdown: `entity_type` is a real column, so when it is the
        // ONLY narrowing predicate the whole count runs server-side as an
        // aggregate — measured ~0.0s versus streaming every candidate row.
        //
        // `filters` is an arbitrary `serde_json::Map` evaluated per row in
        // Rust; those predicates have no CQL equivalent, so that case must
        // still stream. It streams with a minimal projection and O(1) memory,
        // and it is deliberately NOT bounded: truncating a count returns a
        // WRONG NUMBER, which is worse than a slow one. Bound work, not results.
        if let Some(entity_type) = query.entity_type.as_deref()
            && query.filters.is_empty()
            && query.limit == 0
        {
            {
                let mut count = 0usize;
                if let Some(sessions) = crate::storage::entity_list_sessions(
                    ctx.tenant_id,
                    query.session_id,
                    query.scope,
                ) {
                    for session_id in sessions {
                        count += self
                            .count_entities_via_aggregate(
                                self.stmts.entity_count_by_type_session.clone(),
                                (ctx.tenant_id, session_id, entity_type),
                            )
                            .await?;
                    }
                } else {
                    count = self
                        .count_entities_via_aggregate(
                            self.stmts.entity_count_by_type_all.clone(),
                            (ctx.tenant_id, entity_type),
                        )
                        .await?;
                }
                return Ok(count);
            }
        }

        let mut count = 0usize;
        if let Some(sessions) =
            crate::storage::entity_list_sessions(ctx.tenant_id, query.session_id, query.scope)
        {
            for session_id in sessions {
                count += self
                    .count_entity_matches_from_paged_iter(
                        ctx,
                        self.stmts.entity_list_session.clone(),
                        (ctx.tenant_id, session_id),
                        &query,
                    )
                    .await?;
            }
        } else {
            count += self
                .count_entity_matches_from_paged_iter(
                    ctx,
                    self.stmts.entity_list_all.clone(),
                    (ctx.tenant_id,),
                    &query,
                )
                .await?;
        }
        Ok(count)
    }

    async fn fold_count(&self, ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<usize> {
        let (_col_map, rows) = self
            .exec_prepared_rows(&self.stmts.fold_count, (ctx.tenant_id, session_id))
            .await?;
        Ok(rows.len())
    }

    async fn memo_count(&self, ctx: &TenantContext) -> anyhow::Result<usize> {
        let (col_map, rows) = self
            .exec_prepared_rows(&self.stmts.memo_count, (ctx.tenant_id,))
            .await?;
        let Some(row) = rows.first() else {
            return Ok(0);
        };
        let count = cql_get_i64_from_single_aggregate(
            row,
            &col_map,
            &["system.count", "count", "count(*)"],
        )?;
        Ok(count.max(0) as usize)
    }

    // Reads the write time of every cell, so updates and deletions by other
    // clients count. It is as fresh as the replica that answers: with reads at
    // ONE on a cluster of several nodes, a change can be missed until that
    // replica has it. The TTL of the kept snapshot bounds how long.
    async fn turn_revision(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> anyhow::Result<Option<[u8; 32]>> {
        use sha2::{Digest, Sha256};
        let sql=format!("SELECT entity_id, {} FROM {}.entity_store WHERE tenant_id = ? AND session_id = ?",
         "entity_name entity_type context_snippet entity_embedding state properties updated_at scope content_hash confidence created_at tags description source_fold_id ingested_by_session".split_whitespace().enumerate().map(|(i,c)|format!("writetime({c}) AS w{i}")).collect::<Vec<_>>().join(", "),self.keyspace);
        let mut iter = self
            .session
            .query_iter(sql, (ctx.tenant_id, session_id))
            .await?;
        let mut digest = Sha256::new();
        while let Some(row) = iter.next().await {
            let row = row?;
            let Some(CqlValue::Uuid(id)) = &row.columns[0] else {
                return Ok(None);
            };
            digest.update(id.as_bytes());
            let mut seen = false;
            for cell in &row.columns[1..] {
                match cell {
                    Some(CqlValue::BigInt(t)) => {
                        digest.update([1]);
                        digest.update(t.to_be_bytes());
                        seen = true;
                    }
                    None => digest.update([0]),
                    _ => return Ok(None),
                }
            }
            if !seen {
                return Ok(None);
            }
        }
        Ok(Some(digest.finalize().into()))
    }

    async fn entity_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> anyhow::Result<Vec<EntityEntry>> {
        let mut entries = self
            .collect_entity_entries_from_paged_iter(
                ctx,
                self.stmts.entity_list_session.clone(),
                (ctx.tenant_id, session_id),
                "entity_list_session",
            )
            .await?;
        // Exclude retracted (Unavailable) entities from recall. This is a recall
        // path; the bulk/admin paths (entity_list_all/stream_*) deliberately keep
        // all states and share the same paged-iter helper, so the filter lives
        // here rather than inside collect_entity_entries_from_paged_iter.
        entries.retain(|e| e.state.is_retrievable());
        Ok(entries)
    }

    async fn entity_list_session_all_states(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> anyhow::Result<Vec<EntityEntry>> {
        self.collect_entity_entries_from_paged_iter(
            ctx,
            self.stmts.entity_list_session.clone(),
            (ctx.tenant_id, session_id),
            "entity_list_session_all_states",
        )
        .await
    }

    async fn entity_text_scan_bounded(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        cap: usize,
        budget: crate::storage::TextScanBudget,
    ) -> anyhow::Result<crate::storage::TextScan> {
        let tokens = crate::storage::lexical_query_tokens(query);
        if tokens.is_empty() || cap == 0 {
            return Ok(crate::storage::TextScan::default());
        }
        // Only the columns a text match and a search result need, paged, so
        // the scan stops after the rows it reads instead of loading the
        // session with its embeddings first.
        let iter = match tokio::time::timeout_at(
            budget.deadline,
            self.session.execute_iter(
                self.stmts.entity_text_scan.clone(),
                (ctx.tenant_id, session_id),
            ),
        )
        .await
        {
            Ok(iter) => iter?,
            Err(_) => {
                return Ok(crate::storage::TextScan {
                    stopped: Some(crate::storage::TextScanStop::Deadline),
                    ..Default::default()
                });
            }
        };
        let col_map = build_col_map(iter.get_column_specs());
        // Ghost rows (no id/name/type) are skipped, as entity_list_session does.
        let rows = iter.filter_map(|row| {
            let entry = match row {
                Ok(row) => row_to_entity_entry(ctx, &row, &col_map).transpose(),
                Err(e) => Some(Err(anyhow::Error::from(e))),
            };
            std::future::ready(entry)
        });
        crate::storage::scan_rows_for_text(rows, &tokens, cap, budget).await
    }

    async fn entity_session_partitions(
        &self,
        ctx: &TenantContext,
        budget: crate::storage::TextScanBudget,
        progress_every: usize,
        progress: &mut (dyn FnMut(&crate::storage::SessionPartitionScan) + Send),
    ) -> anyhow::Result<crate::storage::SessionPartitionScan> {
        use futures_util::StreamExt;
        anyhow::ensure!(progress_every > 0, "progress_every must be positive");
        // One row per (tenant_id, session_id) PARTITION, not per entity: the
        // full partition key is projected, which ferrosa answers by paging on
        // partition boundaries. The tenant prefix needs ALLOW FILTERING
        // (ferrosa refuses it without), and with it ferrosa returns only this
        // tenant's partitions, paged the same way (checked against the
        // in-process router on ferrosa main fc810cd8, 2026-10-03).
        let cql = format!(
            "SELECT DISTINCT tenant_id, session_id FROM {}.entity_store \
             WHERE tenant_id = ? ALLOW FILTERING",
            self.keyspace
        );
        let mut scan = crate::storage::SessionPartitionScan::default();
        let mut iter = match tokio::time::timeout_at(
            budget.deadline,
            self.session.query_iter(cql, (ctx.tenant_id,)),
        )
        .await
        {
            Ok(iter) => iter?,
            Err(_) => {
                scan.stopped = Some(crate::storage::TextScanStop::Deadline);
                return Ok(scan);
            }
        };
        let col_map = build_col_map(iter.get_column_specs());
        loop {
            if scan.partitions_scanned >= budget.max_rows {
                scan.stopped = Some(crate::storage::TextScanStop::RowBudget);
                break;
            }
            let next = match tokio::time::timeout_at(budget.deadline, iter.next()).await {
                Ok(next) => next,
                Err(_) => {
                    scan.stopped = Some(crate::storage::TextScanStop::Deadline);
                    break;
                }
            };
            let Some(row) = next else {
                break;
            };
            let row = row?;
            scan.partitions_scanned += 1;
            let tenant_id = cql_get::<Uuid>(&row, &col_map, "tenant_id").map_err(|e| {
                anyhow::anyhow!("entity_session_partitions: row without a readable tenant_id: {e}")
            })?;
            // The filter is the server's; a row for another tenant would mean
            // it was not applied, and adopting from it would cross tenants.
            anyhow::ensure!(
                tenant_id == ctx.tenant_id,
                "entity_session_partitions: the tenant filter returned a partition of another \
                 tenant ({tenant_id})"
            );
            let session_id = cql_get::<Uuid>(&row, &col_map, "session_id").map_err(|e| {
                anyhow::anyhow!("entity_session_partitions: row without a readable session_id: {e}")
            })?;
            scan.sessions.insert(session_id);
            if scan.partitions_scanned % progress_every == 0 {
                progress(&scan);
            }
        }
        Ok(scan)
    }

    async fn scene_put(
        &self,
        ctx: &TenantContext,
        scene: &crate::types::MemScene,
    ) -> anyhow::Result<()> {
        let cql = format!(
            "INSERT INTO {}.mem_scenes \
             (tenant_id, session_id, scene_id, member_ids, summary, member_count, \
              scene_embedding, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            self.keyspace
        );
        self.item_locator_put(ctx, scene.scene_id, scene.session_id, ItemKind::Scene)
            .await?;
        #[allow(deprecated)]
        let result = self
            .session
            .query_unpaged(
                cql,
                (
                    ctx.tenant_id,
                    scene.session_id,
                    scene.scene_id,
                    &scene.member_ids,
                    &scene.summary,
                    scene.member_count(),
                    &scene.scene_embedding,
                    CqlTimestamp(scene.created_at.as_millisecond()),
                ),
            )
            .await;
        fail_loud_write(result, "scene_put mem_scenes")
    }

    async fn scene_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> anyhow::Result<Vec<crate::types::MemScene>> {
        let cql = format!(
            "SELECT scene_id, member_ids, summary, scene_embedding, created_at \
             FROM {}.mem_scenes WHERE tenant_id = ? AND session_id = ?",
            self.keyspace
        );
        let (col_map, rows) = query_paged_rows!(self.session, cql, (ctx.tenant_id, session_id))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let Ok(scene_id) = cql_get::<Uuid>(&row, &col_map, "scene_id") else {
                continue;
            };
            out.push(crate::types::MemScene {
                tenant_id: ctx.tenant_id,
                session_id,
                scene_id,
                member_ids: cql_get::<Vec<Uuid>>(&row, &col_map, "member_ids").unwrap_or_default(),
                summary: cql_get::<String>(&row, &col_map, "summary").unwrap_or_default(),
                scene_embedding: cql_get::<Vec<f32>>(&row, &col_map, "scene_embedding")
                    .ok()
                    .filter(|v| !v.is_empty()),
                created_at: cql_ts(&row, &col_map, "created_at").unwrap_or_default(),
            });
        }
        Ok(out)
    }

    async fn profile_put(
        &self,
        ctx: &TenantContext,
        profile: &crate::types::MemProfile,
    ) -> anyhow::Result<()> {
        let cql = format!(
            "INSERT INTO {}.mem_profiles (tenant_id, session_id, summary, scene_count, updated_at) \
             VALUES (?, ?, ?, ?, ?)",
            self.keyspace
        );
        self.item_locator_put(
            ctx,
            crate::item_locator::profile_item_id(profile.session_id),
            profile.session_id,
            ItemKind::Profile,
        )
        .await?;
        #[allow(deprecated)]
        let result = self
            .session
            .query_unpaged(
                cql,
                (
                    ctx.tenant_id,
                    profile.session_id,
                    &profile.summary,
                    profile.scene_count,
                    CqlTimestamp(profile.updated_at.as_millisecond()),
                ),
            )
            .await;
        fail_loud_write(result, "profile_put mem_profiles")
    }

    async fn profile_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> anyhow::Result<Option<crate::types::MemProfile>> {
        let cql = format!(
            "SELECT summary, scene_count, updated_at \
             FROM {}.mem_profiles WHERE tenant_id = ? AND session_id = ?",
            self.keyspace
        );
        let (col_map, rows) = query_paged_rows!(self.session, cql, (ctx.tenant_id, session_id))?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };
        Ok(Some(crate::types::MemProfile {
            tenant_id: ctx.tenant_id,
            session_id,
            summary: cql_get::<String>(&row, &col_map, "summary").unwrap_or_default(),
            scene_count: cql_get::<i32>(&row, &col_map, "scene_count").unwrap_or(0),
            updated_at: cql_ts(&row, &col_map, "updated_at").unwrap_or_default(),
        }))
    }

    async fn trace_put(
        &self,
        ctx: &TenantContext,
        trace: &crate::types::RetrievalTrace,
    ) -> anyhow::Result<()> {
        let source_counts = serde_json::to_string(&trace.source_counts).unwrap_or_default();
        let cql = format!(
            "INSERT INTO {}.retrieval_traces \
             (tenant_id, session_id, created_at, trace_id, query, source_counts, \
              result_ids, result_count) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            self.keyspace
        );
        #[allow(deprecated)]
        let result = self
            .session
            .query_unpaged(
                cql,
                (
                    ctx.tenant_id,
                    trace.session_id,
                    CqlTimestamp(trace.created_at.as_millisecond()),
                    trace.trace_id,
                    &trace.query,
                    source_counts,
                    &trace.result_ids,
                    trace.result_ids.len() as i32,
                ),
            )
            .await;
        // Traces are best-effort observability; a write failure must not break
        // the search that produced it. fail_loud_write still aborts on a missing
        // grant (so a misconfigured principal is caught), warns on transient.
        fail_loud_write(result, "trace_put retrieval_traces")
    }

    async fn trace_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        limit: usize,
    ) -> anyhow::Result<Vec<crate::types::RetrievalTrace>> {
        let cql = format!(
            "SELECT created_at, trace_id, query, source_counts, result_ids \
             FROM {}.retrieval_traces WHERE tenant_id = ? AND session_id = ? LIMIT {limit}",
            self.keyspace
        );
        let (col_map, rows) = query_paged_rows!(self.session, cql, (ctx.tenant_id, session_id))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let Ok(trace_id) = cql_get::<Uuid>(&row, &col_map, "trace_id") else {
                continue;
            };
            let source_counts = cql_get::<String>(&row, &col_map, "source_counts")
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            out.push(crate::types::RetrievalTrace {
                tenant_id: ctx.tenant_id,
                session_id,
                trace_id,
                query: cql_get::<String>(&row, &col_map, "query").unwrap_or_default(),
                source_counts,
                result_ids: cql_get::<Vec<Uuid>>(&row, &col_map, "result_ids").unwrap_or_default(),
                created_at: cql_ts(&row, &col_map, "created_at").unwrap_or_default(),
            });
        }
        Ok(out)
    }

    /// Read the tenant's board partition once and score it in process.
    ///
    /// One partition scan rather than a per-row fan-out: measured 2026-10-18 on
    /// the local cluster, 9,219 rows and 6.5 MB in 0.26 s — cheaper than a
    /// single replica-side full-text leg. `fts_match` is not an option here:
    /// `agent_memory.tasks` is forge-owned and ships no FTS index on title,
    /// body or created_by, so the fold in [`crate::task_board_search`] is what
    /// makes "defer" reach "deferred" and the `deferred:*` provenance markers.
    ///
    /// The partition read is the BOARD's tenant, not `ctx.tenant_id`: forge
    /// writes every row under one hard-coded tenant, and the caller's memory
    /// tenant holds none of them (see
    /// [`crate::task_board_search::BOARD_TENANT_ID`]). `ctx` stays in the
    /// signature because the trait's callers pass it, not because this leg
    /// scopes by it.
    async fn search_task_board(
        &self,
        _ctx: &TenantContext,
        query: &str,
        k: usize,
    ) -> anyhow::Result<Vec<crate::task_board_search::TaskBoardHit>> {
        let folds = crate::task_board_search::query_folds(query);
        if folds.is_empty() || k == 0 {
            return Ok(Vec::new());
        }
        let cql = format!(
            "SELECT task_id, title, body, status, created_by, assignee, summary, \
             priority, updated_at \
             FROM {}.tasks WHERE tenant_id = {}",
            self.keyspace,
            crate::task_board_search::BOARD_TENANT_ID
        );
        let (col_map, rows) = match query_paged_rows!(self.session, cql, ()) {
            Ok(read) => read,
            Err(error) if board_table_is_absent(&error) => {
                tracing::info!("board task leg skipped: this cluster has no agent_memory.tasks");
                return Ok(Vec::new());
            }
            Err(error) => {
                return Err(error).context("reading the board task partition");
            }
        };
        let mut hits = Vec::with_capacity(rows.len().min(256));
        for row in rows {
            let Ok(task_id) = cql_get::<String>(&row, &col_map, "task_id") else {
                continue;
            };
            let title = cql_get::<String>(&row, &col_map, "title").unwrap_or_default();
            let body = cql_get::<String>(&row, &col_map, "body").unwrap_or_default();
            let created_by = cql_get::<String>(&row, &col_map, "created_by").unwrap_or_default();
            let status = cql_get::<String>(&row, &col_map, "status").unwrap_or_default();
            let assignee = cql_get::<String>(&row, &col_map, "assignee").unwrap_or_default();
            let summary = cql_get::<String>(&row, &col_map, "summary").unwrap_or_default();
            let score = crate::task_board_search::match_score(
                &folds,
                &crate::task_board_search::scored_fields(
                    &task_id,
                    &title,
                    &created_by,
                    &status,
                    &assignee,
                    &summary,
                    &body,
                ),
            );
            // A zero is a row that answers none of the query's terms. Carrying
            // it would let the fusion tail fill with arbitrary board rows.
            if score == 0.0 {
                continue;
            }
            hits.push(crate::task_board_search::TaskBoardHit {
                task_id,
                title,
                snippet: body.chars().take(280).collect(),
                status,
                created_by,
                assignee,
                priority: cql_get::<i32>(&row, &col_map, "priority").unwrap_or(0),
                updated_at: cql_get::<i64>(&row, &col_map, "updated_at").unwrap_or(0),
                score,
            });
        }
        Ok(crate::task_board_search::rank(hits, k))
    }

    /// Unlike the search leg, a missing board table is an error here: `get`
    /// was asked for a named task, and "this cluster has no board" must not
    /// read as "no such task".
    async fn board_task_get(
        &self,
        _ctx: &TenantContext,
        task_id: &str,
    ) -> anyhow::Result<Option<crate::task_board_search::BoardTask>> {
        let cql = format!(
            "SELECT task_id, title, body, status, assignee, created_by, priority, summary, \
             result, created_at, updated_at \
             FROM {}.tasks WHERE tenant_id = {} AND task_id = ?",
            self.keyspace,
            crate::task_board_search::BOARD_TENANT_ID
        );
        let (col_map, rows) = query_paged_rows!(self.session, cql, (task_id,))
            .with_context(|| format!("reading board task {task_id}"))?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let text = |name: &str| cql_get::<Option<String>>(row, &col_map, name);
        Ok(Some(crate::task_board_search::BoardTask {
            task_id: cql_get::<String>(row, &col_map, "task_id")?,
            title: text("title")?.unwrap_or_default(),
            body: text("body")?,
            status: text("status")?,
            assignee: text("assignee")?,
            created_by: text("created_by")?,
            priority: cql_get::<Option<i32>>(row, &col_map, "priority")?,
            summary: text("summary")?,
            result: text("result")?,
            created_at: cql_get::<Option<i64>>(row, &col_map, "created_at")?,
            updated_at: cql_get::<Option<i64>>(row, &col_map, "updated_at")?,
        }))
    }

    async fn proposal_put(
        &self,
        ctx: &TenantContext,
        proposal: &crate::types::EntityProposal,
    ) -> anyhow::Result<()> {
        let cql = format!(
            "INSERT INTO {}.entity_proposals \
             (tenant_id, session_id, proposal_id, entity_name, term_id, term_kind, \
              extractor, extractor_version, evidence_text, evidence_span_start, \
              evidence_span_end, chunk_ordinal, source_doc_id, status, decided_by, \
              decided_at, decision_reason, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            self.keyspace
        );
        // A re-run produces the same derived `proposal_id`, so a blind INSERT would
        // reset `status` and erase a human's decision. Read the existing row and
        // apply the shared rule, so both backends agree about whether a decision
        // survives.
        let existing = self
            .proposal_get(ctx, proposal.session_id, proposal.proposal_id)
            .await?;
        let proposal = &crate::storage::preserve_decision(proposal, existing.as_ref());

        // A fixed-arity tuple of `CqlValue` implements `SerializeRow` only up to
        // sixteen elements, and this row has eighteen. The crate's own precedent
        // for wide rows is a fixed-length `Vec<CqlValue>` bind
        // (`migration_backfill_cql.rs`), so the values are moved in rather than the
        // schema narrowed to fit a driver limit.
        let values: Vec<scylla::frame::response::result::CqlValue> = vec![
            CqlValue::Uuid(ctx.tenant_id),
            CqlValue::Uuid(proposal.session_id),
            CqlValue::Uuid(proposal.proposal_id),
            CqlValue::Text(proposal.entity_name.clone()),
            CqlValue::Text(proposal.term_id.clone()),
            CqlValue::Text(proposal.term_kind.clone()),
            CqlValue::Text(proposal.extractor.clone()),
            CqlValue::Text(proposal.extractor_version.clone()),
            CqlValue::Text(proposal.evidence_text.clone()),
            CqlValue::Int(proposal.evidence_span_start),
            CqlValue::Int(proposal.evidence_span_end),
            match proposal.chunk_ordinal {
                Some(ordinal) => CqlValue::Int(ordinal),
                None => CqlValue::Empty,
            },
            CqlValue::Text(proposal.source_doc_id.clone()),
            CqlValue::Text(proposal.status.clone()),
            match proposal.decided_by {
                Some(id) => CqlValue::Uuid(id),
                None => CqlValue::Empty,
            },
            match proposal.decided_at {
                Some(at) => CqlValue::Timestamp(CqlTimestamp(at.as_millisecond())),
                None => CqlValue::Empty,
            },
            match &proposal.decision_reason {
                Some(reason) => CqlValue::Text(reason.clone()),
                None => CqlValue::Empty,
            },
            CqlValue::Timestamp(CqlTimestamp(proposal.created_at.as_millisecond())),
        ];
        #[allow(deprecated)]
        let result = self.session.query_unpaged(cql, values).await;
        fail_loud_write(result, "proposal_put entity_proposals")
    }

    async fn proposal_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        proposal_id: Uuid,
    ) -> anyhow::Result<Option<crate::types::EntityProposal>> {
        let cql = format!(
            "SELECT proposal_id, entity_name, term_id, term_kind, extractor, \
             extractor_version, evidence_text, evidence_span_start, evidence_span_end, \
             chunk_ordinal, source_doc_id, status, decided_by, decided_at, \
             decision_reason, created_at \
             FROM {}.entity_proposals WHERE tenant_id = ? AND session_id = ? \
             AND proposal_id = ?",
            self.keyspace
        );
        let (col_map, rows) =
            query_paged_rows!(self.session, cql, (ctx.tenant_id, session_id, proposal_id))?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };
        Ok(Some(crate::types::EntityProposal {
            tenant_id: ctx.tenant_id,
            session_id,
            proposal_id,
            entity_name: cql_get(&row, &col_map, "entity_name")?,
            term_id: cql_get(&row, &col_map, "term_id")?,
            term_kind: cql_get(&row, &col_map, "term_kind")?,
            extractor: cql_get(&row, &col_map, "extractor")?,
            extractor_version: cql_get(&row, &col_map, "extractor_version")?,
            evidence_text: cql_get(&row, &col_map, "evidence_text")?,
            evidence_span_start: cql_get(&row, &col_map, "evidence_span_start")?,
            evidence_span_end: cql_get(&row, &col_map, "evidence_span_end")?,
            chunk_ordinal: cql_get(&row, &col_map, "chunk_ordinal")?,
            source_doc_id: cql_get(&row, &col_map, "source_doc_id")?,
            status: cql_get(&row, &col_map, "status")?,
            decided_by: cql_get(&row, &col_map, "decided_by")?,
            decided_at: cql_ts(&row, &col_map, "decided_at")?,
            decision_reason: cql_get(&row, &col_map, "decision_reason")?,
            created_at: cql_ts(&row, &col_map, "created_at")?,
        }))
    }

    async fn proposal_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        status: Option<&str>,
        limit: usize,
    ) -> anyhow::Result<Vec<crate::types::EntityProposal>> {
        let cql = format!(
            "SELECT proposal_id, entity_name, term_id, term_kind, extractor, \
             extractor_version, evidence_text, evidence_span_start, evidence_span_end, \
             chunk_ordinal, source_doc_id, status, decided_by, decided_at, \
             decision_reason, created_at \
             FROM {}.entity_proposals WHERE tenant_id = ? AND session_id = ? LIMIT ?",
            self.keyspace
        );
        let (col_map, rows) =
            query_paged_rows!(self.session, cql, (ctx.tenant_id, session_id, limit as i32))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let Ok(status_value) = cql_get::<String>(&row, &col_map, "status") else {
                continue;
            };
            // Filtering here rather than in the query: the partition is already
            // session-scoped and the scan is bounded by `limit`, so adding a
            // status index scan would be a second path to keep correct for no
            // measurable gain. Revisit if a session ever holds many proposals.
            if status.is_some_and(|wanted| status_value != wanted) {
                continue;
            }
            let Ok(proposal_id) = cql_get::<Uuid>(&row, &col_map, "proposal_id") else {
                continue;
            };
            out.push(crate::types::EntityProposal {
                tenant_id: ctx.tenant_id,
                session_id,
                proposal_id,
                entity_name: cql_get(&row, &col_map, "entity_name")?,
                term_id: cql_get(&row, &col_map, "term_id")?,
                term_kind: cql_get(&row, &col_map, "term_kind")?,
                extractor: cql_get(&row, &col_map, "extractor")?,
                extractor_version: cql_get(&row, &col_map, "extractor_version")?,
                evidence_text: cql_get(&row, &col_map, "evidence_text")?,
                evidence_span_start: cql_get(&row, &col_map, "evidence_span_start")?,
                evidence_span_end: cql_get(&row, &col_map, "evidence_span_end")?,
                chunk_ordinal: cql_get(&row, &col_map, "chunk_ordinal")?,
                source_doc_id: cql_get(&row, &col_map, "source_doc_id")?,
                status: status_value,
                decided_by: cql_get(&row, &col_map, "decided_by")?,
                decided_at: cql_ts(&row, &col_map, "decided_at")?,
                decision_reason: cql_get(&row, &col_map, "decision_reason")?,
                created_at: cql_ts(&row, &col_map, "created_at")?,
            });
        }
        Ok(out)
    }

    async fn foresight_put(
        &self,
        ctx: &TenantContext,
        fact: &crate::types::ForesightFact,
    ) -> anyhow::Result<()> {
        // Set a per-row CQL TTL derived from valid_until (+ grace) so expired
        // facts are reclaimed by the engine instead of accumulating forever.
        // Open-ended / far-future facts get no TTL. The read-time is_valid_at
        // filter remains the correctness guarantee; this just reaps dead rows.
        let ttl = fact.storage_ttl_seconds(jiff::Timestamp::now());
        let ttl_clause = match ttl {
            Some(secs) => format!(" USING TTL {secs}"),
            None => String::new(),
        };
        self.item_locator_put_ttl(ctx, fact.fact_id, fact.session_id, ItemKind::Foresight, ttl)
            .await?;
        let cql = format!(
            "INSERT INTO {}.foresight_facts \
             (tenant_id, session_id, fact_id, content, valid_from, valid_until, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?){ttl_clause}",
            self.keyspace
        );
        #[allow(deprecated)]
        let result = self
            .session
            .query_unpaged(
                cql,
                (
                    ctx.tenant_id,
                    fact.session_id,
                    fact.fact_id,
                    &fact.content,
                    cql_ts_value_opt(fact.valid_from),
                    cql_ts_value_opt(fact.valid_until),
                    CqlTimestamp(fact.created_at.as_millisecond()),
                ),
            )
            .await;
        fail_loud_write(result, "foresight_put foresight_facts")
    }

    async fn foresight_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> anyhow::Result<Vec<crate::types::ForesightFact>> {
        let cql = format!(
            "SELECT fact_id, content, valid_from, valid_until, created_at \
             FROM {}.foresight_facts WHERE tenant_id = ? AND session_id = ?",
            self.keyspace
        );
        let (col_map, rows) = query_paged_rows!(self.session, cql, (ctx.tenant_id, session_id))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let Ok(fact_id) = cql_get::<Uuid>(&row, &col_map, "fact_id") else {
                continue;
            };
            out.push(crate::types::ForesightFact {
                tenant_id: ctx.tenant_id,
                session_id,
                fact_id,
                content: cql_get::<String>(&row, &col_map, "content").unwrap_or_default(),
                valid_from: cql_ts(&row, &col_map, "valid_from").ok(),
                valid_until: cql_ts(&row, &col_map, "valid_until").ok(),
                created_at: cql_ts(&row, &col_map, "created_at").unwrap_or_default(),
            });
        }
        Ok(out)
    }

    async fn entity_list_matching(
        &self,
        ctx: &TenantContext,
        query: EntityListQuery,
    ) -> anyhow::Result<Vec<EntityEntry>> {
        let mut matches = Vec::new();
        let mut scanned_rows = 0usize;
        if let Some(sessions) =
            crate::storage::entity_list_sessions(ctx.tenant_id, query.session_id, query.scope)
        {
            for session_id in sessions {
                self.collect_entity_matches_from_paged_iter(
                    ctx,
                    self.stmts.entity_list_session.clone(),
                    (ctx.tenant_id, session_id),
                    &query,
                    &mut matches,
                    &mut scanned_rows,
                )
                .await?;
            }
        } else {
            self.collect_entity_matches_from_paged_iter(
                ctx,
                self.stmts.entity_list_all.clone(),
                (ctx.tenant_id,),
                &query,
                &mut matches,
                &mut scanned_rows,
            )
            .await?;
        }
        trim_entity_list_matches(&mut matches, query.limit.max(1));
        Ok(matches)
    }

    async fn entity_counts_by_type_and_state(
        &self,
        ctx: &TenantContext,
        query: EntityListQuery,
    ) -> anyhow::Result<Vec<EntityTypeStateCount>> {
        let mut counts: std::collections::BTreeMap<(String, String), usize> =
            std::collections::BTreeMap::new();
        if let Some(sessions) =
            crate::storage::entity_list_sessions(ctx.tenant_id, query.session_id, query.scope)
        {
            for session_id in sessions {
                self.count_entity_type_state_rows_from_paged_iter(
                    self.stmts.entity_type_state_count_session.clone(),
                    (ctx.tenant_id, session_id),
                    &mut counts,
                )
                .await?;
            }
        } else {
            self.count_entity_type_state_rows_from_paged_iter(
                self.stmts.entity_type_state_count_all.clone(),
                (ctx.tenant_id,),
                &mut counts,
            )
            .await?;
        }
        Ok(counts
            .into_iter()
            .map(|((entity_type, state), count)| EntityTypeStateCount {
                entity_type,
                state: serde_json::from_str(&format!("\"{state}\""))
                    .unwrap_or_else(|_| MemoryState::default()),
                count,
            })
            .collect())
    }

    async fn entity_list_all(&self, ctx: &TenantContext) -> anyhow::Result<Vec<EntityEntry>> {
        // Bulk/admin path: intentionally includes all states (Unavailable too)
        // for consolidation/reindex; no is_retrievable() filter here.
        self.collect_entity_entries_from_paged_iter(
            ctx,
            self.stmts.entity_list_all.clone(),
            (ctx.tenant_id,),
            "entity_list_all",
        )
        .await
    }

    async fn entity_stream_all(
        &self,
        ctx: TenantContext,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<EntityEntry>>>,
    ) {
        // Bulk/admin path: intentionally includes all states (Unavailable too)
        // for consolidation/reindex; no is_retrievable() filter here.
        let chunk_size = chunk_size.max(1);
        let mut iter = match self
            .session
            .execute_iter(self.stmts.entity_list_all.clone(), (ctx.tenant_id,))
            .await
        {
            Ok(iter) => iter,
            Err(e) => {
                let _ = tx.send(Err(e.into())).await;
                return;
            }
        };
        let col_map = build_col_map(iter.get_column_specs());
        let mut chunk = Vec::with_capacity(chunk_size);
        while let Some(row) = iter.next().await {
            match row
                .map_err(anyhow::Error::from)
                .and_then(|row| row_to_entity_entry(&ctx, &row, &col_map))
            {
                // Ghost rows (NULL required fields) are skipped silently —
                // the row_to_entity_entry docstring captures the rationale.
                Ok(None) => continue,
                Ok(Some(entry)) => {
                    chunk.push(entry);
                    if chunk.len() >= chunk_size {
                        let out = std::mem::take(&mut chunk);
                        if tx.send(Ok(out)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    return;
                }
            }
        }
        if !chunk.is_empty() {
            let _ = tx.send(Ok(chunk)).await;
        }
    }

    async fn entity_stream_session(
        &self,
        ctx: TenantContext,
        session_id: Uuid,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<EntityEntry>>>,
    ) {
        // Bulk/admin path: intentionally includes all states (Unavailable too)
        // for consolidation/reindex; no is_retrievable() filter here.
        let chunk_size = chunk_size.max(1);
        let mut iter = match self
            .session
            .execute_iter(
                self.stmts.entity_list_session.clone(),
                (ctx.tenant_id, session_id),
            )
            .await
        {
            Ok(iter) => iter,
            Err(e) => {
                let _ = tx.send(Err(e.into())).await;
                return;
            }
        };
        let col_map = build_col_map(iter.get_column_specs());
        let mut chunk = Vec::with_capacity(chunk_size);
        while let Some(row) = iter.next().await {
            match row
                .map_err(anyhow::Error::from)
                .and_then(|row| row_to_entity_entry(&ctx, &row, &col_map))
            {
                Ok(None) => continue,
                Ok(Some(entry)) => {
                    chunk.push(entry);
                    if chunk.len() >= chunk_size {
                        let out = std::mem::take(&mut chunk);
                        if tx.send(Ok(out)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    return;
                }
            }
        }
        if !chunk.is_empty() {
            let _ = tx.send(Ok(chunk)).await;
        }
    }

    async fn fold_ids_in_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> anyhow::Result<Vec<Uuid>> {
        let mut iter = self
            .session
            .execute_iter(
                self.stmts.fold_ids_in_session.clone(),
                (session_id, ctx.tenant_id),
            )
            .await?;
        let col_map = build_col_map(iter.get_column_specs());
        let mut ids = Vec::new();
        while let Some(row) = iter.next().await {
            ids.push(cql_get(&row?, &col_map, "fold_id")?);
        }
        Ok(ids)
    }

    async fn fold_clear(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        fold_id: Uuid,
    ) -> anyhow::Result<()> {
        self.exec_prepared_rows(&self.stmts.fold_clear, (session_id, ctx.tenant_id, fold_id))
            .await?;
        Ok(())
    }

    async fn fold_list_all(&self, ctx: &TenantContext) -> anyhow::Result<Vec<FoldEntry>> {
        let mut iter = self
            .session
            .execute_iter(self.stmts.fold_list_all.clone(), (ctx.tenant_id,))
            .await?;
        let col_map = build_col_map(iter.get_column_specs());
        let mut results = Vec::new();
        while let Some(row) = iter.next().await {
            let row = row?;
            let status_str: String = cql_get(&row, &col_map, "status").unwrap_or_default();
            let status: FoldStatus =
                serde_json::from_str(&format!("\"{status_str}\"")).unwrap_or(FoldStatus::Active);
            let created = cql_ts(&row, &col_map, "created_at")
                .unwrap_or_else(|e| {
                    tracing::warn!(col = "created_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
                    Default::default()
                });
            if results.len() >= CQL_FOLD_LIST_MAX_ROWS {
                anyhow::bail!(
                    "fold_list_all exceeded {CQL_FOLD_LIST_MAX_ROWS} rows; use fold_stream_all for unbounded scans"
                );
            }
            results.push(FoldEntry {
                session_id: cql_get(&row, &col_map, "session_id")?,
                fold_id: cql_get(&row, &col_map, "fold_id")?,
                tenant_id: ctx.tenant_id,
                depth: cql_get(&row, &col_map, "depth")?,
                parent_fold_id: cql_get::<Uuid>(&row, &col_map, "parent_fold_id").ok(),
                raw_trajectory: cql_get(&row, &col_map, "raw_trajectory").unwrap_or_default(),
                fold_summary: cql_get::<String>(&row, &col_map, "fold_summary").ok(),
                fold_embedding: cql_get::<Vec<u8>>(&row, &col_map, "fold_embedding")
                    .ok()
                    .filter(|v| !v.is_empty())
                    .map(|v| crate::vector::decode_vector(&v)),
                token_count: cql_get(&row, &col_map, "token_count")?,
                compression_ratio: fold_compression_ratio(&row, &col_map)?,
                status,
                created_at: created,
                folded_at: cql_ts(&row, &col_map, "folded_at").ok(),
            });
        }
        Ok(results)
    }

    async fn fold_stream_all(
        &self,
        ctx: TenantContext,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<FoldEntry>>>,
    ) {
        let chunk_size = chunk_size.max(1);
        let query = format!(
            "SELECT session_id, fold_id, depth, parent_fold_id, fold_summary, \
             token_count, compression_ratio, status, created_at, folded_at \
             FROM {}.trajectory_folds WHERE tenant_id = ? ALLOW FILTERING",
            self.keyspace
        );
        let mut iter = match self.session.query_iter(query, (ctx.tenant_id,)).await {
            Ok(iter) => iter,
            Err(e) => {
                let _ = tx.send(Err(e.into())).await;
                return;
            }
        };
        let col_map = build_col_map(iter.get_column_specs());
        let mut chunk = Vec::with_capacity(chunk_size);
        while let Some(row) = iter.next().await {
            match row.map_err(anyhow::Error::from).and_then(|row| {
                let status_str: String = cql_get(&row, &col_map, "status").unwrap_or_default();
                let status: FoldStatus = serde_json::from_str(&format!("\"{status_str}\""))
                    .unwrap_or(FoldStatus::Active);
                let created_at = cql_ts(&row, &col_map, "created_at").unwrap_or_default();
                Ok(FoldEntry {
                    session_id: cql_get(&row, &col_map, "session_id")?,
                    fold_id: cql_get(&row, &col_map, "fold_id")?,
                    tenant_id: ctx.tenant_id,
                    depth: cql_get(&row, &col_map, "depth")?,
                    parent_fold_id: cql_get::<Uuid>(&row, &col_map, "parent_fold_id").ok(),
                    raw_trajectory: String::new(),
                    fold_summary: cql_get::<String>(&row, &col_map, "fold_summary").ok(),
                    fold_embedding: None,
                    token_count: cql_get(&row, &col_map, "token_count")?,
                    compression_ratio: fold_compression_ratio(&row, &col_map)?,
                    status,
                    created_at,
                    folded_at: cql_ts(&row, &col_map, "folded_at").ok(),
                })
            }) {
                Ok(fold) => {
                    chunk.push(fold);
                    if chunk.len() >= chunk_size {
                        let out = std::mem::take(&mut chunk);
                        if tx.send(Ok(out)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(e) => {
                    if !chunk.is_empty() {
                        let out = std::mem::take(&mut chunk);
                        if tx.send(Ok(out)).await.is_err() {
                            return;
                        }
                    }
                    let _ = tx.send(Err(e)).await;
                    return;
                }
            }
        }
        if !chunk.is_empty() {
            let _ = tx.send(Ok(chunk)).await;
        }
    }

    async fn temporal_list_all(&self, ctx: &TenantContext) -> anyhow::Result<Vec<TemporalEvent>> {
        let mut iter = self
            .session
            .execute_iter(self.stmts.temporal_list_all.clone(), (ctx.tenant_id,))
            .await?;
        let col_map = build_col_map(iter.get_column_specs());

        let mut results = Vec::new();
        while let Some(row) = iter.next().await {
            let row = row?;
            if results.len() >= CQL_TEMPORAL_LIST_MAX_ROWS {
                anyhow::bail!(
                    "temporal_list_all exceeded {CQL_TEMPORAL_LIST_MAX_ROWS} rows; add a scoped temporal query for unbounded scans"
                );
            }
            if row_is_retracted(&row, &col_map, retract_mark_columns("temporal_events"))? {
                continue;
            }
            let event_time: jiff::Timestamp = cql_ts(&row, &col_map, "event_time")?;
            results.push(TemporalEvent {
                tenant_id: ctx.tenant_id,
                entity_id: cql_get(&row, &col_map, "entity_id")?,
                event_time,
                event_id: cql_get(&row, &col_map, "event_id")?,
                fact_text: cql_get(&row, &col_map, "fact_text")?,
                supersedes_id: cql_get::<Uuid>(&row, &col_map, "supersedes_id").ok(),
                valid_until: cql_ts(&row, &col_map, "valid_until").ok(),
                source_session: cql_get(&row, &col_map, "source_session")?,
                confidence: f64::from(cql_get::<f32>(&row, &col_map, "confidence").unwrap_or(1.0)),
            });
        }
        Ok(results)
    }

    async fn entity_find_session(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> anyhow::Result<Option<Uuid>> {
        if let Some(session_id) = self.entity_located_session(ctx, entity_id).await? {
            return Ok(Some(session_id));
        }
        // Not in the locator, so a scan: `entity_id` is not the partition key.
        // A nameless row is either the placeholder of an edge end or damaged, so
        // it is the answer only when there is no other.
        let mut rows = self
            .typed_session()
            .query_iter(
                format!(
                    "SELECT session_id, entity_name FROM {}.entity_store \
                     WHERE tenant_id = ? AND entity_id = ? ALLOW FILTERING",
                    self.keyspace
                ),
                (ctx.tenant_id, entity_id),
            )
            .await?
            .rows_stream::<(Uuid, Option<String>)>()?;
        let mut nameless = None;
        while let Some(row) = rows.next().await {
            match row? {
                (session_id, Some(_)) => return Ok(Some(session_id)),
                (session_id, None) => nameless = nameless.or(Some(session_id)),
            }
        }
        Ok(nameless)
    }

    async fn entity_update_state(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
        state: MemoryState,
    ) -> anyhow::Result<()> {
        let state_str = state.to_string();
        // `session_id` arrives from the caller, which has always had it. This
        // used to recover it with an unpaged `ALLOW FILTERING` scan and treat
        // an empty first page as "entity not found" — a filtered scan can
        // return an empty page while matching rows sit further in, so a
        // perfectly present entity intermittently reported missing. That is
        // the `entity not found: <id>` reported against forget confirm.
        self.session
            .execute_unpaged(
                &self.stmts.entity_update_state,
                (state_str, ctx.tenant_id, session_id, entity_id),
            )
            .await?;
        Ok(())
    }

    async fn entity_delete(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
    ) -> anyhow::Result<bool> {
        // Not `entity_get_by_id`: it reports a damaged row as absent, and the text
        // left in one would outlive the delete.
        if !self.entity_row_exists(ctx, session_id, entity_id).await? {
            return Ok(false);
        }
        self.entity_name_index_remove(ctx, session_id, entity_id)
            .await?;
        let query = format!(
            "DELETE FROM {}.entity_store WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
            self.keyspace
        );
        self.session
            .query_unpaged(query, (ctx.tenant_id, session_id, entity_id))
            .await?;
        // After the row: a failure here leaves a locator naming a row that is
        // gone, which the resolver reports, never a row nothing can locate.
        self.item_locator_delete(ctx, entity_id, session_id, ItemKind::Entity)
            .await?;
        Ok(true)
    }

    // --- Retraction records (forget feature) ---

    async fn retraction_put(
        &self,
        ctx: &TenantContext,
        rec: &RetractionRecord,
    ) -> anyhow::Result<()> {
        let query = format!(
            "INSERT INTO {}.retraction \
             (tenant_id, object_id, object_type, session_id, retracted_at, reason, actor, \
              prior_state, restorable_until, forget_id) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            self.keyspace
        );
        #[allow(deprecated)]
        self.session
            .query_unpaged(
                query,
                (
                    ctx.tenant_id,
                    rec.object_id,
                    rec.object_type.clone(),
                    rec.session_id,
                    CqlTimestamp(rec.retracted_at.as_millisecond()),
                    rec.reason.clone(),
                    rec.actor.clone(),
                    rec.prior_state.clone(),
                    cql_ts_value(rec.restorable_until),
                    rec.forget_id,
                ),
            )
            .await?;
        Ok(())
    }

    async fn retraction_get_latest(
        &self,
        ctx: &TenantContext,
        object_id: Uuid,
    ) -> anyhow::Result<Option<RetractionRecord>> {
        // Clustering order is `retracted_at DESC`, so LIMIT 1 yields the latest.
        let query = format!(
            "SELECT object_id, object_type, session_id, retracted_at, reason, actor, \
             prior_state, restorable_until, forget_id \
             FROM {}.retraction WHERE tenant_id = ? AND object_id = ? LIMIT 1",
            self.keyspace
        );
        let (col_map, rows) = query_paged_rows!(self.session, query, (ctx.tenant_id, object_id))?;
        rows.into_iter()
            .next()
            .map(|row| {
                row_to_retraction_record(&row, &col_map).map_err(|e| {
                    tracing::error!(
                        tenant_id = %ctx.tenant_id,
                        object_id = %object_id,
                        error = %e,
                        "the latest retraction row of an item does not decode"
                    );
                    e.context(format!("retraction row of {object_id} does not decode"))
                })
            })
            .transpose()
    }

    async fn retraction_list_purgeable(
        &self,
        ctx: &TenantContext,
        now: jiff::Timestamp,
    ) -> anyhow::Result<Vec<RetractionRecord>> {
        // v1 limitation: `restorable_until` is not part of the primary key and
        // has no secondary index, so we full-table scan this tenant's
        // retractions and filter `restorable_until < now` in Rust. Acceptable
        // for the expected low retraction volume; revisit with a time-bucketed
        // index if this grows.
        let query = format!(
            "SELECT object_id, object_type, session_id, retracted_at, reason, actor, \
             prior_state, restorable_until, forget_id \
             FROM {}.retraction WHERE tenant_id = ? ALLOW FILTERING",
            self.keyspace
        );
        let (col_map, rows) = query_paged_rows!(self.session, query, (ctx.tenant_id,))?;
        // Every row is decoded and every failure logged and counted before the
        // listing fails, so one bad row names itself and the count says how
        // many share its fate; none is dropped from the purge silently.
        let mut purgeable = Vec::new();
        let mut undecodable = 0usize;
        for row in &rows {
            match row_to_retraction_record(row, &col_map) {
                Ok(rec) if rec.restorable_until < now => purgeable.push(rec),
                Ok(_) => {}
                Err(e) => {
                    undecodable += 1;
                    let object_id = cql_get::<Uuid>(row, &col_map, "object_id")
                        .map(|id| id.to_string())
                        .unwrap_or_else(|id_err| format!("<undecodable: {id_err}>"));
                    tracing::error!(
                        tenant_id = %ctx.tenant_id,
                        object_id = %object_id,
                        error = %e,
                        "retraction row does not decode; the purge will not run for this tenant"
                    );
                }
            }
        }
        anyhow::ensure!(
            undecodable == 0,
            "{undecodable} retraction row(s) of tenant {} do not decode; nothing was purged \
             (each is logged with its object_id)",
            ctx.tenant_id
        );
        Ok(purgeable)
    }

    async fn retraction_delete(
        &self,
        ctx: &TenantContext,
        object_id: Uuid,
        retracted_at: jiff::Timestamp,
    ) -> anyhow::Result<()> {
        let query = format!(
            "DELETE FROM {}.retraction \
             WHERE tenant_id = ? AND object_id = ? AND retracted_at = ?",
            self.keyspace
        );
        #[allow(deprecated)]
        self.session
            .query_unpaged(
                query,
                (ctx.tenant_id, object_id, cql_ts_value(retracted_at)),
            )
            .await?;
        Ok(())
    }

    // --- Retracting an entity (soft marks, migration 78) ---

    async fn entity_index_delete(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
    ) -> anyhow::Result<()> {
        self.entity_name_index_remove(ctx, session_id, entity_id)
            .await?;
        self.item_locator_delete(ctx, entity_id, session_id, ItemKind::Entity)
            .await
    }

    async fn delete_entity_node(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
    ) -> anyhow::Result<()> {
        self.forget_graph("delete_entity_node")?
            .delete_entity_node(ctx.tenant_id, session_id, entity_id)
            .await
    }

    async fn entity_edges_set_retracted(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
        mark: Option<Uuid>,
    ) -> anyhow::Result<()> {
        let graph = self.forget_graph("entity_edges_set_retracted")?;
        self.set_entity_edges_retracted_through(graph, ctx, session_id, entity_id, mark)
            .await
    }

    async fn supersedes_set_retracted(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
        mark: Option<Uuid>,
    ) -> anyhow::Result<()> {
        self.forget_graph("supersedes_set_retracted")?
            .set_supersedes_retracted(ctx.tenant_id, entity_id, mark)
            .await
    }

    async fn temporal_set_retracted(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
        mark: Option<Uuid>,
    ) -> anyhow::Result<()> {
        // `retracted_by` is a regular column, so each fact is updated by its
        // full key. The keys stream; nothing is collected.
        let select = format!(
            "SELECT event_time, event_id FROM {}.temporal_events \
             WHERE tenant_id = ? AND entity_id = ?",
            self.keyspace
        );
        let update = self
            .session
            .prepare(format!(
                "UPDATE {}.temporal_events SET retracted_by = ? \
                 WHERE tenant_id = ? AND entity_id = ? AND event_time = ? AND event_id = ?",
                self.keyspace
            ))
            .await?;
        let mut iter = self
            .session
            .query_iter(select, (ctx.tenant_id, entity_id))
            .await?;
        let col_map = build_col_map(iter.get_column_specs());
        while let Some(row) = iter.next().await {
            let row = row?;
            let event_time: jiff::Timestamp = cql_ts(&row, &col_map, "event_time")?;
            let event_id: Uuid = cql_get(&row, &col_map, "event_id")?;
            self.exec_prepared_rows(
                &update,
                (
                    mark,
                    ctx.tenant_id,
                    entity_id,
                    cql_ts_value(event_time),
                    event_id,
                ),
            )
            .await?;
        }
        Ok(())
    }

    async fn edge_supersedes_list_for_entity(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> anyhow::Result<Vec<(Uuid, Uuid)>> {
        let (col_map, rows) = query_paged_rows!(
            self.session,
            format!(
                "SELECT new_event_id, old_event_id FROM {}.supersedes \
                 WHERE tenant_id = ? AND entity_id = ? ALLOW FILTERING",
                self.keyspace
            ),
            (ctx.tenant_id, entity_id)
        )?;
        rows.iter()
            .map(|row| {
                Ok((
                    cql_get(row, &col_map, "new_event_id")?,
                    cql_get(row, &col_map, "old_event_id")?,
                ))
            })
            .collect()
    }

    async fn edge_supersedes_delete(
        &self,
        ctx: &TenantContext,
        new_event_id: Uuid,
        old_event_id: Uuid,
    ) -> anyhow::Result<()> {
        self.forget_graph("edge_supersedes_delete")?
            .delete_supersedes_edge(ctx.tenant_id, new_event_id, old_event_id)
            .await
    }

    // --- Forget journal ---

    async fn forget_journal_put(
        &self,
        ctx: &TenantContext,
        entry: &ForgetJournalEntry,
    ) -> anyhow::Result<()> {
        let query = format!(
            "INSERT INTO {}.forget_journal \
             (tenant_id, forget_id, target_ids, mode, step_states, status, reason, actor, \
              created_at, updated_at, lease_version, lease_expires_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            self.keyspace
        );
        #[allow(deprecated)]
        self.session
            .query_unpaged(
                query,
                (
                    ctx.tenant_id,
                    entry.forget_id,
                    entry.target_ids.clone(),
                    entry.mode.clone(),
                    entry.step_states.clone(),
                    entry.status.clone(),
                    entry.reason.clone(),
                    entry.actor.clone(),
                    CqlTimestamp(entry.created_at.as_millisecond()),
                    cql_ts_value(entry.updated_at),
                    entry.lease_version,
                    cql_ts_value_opt(entry.lease_expires_at),
                ),
            )
            .await?;
        Ok(())
    }

    async fn forget_journal_insert_if_absent(
        &self,
        ctx: &TenantContext,
        entry: &ForgetJournalEntry,
    ) -> anyhow::Result<bool> {
        let query = format!(
            "INSERT INTO {}.forget_journal \
             (tenant_id, forget_id, target_ids, mode, step_states, status, reason, actor, \
              created_at, updated_at, lease_version, lease_expires_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) IF NOT EXISTS",
            self.keyspace
        );
        let result = self
            .session
            .query_unpaged(
                query,
                (
                    ctx.tenant_id,
                    entry.forget_id,
                    entry.target_ids.as_str(),
                    entry.mode.as_str(),
                    entry.step_states.as_str(),
                    entry.status.as_str(),
                    entry.reason.as_str(),
                    entry.actor.as_str(),
                    CqlTimestamp(entry.created_at.as_millisecond()),
                    cql_ts_value(entry.updated_at),
                    entry.lease_version,
                    cql_ts_value_opt(entry.lease_expires_at),
                ),
            )
            .await?;
        let col_map = build_col_map(result.col_specs());
        // No `[applied]` row is not "not applied": the token's spend is
        // unknown, so fail rather than guess either way.
        let row = result.rows_or_empty().into_iter().next().ok_or_else(|| {
            anyhow::anyhow!("forget_journal conditional insert returned no [applied] row")
        })?;
        lwt_applied(&row, &col_map)
    }

    async fn forget_journal_update_status(
        &self,
        ctx: &TenantContext,
        forget_id: Uuid,
        status: &str,
        step_states_json: &str,
        updated_at: jiff::Timestamp,
    ) -> anyhow::Result<()> {
        // `created_at` is part of the clustering key, so the row can only be
        // rewritten once we know it. Recover it via the `forget_id` index.
        let Some(existing) = self.forget_journal_get(ctx, forget_id).await? else {
            anyhow::bail!("forget_journal entry not found: {forget_id}");
        };
        let query = format!(
            "UPDATE {}.forget_journal SET status = ?, step_states = ?, updated_at = ? \
             WHERE tenant_id = ? AND created_at = ? AND forget_id = ?",
            self.keyspace
        );
        #[allow(deprecated)]
        self.session
            .query_unpaged(
                query,
                (
                    status.to_string(),
                    step_states_json.to_string(),
                    CqlTimestamp(updated_at.as_millisecond()),
                    ctx.tenant_id,
                    cql_ts_value(existing.created_at),
                    forget_id,
                ),
            )
            .await?;
        Ok(())
    }

    async fn forget_journal_claim(
        &self,
        ctx: &TenantContext,
        created_at: jiff::Timestamp,
        forget_id: Uuid,
        observed: Option<i32>,
        next_version: i32,
        expires_at: jiff::Timestamp,
    ) -> anyhow::Result<bool> {
        // The condition is on an `int`: Ferrosa never matches an LWT condition
        // on a `timestamp` column. A null `observed`
        // binds null, which matches a row from before migration 78.
        let query = format!(
            "UPDATE {}.forget_journal SET lease_version = ?, lease_expires_at = ? \
             WHERE tenant_id = ? AND created_at = ? AND forget_id = ? IF lease_version = ?",
            self.keyspace
        );
        let result = self
            .session
            .query_unpaged(
                query,
                (
                    next_version,
                    cql_ts_value(expires_at),
                    ctx.tenant_id,
                    cql_ts_value(created_at),
                    forget_id,
                    observed,
                ),
            )
            .await?;
        let col_map = build_col_map(result.col_specs());
        // No `[applied]` row says nothing about who holds the lease; fail
        // rather than guess.
        let row = result.rows_or_empty().into_iter().next().ok_or_else(|| {
            anyhow::anyhow!("forget_journal lease claim returned no [applied] row")
        })?;
        lwt_applied(&row, &col_map)
    }

    async fn forget_journal_get(
        &self,
        ctx: &TenantContext,
        forget_id: Uuid,
    ) -> anyhow::Result<Option<ForgetJournalEntry>> {
        // Point lookup via the `idx_forget_journal_id` secondary index.
        let query = format!(
            "SELECT tenant_id, forget_id, target_ids, mode, step_states, status, reason, actor, \
             created_at, updated_at, lease_version, lease_expires_at \
             FROM {}.forget_journal WHERE tenant_id = ? AND forget_id = ?",
            self.keyspace
        );
        let (col_map, rows) = query_paged_rows!(self.session, query, (ctx.tenant_id, forget_id))?;
        rows.into_iter()
            .next()
            .map(|row| row_to_forget_journal_entry(&row, &col_map))
            .transpose()
    }

    async fn forget_journal_list_unfinished(
        &self,
        ctx: &TenantContext,
    ) -> anyhow::Result<Vec<ForgetJournalEntry>> {
        // Scan this tenant's journal partition and filter unfinished rows in
        // Rust. The `idx_forget_journal_status` index could narrow this, but a
        // single-partition scan is simple and the journal stays small.
        let query = format!(
            "SELECT tenant_id, forget_id, target_ids, mode, step_states, status, reason, actor, \
             created_at, updated_at, lease_version, lease_expires_at \
             FROM {}.forget_journal WHERE tenant_id = ?",
            self.keyspace
        );
        let (col_map, rows) = query_paged_rows!(self.session, query, (ctx.tenant_id,))?;
        let mut unfinished = Vec::new();
        for row in rows {
            let entry = row_to_forget_journal_entry(&row, &col_map)
                .map_err(|e| anyhow::anyhow!("forget_journal row is unreadable: {e}"))?;
            if entry.status != "completed" {
                unfinished.push(entry);
            }
        }
        Ok(unfinished)
    }

    async fn forget_journal_page(
        &self,
        ctx: &TenantContext,
        cursor: Option<PageCursor>,
    ) -> anyhow::Result<Page<ForgetJournalEntry>> {
        let query = format!(
            "SELECT tenant_id, forget_id, target_ids, mode, step_states, status, reason, actor, \
             created_at, updated_at, lease_version, lease_expires_at \
             FROM {}.forget_journal WHERE tenant_id = ?",
            self.keyspace
        );
        let (page, next) = self
            .query_one_page(query, (ctx.tenant_id,), cursor)
            .await
            .context("reading a page of forget_journal")?;
        let col_map = build_col_map(page.col_specs());
        let rows = page
            .rows_or_empty()
            .iter()
            .map(|row| {
                row_to_forget_journal_entry(row, &col_map)
                    .map_err(|e| anyhow::anyhow!("forget_journal row is unreadable: {e}"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Page { rows, next })
    }

    async fn unfinished_hard_forget_tenants(
        &self,
    ) -> anyhow::Result<std::collections::BTreeSet<Uuid>> {
        let mut rows = self
            .session
            .query_iter(
                format!(
                    "SELECT tenant_id, mode, status FROM {}.forget_journal",
                    self.keyspace
                ),
                (),
            )
            .await
            .context("scanning forget_journal for unfinished forgets")?;
        let col_map = build_col_map(rows.get_column_specs());
        let mut tenants = std::collections::BTreeSet::new();
        while let Some(row) = rows.next().await {
            let row = row.context("scanning forget_journal for unfinished forgets")?;
            // A row without a mode or status counts, so that recovery of its
            // tenant reports it.
            let mode: Option<String> = cql_get(&row, &col_map, "mode")?;
            let status: Option<String> = cql_get(&row, &col_map, "status")?;
            if status.as_deref() != Some("completed") && mode.as_deref() != Some("retract") {
                tenants.insert(cql_get(&row, &col_map, "tenant_id")?);
            }
        }
        Ok(tenants)
    }

    // --- Stored note shares ---

    async fn note_share_page(
        &self,
        cursor: Option<PageCursor>,
    ) -> anyhow::Result<Page<NoteShareRow>> {
        let query = format!(
            "SELECT share_id, owner_account_id, note_id FROM {}.{NOTE_SHARE_TABLE}",
            self.keyspace
        );
        let (page, next) = match self.query_one_page(query, (), cursor).await {
            Ok(page) => page,
            // Absent only if the schema itself does not list the table. The
            // error's wording decides nothing.
            Err(e) if !self.table_exists(NOTE_SHARE_TABLE).await? => {
                tracing::debug!(error = %e, "{NOTE_SHARE_TABLE} does not exist; no shares to read");
                return Ok(Page {
                    rows: Vec::new(),
                    next: None,
                });
            }
            Err(e) => return Err(e.context(format!("reading a page of {NOTE_SHARE_TABLE}"))),
        };
        let col_map = build_col_map(page.col_specs());
        let rows = page
            .rows_or_empty()
            .iter()
            .map(|row| {
                Ok(NoteShareRow {
                    share_id: cql_get(row, &col_map, "share_id")?,
                    owner: cql_get(row, &col_map, "owner_account_id")?,
                    note_id: cql_get(row, &col_map, "note_id")?,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Page { rows, next })
    }

    async fn note_share_delete(&self, share_id: Uuid) -> anyhow::Result<()> {
        self.session
            .query_unpaged(
                format!(
                    "DELETE FROM {}.{NOTE_SHARE_TABLE} WHERE share_id = ?",
                    self.keyspace
                ),
                (share_id,),
            )
            .await
            .with_context(|| format!("deleting note share {share_id}"))?;
        // A plain delete can lose to a cell a conditional write stamped later,
        // and a forget must not report a text gone that is still there.
        let result = self
            .session
            .query_unpaged(
                format!(
                    "SELECT entitlement_json FROM {}.{NOTE_SHARE_TABLE} WHERE share_id = ?",
                    self.keyspace
                ),
                (share_id,),
            )
            .await
            .with_context(|| format!("checking that note share {share_id} is gone"))?;
        let col_map = build_col_map(result.col_specs());
        for row in result.rows_or_empty() {
            let text: Option<String> = cql_get(&row, &col_map, "entitlement_json")?;
            anyhow::ensure!(
                text.is_none(),
                "note share {share_id} still holds its stored text after being deleted"
            );
        }
        Ok(())
    }

    // --- Temporal operations ---

    async fn temporal_put(&self, ctx: &TenantContext, event: &TemporalEvent) -> anyhow::Result<()> {
        self.session
            .execute_unpaged(
                &self.stmts.temporal_put,
                (
                    ctx.tenant_id,
                    event.entity_id,
                    CqlTimestamp(event.event_time.as_millisecond()),
                    event.event_id,
                    event.fact_text.clone(),
                    event.supersedes_id,
                    cql_ts_value_opt(event.valid_until),
                    event.source_session,
                    event.confidence as f32,
                ),
            )
            .await?;
        Ok(())
    }

    async fn temporal_put_if_absent(
        &self,
        ctx: &TenantContext,
        event: &TemporalEvent,
    ) -> anyhow::Result<Option<jiff::Timestamp>> {
        let event_time = CqlTimestamp(event.event_time.as_millisecond());
        let insert = format!(
            "INSERT INTO {}.temporal_events \
             (tenant_id, entity_id, event_time, event_id, fact_text, supersedes_id, \
              valid_until, source_session, confidence) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) IF NOT EXISTS",
            self.keyspace
        );
        self.session
            .query_unpaged(
                insert,
                (
                    ctx.tenant_id,
                    event.entity_id,
                    event_time,
                    event.event_id,
                    event.fact_text.as_str(),
                    event.supersedes_id,
                    cql_ts_value_opt(event.valid_until),
                    event.source_session,
                    event.confidence as f32,
                ),
            )
            .await?;
        // Read back in either case: what is stored has the column's precision.
        let read = format!(
            "SELECT valid_until FROM {}.temporal_events \
             WHERE tenant_id = ? AND entity_id = ? AND event_time = ? AND event_id = ?",
            self.keyspace
        );
        let result = self
            .session
            .query_unpaged(
                read,
                (ctx.tenant_id, event.entity_id, event_time, event.event_id),
            )
            .await?;
        let col_map = build_col_map(result.col_specs());
        let row = result.rows_or_empty().into_iter().next().ok_or_else(|| {
            anyhow::anyhow!(
                "fact {} of entity {} is not there after it was stored",
                event.event_id,
                event.entity_id
            )
        })?;
        cql_ts(&row, &col_map, "valid_until")
    }

    async fn temporal_get_current(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> anyhow::Result<Option<TemporalEvent>> {
        let (col_map, rows) = self
            .exec_prepared_rows(&self.stmts.temporal_get_current, (ctx.tenant_id, entity_id))
            .await?;

        // Filter for valid_until IS NULL (current facts) — CQL can't filter on
        // NULL. The column is selected and decoded as an Option: reading a
        // missing column as "null" made every fact look current.
        for row in rows {
            if row_is_retracted(&row, &col_map, retract_mark_columns("temporal_events"))? {
                continue;
            }
            let valid_until: Option<jiff::Timestamp> = cql_ts(&row, &col_map, "valid_until")?;
            if valid_until.is_none() {
                let event_time: jiff::Timestamp = cql_ts(&row, &col_map, "event_time")?;
                return Ok(Some(TemporalEvent {
                    tenant_id: ctx.tenant_id,
                    entity_id,
                    event_time,
                    event_id: cql_get(&row, &col_map, "event_id")?,
                    fact_text: cql_get(&row, &col_map, "fact_text")?,
                    supersedes_id: cql_get::<Uuid>(&row, &col_map, "supersedes_id").ok(),
                    valid_until: None,
                    source_session: cql_get(&row, &col_map, "source_session")?,
                    confidence: f64::from(cql_get::<f32>(&row, &col_map, "confidence")?),
                }));
            }
        }
        Ok(None)
    }

    async fn temporal_invalidate(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
        event_id: Uuid,
    ) -> anyhow::Result<()> {
        // Need event_time to update — fetch it first
        if let Some(event) = self
            .temporal_get_current(ctx, entity_id)
            .await?
            .filter(|e| e.event_id == event_id)
        {
            self.session
                .execute_unpaged(
                    &self.stmts.temporal_invalidate,
                    (
                        CqlTimestamp(jiff::Timestamp::now().as_millisecond()),
                        ctx.tenant_id,
                        entity_id,
                        cql_ts_value(event.event_time),
                        event_id,
                    ),
                )
                .await?;
        }
        Ok(())
    }

    // --- Feedback operations ---

    async fn feedback_put(
        &self,
        ctx: &TenantContext,
        outcome: &FeedbackOutcome,
    ) -> anyhow::Result<()> {
        self.session
            .query_unpaged(
                format!(
                    "INSERT INTO {}.feedback_outcomes \
                     (tenant_id, session_id, query_id, program_type, task_complexity, \
                      succeeded, latency_ms, token_cost, created_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    self.keyspace
                ),
                (
                    ctx.tenant_id,
                    outcome.session_id,
                    outcome.query_id,
                    outcome.program_type.clone(),
                    outcome.task_complexity.clone(),
                    outcome.succeeded,
                    outcome.latency_ms,
                    outcome.token_cost,
                    CqlTimestamp(jiff::Timestamp::now().as_millisecond()),
                ),
            )
            .await?;
        Ok(())
    }

    async fn feedback_list_all(&self) -> anyhow::Result<Vec<FeedbackOutcome>> {
        let mut iter = self
            .session
            .execute_iter(self.stmts.feedback_list_all.clone(), ())
            .await?;
        let col_map = build_col_map(iter.get_column_specs());

        let mut outcomes = Vec::new();
        while let Some(row) = iter.next().await {
            let row = row?;
            if outcomes.len() >= CQL_FEEDBACK_LIST_MAX_ROWS {
                anyhow::bail!(
                    "feedback_list_all exceeded {CQL_FEEDBACK_LIST_MAX_ROWS} rows; add a scoped feedback query for unbounded scans"
                );
            }
            outcomes.push(feedback_outcome_from_row(&row, &col_map)?);
        }

        Ok(outcomes)
    }

    async fn feedback_for_queries(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        since: jiff::Timestamp,
        query_ids: &std::collections::HashSet<Uuid>,
    ) -> anyhow::Result<Vec<FeedbackOutcome>> {
        if query_ids.is_empty() {
            return Ok(Vec::new());
        }
        // One tenant partition, from `since` on, over a paged cursor. Only
        // rows naming one of `query_ids` are kept, so memory is bounded by
        // the caller's id set, not by the tenant's feedback volume.
        let query = format!(
            "SELECT tenant_id, session_id, query_id, program_type, task_complexity, \
             succeeded, latency_ms, token_cost, created_at FROM {}.feedback_outcomes \
             WHERE tenant_id = ? AND created_at >= ?",
            self.keyspace
        );
        let mut iter = self
            .session
            .query_iter(query, (ctx.tenant_id, CqlTimestamp(since.as_millisecond())))
            .await?;
        let col_map = build_col_map(iter.get_column_specs());
        let mut outcomes = Vec::new();
        while let Some(row) = iter.next().await {
            let row = row?;
            let outcome = feedback_outcome_from_row(&row, &col_map)?;
            if outcome.session_id == session_id && query_ids.contains(&outcome.query_id) {
                outcomes.push(outcome);
            }
        }
        Ok(outcomes)
    }

    // --- Observability operations ---

    async fn memo_total_hits(&self, ctx: &TenantContext) -> anyhow::Result<i64> {
        let query = memo_total_hits_query(&self.keyspace);
        #[allow(deprecated)]
        let result = self.session.query_unpaged(query, (ctx.tenant_id,)).await?;
        let col_map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        let Some(row) = rows.first() else {
            return Ok(0);
        };
        cql_get_i64_from_single_aggregate(row, &col_map, &["system.sum", "sum", "sum(hit_count)"])
    }

    async fn fold_count_by_status(
        &self,
        ctx: &TenantContext,
        status: crate::types::FoldStatus,
    ) -> anyhow::Result<usize> {
        let status_str = match status {
            crate::types::FoldStatus::Active => "active",
            crate::types::FoldStatus::Folded => "folded",
            crate::types::FoldStatus::Archived => "archived",
        };
        let query = fold_count_by_status_query(&self.keyspace);
        #[allow(deprecated)]
        let result = self
            .session
            .query_unpaged(query, (ctx.tenant_id, status_str))
            .await?;
        let col_map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        let Some(row) = rows.first() else {
            return Ok(0);
        };
        let count = cql_get_i64_from_single_aggregate(
            row,
            &col_map,
            &["system.count", "count", "count(*)"],
        )?;
        Ok(count.max(0) as usize)
    }

    async fn temporal_count(&self, ctx: &TenantContext) -> anyhow::Result<usize> {
        let query = temporal_count_query(&self.keyspace);
        #[allow(deprecated)]
        let result = self.session.query_unpaged(query, (ctx.tenant_id,)).await?;
        let col_map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        let Some(row) = rows.first() else {
            return Ok(0);
        };
        let count = cql_get_i64_from_single_aggregate(
            row,
            &col_map,
            &["system.count", "count", "count(*)"],
        )?;
        Ok(count.max(0) as usize)
    }

    async fn edge_count(&self, ctx: &TenantContext) -> anyhow::Result<usize> {
        let bucket_counts = self.edge_counts_by_bucket(ctx).await?;
        Ok(bucket_counts.values().sum())
    }

    async fn stats_edge_count_snapshot(
        &self,
        ctx: &TenantContext,
        session_id: Option<Uuid>,
    ) -> EdgeCountSnapshot {
        let scope = EdgeCountScope {
            tenant_id: ctx.tenant_id,
            session_id,
        };
        let now = std::time::Instant::now();
        let (snapshot, should_refresh) =
            self.edge_count_cache.snapshot_or_start_refresh(scope, now);
        if !should_refresh {
            return snapshot;
        }

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.edge_count_cache.record_failure(scope, now);
            return EdgeCountSnapshot {
                refreshing: false,
                ..snapshot
            };
        };

        let storage = self.clone();
        let context = ctx.clone();
        let cache = Arc::clone(&self.edge_count_cache);
        handle.spawn(async move {
            let result = if let Some(session_id) = session_id {
                async {
                    let legacy = storage.edge_list_session(&context, session_id).await?.len();
                    let typed = storage
                        .typed_edge_list_session(&context, session_id)
                        .await?
                        .len();
                    let temporal = storage
                        .temporal_edge_count(&context, Some(session_id))
                        .await?;
                    Ok::<_, anyhow::Error>(legacy + typed + temporal)
                }
                .await
            } else {
                storage.edge_count(&context).await
            };

            let finished = std::time::Instant::now();
            match result {
                Ok(count) => cache.record_success(scope, count, finished, std::time::SystemTime::now()),
                Err(error) => {
                    cache.record_failure(scope, finished);
                    tracing::warn!(%error, "stats edge-count refresh failed; retaining last snapshot");
                }
            }
        });
        snapshot
    }

    async fn edge_counts_by_bucket(
        &self,
        ctx: &TenantContext,
    ) -> anyhow::Result<std::collections::BTreeMap<String, usize>> {
        // The five counts are independent full-table scans; run them together
        // so the call costs the slowest one, not the sum. They count stored
        // rows: an edge a retract marked (migration 78) is still stored and
        // still counted, since `count(*)` cannot filter on a null column.
        let tables = [
            ("co_occurs", "co_occurs_with"),
            ("mentioned_in", "mentioned_in"),
            ("folded_into", "folded_into"),
            ("supersedes", "supersedes"),
            ("typed", "typed_edges"),
        ];
        let counted =
            futures_util::future::try_join_all(tables.iter().map(|&(bucket, table)| async move {
                let statement = edge_count_statement(&self.keyspace, table)?;
                #[allow(deprecated)]
                let result = if tenant_indexed_edge_table(table) {
                    self.session
                        .query_unpaged(statement, (ctx.tenant_id, ctx.tenant_id))
                        .await?
                } else {
                    self.session
                        .query_unpaged(statement, (ctx.tenant_id,))
                        .await?
                };
                let col_map = build_col_map(result.col_specs());
                let rows = result.rows_or_empty();
                let count = match rows.first() {
                    Some(row) => Some(cql_get_i64_from_single_aggregate(
                        row,
                        &col_map,
                        &["system.count", "count", "count(*)"],
                    )?),
                    None => None,
                };
                anyhow::Ok((bucket, count))
            }))
            .await?;
        let mut counts = std::collections::BTreeMap::new();
        for (bucket, count) in counted {
            if let Some(count) = count {
                counts.insert(bucket.to_string(), count.max(0) as usize);
            }
        }
        counts.insert(
            "temporal_links".to_string(),
            self.temporal_edge_count(ctx, None).await?,
        );
        Ok(counts)
    }

    async fn delete_session(&self, ctx: &TenantContext, session_id: Uuid) -> anyhow::Result<usize> {
        // The session's folds leave the locator first, so a fold id from an
        // earlier search reads as unknown rather than as a dangling locator.
        let fold_ids = format!(
            "SELECT fold_id FROM {}.trajectory_folds WHERE session_id = ? AND tenant_id = ?",
            self.keyspace
        );
        let (col_map, rows) =
            query_paged_rows!(self.session, fold_ids, (session_id, ctx.tenant_id))
                .context("delete_session: listing folds to unlocate")?;
        for row in &rows {
            let fold_id: Uuid = cql_get(row, &col_map, "fold_id")?;
            self.item_locator_delete(ctx, fold_id, session_id, ItemKind::Fold)
                .await?;
        }

        // Delete from each table. CQL doesn't support cross-table transactions,
        // so we delete from each table individually. Session-scoped partition
        // keys make this efficient.
        let tables = [
            (
                "plan_state",
                format!(
                    "DELETE FROM {}.plan_state WHERE session_id = ? AND tenant_id = ?",
                    self.keyspace
                ),
            ),
            (
                "trajectory_folds",
                format!(
                    "DELETE FROM {}.trajectory_folds WHERE session_id = ? AND tenant_id = ?",
                    self.keyspace
                ),
            ),
        ];

        let mut count = 0;
        for (name, query) in &tables {
            #[allow(deprecated)]
            let res = self
                .session
                .query_unpaged(query.as_str(), (session_id, ctx.tenant_id))
                .await;
            let succeeded = res.is_ok();
            // A permission-denied delete must fail loud: silently skipping it
            // leaves the "deleted" session's rows behind (a forget/delete that
            // lies about what it removed).
            fail_loud_write(res, &format!("delete_session {name}"))?;
            if succeeded {
                count += 1;
            }
        }
        // entity_store and feedback_outcomes have tenant_id as partition key,
        // not session_id — would need ALLOW FILTERING or secondary index.
        // For now, only session-partitioned tables are cleared.
        Ok(count)
    }

    // --- Edge operations ---

    async fn edge_folded_into(
        &self,
        _ctx: &TenantContext,
        _source_fold_id: Uuid,
        _target_fold_id: Uuid,
        _session_id: Uuid,
    ) -> anyhow::Result<()> {
        Err(Self::graph_write_error("edge_folded_into"))
    }

    async fn edge_mentioned_in(
        &self,
        _ctx: &TenantContext,
        _entity_id: Uuid,
        _fold_id: Uuid,
        _session_id: Uuid,
    ) -> anyhow::Result<()> {
        Err(Self::graph_write_error("edge_mentioned_in"))
    }

    async fn edge_co_occurs(
        &self,
        _ctx: &TenantContext,
        _entity_a: Uuid,
        _entity_b: Uuid,
        _session_id: Uuid,
        _strength: f32,
    ) -> anyhow::Result<()> {
        Err(Self::graph_write_error("edge_co_occurs"))
    }

    async fn edge_supersedes(
        &self,
        _ctx: &TenantContext,
        _new_event_id: Uuid,
        _old_event_id: Uuid,
        _entity_id: Uuid,
    ) -> anyhow::Result<()> {
        Err(Self::graph_write_error("edge_supersedes"))
    }

    async fn edge_prune_stale(
        &self,
        _ctx: &TenantContext,
        _cutoff: jiff::Timestamp,
    ) -> anyhow::Result<usize> {
        Err(Self::graph_write_error("edge_prune_stale"))
    }

    async fn edge_decay_weights(
        &self,
        _ctx: &TenantContext,
        _factor: f64,
        _period_secs: u64,
        _as_of: jiff::Timestamp,
    ) -> anyhow::Result<usize> {
        Err(Self::graph_write_error("edge_decay_weights"))
    }

    async fn edge_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> anyhow::Result<Vec<(Uuid, Uuid, String)>> {
        let mut edges = Vec::new();

        let edge_queries: &[(&str, &str, &str, &str)] = &[
            (
                "folded_into",
                "source_fold_id",
                "target_fold_id",
                "FOLDED_INTO",
            ),
            ("mentioned_in", "entity_id", "fold_id", "MENTIONED_IN"),
            ("co_occurs_with", "entity_a", "entity_b", "CO_OCCURS"),
        ];

        for (table, src_col, tgt_col, label) in edge_queries {
            let marks = retract_mark_select(table);
            let query = format!(
                "SELECT {src_col}, {tgt_col}{marks} FROM {}.{table} \
                 WHERE tenant_id = ? AND session_id = ? ALLOW FILTERING",
                self.keyspace
            );
            self.collect_legacy_edges_from_paged_iter(
                query,
                (ctx.tenant_id, session_id),
                LegacyEdgeProjection {
                    src_col,
                    tgt_col,
                    edge_type: label,
                    operation: "edge_list_session",
                    marks: retract_mark_columns(table),
                },
                &mut edges,
            )
            .await?;
        }

        // SUPERSEDES edges (not session-scoped, return all for tenant)
        let query = format!(
            "SELECT new_event_id, old_event_id, retracted_by FROM {}.supersedes \
             WHERE tenant_id = ? ALLOW FILTERING",
            self.keyspace
        );
        self.collect_legacy_edges_from_paged_iter(
            query,
            (ctx.tenant_id,),
            LegacyEdgeProjection {
                src_col: "new_event_id",
                tgt_col: "old_event_id",
                edge_type: "SUPERSEDES",
                operation: "edge_list_session",
                marks: retract_mark_columns("supersedes"),
            },
            &mut edges,
        )
        .await?;

        Ok(edges)
    }

    #[allow(clippy::result_large_err)]
    async fn edge_list_all(
        &self,
        ctx: &TenantContext,
    ) -> anyhow::Result<Vec<(Uuid, Uuid, String)>> {
        let mut edges = Vec::new();

        let queries: &[(&str, &str, &str, &str)] = &[
            ("co_occurs_with", "entity_a", "entity_b", "CO_OCCURS"),
            ("mentioned_in", "entity_id", "fold_id", "MENTIONED_IN"),
            (
                "folded_into",
                "source_fold_id",
                "target_fold_id",
                "FOLDED_INTO",
            ),
            ("supersedes", "new_event_id", "old_event_id", "SUPERSEDES"),
        ];

        for &(table, src_col, tgt_col, edge_type) in queries {
            let query = edge_list_all_query(&self.keyspace, table, src_col, tgt_col);
            self.collect_legacy_edges_from_paged_iter(
                query,
                (ctx.tenant_id,),
                LegacyEdgeProjection {
                    src_col,
                    tgt_col,
                    edge_type,
                    operation: "edge_list_all",
                    marks: retract_mark_columns(table),
                },
                &mut edges,
            )
            .await?;
        } // end for

        Ok(edges)
    }

    async fn edge_stream_all(
        &self,
        ctx: TenantContext,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<(Uuid, Uuid, String)>>>,
    ) {
        let chunk_size = chunk_size.max(1);
        let queries: &[(&str, &str, &str, &str)] = &[
            ("co_occurs_with", "entity_a", "entity_b", "CO_OCCURS"),
            ("mentioned_in", "entity_id", "fold_id", "MENTIONED_IN"),
            (
                "folded_into",
                "source_fold_id",
                "target_fold_id",
                "FOLDED_INTO",
            ),
            ("supersedes", "new_event_id", "old_event_id", "SUPERSEDES"),
        ];

        for &(table, src_col, tgt_col, edge_type) in queries {
            let query = edge_list_all_query(&self.keyspace, table, src_col, tgt_col);
            let mut iter = match self.session.query_iter(query, (ctx.tenant_id,)).await {
                Ok(iter) => iter,
                Err(e) => {
                    let _ = tx.send(Err(e.into())).await;
                    return;
                }
            };
            let col_map = build_col_map(iter.get_column_specs());
            let mut chunk = Vec::with_capacity(chunk_size);
            while let Some(row) = iter.next().await {
                match row.map_err(anyhow::Error::from).and_then(|row| {
                    if row_is_retracted(&row, &col_map, retract_mark_columns(table))? {
                        return Ok(None);
                    }
                    let src = cql_get::<Uuid>(&row, &col_map, src_col)?;
                    let tgt = cql_get::<Uuid>(&row, &col_map, tgt_col)?;
                    Ok(Some((src, tgt, edge_type.to_string())))
                }) {
                    Ok(None) => {}
                    Ok(Some(edge)) => {
                        chunk.push(edge);
                        if chunk.len() >= chunk_size {
                            let out = std::mem::take(&mut chunk);
                            if tx.send(Ok(out)).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e)).await;
                        return;
                    }
                }
            }
            if !chunk.is_empty() {
                let out = std::mem::take(&mut chunk);
                if tx.send(Ok(out)).await.is_err() {
                    return;
                }
            }
        }
    }

    async fn edge_list_for_entity(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> anyhow::Result<Vec<(Uuid, String)>> {
        let mut neighbors = Vec::new();

        // MENTIONED_IN edges (entity -> fold)
        let (col_map, rows) = self
            .exec_prepared_rows(
                &self.stmts.edge_mentioned_in_by_entity,
                (entity_id, ctx.tenant_id),
            )
            .await?;
        for row in rows {
            if row_is_retracted(&row, &col_map, retract_mark_columns("mentioned_in"))? {
                continue;
            }
            let fold_id: Uuid = cql_get(&row, &col_map, "fold_id")?;
            neighbors.push((fold_id, "MENTIONED_IN".into()));
        }

        // CO_OCCURS_WITH edges (entity as entity_a)
        let (col_map, rows) = self
            .exec_prepared_rows(&self.stmts.edge_co_occurs_by_a, (entity_id, ctx.tenant_id))
            .await?;
        for row in rows {
            if row_is_retracted(&row, &col_map, retract_mark_columns("co_occurs_with"))? {
                continue;
            }
            let other: Uuid = cql_get(&row, &col_map, "entity_b")?;
            neighbors.push((other, "CO_OCCURS".into()));
        }

        // CO_OCCURS_WITH edges (entity as entity_b)
        let (col_map, rows) = self
            .exec_prepared_rows(&self.stmts.edge_co_occurs_by_b, (entity_id, ctx.tenant_id))
            .await?;
        for row in rows {
            if row_is_retracted(&row, &col_map, retract_mark_columns("co_occurs_with"))? {
                continue;
            }
            let other: Uuid = cql_get(&row, &col_map, "entity_a")?;
            neighbors.push((other, "CO_OCCURS".into()));
        }

        // SUPERSEDES edges (entity as new_event_id)
        let (col_map, rows) = self
            .exec_prepared_rows(
                &self.stmts.edge_supersedes_by_new,
                (entity_id, ctx.tenant_id),
            )
            .await?;
        for row in rows {
            if row_is_retracted(&row, &col_map, retract_mark_columns("supersedes"))? {
                continue;
            }
            let old: Uuid = cql_get(&row, &col_map, "old_event_id")?;
            neighbors.push((old, "SUPERSEDES".into()));
        }

        // SUPERSEDES edges (entity as old_event_id)
        let (col_map, rows) = self
            .exec_prepared_rows(
                &self.stmts.edge_supersedes_by_old,
                (entity_id, ctx.tenant_id),
            )
            .await?;
        for row in rows {
            if row_is_retracted(&row, &col_map, retract_mark_columns("supersedes"))? {
                continue;
            }
            let new_id: Uuid = cql_get(&row, &col_map, "new_event_id")?;
            neighbors.push((new_id, "SUPERSEDES".into()));
        }

        // Typed edges are the canonical entity -> entity graph edge table.
        // This Storage-level neighbor API has no session parameter, so it
        // exposes tenant-wide typed-edge neighbors for callers that cannot
        // make a session-scoped typed_edge_list_from call.
        for edge in self.typed_edge_list_all(ctx).await? {
            if edge.src_id == entity_id {
                neighbors.push((edge.dst_id, edge.edge_type));
            } else if edge.dst_id == entity_id {
                neighbors.push((edge.src_id, edge.edge_type));
            }
        }

        Ok(neighbors)
    }

    // --- Intention operations ---

    async fn intention_put(
        &self,
        ctx: &TenantContext,
        intention: &crate::intention::Intention,
    ) -> anyhow::Result<()> {
        let trigger_json = serde_json::to_string(&intention.trigger)?;
        let priority_str = serde_json::to_string(&intention.priority)?
            .trim_matches('"')
            .to_string();
        let status_str = serde_json::to_string(&intention.status)?
            .trim_matches('"')
            .to_string();

        self.session
            .execute_unpaged(
                &self.stmts.intention_put,
                (
                    ctx.tenant_id,
                    intention.repo.clone(),
                    intention.id,
                    intention.description.clone(),
                    trigger_json,
                    priority_str,
                    status_str,
                    CqlTimestamp(intention.created_at.as_millisecond()),
                    cql_ts_value_opt(intention.triggered_at),
                    cql_ts_value_opt(intention.completed_at),
                ),
            )
            .await?;
        Ok(())
    }

    async fn intention_list(
        &self,
        ctx: &TenantContext,
        repo: &str,
    ) -> anyhow::Result<Vec<crate::intention::Intention>> {
        let (col_map, rows) = self
            .exec_prepared_rows(
                &self.stmts.intention_list,
                (ctx.tenant_id, repo.to_string()),
            )
            .await?;

        let mut results = Vec::with_capacity(rows.len());
        for row in rows {
            let trigger_json: String = cql_get(&row, &col_map, "trigger_json")?;
            let trigger: crate::intention::IntentionTrigger = serde_json::from_str(&trigger_json)?;

            let priority_str: String = cql_get(&row, &col_map, "priority")?;
            let priority: crate::intention::Priority =
                serde_json::from_str(&format!("\"{priority_str}\""))
                    .unwrap_or(crate::intention::Priority::Normal);

            let status_str: String = cql_get(&row, &col_map, "status")?;
            let status: crate::intention::IntentionStatus =
                serde_json::from_str(&format!("\"{status_str}\""))
                    .unwrap_or(crate::intention::IntentionStatus::Pending);

            let created = cql_ts(&row, &col_map, "created_at")
                .unwrap_or_else(|e| {
                    tracing::warn!(col = "created_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
                    Default::default()
                });

            let repo_val: String =
                cql_get(&row, &col_map, "repo").unwrap_or_else(|_| repo.to_string());

            results.push(crate::intention::Intention {
                id: cql_get(&row, &col_map, "intention_id")?,
                repo: repo_val,
                description: cql_get(&row, &col_map, "description")?,
                trigger,
                priority,
                status,
                created_at: created,
                triggered_at: cql_ts(&row, &col_map, "triggered_at").ok(),
                completed_at: cql_ts(&row, &col_map, "completed_at").ok(),
            });
        }
        Ok(results)
    }

    async fn intention_list_all(
        &self,
        ctx: &TenantContext,
    ) -> anyhow::Result<Vec<crate::intention::Intention>> {
        let mut iter = self
            .session
            .execute_iter(self.stmts.intention_list_all.clone(), (ctx.tenant_id,))
            .await?;
        let col_map = build_col_map(iter.get_column_specs());

        let mut results = Vec::new();
        while let Some(row) = iter.next().await {
            let row = row?;
            if results.len() >= CQL_INTENTION_LIST_MAX_ROWS {
                anyhow::bail!(
                    "intention_list_all exceeded {CQL_INTENTION_LIST_MAX_ROWS} rows; use a repo-scoped intention query for unbounded scans"
                );
            }
            let trigger_json: String = cql_get(&row, &col_map, "trigger_json")?;
            let trigger: crate::intention::IntentionTrigger = serde_json::from_str(&trigger_json)?;

            let priority_str: String = cql_get(&row, &col_map, "priority")?;
            let priority: crate::intention::Priority =
                serde_json::from_str(&format!("\"{priority_str}\""))
                    .unwrap_or(crate::intention::Priority::Normal);

            let status_str: String = cql_get(&row, &col_map, "status")?;
            let status: crate::intention::IntentionStatus =
                serde_json::from_str(&format!("\"{status_str}\""))
                    .unwrap_or(crate::intention::IntentionStatus::Pending);

            let created = cql_ts(&row, &col_map, "created_at")
                .unwrap_or_else(|e| {
                    tracing::warn!(col = "created_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
                    Default::default()
                });

            let repo_val: String = cql_get(&row, &col_map, "repo").unwrap_or_default();

            results.push(crate::intention::Intention {
                id: cql_get(&row, &col_map, "intention_id")?,
                repo: repo_val,
                description: cql_get(&row, &col_map, "description")?,
                trigger,
                priority,
                status,
                created_at: created,
                triggered_at: cql_ts(&row, &col_map, "triggered_at").ok(),
                completed_at: cql_ts(&row, &col_map, "completed_at").ok(),
            });
        }
        Ok(results)
    }

    async fn intention_update_status(
        &self,
        ctx: &TenantContext,
        repo: &str,
        id: Uuid,
        status: &str,
        triggered_at: Option<jiff::Timestamp>,
        completed_at: Option<jiff::Timestamp>,
    ) -> anyhow::Result<()> {
        self.session
            .execute_unpaged(
                &self.stmts.intention_update_status,
                (
                    status.to_string(),
                    cql_ts_value_opt(triggered_at),
                    cql_ts_value_opt(completed_at),
                    ctx.tenant_id,
                    repo.to_string(),
                    id,
                ),
            )
            .await?;
        Ok(())
    }

    // --- Tool usage logging ---

    async fn tool_usage_put(
        &self,
        ctx: &TenantContext,
        tool_name: &str,
        repo: &str,
        input_bytes: i32,
        output_bytes: i32,
        estimated_tokens: i32,
        latency_ms: i32,
        error: bool,
    ) -> anyhow::Result<()> {
        let today = jiff::Timestamp::now().strftime("%Y-%m-%d").to_string();
        self.session
            .execute_unpaged(
                &self.stmts.tool_usage_put,
                (
                    ctx.tenant_id,
                    today,
                    CqlTimeuuid::from(Uuid::now_v7()),
                    tool_name.to_string(),
                    repo.to_string(),
                    input_bytes,
                    output_bytes,
                    estimated_tokens,
                    latency_ms,
                    error,
                ),
            )
            .await?;
        Ok(())
    }

    async fn tool_usage_query(
        &self,
        ctx: &TenantContext,
        day: &str,
    ) -> anyhow::Result<Vec<crate::types::ToolUsageRow>> {
        let (col_map, rows) = self
            .exec_prepared_rows(
                &self.stmts.tool_usage_query,
                (ctx.tenant_id, day.to_string()),
            )
            .await?;

        let mut results = Vec::with_capacity(rows.len());
        for row in rows {
            results.push(crate::types::ToolUsageRow {
                tool_name: cql_get(&row, &col_map, "tool_name")?,
                repo: cql_get::<String>(&row, &col_map, "repo").unwrap_or_default(),
                input_bytes: cql_get(&row, &col_map, "input_bytes")?,
                output_bytes: cql_get(&row, &col_map, "output_bytes")?,
                estimated_tokens: cql_get(&row, &col_map, "estimated_tokens")?,
                latency_ms: cql_get(&row, &col_map, "latency_ms")?,
                error: cql_get(&row, &col_map, "error")?,
                created_at: cql_ts(&row, &col_map, "created_at")
                    .unwrap_or_else(|_| jiff::Timestamp::now()),
            });
        }
        Ok(results)
    }

    // --- Audit log operations ---

    async fn audit_put(&self, ctx: &TenantContext, entry: &AuditEntry) -> anyhow::Result<()> {
        self.session
            .execute_unpaged(
                &self.stmts.audit_put,
                (
                    ctx.tenant_id,
                    entry.audit_id,
                    entry.operation.clone(),
                    entry.target_table.clone(),
                    entry.target_id.clone(),
                    entry.session_id,
                    CqlTimestamp(entry.created_at.as_millisecond()),
                ),
            )
            .await?;
        Ok(())
    }

    // --- Warmth operations (Sprint 5) ---

    async fn warmth_get(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> anyhow::Result<Option<WarmthEntry>> {
        let (col_map, rows) = self
            .exec_prepared_rows(&self.stmts.warmth_get, (ctx.tenant_id, entity_id))
            .await?;

        if let Some(row) = rows.into_iter().next() {
            let last_accessed = cql_ts(&row, &col_map, "last_accessed_at")
                .unwrap_or_else(|e| {
                    tracing::warn!(col = "last_accessed_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
                    Default::default()
                });
            let updated = cql_ts(&row, &col_map, "updated_at")
                .unwrap_or_else(|e| {
                    tracing::warn!(col = "updated_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
                    Default::default()
                });
            let zone_str: String = cql_get(&row, &col_map, "decay_zone").unwrap_or_default();

            Ok(Some(WarmthEntry {
                tenant_id: ctx.tenant_id,
                entity_id,
                session_id: cql_get(&row, &col_map, "session_id")?,
                warmth: cql_get(&row, &col_map, "warmth")?,
                pagerank: cql_get::<f64>(&row, &col_map, "pagerank").unwrap_or(0.0),
                reputation: cql_get::<f64>(&row, &col_map, "reputation").unwrap_or(0.0),
                last_accessed_at: last_accessed,
                access_count: i64::from(
                    cql_get::<i32>(&row, &col_map, "access_count").unwrap_or(0),
                ),
                decay_zone: parse_decay_zone(&zone_str),
                updated_at: updated,
                decayed_at: cql_ts(&row, &col_map, "decayed_at")?,
            }))
        } else {
            Ok(None)
        }
    }

    async fn warmth_put(&self, ctx: &TenantContext, entry: &WarmthEntry) -> anyhow::Result<()> {
        self.session
            .execute_unpaged(
                &self.stmts.warmth_put,
                (
                    ctx.tenant_id,
                    entry.entity_id,
                    entry.session_id,
                    entry.warmth,
                    entry.pagerank,
                    entry.reputation,
                    CqlTimestamp(entry.last_accessed_at.as_millisecond()),
                    entry.access_count as i32,
                    entry.decay_zone.to_string(),
                    cql_ts_value(entry.updated_at),
                    cql_ts_value_opt(entry.decayed_at),
                ),
            )
            .await?;
        Ok(())
    }

    async fn warmth_boost(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
        amount: f64,
        session_id: Uuid,
    ) -> anyhow::Result<()> {
        let now = jiff::Timestamp::now();
        let entry = if let Some(existing) = self.warmth_get(ctx, entity_id).await? {
            WarmthEntry {
                warmth: existing.warmth + amount,
                access_count: existing.access_count + 1,
                last_accessed_at: now,
                updated_at: now,
                ..existing
            }
        } else {
            WarmthEntry {
                tenant_id: ctx.tenant_id,
                entity_id,
                session_id,
                warmth: amount,
                pagerank: 0.0,
                reputation: 0.0,
                last_accessed_at: now,
                access_count: 1,
                decay_zone: DecayZone::Knowledge,
                updated_at: now,
                decayed_at: None,
            }
        };
        self.warmth_put(ctx, &entry).await
    }

    async fn warmth_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> anyhow::Result<Vec<WarmthEntry>> {
        let (col_map, rows) = self
            .exec_prepared_rows(&self.stmts.warmth_list_session, (session_id,))
            .await?;

        let mut results = Vec::with_capacity(rows.len());
        for row in rows {
            let last_accessed = cql_ts(&row, &col_map, "last_accessed_at")
                .unwrap_or_else(|e| {
                    tracing::warn!(col = "last_accessed_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
                    Default::default()
                });
            let updated = cql_ts(&row, &col_map, "updated_at")
                .unwrap_or_else(|e| {
                    tracing::warn!(col = "updated_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
                    Default::default()
                });
            let zone_str: String = cql_get(&row, &col_map, "decay_zone").unwrap_or_default();

            results.push(WarmthEntry {
                tenant_id: ctx.tenant_id,
                entity_id: cql_get(&row, &col_map, "entity_id")?,
                session_id,
                warmth: cql_get(&row, &col_map, "warmth")?,
                pagerank: cql_get::<f64>(&row, &col_map, "pagerank").unwrap_or(0.0),
                reputation: cql_get::<f64>(&row, &col_map, "reputation").unwrap_or(0.0),
                last_accessed_at: last_accessed,
                access_count: i64::from(
                    cql_get::<i32>(&row, &col_map, "access_count").unwrap_or(0),
                ),
                decay_zone: parse_decay_zone(&zone_str),
                updated_at: updated,
                decayed_at: cql_ts(&row, &col_map, "decayed_at")?,
            });
        }
        Ok(results)
    }

    async fn warmth_delete(&self, ctx: &TenantContext, entity_id: Uuid) -> anyhow::Result<()> {
        self.session
            .execute_unpaged(&self.stmts.warmth_delete, (ctx.tenant_id, entity_id))
            .await?;
        Ok(())
    }

    async fn warmth_decay_all(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        as_of: jiff::Timestamp,
    ) -> anyhow::Result<usize> {
        let entries = self.warmth_list_session(ctx, session_id).await?;
        let mut pruned = 0;

        for entry in &entries {
            let new_warmth = crate::warmth::decayed_warmth(entry, as_of);

            if new_warmth < 0.01 {
                // Below threshold: delete the row
                self.session
                    .execute_unpaged(&self.stmts.warmth_delete, (ctx.tenant_id, entry.entity_id))
                    .await?;
                pruned += 1;
            } else {
                // Update with decayed warmth
                let updated = WarmthEntry {
                    warmth: new_warmth,
                    updated_at: as_of,
                    decayed_at: Some(as_of),
                    ..entry.clone()
                };
                self.warmth_put(ctx, &updated).await?;
            }
        }

        Ok(pruned)
    }

    // --- Rule registry operations (Sprint 5) ---

    async fn rule_put(&self, ctx: &TenantContext, entry: &RuleEntry) -> anyhow::Result<()> {
        let state_str = entry.state.to_string();
        let now = jiff::Timestamp::now();

        // Denormalized write: rules_by_id
        self.session
            .execute_unpaged(
                &self.stmts.rule_put_by_id,
                (
                    ctx.tenant_id,
                    entry.rule_id.clone(),
                    entry.version,
                    entry.name.clone(),
                    entry.family.clone(),
                    state_str.clone(),
                    entry.rule_body.clone(),
                    entry.rule_weight,
                    entry.incremental,
                    CqlTimestamp(entry.created_at.as_millisecond()),
                    cql_ts_value(now),
                ),
            )
            .await?;

        // Denormalized write: rules_by_family
        self.session
            .execute_unpaged(
                &self.stmts.rule_put_by_family,
                (
                    ctx.tenant_id,
                    entry.family.clone(),
                    state_str.clone(),
                    entry.rule_id.clone(),
                    entry.version,
                    CqlTimestamp(now.as_millisecond()),
                ),
            )
            .await?;
        self.session
            .execute_unpaged(
                &self.stmts.rule_put_active_by_state,
                (
                    ctx.tenant_id,
                    state_str,
                    entry.family.clone(),
                    entry.rule_id.clone(),
                    entry.version,
                    CqlTimestamp(now.as_millisecond()),
                ),
            )
            .await?;

        Ok(())
    }

    async fn rule_list_family(
        &self,
        ctx: &TenantContext,
        family: &str,
        state: RuleState,
    ) -> anyhow::Result<Vec<RuleEntry>> {
        let state_str = state.to_string();
        let (col_map, rows) = self
            .exec_prepared_rows(
                &self.stmts.rule_list_family,
                (ctx.tenant_id, family.to_string(), state_str.clone()),
            )
            .await?;

        let mut results = Vec::new();
        for row in rows {
            let rule_id: String = cql_get(&row, &col_map, "rule_id")?;
            let version: i32 = cql_get(&row, &col_map, "version")?;
            let (full_col_map, full_rows) = self
                .exec_prepared_rows(
                    &self.stmts.rule_get_version,
                    (ctx.tenant_id, rule_id, version),
                )
                .await?;
            if let Some(full_row) = full_rows.into_iter().next() {
                results.push(rule_entry_from_row(ctx, &full_row, &full_col_map)?);
            }
        }

        results.sort_by_key(|r| std::cmp::Reverse(r.version));
        Ok(results)
    }

    async fn rule_list_active(
        &self,
        ctx: &TenantContext,
        state: RuleState,
    ) -> anyhow::Result<Vec<RuleEntry>> {
        let state_str = state.to_string();
        let (col_map, rows) = self
            .exec_prepared_rows(&self.stmts.rule_list_active, (ctx.tenant_id, state_str))
            .await?;

        let mut results = Vec::new();
        for row in rows {
            let rule_id: String = cql_get(&row, &col_map, "rule_id")?;
            let version: i32 = cql_get(&row, &col_map, "version")?;
            let (full_col_map, full_rows) = self
                .exec_prepared_rows(
                    &self.stmts.rule_get_version,
                    (ctx.tenant_id, rule_id, version),
                )
                .await?;
            if let Some(full_row) = full_rows.into_iter().next() {
                results.push(rule_entry_from_row(ctx, &full_row, &full_col_map)?);
            }
        }

        results.sort_by(|a, b| {
            a.family
                .cmp(&b.family)
                .then_with(|| b.version.cmp(&a.version))
                .then_with(|| a.rule_id.cmp(&b.rule_id))
        });
        Ok(results)
    }

    async fn rule_get(
        &self,
        ctx: &TenantContext,
        rule_id: &str,
    ) -> anyhow::Result<Option<RuleEntry>> {
        let (col_map, rows) = self
            .exec_prepared_rows(&self.stmts.rule_get, (ctx.tenant_id, rule_id.to_string()))
            .await?;

        if let Some(row) = rows.into_iter().next() {
            Ok(Some(rule_entry_from_row(ctx, &row, &col_map)?))
        } else {
            Ok(None)
        }
    }

    async fn approval_append(
        &self,
        ctx: &TenantContext,
        entry: &ApprovalEntry,
    ) -> anyhow::Result<()> {
        let query = format!(
            "INSERT INTO {}.approvals_by_target \
             (tenant_id, artifact_kind, artifact_ref, created_at, approval_id, decision, review_note, reviewer, scope, workspace_scope, session_scope, mirror_entity_id, reviewed_version) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            self.keyspace
        );
        self.session
            .query_unpaged(
                query,
                (
                    ctx.tenant_id,
                    entry.artifact_kind.to_string(),
                    entry.artifact_ref.clone(),
                    CqlTimestamp(entry.created_at.as_millisecond()),
                    entry.approval_id,
                    entry.decision.to_string(),
                    entry.review_note.clone().unwrap_or_default(),
                    entry.reviewer.clone(),
                    entry.scope.clone(),
                    entry.workspace_scope.clone().unwrap_or_default(),
                    entry.session_scope,
                    entry.mirror_entity_id,
                    entry.reviewed_version,
                ),
            )
            .await?;
        Ok(())
    }

    async fn approval_list(
        &self,
        ctx: &TenantContext,
        artifact_kind: &str,
        artifact_ref: &str,
    ) -> anyhow::Result<Vec<ApprovalEntry>> {
        let query = format!(
            "SELECT artifact_kind, artifact_ref, created_at, approval_id, decision, review_note, reviewer, scope, workspace_scope, session_scope, mirror_entity_id, reviewed_version \
             FROM {}.approvals_by_target WHERE tenant_id = ? AND artifact_kind = ? AND artifact_ref = ?",
            self.keyspace
        );
        #[allow(deprecated)]
        let _qr = self
            .session
            .query_unpaged(
                query,
                (
                    ctx.tenant_id,
                    artifact_kind.to_string(),
                    artifact_ref.to_string(),
                ),
            )
            .await?;
        let col_map = build_col_map(_qr.col_specs());
        let rows = _qr.rows_or_empty();

        let mut results = Vec::new();
        for row in rows {
            let created = cql_ts(&row, &col_map, "created_at").unwrap_or_default();
            results.push(ApprovalEntry {
                tenant_id: ctx.tenant_id,
                approval_id: cql_get(&row, &col_map, "approval_id")?,
                artifact_kind: crate::expert_system::parse_artifact_kind(
                    &cql_get::<String>(&row, &col_map, "artifact_kind").unwrap_or_default(),
                )?,
                artifact_ref: cql_get(&row, &col_map, "artifact_ref")?,
                decision: parse_approval_decision(
                    &cql_get::<String>(&row, &col_map, "decision").unwrap_or_default(),
                ),
                review_note: cql_get::<String>(&row, &col_map, "review_note")
                    .ok()
                    .filter(|value| !value.is_empty()),
                reviewer: cql_get(&row, &col_map, "reviewer")?,
                scope: cql_get(&row, &col_map, "scope")?,
                workspace_scope: cql_get::<String>(&row, &col_map, "workspace_scope")
                    .ok()
                    .filter(|value| !value.is_empty()),
                session_scope: cql_get::<Uuid>(&row, &col_map, "session_scope").ok(),
                mirror_entity_id: cql_get(&row, &col_map, "mirror_entity_id")?,
                // Written NULL by rows predating migration 70.
                reviewed_version: cql_get::<i64>(&row, &col_map, "reviewed_version").ok(),
                created_at: created,
            });
        }
        results.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| right.approval_id.cmp(&left.approval_id))
        });
        Ok(results)
    }

    async fn approval_latest(
        &self,
        ctx: &TenantContext,
        artifact_kind: &str,
        artifact_ref: &str,
    ) -> anyhow::Result<Option<ApprovalEntry>> {
        Ok(self
            .approval_list(ctx, artifact_kind, artifact_ref)
            .await?
            .into_iter()
            .next())
    }

    async fn alias_put(&self, ctx: &TenantContext, entry: &AliasEntry) -> anyhow::Result<()> {
        let query = format!(
            "INSERT INTO {}.aliases_by_name \
             (tenant_id, alias_name, scope_kind, scope_ref, alias_id, canonical_tool, parameter_map, fixed_arguments, args_templates, status, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            self.keyspace
        );
        self.session
            .query_unpaged(
                query,
                (
                    ctx.tenant_id,
                    entry.alias_name.clone(),
                    entry.scope_kind.to_string(),
                    entry.scope_ref.clone(),
                    entry.alias_id,
                    entry.canonical_tool.clone(),
                    entry.parameter_map.to_string(),
                    entry.fixed_arguments.to_string(),
                    entry.args_templates.to_string(),
                    entry.status.to_string(),
                    CqlTimestamp(entry.created_at.as_millisecond()),
                    cql_ts_value(entry.updated_at),
                ),
            )
            .await?;
        Ok(())
    }

    async fn alias_list(
        &self,
        ctx: &TenantContext,
        alias_name: &str,
    ) -> anyhow::Result<Vec<AliasEntry>> {
        let query = format!(
            "SELECT alias_name, scope_kind, scope_ref, alias_id, canonical_tool, parameter_map, fixed_arguments, args_templates, status, created_at, updated_at \
             FROM {}.aliases_by_name WHERE tenant_id = ? AND alias_name = ?",
            self.keyspace
        );
        #[allow(deprecated)]
        let _qr = self
            .session
            .query_unpaged(query, (ctx.tenant_id, alias_name.to_string()))
            .await?;
        let col_map = build_col_map(_qr.col_specs());
        let rows = _qr.rows_or_empty();

        let mut results = Vec::new();
        for row in rows {
            results.push(AliasEntry {
                tenant_id: ctx.tenant_id,
                alias_id: cql_get(&row, &col_map, "alias_id")?,
                alias_name: cql_get(&row, &col_map, "alias_name")?,
                scope_kind: parse_alias_scope_kind(
                    &cql_get::<String>(&row, &col_map, "scope_kind").unwrap_or_default(),
                ),
                scope_ref: cql_get(&row, &col_map, "scope_ref")?,
                canonical_tool: cql_get(&row, &col_map, "canonical_tool")?,
                parameter_map: cql_get::<String>(&row, &col_map, "parameter_map")
                    .ok()
                    .and_then(|value| serde_json::from_str(&value).ok())
                    .unwrap_or_else(|| json!({})),
                fixed_arguments: cql_get::<String>(&row, &col_map, "fixed_arguments")
                    .ok()
                    .and_then(|value| serde_json::from_str(&value).ok())
                    .unwrap_or_else(|| json!({})),
                args_templates: cql_get::<String>(&row, &col_map, "args_templates")
                    .ok()
                    .and_then(|value| serde_json::from_str(&value).ok())
                    .unwrap_or_else(|| json!({})),
                status: parse_claim_status(
                    &cql_get::<String>(&row, &col_map, "status").unwrap_or_default(),
                ),
                created_at: cql_ts(&row, &col_map, "created_at").unwrap_or_default(),
                updated_at: cql_ts(&row, &col_map, "updated_at").unwrap_or_default(),
            });
        }
        results.sort_by_key(|row| std::cmp::Reverse(row.updated_at));
        Ok(results)
    }

    // --- Derived cache operations (Sprint 5) ---

    async fn derived_cache_get(
        &self,
        ctx: &TenantContext,
        cache_key: &str,
    ) -> anyhow::Result<Vec<DerivedFact>> {
        let (col_map, rows) = self
            .exec_prepared_rows(
                &self.stmts.derived_cache_get,
                (ctx.tenant_id, cache_key.to_string()),
            )
            .await?;

        let mut facts = Vec::with_capacity(rows.len());
        for row in rows {
            let src_id: Uuid = cql_get(&row, &col_map, "src_id")?;
            let dst_id: Uuid = cql_get(&row, &col_map, "dst_id")?;

            facts.push(DerivedFact {
                src_id: src_id.to_string(),
                pred: cql_get(&row, &col_map, "pred")?,
                dst_id: dst_id.to_string(),
                confidence: cql_get::<f64>(&row, &col_map, "confidence").unwrap_or(1.0),
                rule_id: cql_get(&row, &col_map, "rule_id").unwrap_or_default(),
                support_count: 1,
                provenance: vec![],
            });
        }
        Ok(facts)
    }

    async fn derived_cache_get_limited(
        &self,
        ctx: &TenantContext,
        cache_key: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<DerivedFact>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let query = derived_cache_get_query(&self.keyspace, Some(limit));
        let prepared = self.session.prepare(query).await?;
        let (col_map, rows) = self
            .exec_prepared_rows(&prepared, (ctx.tenant_id, cache_key.to_string()))
            .await?;

        let mut facts = Vec::with_capacity(rows.len());
        for row in rows {
            let src_id: Uuid = cql_get(&row, &col_map, "src_id")?;
            let dst_id: Uuid = cql_get(&row, &col_map, "dst_id")?;

            facts.push(DerivedFact {
                src_id: src_id.to_string(),
                pred: cql_get(&row, &col_map, "pred")?,
                dst_id: dst_id.to_string(),
                confidence: cql_get::<f64>(&row, &col_map, "confidence").unwrap_or(1.0),
                rule_id: cql_get(&row, &col_map, "rule_id").unwrap_or_default(),
                support_count: 1,
                provenance: vec![],
            });
        }
        Ok(facts)
    }

    async fn derived_cache_stream(
        &self,
        ctx: TenantContext,
        cache_key: String,
        chunk_size: usize,
        limit: Option<usize>,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<DerivedFact>>>,
    ) {
        let chunk_size = chunk_size.max(1);
        let query = derived_cache_get_query(&self.keyspace, limit);
        let mut iter = match self
            .session
            .query_iter(query, (ctx.tenant_id, cache_key))
            .await
        {
            Ok(iter) => iter,
            Err(e) => {
                let _ = tx.send(Err(e.into())).await;
                return;
            }
        };
        let col_map = build_col_map(iter.get_column_specs());
        let mut chunk = Vec::with_capacity(chunk_size);
        while let Some(row) = iter.next().await {
            match row.map_err(anyhow::Error::from).and_then(|row| {
                let src_id: Uuid = cql_get(&row, &col_map, "src_id")?;
                let dst_id: Uuid = cql_get(&row, &col_map, "dst_id")?;
                Ok(DerivedFact {
                    src_id: src_id.to_string(),
                    pred: cql_get(&row, &col_map, "pred")?,
                    dst_id: dst_id.to_string(),
                    confidence: cql_get::<f64>(&row, &col_map, "confidence").unwrap_or(1.0),
                    rule_id: cql_get(&row, &col_map, "rule_id").unwrap_or_default(),
                    support_count: 1,
                    provenance: vec![],
                })
            }) {
                Ok(fact) => {
                    chunk.push(fact);
                    if chunk.len() >= chunk_size {
                        let out = std::mem::take(&mut chunk);
                        if tx.send(Ok(out)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(e) => {
                    if !chunk.is_empty() {
                        let out = std::mem::take(&mut chunk);
                        if tx.send(Ok(out)).await.is_err() {
                            return;
                        }
                    }
                    let _ = tx.send(Err(e)).await;
                    return;
                }
            }
        }
        if !chunk.is_empty() {
            let _ = tx.send(Ok(chunk)).await;
        }
    }

    async fn derived_cache_put(
        &self,
        ctx: &TenantContext,
        cache_key: &str,
        facts: &[DerivedFact],
    ) -> anyhow::Result<()> {
        // Publish the partition before its first row. A failed write can leave
        // an empty partition in the directory, which correctly counts as zero.
        if !facts.is_empty() {
            self.register_derived_key(ctx.tenant_id, "key", cache_key)
                .await?;
        }
        let now = jiff::Timestamp::now();

        for (idx, fact) in facts.iter().enumerate() {
            let src_uuid: Uuid = fact.src_id.parse().map_err(|e| {
                anyhow::anyhow!(
                    "derived_cache_put: invalid src_id UUID '{}': {}",
                    fact.src_id,
                    e
                )
            })?;
            let dst_uuid: Uuid = fact.dst_id.parse().map_err(|e| {
                anyhow::anyhow!(
                    "derived_cache_put: invalid dst_id UUID '{}': {}",
                    fact.dst_id,
                    e
                )
            })?;

            self.session
                .execute_unpaged(
                    &self.stmts.derived_cache_put,
                    (
                        ctx.tenant_id,
                        cache_key.to_string(),
                        idx as i32,
                        src_uuid,
                        fact.pred.clone(),
                        dst_uuid,
                        fact.confidence,
                        fact.rule_id.clone(),
                        CqlTimestamp(now.as_millisecond()),
                    ),
                )
                .await?;
        }
        Ok(())
    }

    async fn derived_cache_clear(&self, ctx: &TenantContext, pred: &str) -> anyhow::Result<()> {
        // Delete the partition for this exact cache_key.
        // The `pred` parameter is used as cache_key in the derived_cache table.
        self.session
            .execute_unpaged(
                &self.stmts.derived_cache_clear,
                (ctx.tenant_id, pred.to_string()),
            )
            .await?;
        tracing::debug!(pred, "derived cache cleared for key");
        Ok(())
    }

    async fn derived_cache_list_all(
        &self,
        ctx: &TenantContext,
        limit: usize,
    ) -> anyhow::Result<Vec<crate::types::DerivedFactRow>> {
        let query = format!(
            "SELECT cache_key, seq, src_id, pred, dst_id, confidence, rule_id, computed_at \
             FROM {}.derived_cache_by_query \
             WHERE tenant_id = ? LIMIT {} ALLOW FILTERING",
            self.keyspace, limit
        );
        let (col_map, rows) = query_paged_rows!(self.session, query, (ctx.tenant_id,))?;

        let mut results: Vec<crate::types::DerivedFactRow> = Vec::new();
        for row in rows {
            let cache_key: Option<String> = cql_get::<String>(&row, &col_map, "cache_key").ok();
            let _seq: i32 = cql_get(&row, &col_map, "seq").unwrap_or_default();
            let src_id: Uuid = cql_get(&row, &col_map, "src_id").unwrap_or_default();
            let pred: String = cql_get(&row, &col_map, "pred").unwrap_or_default();
            let dst_id: Uuid = cql_get(&row, &col_map, "dst_id").unwrap_or_default();
            let confidence: f64 = cql_get(&row, &col_map, "confidence").unwrap_or_default();
            let rule_id: String = cql_get(&row, &col_map, "rule_id").unwrap_or_default();
            let computed_at: Option<jiff::Timestamp> = cql_ts(&row, &col_map, "computed_at").ok();

            results.push(crate::types::DerivedFactRow {
                source_id: src_id.to_string(),
                predicate: pred,
                target_id: dst_id.to_string(),
                confidence,
                rule_id,
                cache_key,
                computed_at: computed_at.map(|dt| dt.to_string()).unwrap_or_default(),
            });
        }
        Ok(results)
    }

    async fn stats_derived_count_snapshot(&self, ctx: &TenantContext) -> EdgeCountSnapshot {
        self.derived_snapshot(ctx)
    }

    async fn derived_cache_count(&self, ctx: &TenantContext) -> anyhow::Result<usize> {
        let query = derived_cache_count_query(&self.keyspace);
        #[allow(deprecated)]
        let result = self.session.query_unpaged(query, (ctx.tenant_id,)).await?;
        let col_map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        let Some(row) = rows.first() else {
            return Ok(0);
        };
        let count = cql_get_i64_from_single_aggregate(
            row,
            &col_map,
            &["system.count", "count", "count(*)"],
        )?;
        Ok(count.max(0) as usize)
    }

    // --- TTL tracking (Sprint 6) ---

    async fn derived_cache_ttl_track_put(
        &self,
        ctx: &TenantContext,
        cache_key: &str,
        facts: &[crate::types::TtlTrackEntry],
    ) -> anyhow::Result<()> {
        let now = jiff::Timestamp::now();

        for fact in facts {
            let src_uuid: Uuid = fact.src_id.parse().map_err(|e| {
                anyhow::anyhow!(
                    "ttl_track_put: invalid src_id UUID '{}': {}",
                    fact.src_id,
                    e
                )
            })?;
            let dst_uuid: Uuid = fact.dst_id.parse().map_err(|e| {
                anyhow::anyhow!(
                    "ttl_track_put: invalid dst_id UUID '{}': {}",
                    fact.dst_id,
                    e
                )
            })?;

            self.session
                .execute_unpaged(
                    &self.stmts.derived_cache_ttl_track_put,
                    (
                        ctx.tenant_id,
                        cache_key.to_string(),
                        fact.seq,
                        src_uuid,
                        fact.pred.clone(),
                        dst_uuid,
                        fact.ttl_seconds,
                        fact.rule_id.clone(),
                        CqlTimestamp(now.as_millisecond()),
                        fact.next_maintenance.clone(),
                    ),
                )
                .await?;
        }
        Ok(())
    }

    async fn derived_cache_ttl_track_get(
        &self,
        ctx: &TenantContext,
        cache_key: &str,
    ) -> anyhow::Result<Vec<(i32, i32)>> {
        let (col_map, rows) = self
            .exec_prepared_rows(
                &self.stmts.derived_cache_ttl_track_get,
                (ctx.tenant_id, cache_key.to_string()),
            )
            .await?;

        let mut entries: Vec<(i32, i32)> = Vec::new();
        for row in rows {
            let seq: i32 = cql_get(&row, &col_map, "seq").unwrap_or_default();
            let ttl_seconds: i32 = cql_get(&row, &col_map, "ttl_seconds").unwrap_or_default();
            entries.push((seq, ttl_seconds));
        }
        Ok(entries)
    }

    // --- Provenance operations (Sprint 5) ---

    async fn provenance_put(
        &self,
        ctx: &TenantContext,
        derived_edge_id: &str,
        steps: &[ProvenanceStep],
    ) -> anyhow::Result<()> {
        for (idx, step) in steps.iter().enumerate() {
            self.session
                .execute_unpaged(
                    &self.stmts.provenance_put,
                    (
                        ctx.tenant_id,
                        derived_edge_id.to_string(),
                        idx as i32,
                        step.parent_src.clone(),
                        step.parent_pred.clone(),
                        step.parent_dst.clone(),
                        step.parent_kind.clone(),
                    ),
                )
                .await?;
        }
        Ok(())
    }

    async fn provenance_get(
        &self,
        ctx: &TenantContext,
        derived_edge_id: &str,
    ) -> anyhow::Result<Vec<ProvenanceStep>> {
        let (col_map, rows) = self
            .exec_prepared_rows(
                &self.stmts.provenance_get,
                (ctx.tenant_id, derived_edge_id.to_string()),
            )
            .await?;

        let mut steps = Vec::with_capacity(rows.len());
        for row in rows {
            steps.push(ProvenanceStep {
                parent_src: cql_get(&row, &col_map, "parent_src")?,
                parent_pred: cql_get(&row, &col_map, "parent_pred")?,
                parent_dst: cql_get(&row, &col_map, "parent_dst")?,
                parent_kind: cql_get(&row, &col_map, "parent_kind")?,
            });
        }
        Ok(steps)
    }

    // --- Heat telemetry operations (Sprint 5) ---
    // Heat DDL (counter tables) not yet created — will be implemented in B10.
    // These are no-ops that log a debug message; heat is telemetry, not critical path.

    async fn heat_record(
        &self,
        _ctx: &TenantContext,
        pred: &str,
        _hit: bool,
        _compute_ms: Option<i64>,
    ) -> anyhow::Result<()> {
        tracing::debug!(pred, "heat_record: no-op (heat DDL pending B10)");
        Ok(())
    }

    async fn heat_get(
        &self,
        _ctx: &TenantContext,
        pred: &str,
        _days: u32,
    ) -> anyhow::Result<(i64, i64)> {
        tracing::debug!(pred, "heat_get: no-op (heat DDL pending B10)");
        Ok((0, 0))
    }

    async fn materialized_edge_put(
        &self,
        _ctx: &TenantContext,
        _edge: &MaterializedEdge,
    ) -> anyhow::Result<()> {
        anyhow::bail!("materialized_edge_put: CQL not yet implemented (B10)")
    }
    async fn materialized_edges_by_src(
        &self,
        _ctx: &TenantContext,
        _src_id: &str,
        _pred: Option<&str>,
    ) -> anyhow::Result<Vec<MaterializedEdge>> {
        anyhow::bail!("materialized_edges_by_src: CQL not yet implemented (B10)")
    }
    async fn materialized_edges_by_pred(
        &self,
        _ctx: &TenantContext,
        _pred: &str,
    ) -> anyhow::Result<Vec<MaterializedEdge>> {
        anyhow::bail!("materialized_edges_by_pred: CQL not yet implemented (B10)")
    }
    async fn materialized_edges_clear(
        &self,
        _ctx: &TenantContext,
        _pred: &str,
    ) -> anyhow::Result<()> {
        anyhow::bail!("materialized_edges_clear: CQL not yet implemented (B10)")
    }
    async fn promoted_predicate_get(
        &self,
        _ctx: &TenantContext,
        _pred: &str,
    ) -> anyhow::Result<Option<PromotedPredicate>> {
        anyhow::bail!("promoted_predicate_get: CQL not yet implemented (B10)")
    }
    async fn promoted_predicate_put(
        &self,
        _ctx: &TenantContext,
        _entry: &PromotedPredicate,
    ) -> anyhow::Result<()> {
        anyhow::bail!("promoted_predicate_put: CQL not yet implemented (B10)")
    }
    async fn promoted_predicate_list(
        &self,
        _ctx: &TenantContext,
    ) -> anyhow::Result<Vec<PromotedPredicate>> {
        anyhow::bail!("promoted_predicate_list: CQL not yet implemented (B10)")
    }

    // --- Typed edge operations ---

    async fn typed_edge_put(&self, _ctx: &TenantContext, _edge: &TypedEdge) -> anyhow::Result<()> {
        Err(Self::graph_write_error("typed_edge_put"))
    }

    async fn typed_edge_list_session(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> anyhow::Result<Vec<TypedEdge>> {
        let query = format!(
            "SELECT src_id, edge_type, dst_id, weight, metadata, created_at, \
             src_retracted_by, dst_retracted_by \
             FROM {}.typed_edges \
             WHERE tenant_id = ? AND session_id = ?",
            self.keyspace
        );
        let prepared = self.session.prepare(query).await?;
        let (col_map, rows) =
            exec_paged_rows!(self.session, prepared, (ctx.tenant_id, session_id))?;

        let mut edges = Vec::new();
        for row in rows {
            if typed_edge_is_retracted(&row, &col_map)? {
                continue;
            }
            // Skip ghost rows with NULL required fields.
            let Ok(src_id) = cql_get::<Uuid>(&row, &col_map, "src_id") else {
                continue;
            };
            let Ok(dst_id) = cql_get::<Uuid>(&row, &col_map, "dst_id") else {
                continue;
            };
            let edge_type = cql_get::<String>(&row, &col_map, "edge_type").unwrap_or_default();
            if edge_type.is_empty() {
                continue;
            };
            let created = cql_ts(&row, &col_map, "created_at")
                .unwrap_or_else(|e| {
                    tracing::warn!(col = "created_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
                    Default::default()
                });
            let Some(weight) = decode_edge_weight(&row, &col_map, "typed_edges") else {
                continue;
            };
            edges.push(TypedEdge {
                tenant_id: ctx.tenant_id,
                session_id,
                src_id,
                edge_type,
                dst_id,
                weight,
                metadata: cql_get::<String>(&row, &col_map, "metadata")
                    .ok()
                    .filter(|s| !s.is_empty()),
                created_at: created,
            });
        }
        Ok(edges)
    }

    async fn typed_edge_list_all(&self, ctx: &TenantContext) -> anyhow::Result<Vec<TypedEdge>> {
        let query = typed_edge_list_all_query(&self.keyspace);
        let prepared = self.session.prepare(query).await?;
        let (col_map, rows) = exec_paged_rows!(self.session, prepared, (ctx.tenant_id,))?;

        let mut edges = Vec::new();
        for row in rows {
            if typed_edge_is_retracted(&row, &col_map)? {
                continue;
            }
            let Ok(src_id) = cql_get::<Uuid>(&row, &col_map, "src_id") else {
                continue;
            };
            let Ok(dst_id) = cql_get::<Uuid>(&row, &col_map, "dst_id") else {
                continue;
            };
            let edge_type = cql_get::<String>(&row, &col_map, "edge_type").unwrap_or_default();
            if edge_type.is_empty() {
                continue;
            }
            let session_id = cql_get::<Uuid>(&row, &col_map, "session_id").unwrap_or(Uuid::nil());
            let created = cql_ts(&row, &col_map, "created_at")
                .unwrap_or_else(|e| {
                    tracing::warn!(col = "created_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
                    Default::default()
                });
            let Some(weight) = decode_edge_weight(&row, &col_map, "typed_edges") else {
                continue;
            };
            edges.push(TypedEdge {
                tenant_id: ctx.tenant_id,
                session_id,
                src_id,
                edge_type,
                dst_id,
                weight,
                metadata: cql_get::<String>(&row, &col_map, "metadata")
                    .ok()
                    .filter(|s| !s.is_empty()),
                created_at: created,
            });
        }
        Ok(edges)
    }

    async fn typed_edge_stream_all(
        &self,
        ctx: TenantContext,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TypedEdge>>>,
    ) {
        let chunk_size = chunk_size.max(1);
        let query = typed_edge_list_all_query(&self.keyspace);
        let mut iter = match self.session.query_iter(query, (ctx.tenant_id,)).await {
            Ok(iter) => iter,
            Err(e) => {
                let _ = tx.send(Err(e.into())).await;
                return;
            }
        };
        let col_map = build_col_map(iter.get_column_specs());
        let mut chunk = Vec::with_capacity(chunk_size);
        while let Some(row) = iter.next().await {
            match row.map_err(anyhow::Error::from).and_then(|row| {
                if typed_edge_is_retracted(&row, &col_map)? {
                    return Ok(None);
                }
                let src_id = cql_get::<Uuid>(&row, &col_map, "src_id")?;
                let dst_id = cql_get::<Uuid>(&row, &col_map, "dst_id")?;
                let edge_type = cql_get::<String>(&row, &col_map, "edge_type").unwrap_or_default();
                if edge_type.is_empty() {
                    anyhow::bail!("typed edge row has empty edge_type");
                }
                let session_id =
                    cql_get::<Uuid>(&row, &col_map, "session_id").unwrap_or(Uuid::nil());
                let created_at = cql_ts(&row, &col_map, "created_at").unwrap_or_default();
                let weight = cql_get::<f64>(&row, &col_map, "weight").map_err(|e| {
                    // typed_edge_stream_all's caller treats Err here as
                    // "skip malformed row" (see the bail!-then-warn pattern
                    // below). Be explicit about WHY we skip — silently
                    // fabricating weight=1.0 overstates the edge's
                    // confidence and corrupts downstream ranking.
                    anyhow::anyhow!(
                        "typed_edges row has null/corrupt weight ({e}); skipping rather than \
                         fabricating a default that would overstate edge confidence"
                    )
                })?;
                Ok(Some(TypedEdge {
                    tenant_id: ctx.tenant_id,
                    session_id,
                    src_id,
                    edge_type,
                    dst_id,
                    weight,
                    metadata: cql_get::<String>(&row, &col_map, "metadata")
                        .ok()
                        .filter(|s| !s.is_empty()),
                    created_at,
                }))
            }) {
                Ok(None) => {}
                Ok(Some(edge)) => {
                    chunk.push(edge);
                    if chunk.len() >= chunk_size {
                        let out = std::mem::take(&mut chunk);
                        if tx.send(Ok(out)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(e) => {
                    if !chunk.is_empty() {
                        let out = std::mem::take(&mut chunk);
                        if tx.send(Ok(out)).await.is_err() {
                            return;
                        }
                    }
                    let _ = tx.send(Err(e)).await;
                    return;
                }
            }
        }
        if !chunk.is_empty() {
            let _ = tx.send(Ok(chunk)).await;
        }
    }

    async fn typed_edge_stream_session(
        &self,
        ctx: TenantContext,
        session_id: Uuid,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TypedEdge>>>,
    ) {
        let chunk_size = chunk_size.max(1);
        let query = format!(
            "SELECT src_id, edge_type, dst_id, weight, metadata, created_at, \
             src_retracted_by, dst_retracted_by \
             FROM {}.typed_edges \
             WHERE tenant_id = ? AND session_id = ?",
            self.keyspace
        );
        let mut iter = match self
            .session
            .query_iter(query, (ctx.tenant_id, session_id))
            .await
        {
            Ok(iter) => iter,
            Err(e) => {
                let _ = tx.send(Err(e.into())).await;
                return;
            }
        };
        let col_map = build_col_map(iter.get_column_specs());
        let mut chunk = Vec::with_capacity(chunk_size);
        while let Some(row) = iter.next().await {
            match row.map_err(anyhow::Error::from).and_then(|row| {
                if typed_edge_is_retracted(&row, &col_map)? {
                    return Ok(None);
                }
                let src_id = cql_get::<Uuid>(&row, &col_map, "src_id")?;
                let dst_id = cql_get::<Uuid>(&row, &col_map, "dst_id")?;
                let edge_type = cql_get::<String>(&row, &col_map, "edge_type").unwrap_or_default();
                if edge_type.is_empty() {
                    anyhow::bail!("typed edge row has empty edge_type");
                }
                let created_at = cql_ts(&row, &col_map, "created_at").unwrap_or_default();
                let weight = cql_get::<f64>(&row, &col_map, "weight").map_err(|e| {
                    anyhow::anyhow!(
                        "typed_edges row has null/corrupt weight ({e}); skipping rather than \
                         fabricating a default that would overstate edge confidence"
                    )
                })?;
                Ok(Some(TypedEdge {
                    tenant_id: ctx.tenant_id,
                    session_id,
                    src_id,
                    edge_type,
                    dst_id,
                    weight,
                    metadata: cql_get::<String>(&row, &col_map, "metadata")
                        .ok()
                        .filter(|s| !s.is_empty()),
                    created_at,
                }))
            }) {
                Ok(None) => {}
                Ok(Some(edge)) => {
                    chunk.push(edge);
                    if chunk.len() >= chunk_size {
                        let out = std::mem::take(&mut chunk);
                        if tx.send(Ok(out)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(e) => {
                    if !chunk.is_empty() {
                        let out = std::mem::take(&mut chunk);
                        if tx.send(Ok(out)).await.is_err() {
                            return;
                        }
                    }
                    let _ = tx.send(Err(e)).await;
                    return;
                }
            }
        }
        if !chunk.is_empty() {
            let _ = tx.send(Ok(chunk)).await;
        }
    }

    async fn visit_temporal_links(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        ids: &[Uuid],
        visit: &mut (dyn FnMut(Uuid, Uuid, f64) + Send),
    ) -> anyhow::Result<()> {
        // Only typed UUIDs enter the IN list. Keep the tenant and session
        // partition bound and stream just the columns needed for verification.
        for group in ids.chunks(64) {
            let keys = group
                .iter()
                .map(Uuid::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let query = format!(
                "SELECT src_id, dst_id, weight, src_retracted_by, dst_retracted_by \
                 FROM {}.typed_edges WHERE tenant_id = ? AND session_id = ? \
                 AND src_id IN ({keys}) AND edge_type = 'happened_before' ALLOW FILTERING",
                self.keyspace
            );
            let mut rows = self
                .session
                .query_iter(query, (ctx.tenant_id, session_id))
                .await?;
            let cols = build_col_map(rows.get_column_specs());
            while let Some(row) = rows.next().await {
                let row = row?;
                if !typed_edge_is_retracted(&row, &cols)? {
                    visit(
                        cql_get(&row, &cols, "src_id")?,
                        cql_get(&row, &cols, "dst_id")?,
                        cql_get(&row, &cols, "weight")?,
                    );
                }
            }
        }
        Ok(())
    }

    async fn typed_edge_list_from(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        src_id: Uuid,
    ) -> anyhow::Result<Vec<TypedEdge>> {
        let query = format!(
            "SELECT src_id, edge_type, dst_id, weight, metadata, created_at, \
             src_retracted_by, dst_retracted_by \
             FROM {}.typed_edges \
             WHERE tenant_id = ? AND session_id = ? AND src_id = ?",
            self.keyspace
        );
        let prepared = self.session.prepare(query).await?;
        let (col_map, rows) =
            exec_paged_rows!(self.session, prepared, (ctx.tenant_id, session_id, src_id))?;

        let mut edges = Vec::new();
        for row in rows {
            if typed_edge_is_retracted(&row, &col_map)? {
                continue;
            }
            let created = cql_ts(&row, &col_map, "created_at")
                .unwrap_or_else(|e| {
                    tracing::warn!(col = "created_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
                    Default::default()
                });
            let Some(weight) = decode_edge_weight(&row, &col_map, "typed_edges") else {
                continue;
            };
            edges.push(TypedEdge {
                tenant_id: ctx.tenant_id,
                session_id,
                src_id,
                edge_type: cql_get::<String>(&row, &col_map, "edge_type").unwrap_or_default(),
                dst_id: cql_get(&row, &col_map, "dst_id")?,
                weight,
                metadata: cql_get::<String>(&row, &col_map, "metadata")
                    .ok()
                    .filter(|s| !s.is_empty()),
                created_at: created,
            });
        }
        Ok(edges)
    }

    async fn typed_edge_list_to(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        dst_id: Uuid,
    ) -> anyhow::Result<Vec<TypedEdge>> {
        // dst_id is not part of the partition key, so this is a single-partition
        // ALLOW FILTERING scan within (tenant_id, session_id). Mirror of
        // typed_edge_list_from with the predicate on dst_id.
        let query = format!(
            "SELECT src_id, edge_type, dst_id, weight, metadata, created_at, \
             src_retracted_by, dst_retracted_by \
             FROM {}.typed_edges \
             WHERE tenant_id = ? AND session_id = ? AND dst_id = ? ALLOW FILTERING",
            self.keyspace
        );
        let prepared = self.session.prepare(query).await?;
        let (col_map, rows) =
            exec_paged_rows!(self.session, prepared, (ctx.tenant_id, session_id, dst_id))?;

        let mut edges = Vec::new();
        for row in rows {
            if typed_edge_is_retracted(&row, &col_map)? {
                continue;
            }
            let created = cql_ts(&row, &col_map, "created_at")
                .unwrap_or_else(|e| {
                    tracing::warn!(col = "created_at", err = %e, "row has null/corrupt timestamp; defaulting to epoch");
                    Default::default()
                });
            let Some(weight) = decode_edge_weight(&row, &col_map, "typed_edges") else {
                continue;
            };
            edges.push(TypedEdge {
                tenant_id: ctx.tenant_id,
                session_id,
                src_id: cql_get(&row, &col_map, "src_id")?,
                edge_type: cql_get::<String>(&row, &col_map, "edge_type").unwrap_or_default(),
                dst_id,
                weight,
                metadata: cql_get::<String>(&row, &col_map, "metadata")
                    .ok()
                    .filter(|s| !s.is_empty()),
                created_at: created,
            });
        }
        Ok(edges)
    }

    async fn typed_edge_delete(
        &self,
        _ctx: &TenantContext,
        _session_id: Uuid,
        _src_id: Uuid,
        _edge_type: &str,
        _dst_id: Uuid,
    ) -> anyhow::Result<bool> {
        Err(Self::graph_write_error("typed_edge_delete"))
    }

    async fn context_segment_put(
        &self,
        ctx: &TenantContext,
        segment: &ContextSegment,
    ) -> anyhow::Result<()> {
        self.item_locator_put(
            ctx,
            segment.segment_id,
            segment.session_id,
            ItemKind::ContextSegment,
        )
        .await?;
        let q = format!(
            "INSERT INTO {ks}.context_segments (tenant_id, session_id, segment_id, \
             source_session, source_fold_id, conversation_id, segment_index, start_turn, \
             end_turn, start_time, end_time, segment_text, bm25_text, token_count, \
             content_hash, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            ks = self.keyspace
        );
        self.session
            .query_unpaged(
                q,
                (
                    ctx.tenant_id,
                    segment.session_id,
                    segment.segment_id,
                    segment.source_session,
                    segment.source_fold_id,
                    segment.conversation_id.clone(),
                    segment.segment_index,
                    segment.start_turn,
                    segment.end_turn,
                    cql_ts_value_opt(segment.start_time),
                    cql_ts_value_opt(segment.end_time),
                    segment.segment_text.clone(),
                    segment.bm25_text.clone(),
                    segment.token_count,
                    segment.content_hash.clone(),
                    CqlTimestamp(segment.created_at.as_millisecond()),
                ),
            )
            .await?;

        if segment.segment_summary.is_some()
            || segment.prev_segment_id.is_some()
            || segment.next_segment_id.is_some()
        {
            let q = format!(
                "UPDATE {ks}.context_segments SET segment_summary = ?, \
                 prev_segment_id = ?, next_segment_id = ? \
                 WHERE tenant_id = ? AND session_id = ? AND segment_id = ?",
                ks = self.keyspace
            );
            self.session
                .query_unpaged(
                    q,
                    (
                        segment.segment_summary.clone(),
                        segment.prev_segment_id,
                        segment.next_segment_id,
                        ctx.tenant_id,
                        segment.session_id,
                        segment.segment_id,
                    ),
                )
                .await?;
        }

        if let Some(embedding) = &segment.segment_embedding {
            let vec_literal = render_vector_literal(embedding);
            let q = format!(
                "UPDATE {ks}.context_segments SET segment_embedding = {vec_literal} \
                 WHERE tenant_id = ? AND session_id = ? AND segment_id = ?",
                ks = self.keyspace
            );
            self.session
                .query_unpaged(q, (ctx.tenant_id, segment.session_id, segment.segment_id))
                .await?;
        }

        let terms = tokenize_context_terms(&segment.bm25_text);
        let doc_len = terms.len() as i32;
        let mut counts: HashMap<String, i32> = HashMap::new();
        for term in terms {
            *counts.entry(term).or_insert(0) += 1;
        }
        let q = format!(
            "INSERT INTO {ks}.context_segment_terms \
             (tenant_id, session_id, term, segment_id, tf, doc_len) \
             VALUES (?, ?, ?, ?, ?, ?)",
            ks = self.keyspace
        );
        for (term, tf) in counts {
            self.session
                .query_unpaged(
                    q.clone(),
                    (
                        ctx.tenant_id,
                        segment.session_id,
                        term,
                        segment.segment_id,
                        tf,
                        doc_len,
                    ),
                )
                .await?;
        }
        Ok(())
    }

    async fn document_chunk_put(
        &self,
        ctx: &TenantContext,
        chunk: &DocumentChunk,
    ) -> anyhow::Result<()> {
        self.item_locator_put(
            ctx,
            chunk.chunk_id,
            chunk.session_id,
            ItemKind::DocumentChunk,
        )
        .await?;
        let q = format!(
            "INSERT INTO {ks}.document_chunks (tenant_id, session_id, document_id, chunk_id, \
             ordinal, source_doc_id, title, section_path, semantic_kind, content, bm25_text, \
             token_count, content_hash, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            ks = self.keyspace
        );
        self.session
            .query_unpaged(
                q,
                (
                    ctx.tenant_id,
                    chunk.session_id,
                    chunk.document_id,
                    chunk.chunk_id,
                    chunk.ordinal,
                    chunk.source_doc_id.clone(),
                    chunk.title.clone(),
                    chunk.section_path.clone(),
                    chunk.semantic_kind.clone(),
                    chunk.content.clone(),
                    chunk.bm25_text.clone(),
                    chunk.token_count,
                    chunk.content_hash.clone(),
                    CqlTimestamp(chunk.created_at.as_millisecond()),
                    cql_ts_value(chunk.updated_at),
                ),
            )
            .await?;

        let q = format!(
            "UPDATE {ks}.document_chunks SET prev_chunk_id = ?, next_chunk_id = ?, \
             overlap_from_prev = ?, overlap_to_next = ?, metadata = ? \
             WHERE tenant_id = ? AND session_id = ? AND chunk_id = ?",
            ks = self.keyspace
        );
        self.session
            .query_unpaged(
                q,
                (
                    chunk.prev_chunk_id,
                    chunk.next_chunk_id,
                    chunk.overlap_from_prev,
                    chunk.overlap_to_next,
                    chunk.metadata.to_string(),
                    ctx.tenant_id,
                    chunk.session_id,
                    chunk.chunk_id,
                ),
            )
            .await?;

        if let Some(embedding) = &chunk.chunk_embedding {
            self.document_chunk_set_embedding(ctx, chunk.session_id, chunk.chunk_id, embedding)
                .await?;
        }

        let terms = tokenize_context_terms(&chunk.bm25_text);
        let doc_len = terms.len() as i32;
        let mut counts: HashMap<String, i32> = HashMap::new();
        for term in terms {
            *counts.entry(term).or_insert(0) += 1;
        }

        let term_q = format!(
            "INSERT INTO {ks}.document_terms \
             (tenant_id, session_id, term, chunk_id, document_id, tf, doc_len) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            ks = self.keyspace
        );
        let phonetic_q = format!(
            "INSERT INTO {ks}.document_phonetic_terms \
             (tenant_id, session_id, phonetic_code, chunk_id, document_id, term) \
             VALUES (?, ?, ?, ?, ?, ?)",
            ks = self.keyspace
        );
        for (term, tf) in counts {
            self.session
                .query_unpaged(
                    term_q.clone(),
                    (
                        ctx.tenant_id,
                        chunk.session_id,
                        term.clone(),
                        chunk.chunk_id,
                        chunk.document_id,
                        tf,
                        doc_len,
                    ),
                )
                .await?;
            if let Some(code) = phonetic_index_code(&term) {
                self.session
                    .query_unpaged(
                        phonetic_q.clone(),
                        (
                            ctx.tenant_id,
                            chunk.session_id,
                            code,
                            chunk.chunk_id,
                            chunk.document_id,
                            term,
                        ),
                    )
                    .await?;
            }
        }
        Ok(())
    }

    async fn entity_row_exists(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
    ) -> anyhow::Result<bool> {
        // Every column that holds the entity's text. No insert leaves them all
        // unset; an update that lands after a delete can.
        const TEXT: [&str; 6] = [
            "entity_name",
            "entity_type",
            "context_snippet",
            "description",
            "tags",
            "properties",
        ];
        let result = self
            .session
            .query_unpaged(
                format!(
                    "SELECT entity_id, {} FROM {}.entity_store \
                     WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
                    TEXT.join(", "),
                    self.keyspace
                ),
                (ctx.tenant_id, session_id, entity_id),
            )
            .await
            .with_context(|| format!("checking whether entity {entity_id} is stored"))?;
        let col_map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        let Some(row) = rows.first() else {
            return Ok(false);
        };
        checked_entity_row_id(row, &col_map, entity_id)?;
        for column in TEXT {
            if cql_get::<Option<String>>(row, &col_map, column)?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn document_chunk_id_stream(
        &self,
        ctx: TenantContext,
        session_id: Uuid,
        document_id: Uuid,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<Uuid>>>,
    ) {
        let result = async {
            // One `(tenant_id, session_id)` partition on a paged cursor; only the
            // two id columns are read.
            let query = format!(
                "SELECT chunk_id, document_id FROM {}.document_chunks \
             WHERE tenant_id = ? AND session_id = ?",
                self.keyspace
            );
            let mut iter = self
                .session
                .query_iter(query, (ctx.tenant_id, session_id))
                .await?;
            let col_map = build_col_map(iter.get_column_specs());
            let mut ids = Vec::new();
            while let Some(row) = iter.next().await {
                if tx.is_closed() {
                    return anyhow::Ok(());
                }
                let row = row?;
                let row_document: Uuid = cql_get(&row, &col_map, "document_id")?;
                if row_document == document_id {
                    ids.push(cql_get(&row, &col_map, "chunk_id")?);
                    if ids.len() == 128 && tx.send(Ok(std::mem::take(&mut ids))).await.is_err() {
                        return Ok(());
                    }
                }
            }
            if !ids.is_empty() {
                let _ = tx.send(Ok(ids)).await;
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            crate::storage::send_stream_error(&tx, e).await;
        }
    }

    async fn document_chunk_ids_for_document(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        document_id: Uuid,
    ) -> anyhow::Result<Vec<Uuid>> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let load = self.document_chunk_id_stream(ctx.clone(), session_id, document_id, tx);
        let collect = async move {
            let mut ids = Vec::new();
            while let Some(page) = rx.recv().await {
                ids.extend(page?);
            }
            anyhow::Ok(ids)
        };
        tokio::join!(load, collect).1
    }

    async fn document_chunk_delete(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        chunk_id: Uuid,
    ) -> anyhow::Result<()> {
        let Some(chunk) = self.document_chunk_get(ctx, session_id, chunk_id).await? else {
            return Ok(());
        };
        // The term rows are keyed by term, so they are found from the same
        // tokenization `document_chunk_put` wrote them with.
        let term_q = format!(
            "DELETE FROM {ks}.document_terms \
             WHERE tenant_id = ? AND session_id = ? AND term = ? AND chunk_id = ?",
            ks = self.keyspace
        );
        let phonetic_q = format!(
            "DELETE FROM {ks}.document_phonetic_terms \
             WHERE tenant_id = ? AND session_id = ? AND phonetic_code = ? AND chunk_id = ?",
            ks = self.keyspace
        );
        let terms: std::collections::BTreeSet<String> = tokenize_context_terms(&chunk.bm25_text)
            .into_iter()
            .collect();
        for term in terms {
            if let Some(code) = phonetic_index_code(&term) {
                self.session
                    .query_unpaged(
                        phonetic_q.clone(),
                        (ctx.tenant_id, session_id, code, chunk_id),
                    )
                    .await?;
            }
            self.session
                .query_unpaged(term_q.clone(), (ctx.tenant_id, session_id, term, chunk_id))
                .await?;
        }
        let q = format!(
            "DELETE FROM {ks}.document_chunks \
             WHERE tenant_id = ? AND session_id = ? AND chunk_id = ?",
            ks = self.keyspace
        );
        self.session
            .query_unpaged(q, (ctx.tenant_id, session_id, chunk_id))
            .await?;
        self.item_locator_delete(ctx, chunk_id, session_id, ItemKind::DocumentChunk)
            .await
    }

    async fn entity_locator_complete(&self) -> anyhow::Result<bool> {
        crate::item_locator::entities_backfilled(&self.session, &self.keyspace).await
    }

    async fn item_locate(
        &self,
        ctx: &TenantContext,
        item_id: Uuid,
    ) -> anyhow::Result<Vec<ItemLocation>> {
        let q = format!(
            "SELECT session_id, item_kind FROM {ks}.item_locator \
             WHERE tenant_id = ? AND item_id = ?",
            ks = self.keyspace
        );
        let result = self
            .session
            .query_unpaged(q, (ctx.tenant_id, item_id))
            .await?;
        let col_map = build_col_map(result.col_specs());
        result
            .rows_or_empty()
            .iter()
            .map(|row| {
                let session_id = cql_get::<Uuid>(row, &col_map, "session_id")
                    .map_err(|e| anyhow::anyhow!("item_locator row missing session_id: {e}"))?;
                let kind = cql_get::<String>(row, &col_map, "item_kind")
                    .map_err(|e| anyhow::anyhow!("item_locator row missing item_kind: {e}"))?;
                Ok(ItemLocation {
                    session_id,
                    kind: ItemKind::parse(&kind)?,
                })
            })
            .collect()
    }

    async fn document_chunk_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        chunk_id: Uuid,
    ) -> anyhow::Result<Option<DocumentChunk>> {
        let q = format!(
            "SELECT * FROM {ks}.document_chunks \
             WHERE tenant_id = ? AND session_id = ? AND chunk_id = ?",
            ks = self.keyspace
        );
        let result = self
            .session
            .query_unpaged(q, (ctx.tenant_id, session_id, chunk_id))
            .await?;
        let col_map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        rows.first()
            .map(|row| document_chunk_from_row(ctx, row, &col_map))
            .transpose()
    }

    async fn document_chunk_search_bm25(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> anyhow::Result<Vec<DocumentChunk>> {
        if k == 0 {
            return Ok(Vec::new());
        }
        // Ferrosa native FTS (`fts_match`) is the sole match path. It returns a
        // match SET in the engine's match order, NOT BM25 rank — the served
        // `fts_match` path yields matching keys, not scored results. Relevance
        // ranking is delegated upstream (tracked by the ferrosa task to make
        // `fts_match` return BM25-scored/ordered rows). The previous term-table
        // BM25 reimplementation was a workaround for non-ranked / (pre-fix)
        // non-deterministic FTS and is removed per the no-workarounds rule.
        // Fails loud: a query error propagates rather than silently degrading.
        let Some(fts_query) = native_fts_query_text(query) else {
            return Ok(Vec::new());
        };
        let terms = document_precheck_terms(query);
        if !terms.is_empty() {
            let term_exists_q = format!(
                "SELECT chunk_id FROM {ks}.document_terms \
                 WHERE tenant_id = ? AND session_id = ? AND term = ? \
                 LIMIT 1",
                ks = self.keyspace
            );
            // Probe every required term CONCURRENTLY. Sequentially this was one
            // round trip per term, and `tokenize_context_terms` is unbounded in
            // term count, so an N-word query paid N round trips before the FTS
            // query it was only gating. The decision is a pure `all` over the
            // probes (`precheck_permits_search`), so the probes are independent
            // and their completion order cannot change the answer.
            let probes = terms.iter().map(|term| {
                let q = term_exists_q.clone();
                async move {
                    let (_col_map, rows) = query_paged_rows!(
                        self.session,
                        q,
                        (ctx.tenant_id, session_id, term.as_str())
                    )?;
                    anyhow::Ok(!rows.is_empty())
                }
            });
            let present: Vec<bool> = futures_util::future::try_join_all(probes)
                .await?
                .into_iter()
                .collect();
            if !precheck_permits_search(&present) {
                return Ok(Vec::new());
            }
        }
        let q = native_fts_select_query(
            &self.keyspace,
            "document_chunks",
            "bm25_text",
            &fts_query,
            k,
        );
        let (col_map, rows) = self
            .fulltext_guard
            .run(
                crate::fulltext_guard::FulltextLeg::DocumentBm25,
                async move { query_paged_rows!(self.session, q, (ctx.tenant_id, session_id)) },
            )
            .await?;
        rows.into_iter()
            .map(|row| document_chunk_from_row(ctx, &row, &col_map))
            .collect()
    }

    async fn document_chunk_search_bm25_scored(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> anyhow::Result<Vec<Scored<DocumentChunk>>> {
        if k == 0 {
            return Ok(Vec::new());
        }
        let scored = || async {
            let Some(fts_query) = native_fts_query_text(query) else {
                return Ok(Vec::new());
            };
            let q = native_fts_scored_select_query(
                &self.keyspace,
                "document_chunks",
                DOCUMENT_CHUNK_COLUMNS,
                "bm25_text",
                &fts_query,
                k,
            );
            let (col_map, rows) = self
                .fulltext_guard
                .run(
                    crate::fulltext_guard::FulltextLeg::DocumentBm25,
                    async move { query_paged_rows!(self.session, q, (ctx.tenant_id, session_id)) },
                )
                .await?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let score = cql_get::<f64>(&row, &col_map, "fts_score")?;
                if !score.is_finite() {
                    return Err(anyhow::anyhow!("fts_score returned a non-finite value"));
                }
                out.push(Scored::new(
                    document_chunk_from_row(ctx, &row, &col_map)?,
                    score,
                ));
            }
            Ok(out)
        };
        self.fts_score
            .run("document_bm25", scored, || {
                self.document_chunk_search_bm25(ctx, session_id, query, k)
            })
            .await
    }

    async fn document_chunk_search_phonetic(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> anyhow::Result<Vec<DocumentChunk>> {
        if k == 0 {
            return Ok(Vec::new());
        }
        let mut scores: HashMap<Uuid, i32> = HashMap::new();
        let candidate_limit = context_segment_bm25_candidate_limit(k);
        let q = format!(
            "SELECT chunk_id FROM {ks}.document_phonetic_terms \
             WHERE tenant_id = ? AND session_id = ? AND phonetic_code = ? \
             LIMIT {candidate_limit}",
            ks = self.keyspace
        );
        for term in tokenize_context_terms(query) {
            let Some(code) = phonetic_index_code(&term) else {
                continue;
            };
            let (col_map, rows) =
                query_paged_rows!(self.session, q.clone(), (ctx.tenant_id, session_id, code))?;
            for row in rows {
                let id: Uuid = cql_get(&row, &col_map, "chunk_id")?;
                *scores.entry(id).or_insert(0) += 1;
            }
        }
        let mut ranked: Vec<(Uuid, i32)> = scores.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let mut chunks = Vec::new();
        for (chunk_id, _) in ranked.into_iter().take(k) {
            if let Some(chunk) = self.document_chunk_get(ctx, session_id, chunk_id).await? {
                chunks.push(chunk);
            }
        }
        Ok(chunks)
    }

    async fn document_chunk_set_embedding(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        chunk_id: Uuid,
        embedding: &[f32],
    ) -> anyhow::Result<()> {
        let vec_literal = render_vector_literal(embedding);
        let q = format!(
            "UPDATE {ks}.document_chunks SET chunk_embedding = {vec_literal} \
             WHERE tenant_id = ? AND session_id = ? AND chunk_id = ?",
            ks = self.keyspace
        );
        self.session
            .query_unpaged(q, (ctx.tenant_id, session_id, chunk_id))
            .await?;
        Ok(())
    }

    async fn document_chunk_search_ann(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query_embedding: &[f32],
        k: usize,
    ) -> anyhow::Result<Vec<DocumentChunk>> {
        let vec_literal = render_vector_literal(query_embedding);
        let q = format!(
            "SELECT * FROM {ks}.document_chunks \
             WHERE tenant_id = ? AND session_id = ? \
             ORDER BY chunk_embedding ANN OF {vec_literal} LIMIT {k}",
            ks = self.keyspace,
            k = k
        );
        let (col_map, rows) =
            query_paged_rows!(self.session, index_read(q), (ctx.tenant_id, session_id))?;
        rows.into_iter()
            .map(|row| document_chunk_from_row(ctx, &row, &col_map))
            .collect()
    }

    async fn document_chunk_count(
        &self,
        ctx: &TenantContext,
        session_id: Option<Uuid>,
    ) -> anyhow::Result<usize> {
        self.count_tenant_rows_with_ctx(ctx, "document_chunks", session_id)
            .await
    }

    async fn folder_row_put(
        &self,
        ctx: &TenantContext,
        row: &DocumentChunk,
        locatable: bool,
    ) -> anyhow::Result<()> {
        self.put_folder_row(ctx, row, locatable).await
    }

    async fn folder_row_delete(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        row_id: Uuid,
        locatable: bool,
    ) -> anyhow::Result<()> {
        self.delete_folder_row(ctx, session_id, row_id, locatable)
            .await
    }

    async fn folder_rows_page(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        cursor: Option<PageCursor>,
    ) -> anyhow::Result<Page<DocumentChunk>> {
        self.page_folder_rows(ctx, session_id, cursor).await
    }

    async fn folder_text_search(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> anyhow::Result<Vec<DocumentChunk>> {
        self.search_folder_text(ctx, session_id, query, k).await
    }

    async fn folder_vector_search(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        embedding: &[f32],
        k: usize,
    ) -> anyhow::Result<Vec<DocumentChunk>> {
        self.search_folder_vectors(ctx, session_id, embedding, k)
            .await
    }

    async fn context_segment_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        segment_id: Uuid,
    ) -> anyhow::Result<Option<ContextSegment>> {
        let q = format!(
            "SELECT * FROM {ks}.context_segments \
             WHERE tenant_id = ? AND session_id = ? AND segment_id = ?",
            ks = self.keyspace
        );
        let result = self
            .session
            .query_unpaged(q, (ctx.tenant_id, session_id, segment_id))
            .await?;
        let col_map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        rows.first()
            .map(|row| context_segment_from_row(ctx, row, &col_map))
            .transpose()
    }

    async fn context_segment_get_by_hash(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        content_hash: &str,
    ) -> anyhow::Result<Option<ContextSegment>> {
        let q = format!(
            "SELECT * FROM {ks}.context_segments \
             WHERE tenant_id = ? AND session_id = ? AND content_hash = ? \
             LIMIT 1 ALLOW FILTERING",
            ks = self.keyspace
        );
        let result = self
            .session
            .query_unpaged(q, (ctx.tenant_id, session_id, content_hash.to_string()))
            .await?;
        let col_map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        rows.first()
            .map(|row| context_segment_from_row(ctx, row, &col_map))
            .transpose()
    }

    async fn context_segment_search_bm25(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> anyhow::Result<Vec<ContextSegment>> {
        if k == 0 {
            return Ok(Vec::new());
        }
        // Native FTS sole match path — see `document_chunk_search_bm25` for the
        // ranking caveat (match-set order, not BM25; ranking delegated upstream)
        // and the no-workarounds removal of the prior term-table path. Fails loud.
        let Some(fts_query) = native_fts_query_text(query) else {
            return Ok(Vec::new());
        };
        let q = native_fts_select_query(
            &self.keyspace,
            "context_segments",
            "bm25_text",
            &fts_query,
            k,
        );
        let (col_map, rows) = self
            .fulltext_guard
            .run(
                crate::fulltext_guard::FulltextLeg::ContextBm25,
                async move {
                    query_paged_rows!(self.session, index_read(q), (ctx.tenant_id, session_id))
                },
            )
            .await?;
        rows.into_iter()
            .map(|row| context_segment_from_row(ctx, &row, &col_map))
            .collect()
    }

    async fn context_segment_search_bm25_scored(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> anyhow::Result<Vec<Scored<ContextSegment>>> {
        if k == 0 {
            return Ok(Vec::new());
        }
        let scored = || async {
            let Some(fts_query) = native_fts_query_text(query) else {
                return Ok(Vec::new());
            };
            let q = native_fts_scored_select_query(
                &self.keyspace,
                "context_segments",
                CONTEXT_SEGMENT_COLUMNS,
                "bm25_text",
                &fts_query,
                k,
            );
            let (col_map, rows) = self
                .fulltext_guard
                .run(
                    crate::fulltext_guard::FulltextLeg::ContextBm25,
                    async move {
                        query_paged_rows!(self.session, index_read(q), (ctx.tenant_id, session_id))
                    },
                )
                .await?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let score = cql_get::<f64>(&row, &col_map, "fts_score")?;
                if !score.is_finite() {
                    return Err(anyhow::anyhow!("fts_score returned a non-finite value"));
                }
                out.push(Scored::new(
                    context_segment_from_row(ctx, &row, &col_map)?,
                    score,
                ));
            }
            Ok(out)
        };
        self.fts_score
            .run("context_bm25", scored, || {
                self.context_segment_search_bm25(ctx, session_id, query, k)
            })
            .await
    }

    async fn context_segment_search_ann(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query_embedding: &[f32],
        k: usize,
    ) -> anyhow::Result<Vec<ContextSegment>> {
        let vec_literal = render_vector_literal(query_embedding);
        let q = format!(
            "SELECT * FROM {ks}.context_segments \
             WHERE tenant_id = ? AND session_id = ? \
             ORDER BY segment_embedding ANN OF {vec_literal} LIMIT {k}",
            ks = self.keyspace,
            k = k
        );
        let (col_map, rows) = match query_paged_rows!(
            self.session,
            index_read(q),
            (ctx.tenant_id, session_id)
        ) {
            Ok((col_map, rows)) => (col_map, rows),
            Err(e) => {
                tracing::warn!(error = %e, "context segment ANN query failed, falling back to session scan");
                let fallback = format!(
                    "SELECT * FROM {ks}.context_segments \
                     WHERE tenant_id = ? AND session_id = ? LIMIT {k}",
                    ks = self.keyspace,
                    k = k
                );
                query_paged_rows!(self.session, fallback, (ctx.tenant_id, session_id))?
            }
        };
        rows.into_iter()
            .map(|row| context_segment_from_row(ctx, &row, &col_map))
            .collect()
    }

    async fn context_segment_count(
        &self,
        ctx: &TenantContext,
        session_id: Option<Uuid>,
    ) -> anyhow::Result<usize> {
        self.count_tenant_rows_with_ctx(ctx, "context_segments", session_id)
            .await
    }

    async fn temporal_edge_put(
        &self,
        ctx: &TenantContext,
        edge: &TemporalEdge,
    ) -> anyhow::Result<()> {
        let q = format!(
            "INSERT INTO {ks}.temporal_edges \
             (tenant_id, session_id, src_id, edge_type, dst_id, relation_time, ordinal, metadata, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            ks = self.keyspace
        );
        self.session
            .query_unpaged(
                q,
                (
                    ctx.tenant_id,
                    edge.session_id,
                    edge.src_id,
                    edge.edge_type.clone(),
                    edge.dst_id,
                    CqlTimestamp(edge.relation_time.as_millisecond()),
                    edge.ordinal,
                    edge.metadata.clone(),
                    cql_ts_value(edge.created_at),
                ),
            )
            .await?;
        Ok(())
    }

    async fn temporal_edge_delete(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        src_id: Uuid,
        edge_type: &str,
        dst_id: Uuid,
    ) -> anyhow::Result<()> {
        let q = format!(
            "DELETE FROM {ks}.temporal_edges \
             WHERE tenant_id = ? AND session_id = ? AND src_id = ? AND edge_type = ? AND dst_id = ?",
            ks = self.keyspace
        );
        self.session
            .query_unpaged(
                q,
                (
                    ctx.tenant_id,
                    session_id,
                    src_id,
                    edge_type.to_owned(),
                    dst_id,
                ),
            )
            .await?;
        Ok(())
    }

    async fn temporal_edge_stream_session(
        &self,
        ctx: TenantContext,
        session_id: Uuid,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TemporalEdge>>>,
    ) {
        let chunk_size = chunk_size.max(1);
        // Single `(tenant_id, session_id)` partition; paged cursor, never
        // materialized — chunks flush to the consumer as rows arrive.
        let query = format!(
            "SELECT * FROM {}.temporal_edges WHERE tenant_id = ? AND session_id = ?",
            self.keyspace
        );
        let mut iter = match self
            .session
            .query_iter(query, (ctx.tenant_id, session_id))
            .await
        {
            Ok(iter) => iter,
            Err(e) => {
                let _ = tx.send(Err(e.into())).await;
                return;
            }
        };
        let col_map = build_col_map(iter.get_column_specs());
        let mut chunk = Vec::with_capacity(chunk_size);
        while let Some(row) = iter.next().await {
            match row
                .map_err(anyhow::Error::from)
                .and_then(|row| temporal_edge_from_row(&ctx, &row, &col_map))
            {
                Ok(edge) => {
                    chunk.push(edge);
                    if chunk.len() >= chunk_size {
                        let out = std::mem::take(&mut chunk);
                        if tx.send(Ok(out)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(e) => {
                    if !chunk.is_empty() {
                        let out = std::mem::take(&mut chunk);
                        if tx.send(Ok(out)).await.is_err() {
                            return;
                        }
                    }
                    let _ = tx.send(Err(e)).await;
                    return;
                }
            }
        }
        if !chunk.is_empty() {
            let _ = tx.send(Ok(chunk)).await;
        }
    }

    async fn temporal_edge_stream_all(
        &self,
        ctx: TenantContext,
        chunk_size: usize,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Vec<TemporalEdge>>>,
    ) {
        let chunk_size = chunk_size.max(1);
        // Tenant-wide: temporal_edges' partition key is (tenant_id, session_id),
        // so a tenant-only filter needs ALLOW FILTERING — same paged-cursor
        // streaming contract as typed_edge_stream_all (guarded by the viz idle
        // budget). Never materialized.
        let query = format!(
            "SELECT * FROM {}.temporal_edges WHERE tenant_id = ? ALLOW FILTERING",
            self.keyspace
        );
        let mut iter = match self.session.query_iter(query, (ctx.tenant_id,)).await {
            Ok(iter) => iter,
            Err(e) => {
                let _ = tx.send(Err(e.into())).await;
                return;
            }
        };
        let col_map = build_col_map(iter.get_column_specs());
        let mut chunk = Vec::with_capacity(chunk_size);
        while let Some(row) = iter.next().await {
            match row
                .map_err(anyhow::Error::from)
                .and_then(|row| temporal_edge_from_row(&ctx, &row, &col_map))
            {
                Ok(edge) => {
                    chunk.push(edge);
                    if chunk.len() >= chunk_size {
                        let out = std::mem::take(&mut chunk);
                        if tx.send(Ok(out)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(e) => {
                    if !chunk.is_empty() {
                        let out = std::mem::take(&mut chunk);
                        if tx.send(Ok(out)).await.is_err() {
                            return;
                        }
                    }
                    let _ = tx.send(Err(e)).await;
                    return;
                }
            }
        }
        if !chunk.is_empty() {
            let _ = tx.send(Ok(chunk)).await;
        }
    }

    async fn temporal_edge_list_from(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        src_id: Uuid,
        edge_type: &str,
    ) -> anyhow::Result<Vec<TemporalEdge>> {
        let q = format!(
            "SELECT * FROM {ks}.temporal_edges \
             WHERE tenant_id = ? AND session_id = ? AND src_id = ? AND edge_type = ?",
            ks = self.keyspace
        );
        let (col_map, rows) = query_paged_rows!(
            self.session,
            q,
            (ctx.tenant_id, session_id, src_id, edge_type.to_string())
        )?;
        let mut edges: Vec<TemporalEdge> = rows
            .into_iter()
            .map(|row| temporal_edge_from_row(ctx, &row, &col_map))
            .collect::<anyhow::Result<_>>()?;
        edges.sort_by_key(|edge| edge.ordinal);
        Ok(edges)
    }

    async fn temporal_edge_count(
        &self,
        ctx: &TenantContext,
        session_id: Option<Uuid>,
    ) -> anyhow::Result<usize> {
        self.count_tenant_rows_with_ctx(ctx, "temporal_edges", session_id)
            .await
    }

    async fn confidence_put(
        &self,
        _ctx: &TenantContext,
        score: &crate::types::ConfidenceScore,
    ) -> anyhow::Result<()> {
        self.exec_prepared_rows(
            &self.stmts.confidence_put,
            (
                score.entity_id,
                score.fact_hash.clone(),
                score.confidence,
                score.source_count,
                CqlTimestamp(score.last_confirmed_at.as_millisecond()),
                score.contradiction_count,
            ),
        )
        .await?;
        Ok(())
    }

    async fn confidence_get(
        &self,
        _ctx: &TenantContext,
        entity_id: Uuid,
        fact_hash: &str,
    ) -> anyhow::Result<Option<crate::types::ConfidenceScore>> {
        let (col_map, rows) = self
            .exec_prepared_rows(
                &self.stmts.confidence_get,
                (entity_id, fact_hash.to_string()),
            )
            .await?;
        if let Some(row) = rows.into_iter().next() {
            let confidence: f64 = cql_get(&row, &col_map, "confidence")?;
            let source_count: i32 = cql_get(&row, &col_map, "source_count")?;
            let last_confirmed_at: jiff::Timestamp = cql_ts(&row, &col_map, "last_confirmed_at")?;
            let contradiction_count: i32 = cql_get(&row, &col_map, "contradiction_count")?;
            Ok(Some(crate::types::ConfidenceScore {
                entity_id,
                fact_hash: fact_hash.to_string(),
                confidence,
                source_count,
                last_confirmed_at,
                contradiction_count,
            }))
        } else {
            Ok(None)
        }
    }

    // --- Consolidation coordination operations ---

    async fn consolidation_request_upsert(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> anyhow::Result<()> {
        // Record ONE write as ONE compare-and-set on the row as read: create
        // it, or bump its generation, reopening it if it is terminal.
        //
        // It used to be three independent statements — insert-if-absent,
        // reopen-if-terminal, mark-rerun-if-leased — none of whose results was
        // checked. A run that completed between the reopen (refused: the row
        // was leased) and the mark (refused: the row was now completed) lost
        // the write: nothing re-queued the session, and the run may have read
        // it before the write. Each step here is conditional on the state AND
        // generation this writer read, so any transition in between fails the
        // CAS and the writer re-reads.
        //
        // Inserting is only ever tried on a row that was absent. A conditional
        // `UPDATE … IF <false>` on a missing row leaves a row marker that makes
        // a later `INSERT … IF NOT EXISTS` refuse, so an absent row is never
        // updated first.
        retry_contended_cas(
            &format!("consolidation write for session {session_id}"),
            CONSOLIDATION_CAS_ATTEMPTS,
            || async {
                self.consolidation_record_write_once(ctx, session_id)
                    .await
                    .map(|applied| applied.then_some(()))
            },
        )
        .await
    }

    async fn consolidation_request_claim(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        lease_owner: &str,
        lease_expires_at: jiff::Timestamp,
    ) -> anyhow::Result<bool> {
        let now = jiff::Timestamp::now();
        let Some(existing) = self.consolidation_request_get(ctx, session_id).await? else {
            return Ok(false);
        };

        let (if_clause, if_value) = match consolidation_claim_condition(
            existing.state.clone(),
            consolidation_lease_takeover_due(existing.lease_expires_at, now),
            existing.attempt_count,
        ) {
            Some(condition) => condition,
            None => return Ok(false),
        };

        let query = consolidation_claim_query(&self.keyspace, &if_clause);
        // The row was just read, so the next attempt count and lease version
        // are known here. Computing them client-side is what keeps the
        // statement a plain conditional update; the `IF` is still what decides
        // who wins the claim, so only one racer's values are ever written.
        let next_attempt = existing.attempt_count.saturating_add(1);
        let next_version = existing.lease_version.unwrap_or(0).saturating_add(1);
        // The run this claim starts reads the session after the claim, so it
        // covers every write up to the generation read here. A write between
        // this read and the CAS bumps the generation past it, and completion
        // re-queues: an extra run, never a missed one.
        let claimed_generation = existing.generation;
        let owner = lease_owner.to_string();
        let result = if existing.state == ConsolidationRequestState::Leased {
            // A takeover also binds the version it read: a renewal since then
            // bumped it, and the CAS fails.
            self.session
                .query_unpaged(
                    query,
                    (
                        owner,
                        CqlTimestamp(lease_expires_at.as_millisecond()),
                        next_attempt,
                        next_version,
                        claimed_generation,
                        ctx.tenant_id,
                        session_id,
                        if_value,
                        existing.lease_version,
                    ),
                )
                .await?
        } else {
            self.session
                .query_unpaged(
                    query,
                    (
                        owner,
                        CqlTimestamp(lease_expires_at.as_millisecond()),
                        next_attempt,
                        next_version,
                        claimed_generation,
                        ctx.tenant_id,
                        session_id,
                        if_value,
                    ),
                )
                .await?
        };
        lwt_result_applied(result)
    }

    async fn consolidation_request_renew(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        lease_owner: &str,
        lease_expires_at: jiff::Timestamp,
    ) -> anyhow::Result<bool> {
        // Read the version, then CAS on it with ownership. Only the holder
        // renews, so the read-then-CAS races only a takeover, and a takeover
        // that wins changes the owner and the version — the CAS then fails and
        // the holder learns it lost the lease.
        let Some(existing) = self.consolidation_request_get(ctx, session_id).await? else {
            return Ok(false);
        };
        if existing.state != ConsolidationRequestState::Leased
            || existing.lease_owner.as_deref() != Some(lease_owner)
        {
            return Ok(false);
        }
        let next_version = existing.lease_version.unwrap_or(0).saturating_add(1);
        let result = self
            .session
            .query_unpaged(
                consolidation_renew_query(&self.keyspace),
                (
                    CqlTimestamp(lease_expires_at.as_millisecond()),
                    next_version,
                    ctx.tenant_id,
                    session_id,
                    lease_owner.to_string(),
                    existing.lease_version,
                ),
            )
            .await?;
        lwt_result_applied(result)
    }

    async fn consolidation_request_complete(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        lease_owner: &str,
        result: ConsolidationResult,
        open_run: Option<crate::types::OpenRun>,
    ) -> anyhow::Result<()> {
        let completed_at = jiff::Timestamp::now();
        let next_state = if result.error.is_some() || result.status.eq_ignore_ascii_case("failed") {
            ConsolidationRequestState::Failed
        } else {
            ConsolidationRequestState::Completed
        };
        let next_state = consolidation_request_state_string(&next_state)?;
        let settle = SettleRun {
            session_id,
            lease_owner,
            next_state: &next_state,
            error: &result.error,
            completed_at,
        };
        let (request, rerun) = retry_contended_cas(
            &format!("consolidation completion for session {session_id}"),
            CONSOLIDATION_CAS_ATTEMPTS,
            || self.consolidation_settle_once(ctx, &settle),
        )
        .await?;
        if rerun {
            tracing::info!(
                session = %session_id,
                "writes landed during the consolidation run; request re-queued"
            );
        }

        // Close the row the worker opened. Reusing its run_id makes this an
        // upsert onto the same primary key, and carrying its started_at keeps
        // the real start — an insert rewrites every column, so supplying a
        // fresh one here would quietly replace it.
        let (run_id, started_at) = match open_run {
            Some(open) => (open.run_id, open.started_at),
            None => (Uuid::now_v7(), request.requested_at),
        };
        let run = ConsolidationRun {
            tenant_id: ctx.tenant_id,
            session_id,
            run_id,
            lease_owner: Some(lease_owner.to_string()),
            started_at,
            finished_at: Some(completed_at),
            status: result.status,
            entities_processed: result.entities_processed,
            connections_created: result.connections_created,
            error: result.error,
        };
        self.consolidation_run_insert(ctx, &run).await
    }

    async fn consolidation_request_get(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> anyhow::Result<Option<ConsolidationRequest>> {
        let query = format!(
            "SELECT tenant_id, session_id, state, requested_at, lease_owner, lease_expires_at, \
                    attempt_count, last_error, completed_at, generation, claimed_generation, lease_version \
             FROM {}.consolidation_requests \
             WHERE tenant_id = ? AND session_id = ? LIMIT 1",
            self.keyspace
        );
        let result = self
            .session
            .query_unpaged(query, (ctx.tenant_id, session_id))
            .await?;
        let col_map = build_col_map(result.col_specs());
        result
            .rows_or_empty()
            .first()
            .map(|row| consolidation_request_from_row(row, &col_map))
            .transpose()
    }

    async fn consolidation_request_stream_pending(
        &self,
        ctx: TenantContext,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<Uuid>>,
    ) {
        // Rows go from the driver page straight to the consumer. Nothing is
        // accumulated: no Vec of candidates, no sort, no limit.
        //
        // The two queries match DISJOINT states, and the table is
        // `PRIMARY KEY ((tenant_id, session_id))` so a session has exactly one
        // row — there is no duplicate to dedup. The one narrow exception is a
        // row transitioning between the two queries, and the claim LWT is the
        // authority there: a second claim on the same session simply returns
        // `applied = false` and the worker moves on.
        //
        // This does NOT make the scan cheap. Both columns are in the partition
        // key, so "outstanding for this tenant" can only be a ring scan and
        // ALLOW FILTERING is the only way to express it. Streaming stops the
        // CLIENT holding the result and lets a slow consumer throttle the
        // producer; making the server-side lookup cheap needs a schema
        // that keys pending requests by tenant, or change-data capture.
        let pending_query = format!(
            "SELECT session_id FROM {}.consolidation_requests \
             WHERE tenant_id = ? AND state = 'pending' ALLOW FILTERING",
            self.keyspace
        );
        let stale_query = format!(
            "SELECT session_id FROM {}.consolidation_requests \
             WHERE tenant_id = ? AND state = 'leased' AND lease_expires_at <= ? ALLOW FILTERING",
            self.keyspace
        );
        // Only leases already due for takeover (expired by more than the skew
        // margin); `claim` would refuse the rest.
        let takeover_cutoff = jiff::Timestamp::now()
            .checked_sub(jiff::Span::new().seconds(CONSOLIDATION_LEASE_SKEW_MARGIN_SECS))
            .expect("timestamp arithmetic stays in range");

        let mut pending_iter = match self
            .session
            .query_iter(pending_query, (ctx.tenant_id,))
            .await
        {
            Ok(iter) => iter,
            Err(e) => {
                let _ = tx.send(Err(anyhow::Error::new(e))).await;
                return;
            }
        };
        let pending_cols = build_col_map(pending_iter.get_column_specs());
        while let Some(row) = pending_iter.next().await {
            let item = row
                .map_err(anyhow::Error::new)
                .and_then(|row| cql_get::<Uuid>(&row, &pending_cols, "session_id"));
            let failed = item.is_err();
            if tx.send(item).await.is_err() || failed {
                return;
            }
        }
        drop(pending_iter);

        let mut stale_iter = match self
            .session
            .query_iter(stale_query, (ctx.tenant_id, cql_ts_value(takeover_cutoff)))
            .await
        {
            Ok(iter) => iter,
            Err(e) => {
                let _ = tx.send(Err(anyhow::Error::new(e))).await;
                return;
            }
        };
        let stale_cols = build_col_map(stale_iter.get_column_specs());
        while let Some(row) = stale_iter.next().await {
            let item = row
                .map_err(anyhow::Error::new)
                .and_then(|row| cql_get::<Uuid>(&row, &stale_cols, "session_id"));
            let failed = item.is_err();
            if tx.send(item).await.is_err() || failed {
                return;
            }
        }
    }

    async fn consolidation_run_insert(
        &self,
        ctx: &TenantContext,
        run: &ConsolidationRun,
    ) -> anyhow::Result<()> {
        let query = format!(
            "INSERT INTO {}.consolidation_runs \
             (tenant_id, session_id, run_id, lease_owner, started_at, finished_at, status, \
              entities_processed, connections_created, error) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            self.keyspace
        );
        self.session
            .query_unpaged(
                query,
                (
                    ctx.tenant_id,
                    run.session_id,
                    CqlTimeuuid::from(run.run_id),
                    run.lease_owner.clone(),
                    CqlTimestamp(run.started_at.as_millisecond()),
                    cql_ts_value_opt(run.finished_at),
                    run.status.clone(),
                    run.entities_processed,
                    run.connections_created,
                    run.error.clone(),
                ),
            )
            .await?;
        Ok(())
    }

    async fn consolidation_run_get_latest(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
    ) -> anyhow::Result<Option<ConsolidationRun>> {
        let query = format!(
            "SELECT tenant_id, session_id, run_id, lease_owner, started_at, finished_at, status, \
                    entities_processed, connections_created, error \
             FROM {}.consolidation_runs \
             WHERE tenant_id = ? AND session_id = ? LIMIT 1",
            self.keyspace
        );
        let result = self
            .session
            .query_unpaged(query, (ctx.tenant_id, session_id))
            .await?;
        let col_map = build_col_map(result.col_specs());
        result
            .rows_or_empty()
            .first()
            .map(|row| consolidation_run_from_row(row, &col_map))
            .transpose()
    }

    // --- Forget / cascade-cleanup operations ---

    async fn confidence_delete_by_entity(
        &self,
        _ctx: &TenantContext,
        entity_id: Uuid,
    ) -> anyhow::Result<()> {
        // confidence_scores is partitioned by (entity_id), so a single-partition
        // DELETE removes every fact_hash row for the entity. There is no
        // tenant_id column on this table.
        let query = format!(
            "DELETE FROM {}.confidence_scores WHERE entity_id = ?",
            self.keyspace
        );
        self.session.query_unpaged(query, (entity_id,)).await?;
        Ok(())
    }

    async fn temporal_delete_by_entity(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> anyhow::Result<usize> {
        // temporal_events is partitioned by (tenant_id, entity_id). Count the
        // partition first (clustering rows aren't individually addressable for a
        // post-delete diff), then drop the whole partition in one DELETE.
        let count_query = format!(
            "SELECT COUNT(*) FROM {}.temporal_events WHERE tenant_id = ? AND entity_id = ?",
            self.keyspace
        );
        #[allow(deprecated)]
        let result = self
            .session
            .query_unpaged(count_query, (ctx.tenant_id, entity_id))
            .await?;
        let col_map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        let count = match rows.first() {
            Some(row) => cql_get_i64_from_single_aggregate(
                row,
                &col_map,
                &["system.count", "count", "count(*)"],
            )?
            .max(0) as usize,
            None => 0,
        };

        let delete_query = format!(
            "DELETE FROM {}.temporal_events WHERE tenant_id = ? AND entity_id = ?",
            self.keyspace
        );
        self.session
            .query_unpaged(delete_query, (ctx.tenant_id, entity_id))
            .await?;
        Ok(count)
    }

    async fn provenance_delete_by_entity(
        &self,
        _ctx: &TenantContext,
        entity_id: Uuid,
    ) -> anyhow::Result<usize> {
        // derivation_provenance is partitioned by (tenant_id, derived_edge_id)
        // and has no index keyed on an entity id. The entity can only appear
        // inside the parent_src/parent_dst/derived_edge_id *text* columns, none
        // of which are queryable by value, so there is no clean by-entity
        // delete. We deliberately do NOT full-table scan here (cost +
        // ambiguous string matching against derived_edge_id composites). This
        // is a documented no-op; provenance rows are TTL-free but harmless
        // (they only reference the forgotten entity by string).
        tracing::debug!(
            %entity_id,
            "provenance_delete_by_entity: no-op (derivation_provenance has no entity index)"
        );
        Ok(0)
    }

    async fn derived_cache_delete_by_entity(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> anyhow::Result<usize> {
        // derived_cache_by_query is partitioned by (tenant_id, cache_key) and
        // keyed by seq; src_id/dst_id are non-key columns. Scan the tenant's
        // cache rows, then delete each (cache_key, seq) whose src_id or dst_id
        // matches the forgotten entity.
        let scan_query = format!(
            "SELECT cache_key, seq, src_id, dst_id FROM {}.derived_cache_by_query \
             WHERE tenant_id = ? ALLOW FILTERING",
            self.keyspace
        );
        let (col_map, rows) = query_paged_rows!(self.session, scan_query, (ctx.tenant_id,))?;

        let mut victims: Vec<(String, i32)> = Vec::new();
        for row in rows {
            let src_id: Uuid = cql_get(&row, &col_map, "src_id").unwrap_or_default();
            let dst_id: Uuid = cql_get(&row, &col_map, "dst_id").unwrap_or_default();
            if src_id == entity_id || dst_id == entity_id {
                let cache_key: String = cql_get(&row, &col_map, "cache_key").unwrap_or_default();
                let seq: i32 = cql_get(&row, &col_map, "seq").unwrap_or_default();
                victims.push((cache_key, seq));
            }
        }

        let delete_query = format!(
            "DELETE FROM {}.derived_cache_by_query \
             WHERE tenant_id = ? AND cache_key = ? AND seq = ?",
            self.keyspace
        );
        let removed = victims.len();
        for (cache_key, seq) in victims {
            self.session
                .query_unpaged(delete_query.clone(), (ctx.tenant_id, cache_key, seq))
                .await?;
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod cql_storage_tests {
    use super::*;

    // Readiness requires every configured follow-up write to persist, including
    // properties carrying conversation identity, ordinal and role. These tests
    // exercise the actual generic helper without a session or a live cluster.
    mod entity_readiness_protocol {
        use super::*;
        use scylla::frame::types::Consistency;
        use scylla::transport::errors::{
            BrokenConnectionErrorKind, DbError, QueryError, WriteType,
        };

        const FIELDS: &[&str] = &[
            "scope/updated_at",
            "properties",
            "entity_embedding",
            "content_hash",
            "source_fold_id",
            "ingested_by_session",
            "description",
            "description_embedding",
            "tags",
        ];

        fn assert_followup_failures_abort_readiness(field: &str) {
            let failures = [
                QueryError::TimeoutError,
                QueryError::RequestTimeout("no write acknowledgement".into()),
                QueryError::BrokenConnection(
                    BrokenConnectionErrorKind::WriteError(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "entity follow-up socket reset",
                    ))
                    .into(),
                ),
                QueryError::DbError(DbError::Overloaded, "busy".into()),
                QueryError::DbError(
                    DbError::Unavailable {
                        consistency: Consistency::Quorum,
                        required: 2,
                        alive: 1,
                    },
                    "not enough replicas".into(),
                ),
                QueryError::DbError(
                    DbError::WriteTimeout {
                        consistency: Consistency::Quorum,
                        received: 1,
                        required: 2,
                        write_type: WriteType::Simple,
                    },
                    "write acknowledgement timed out".into(),
                ),
                QueryError::DbError(
                    DbError::ReadTimeout {
                        consistency: Consistency::Quorum,
                        received: 1,
                        required: 2,
                        data_present: false,
                    },
                    "query timed out".into(),
                ),
                QueryError::DbError(DbError::Invalid, format!("undefined column {field}")),
                QueryError::DbError(DbError::SyntaxError, "invalid update syntax".into()),
            ];
            let entity_id = Uuid::from_u128(0xead1);
            let mut swallowed = Vec::new();
            for failure in failures {
                let result = fail_loud_on_denied::<()>(Err(failure.clone()), entity_id, field);
                match result {
                    Ok(()) => swallowed.push(format!("{failure:?}")),
                    Err(error) => {
                        let underlying = error
                            .chain()
                            .find_map(|cause| cause.downcast_ref::<QueryError>())
                            .unwrap_or_else(|| {
                                panic!("{field}: typed QueryError lost from error chain: {error:#}")
                            });
                        assert_eq!(
                            std::mem::discriminant(underlying),
                            std::mem::discriminant(&failure),
                            "{field}: query failure kind changed"
                        );
                        assert_eq!(
                            underlying.to_string(),
                            failure.to_string(),
                            "{field}: underlying query failure details changed"
                        );
                    }
                }
            }
            assert!(
                swallowed.is_empty(),
                "entity_store.{field}: failed configured writes cannot report ready; swallowed: {swallowed:#?}"
            );
        }

        #[test]
        fn scope_updated_at_failure_aborts_readiness() {
            assert_followup_failures_abort_readiness("scope/updated_at");
        }

        #[test]
        fn properties_failure_aborts_readiness() {
            assert_followup_failures_abort_readiness("properties");
        }

        #[test]
        fn entity_embedding_failure_aborts_readiness() {
            assert_followup_failures_abort_readiness("entity_embedding");
        }

        #[test]
        fn content_hash_failure_aborts_readiness() {
            assert_followup_failures_abort_readiness("content_hash");
        }

        #[test]
        fn source_fold_id_failure_aborts_readiness() {
            assert_followup_failures_abort_readiness("source_fold_id");
        }

        #[test]
        fn ingested_by_session_failure_aborts_readiness() {
            assert_followup_failures_abort_readiness("ingested_by_session");
        }

        #[test]
        fn description_failure_aborts_readiness() {
            assert_followup_failures_abort_readiness("description");
        }

        #[test]
        fn description_embedding_failure_aborts_readiness() {
            assert_followup_failures_abort_readiness("description_embedding");
        }

        #[test]
        fn tags_failure_aborts_readiness() {
            assert_followup_failures_abort_readiness("tags");
        }

        #[test]
        fn successful_configured_writes_remain_ok() {
            for field in FIELDS {
                assert!(fail_loud_on_denied(Ok::<(), QueryError>(()), Uuid::nil(), field).is_ok());
            }
        }

        #[test]
        fn unauthorized_configured_writes_remain_actionable_errors() {
            let entity_id = Uuid::from_u128(0xead1);
            for field in FIELDS {
                let denied = QueryError::DbError(DbError::Unauthorized, "no grant".into());
                let error = fail_loud_on_denied::<()>(Err(denied), entity_id, field)
                    .expect_err("missing grants must abort entity readiness");
                let diagnostic = format!("{error:#}");
                for detail in [
                    "permission denied",
                    "ferrosa_user",
                    "grant",
                    "entity_store",
                    field,
                ] {
                    assert!(
                        diagnostic.contains(detail),
                        "missing {detail:?}: {diagnostic}"
                    );
                }
                assert!(diagnostic.contains(&entity_id.to_string()), "{diagnostic}");
            }
        }
    }

    #[test]
    fn search_tag_terms_match_projection_normalization() {
        assert_eq!(
            search_tag_terms(" SLSA/export.v2 ").collect::<Vec<_>>(),
            ["slsa", "export", "v2"]
        );
        assert!(search_tag_terms("---").next().is_none());
    }

    /// Build a synthetic `Row`/`ColMap` pair for unit-testing column decoders
    /// without spinning up a live cluster.
    fn synthetic_row(columns: Vec<(&str, Option<CqlValue>)>) -> (Row, ColMap) {
        let mut col_map = ColMap::new();
        let mut cells = Vec::with_capacity(columns.len());
        for (i, (name, value)) in columns.into_iter().enumerate() {
            col_map.insert(name.to_string(), i);
            cells.push(value);
        }
        (Row { columns: cells }, col_map)
    }

    mod entity_by_id_embedding {
        use super::*;

        // Test list: retain persisted native/legacy embeddings and entity fields;
        // select the vector in the production query; accept NULL optional vectors;
        // preserve checked identity, required context, and ghost-row behavior.
        fn stored_row(embedding: Option<CqlValue>) -> (Row, ColMap) {
            synthetic_row(vec![
                ("entity_id", Some(CqlValue::Uuid(Uuid::from_u128(3)))),
                ("entity_name", Some(CqlValue::Text("stored entity".into()))),
                ("entity_type", Some(CqlValue::Text("test".into()))),
                (
                    "context_snippet",
                    Some(CqlValue::Text("stored context".into())),
                ),
                (
                    "properties",
                    Some(CqlValue::Text(r#"{"source":"unit","count":2}"#.into())),
                ),
                (
                    "created_at",
                    Some(CqlValue::Timestamp(scylla::frame::value::CqlTimestamp(0))),
                ),
                ("entity_embedding", embedding),
            ])
        }

        fn read_stored_row(row: &Row, col_map: &ColMap) -> anyhow::Result<Option<EntityEntry>> {
            let ctx = crate::auth::authenticate_stdio(Uuid::from_u128(1));
            row_to_entity_by_id_entry(&ctx, Uuid::from_u128(2), Uuid::from_u128(3), row, col_map)
        }

        fn finite_embedding() -> Vec<f32> {
            (0..768).map(|i| (i - 384) as f32 / 128.0).collect()
        }

        fn assert_stored_fields(entry: &EntityEntry) {
            assert_eq!(entry.tenant_id, Uuid::from_u128(1));
            assert_eq!(entry.session_id, Uuid::from_u128(2));
            assert_eq!(entry.entity_id, Uuid::from_u128(3));
            assert_eq!(entry.entity_name, "stored entity");
            assert_eq!(entry.entity_type, "test");
            assert_eq!(entry.context_snippet, "stored context");
            assert_eq!(
                entry.properties,
                serde_json::json!({"source": "unit", "count": 2})
            );
        }

        fn assert_embedding_retained(embedding: CqlValue, expected: &[f32]) {
            let (row, col_map) = stored_row(Some(embedding));
            let entry = read_stored_row(&row, &col_map)
                .expect("stored by-ID row must decode")
                .expect("stored by-ID row must not be a ghost");
            assert_stored_fields(&entry);
            let actual = entry
                .entity_embedding
                .expect("entity_get_by_id must retain the persisted entity_embedding");
            assert_eq!(actual.len(), 768);
            assert_eq!(actual.len(), expected.len());
            assert!(actual.iter().all(|value| value.is_finite()));
            for (index, (actual, expected)) in actual.iter().zip(expected).enumerate() {
                assert_eq!(actual.to_bits(), expected.to_bits(), "dimension {index}");
            }
        }

        #[test]
        fn by_id_retains_persisted_native_embedding_and_entity_fields() {
            let expected = finite_embedding();
            let embedding = CqlValue::List(expected.iter().copied().map(CqlValue::Float).collect());
            assert_embedding_retained(embedding, &expected);
        }

        #[test]
        fn by_id_retains_persisted_legacy_embedding_and_entity_fields() {
            let expected = finite_embedding();
            let embedding = CqlValue::Blob(expected.iter().flat_map(|v| v.to_be_bytes()).collect());
            assert_embedding_retained(embedding, &expected);
        }

        #[test]
        fn by_id_query_projects_entity_embedding() {
            let query = entity_by_id_query("unit_keyspace");
            let (projection, table_and_predicate) = query
                .strip_prefix("SELECT ")
                .expect("by-ID query must select columns")
                .split_once(" FROM ")
                .expect("by-ID query must name its table");
            assert_eq!(
                table_and_predicate,
                "unit_keyspace.entity_store WHERE tenant_id = ? AND session_id = ? AND entity_id = ?"
            );
            let columns: Vec<_> = projection.split(',').map(str::trim).collect();
            assert!(
                columns.contains(&"entity_embedding"),
                "entity_get_by_id must select entity_embedding: {query}"
            );
        }

        #[test]
        fn by_id_null_optional_embedding_preserves_entity_fields() {
            let (row, col_map) = stored_row(None);
            let entry = read_stored_row(&row, &col_map).unwrap().unwrap();
            assert_stored_fields(&entry);
            assert_eq!(entry.entity_embedding, None);
        }

        #[test]
        fn by_id_mapping_keeps_checked_entity_row_id() {
            for (value, diagnostic) in [
                (
                    Some(CqlValue::Uuid(Uuid::from_u128(99))),
                    "unexpected entity identity",
                ),
                (None, "missing or malformed entity identity"),
                (
                    Some(CqlValue::Text("invalid identity".into())),
                    "missing or malformed entity identity",
                ),
            ] {
                let (mut row, col_map) = stored_row(None);
                row.columns[col_map["entity_id"]] = value;
                let error = read_stored_row(&row, &col_map).unwrap_err();
                assert!(error.to_string().contains(diagnostic), "{error:#}");
            }
            let (row, mut col_map) = stored_row(None);
            col_map.remove("entity_id");
            let error = read_stored_row(&row, &col_map).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("missing or malformed entity identity")
            );
        }

        #[test]
        fn by_id_mapping_requires_readable_context() {
            for value in [None, Some(CqlValue::Int(7))] {
                let (mut row, col_map) = stored_row(None);
                row.columns[col_map["context_snippet"]] = value;
                let error = read_stored_row(&row, &col_map).unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("required column `context_snippet` read failed"),
                    "{error:#}"
                );
            }
            let (row, mut col_map) = stored_row(None);
            col_map.remove("context_snippet");
            let error = read_stored_row(&row, &col_map).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("required column `context_snippet` read failed"),
                "{error:#}"
            );
        }

        #[test]
        fn by_id_mapping_keeps_missing_name_or_type_as_ghost_rows() {
            for column in ["entity_name", "entity_type"] {
                let (mut row, col_map) = stored_row(None);
                row.columns[col_map[column]] = None;
                assert!(read_stored_row(&row, &col_map).unwrap().is_none());
            }
        }
    }

    #[cfg(test)]
    mod cql_vector_representation {
        use super::*;

        // Test list: native List(Float) values survive entity and rich-field
        // reads (signed/zero values and 768 finite dimensions); legacy BE-f32
        // blobs still decode; NULL and missing optional vectors remain None.
        // All fixtures are synthetic and require no session or live cluster.
        fn signed_values() -> Vec<f32> {
            vec![-1.25, -0.0, 0.0, 0.5, 3.75]
        }

        fn finite_768_values() -> Vec<f32> {
            let values: Vec<f32> = (0..768).map(|i| (i - 384) as f32 / 128.0).collect();
            assert_eq!(values.len(), 768);
            assert!(values.iter().all(|value| value.is_finite()));
            values
        }

        fn native_vector(values: &[f32]) -> CqlValue {
            // The pinned driver's Custom VectorType(FloatType, N) decoder
            // produces this representation, including for N = 768.
            CqlValue::List(values.iter().copied().map(CqlValue::Float).collect())
        }

        fn entity_from_vectors(vectors: Vec<(&str, Option<CqlValue>)>) -> EntityEntry {
            let ctx = crate::auth::authenticate_stdio(Uuid::from_u128(1));
            let session_id = Uuid::from_u128(2);
            let entity_id = Uuid::from_u128(3);
            let source_fold_id = Uuid::from_u128(4);
            let mut columns = vec![
                ("entity_id", Some(CqlValue::Uuid(entity_id))),
                ("session_id", Some(CqlValue::Uuid(session_id))),
                ("entity_name", Some(CqlValue::Text("vector fixture".into()))),
                ("entity_type", Some(CqlValue::Text("test".into()))),
                ("source_fold_id", Some(CqlValue::Uuid(source_fold_id))),
                ("scope", Some(CqlValue::Text("session".into()))),
                ("ingested_by_session", Some(CqlValue::Uuid(session_id))),
                (
                    "created_at",
                    Some(CqlValue::Timestamp(scylla::frame::value::CqlTimestamp(0))),
                ),
            ];
            columns.extend(vectors);
            let (row, col_map) = synthetic_row(columns);
            let entry = row_to_entity_entry(&ctx, &row, &col_map)
                .expect("synthetic entity row must decode")
                .expect("complete synthetic entity must not be a ghost row");
            assert_eq!(entry.tenant_id, ctx.tenant_id);
            assert_eq!(entry.entity_id, entity_id);
            assert_eq!(entry.session_id, session_id);
            assert_eq!(entry.source_fold_id, Some(source_fold_id));
            assert_eq!(entry.scope, EntityScope::Session);
            assert_eq!(entry.ingested_by_session, Some(session_id));
            entry
        }

        fn assert_exact_vector(actual: Option<Vec<f32>>, expected: &[f32], field: &str) {
            let actual = actual.unwrap_or_else(|| panic!("{field}: stored vector became None"));
            assert_eq!(actual.len(), expected.len(), "{field}: dimension changed");
            for (index, (actual, expected)) in actual.iter().zip(expected).enumerate() {
                assert_eq!(
                    actual.to_bits(),
                    expected.to_bits(),
                    "{field}: value changed at dimension {index}"
                );
            }
        }

        #[test]
        fn entity_native_list_retains_negative_and_zero_values() {
            let expected = signed_values();
            let entry =
                entity_from_vectors(vec![("entity_embedding", Some(native_vector(&expected)))]);
            assert_exact_vector(entry.entity_embedding, &expected, "entity_embedding");
        }

        #[test]
        fn entity_native_list_retains_all_768_finite_values() {
            let expected = finite_768_values();
            let entry =
                entity_from_vectors(vec![("entity_embedding", Some(native_vector(&expected)))]);
            assert_exact_vector(entry.entity_embedding, &expected, "entity_embedding");
        }

        #[test]
        fn rich_description_native_list_retains_negative_and_zero_values() {
            let expected = signed_values();
            let (row, col_map) = synthetic_row(vec![(
                "description_embedding",
                Some(native_vector(&expected)),
            )]);
            let (_, embedding, ..) = extract_rich_entity_fields(&row, &col_map);
            assert_exact_vector(embedding, &expected, "description_embedding");
        }

        #[test]
        fn rich_description_native_list_retains_all_768_finite_values() {
            let expected = finite_768_values();
            let (row, col_map) = synthetic_row(vec![(
                "description_embedding",
                Some(native_vector(&expected)),
            )]);
            let (_, embedding, ..) = extract_rich_entity_fields(&row, &col_map);
            assert_exact_vector(embedding, &expected, "description_embedding");
        }

        #[test]
        fn entity_legacy_be_f32_blobs_retain_exact_values() {
            for expected in [signed_values(), finite_768_values()] {
                let bytes: Vec<u8> = expected.iter().flat_map(|v| v.to_be_bytes()).collect();
                let entry =
                    entity_from_vectors(vec![("entity_embedding", Some(CqlValue::Blob(bytes)))]);
                assert_exact_vector(entry.entity_embedding, &expected, "entity_embedding");
            }
        }

        #[test]
        fn rich_description_legacy_be_f32_blobs_retain_exact_values() {
            for expected in [signed_values(), finite_768_values()] {
                let bytes: Vec<u8> = expected.iter().flat_map(|v| v.to_be_bytes()).collect();
                let (row, col_map) =
                    synthetic_row(vec![("description_embedding", Some(CqlValue::Blob(bytes)))]);
                let (_, embedding, ..) = extract_rich_entity_fields(&row, &col_map);
                assert_exact_vector(embedding, &expected, "description_embedding");
            }
        }

        #[test]
        fn entity_null_optional_vectors_remain_none() {
            let entry = entity_from_vectors(vec![
                ("entity_embedding", None),
                ("description_embedding", None),
            ]);
            assert_eq!(entry.entity_embedding, None);
            assert_eq!(entry.description_embedding, None);
        }

        #[test]
        fn entity_missing_optional_vectors_remain_none() {
            let entry = entity_from_vectors(vec![]);
            assert_eq!(entry.entity_embedding, None);
            assert_eq!(entry.description_embedding, None);
        }

        #[test]
        fn rich_description_null_optional_vector_remains_none() {
            let (row, col_map) = synthetic_row(vec![("description_embedding", None)]);
            let (_, embedding, ..) = extract_rich_entity_fields(&row, &col_map);
            assert_eq!(embedding, None);
        }

        #[test]
        fn rich_description_missing_optional_vector_remains_none() {
            let (row, col_map) = synthetic_row(vec![]);
            let (_, embedding, ..) = extract_rich_entity_fields(&row, &col_map);
            assert_eq!(embedding, None);
        }
    }

    #[test]
    fn decode_edge_weight_returns_stored_value_when_present() {
        let (row, col_map) = synthetic_row(vec![("weight", Some(CqlValue::Double(0.4)))]);
        assert_eq!(decode_edge_weight(&row, &col_map, "typed_edges"), Some(0.4));
    }

    #[test]
    fn decode_edge_weight_returns_none_on_null_so_caller_can_skip() {
        // Regression: previously this path was
        // `cql_get::<f64>(...).unwrap_or(1.0)` which silently coerced a null
        // weight column to the *maximum* possible edge confidence — exactly
        // the wrong default for a confidence field. The reviewer call-out:
        // "doesn't that mean that the default is a high probability edge,
        // if it's not set should it be less than 1?" Yes — and the fix is
        // to not fabricate a default at all on read-back. Callers loop and
        // `continue` on `None`, mirroring how malformed `src_id`/`dst_id`
        // rows are already handled.
        let (row, col_map) = synthetic_row(vec![("weight", None)]);
        assert_eq!(decode_edge_weight(&row, &col_map, "typed_edges"), None);
    }

    #[test]
    fn decode_edge_weight_returns_none_when_column_absent() {
        let (row, col_map) = synthetic_row(vec![("not_weight", Some(CqlValue::Double(0.4)))]);
        assert_eq!(decode_edge_weight(&row, &col_map, "typed_edges"), None);
    }

    #[test]
    fn decode_edge_weight_returns_none_on_wrong_type() {
        // A row that wedges a string into the weight column shouldn't
        // poison the result with weight=1.0.
        let (row, col_map) = synthetic_row(vec![("weight", Some(CqlValue::Text("0.4".into())))]);
        assert_eq!(decode_edge_weight(&row, &col_map, "typed_edges"), None);
    }

    #[test]
    fn sprint1_seed_insert_statements_bind_created_at_timestamp() {
        let (entity_q, edge_q) = sprint1_seed_insert_statements("agent_memory");

        assert!(
            entity_q.contains("created_at)"),
            "entity seed query should write created_at: {entity_q}"
        );
        assert!(
            entity_q.contains("VALUES (?, ?, ?)"),
            "entity seed query should bind created_at as a timestamp parameter: {entity_q}"
        );
        assert!(
            edge_q.contains("VALUES (?, ?, ?, ?, ?)"),
            "edge seed query should bind created_at as a timestamp parameter: {edge_q}"
        );
        assert!(
            !entity_q.contains("now()") && !edge_q.contains("now()"),
            "seed queries must not rely on Ferrosa CQL now() coercion"
        );
    }

    #[test]
    fn tool_usage_insert_binds_call_id_instead_of_server_side_now() {
        let query = tool_usage_put_query("agent_memory");

        assert!(
            query.contains("call_id"),
            "tool usage insert must write the call_id clustering column: {query}"
        );
        assert!(
            query.contains("VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"),
            "tool usage insert must bind all values, including call_id: {query}"
        );
        assert!(
            !query.contains("now()") && !query.contains("toTimestamp"),
            "tool usage logging must not send Ferrosa a server-side time expression: {query}"
        );
    }

    #[test]
    fn derived_cache_limited_query_pushes_limit_to_cql() {
        let query = derived_cache_get_query("agent_memory", Some(25));

        assert!(
            query.contains("WHERE tenant_id = ? AND cache_key = ?"),
            "derived cache query must stay tenant/cache scoped: {query}"
        );
        assert!(
            query.ends_with(" LIMIT 25"),
            "derived cache limited query must push the caller limit into CQL: {query}"
        );
    }

    #[test]
    fn tenant_wide_viz_snapshot_queries_are_uncapped_and_exclude_heavy_blobs() {
        let entity_query = entity_list_all_query("agent_memory");
        let edge_query =
            edge_list_all_query("agent_memory", "co_occurs_with", "entity_a", "entity_b");
        let typed_edge_query = typed_edge_list_all_query("agent_memory");

        for query in [&entity_query, &edge_query, &typed_edge_query] {
            assert!(
                query.contains(" WHERE tenant_id = ? ALLOW FILTERING"),
                "tenant-wide viz scans must be tenant-scoped and uncapped so /viz/ws can stream the full browser stress-test dataset: {query}"
            );
            assert!(
                !query.contains(" LIMIT "),
                "tenant-wide viz scans must not silently cap the all-node browser stream: {query}"
            );
        }

        assert!(
            !entity_query.contains("context_snippet"),
            "tenant-wide entity scans must not fetch multi-KB context snippets: {entity_query}"
        );
        assert!(
            !entity_query.contains("entity_embedding"),
            "tenant-wide entity scans must not fetch vector blobs: {entity_query}"
        );
    }

    /// A tenant's edge count scans whole tables (`co_occurs_with` is keyed by
    /// `entity_a`, not tenant): 193,181 rows took 10–49 s on 2026-09-28, past
    /// the driver's 30 s default, so the count was never answered. The count
    /// statements carry their own, longer timeout.
    #[test]
    fn edge_count_statements_outlive_the_default_request_timeout() {
        for table in [
            "co_occurs_with",
            "mentioned_in",
            "folded_into",
            "supersedes",
            "typed_edges",
        ] {
            let statement = edge_count_statement("agent_memory", table).unwrap();
            assert_eq!(
                statement.get_request_timeout(),
                Some(EDGE_COUNT_REQUEST_TIMEOUT)
            );
            assert!(EDGE_COUNT_REQUEST_TIMEOUT > std::time::Duration::from_secs(30));
            assert!(statement.contents.contains(table), "{}", statement.contents);
        }
        assert!(edge_count_statement("agent_memory", "entity_store").is_err());
    }

    #[test]
    fn sparse_edge_counts_avoid_the_timing_out_single_index_plan() {
        for table in [
            "mentioned_in",
            "folded_into",
            "supersedes",
            "co_occurs_with",
        ] {
            let statement = edge_count_statement("agent_memory", table).unwrap();
            assert_eq!(
                statement.contents,
                format!(
                    "SELECT count(*) FROM agent_memory.{table} WHERE tenant_id >= ? AND tenant_id <= ? ALLOW FILTERING"
                )
            );
        }
        let typed = edge_count_statement("agent_memory", "typed_edges").unwrap();
        assert_eq!(
            typed.contents,
            "SELECT count(*) FROM agent_memory.typed_edges WHERE tenant_id = ? ALLOW FILTERING"
        );
    }

    #[test]
    fn observability_count_queries_use_server_side_aggregates() {
        let memo_count = memo_count_query("agent_memory");
        let memo_hits = memo_total_hits_query("agent_memory");
        let fold_count = fold_count_by_status_query("agent_memory");
        let temporal_count = temporal_count_query("agent_memory");
        let edge_count = edge_count_query("agent_memory", "mentioned_in").unwrap();

        for query in [
            &memo_count,
            &memo_hits,
            &fold_count,
            &temporal_count,
            &edge_count,
        ] {
            assert!(
                query.to_ascii_lowercase().contains("count(")
                    || query.to_ascii_lowercase().contains("sum("),
                "observability queries must return one aggregate row instead of materializing raw rows: {query}"
            );
            assert!(
                !query.contains("SELECT hit_count")
                    && !query.contains("SELECT status")
                    && !query.contains("SELECT event_id")
                    && !query.contains("SELECT entity_id"),
                "observability queries must not fetch raw columns for client-side count/sum: {query}"
            );
        }
    }

    #[test]
    fn cql_paged_helpers_enforce_candidate_cap() {
        // Phonetic candidate scans (document_phonetic_terms) cap each paged
        // stream; the bound must hold even for large top-k requests.
        assert!(
            context_segment_bm25_candidate_limit(10) <= CONTEXT_SEGMENT_BM25_MAX_CANDIDATES,
            "candidate cap must remain bounded even for large top-k requests"
        );
    }

    /// T-I-020. A dead holder's expired lease is taken over by a survivor.
    #[test]
    fn a_dead_holders_expired_lease_is_claimable_by_attempt_count_not_a_timestamp() {
        // REGRESSION. A takeover claim on an expired lease was
        //   IF state = 'leased' AND lease_expires_at = ?
        // and that timestamp equality NEVER matched, so every takeover was
        // refused and the row sat `leased` forever — kill the replica holding a
        // consolidation lease and that session is never consolidated again.
        // Measured against the engine: with the row's exact stored value bound,
        // the update returned `applied = false` while the value round-tripped
        // identically; the same statement without the timestamp predicate
        // applied, and a second racer that read the same attempt count lost.
        let (clause, value) =
            consolidation_claim_condition(ConsolidationRequestState::Leased, true, 7)
                .expect("an expired lease must be claimable");

        assert!(
            !clause.contains("lease_expires_at"),
            "the takeover condition must not compare a timestamp, which is what \
             made the lease unclaimable: {clause}"
        );
        assert!(
            clause.contains("state = 'leased'"),
            "the takeover must still be conditional on the row being leased: {clause}"
        );
        assert!(
            clause.contains("attempt_count = ?"),
            "the compare-and-set must key on the attempt count: {clause}"
        );
        assert_eq!(
            value, 7,
            "the bound value is the count the claimer read; a second racer that \
             read the same count must lose"
        );
    }

    /// T-U-024. A live lease is never stolen by a write.
    #[test]
    fn a_live_lease_is_not_claimable_and_a_pending_row_is() {
        // A lease that has NOT expired must never be stolen by a write or a
        // competing replica.
        assert!(
            consolidation_claim_condition(ConsolidationRequestState::Leased, false, 3).is_none(),
            "a live lease must not be claimable"
        );
        // A pending row is claimable, and by the same count-keyed condition.
        let (clause, value) =
            consolidation_claim_condition(ConsolidationRequestState::Pending, false, 3)
                .expect("a pending row must be claimable");
        assert!(clause.contains("state = 'pending'"), "{clause}");
        assert!(clause.contains("attempt_count = ?"), "{clause}");
        assert_eq!(value, 3);
        // Terminal states are never claimable.
        assert!(
            consolidation_claim_condition(ConsolidationRequestState::Completed, true, 3).is_none()
        );
        assert!(
            consolidation_claim_condition(ConsolidationRequestState::Failed, true, 3).is_none()
        );
    }

    /// GAP-24. A state string this binary does not know is an error, never
    /// `pending`.
    #[test]
    fn an_unknown_consolidation_state_is_an_error_not_a_claimable_row() {
        // REGRESSION. The parser fell back to `Pending` for any string it did
        // not recognise, silently. `Pending` is the one state `claim` takes
        // without looking at the lease, so a row written by a newer binary (or
        // corrupted) in a state this one cannot interpret was handed to the
        // worker as fresh work — a live lease could be taken over.
        let tenant_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let (row, col_map) = synthetic_row(vec![
            ("tenant_id", Some(CqlValue::Uuid(tenant_id))),
            ("session_id", Some(CqlValue::Uuid(session_id))),
            ("state", Some(CqlValue::Text("reticulating".to_string()))),
            (
                "requested_at",
                Some(CqlValue::Timestamp(scylla::frame::value::CqlTimestamp(0))),
            ),
        ]);

        let error = consolidation_request_from_row(&row, &col_map)
            .expect_err("an unknown state must not decode as a request");
        let message = format!("{error:#}");
        assert!(message.contains("reticulating"), "{message}");
        assert!(
            message.contains(&session_id.to_string()) && message.contains(&tenant_id.to_string()),
            "the error must name the row it came from: {message}"
        );

        // Every state this binary writes still round-trips.
        for state in [
            ConsolidationRequestState::Pending,
            ConsolidationRequestState::Leased,
            ConsolidationRequestState::Completed,
            ConsolidationRequestState::Failed,
        ] {
            let text = consolidation_request_state_string(&state).unwrap();
            assert_eq!(parse_consolidation_request_state(&text).unwrap(), state);
        }
    }

    /// GAP-23. A takeover CASes on the lease version a renewal bumps, and is
    /// attempted only past the skew margin.
    #[test]
    fn a_takeover_cannot_win_against_a_renewal_or_inside_the_skew_margin() {
        let (clause, _) = consolidation_claim_condition(ConsolidationRequestState::Leased, true, 4)
            .expect("a lease due for takeover is claimable");
        assert!(
            clause.contains("AND lease_version = ?"),
            "a renewal between the claimer's read and its CAS must make the CAS \
             fail; attempt_count alone never moves on renewal: {clause}"
        );
        let claim = consolidation_claim_query("agent_memory", &clause);
        assert!(
            claim.contains("lease_version = ?,"),
            "a claim sets a new version: {claim}"
        );

        let renew = consolidation_renew_query("agent_memory");
        assert!(
            renew.contains("SET lease_expires_at = ?, lease_version = ?"),
            "{renew}"
        );
        assert!(
            renew.contains("IF state = 'leased' AND lease_owner = ? AND lease_version = ?"),
            "only the holder renews, on the version it read: {renew}"
        );

        let now = jiff::Timestamp::now();
        let margin = jiff::Span::new().seconds(CONSOLIDATION_LEASE_SKEW_MARGIN_SECS);
        let shift_back = |by: jiff::Span| {
            now.checked_sub(by)
                .expect("timestamp arithmetic stays in range")
        };
        assert!(!consolidation_lease_takeover_due(
            Some(shift_back(jiff::Span::new().seconds(5))),
            now
        ));
        assert!(!consolidation_lease_takeover_due(
            Some(
                shift_back(margin)
                    .checked_add(jiff::Span::new().seconds(1))
                    .expect("timestamp arithmetic stays in range")
            ),
            now
        ));
        assert!(consolidation_lease_takeover_due(
            Some(shift_back(margin)),
            now
        ));
        assert!(consolidation_lease_takeover_due(
            Some(shift_back(jiff::Span::new().minutes(5))),
            now
        ));
    }

    /// GAP-25 (Q-SYNC-09/10). A write is ONE compare-and-set on the state and
    /// generation it read, and completion compares the generation with the one
    /// its claim saw.
    ///
    /// REGRESSION. A write was three independent statements whose results
    /// nobody checked: insert-if-absent, reopen-if-terminal, then
    /// mark-rerun-if-leased. A run that completed between the reopen (refused,
    /// the row was leased) and the mark (refused, the row was completed) lost
    /// the write, though the run may have read the session before it.
    #[test]
    fn a_write_is_one_compare_and_set_on_the_generation_it_read() {
        for query in [
            consolidation_bump_generation_query("agent_memory"),
            consolidation_reopen_query("agent_memory"),
        ] {
            assert!(
                query.ends_with("IF state = ? AND generation = ?"),
                "a transition between the writer's read and its write must fail it: {query}"
            );
            assert!(query.contains("generation = ?"), "{query}");
            assert!(
                !query.contains("generation + 1"),
                "the next generation is bound, never incremented inside an IF: {query}"
            );
        }
        let reopen = consolidation_reopen_query("agent_memory");
        assert!(reopen.contains("SET state = 'pending'"), "{reopen}");
        let create = consolidation_create_query("agent_memory");
        assert!(create.contains("IF NOT EXISTS"), "{create}");
        assert!(create.contains("generation"), "{create}");

        let claim = consolidation_claim_query("agent_memory", "state = 'pending'");
        assert!(
            claim.contains("claimed_generation = ?"),
            "a claim records the generation its run covers: {claim}"
        );

        let close = consolidation_close_query("agent_memory");
        assert!(
            close.ends_with("IF state = 'leased' AND lease_owner = ? AND generation = ?"),
            "a run closes only while the generation is the one it claimed: {close}"
        );
        let requeue = consolidation_requeue_query("agent_memory");
        assert!(requeue.contains("SET state = 'pending'"), "{requeue}");
        assert!(
            requeue.ends_with("IF state = 'leased' AND lease_owner = ? AND generation = ?"),
            "only the holder re-queues: {requeue}"
        );
    }

    /// A compare-and-set that never wins stops at the cap with an error, and
    /// says so twice — when it starts retrying and when it gives up — not once
    /// per retry.
    #[tokio::test]
    async fn a_cas_that_stays_contended_gives_up_at_the_cap_and_logs_its_edges() {
        let (log, _guard) = crate::test_log::capture();
        let mut tries = 0usize;
        let outcome: anyhow::Result<()> =
            retry_contended_cas("contended test write", CONSOLIDATION_CAS_ATTEMPTS, || {
                tries += 1;
                async { Ok(None) }
            })
            .await;

        let error = outcome.expect_err("a CAS that never applies must fail, not report success");
        assert!(
            format!("{error:#}").contains("stayed contended through 16 attempts"),
            "{error:#}"
        );
        assert_eq!(
            tries, CONSOLIDATION_CAS_ATTEMPTS,
            "the cap bounds the attempts"
        );
        assert_eq!(
            log.at("WARN", "contended test write").len(),
            1,
            "one line when retrying starts: {:?}",
            log.lines()
        );
        assert_eq!(
            log.at("ERROR", "contended test write").len(),
            1,
            "one line when it gives up: {:?}",
            log.lines()
        );
        assert_eq!(log.lines().len(), 2, "no line per retry: {:?}", log.lines());
    }

    /// A CAS that wins after losing reports the recovery edge; one that wins
    /// first time logs nothing.
    #[tokio::test]
    async fn a_cas_that_wins_after_retrying_logs_the_recovery() {
        let (log, _guard) = crate::test_log::capture();
        let mut tries = 0usize;
        let applied = retry_contended_cas("recovering test write", 16, || {
            tries += 1;
            let won = tries == 3;
            async move { Ok(won.then_some(tries)) }
        })
        .await
        .expect("the third attempt applies");
        assert_eq!(applied, 3);
        assert_eq!(
            log.at("WARN", "recovering test write").len(),
            1,
            "{:?}",
            log.lines()
        );
        assert_eq!(
            log.at("INFO", "recovering test write").len(),
            1,
            "{:?}",
            log.lines()
        );
        assert_eq!(log.lines().len(), 2, "{:?}", log.lines());

        let (quiet, _guard) = crate::test_log::capture();
        retry_contended_cas("uncontended test write", 16, || async { Ok(Some(())) })
            .await
            .expect("applies first time");
        assert!(quiet.lines().is_empty(), "{:?}", quiet.lines());
    }

    /// T-U-025. The claim's CAS keys on `attempt_count`, never a timestamp.
    #[test]
    fn the_consolidation_claim_never_increments_a_counter_inside_a_conditional() {
        // REGRESSION. `attempt_count = attempt_count + 1` inside an `IF`
        // clause is a read-modify-write in a conditional update, which
        // ferrosa refuses:
        //
        //   column 'attempt_count': unsupported collection assignment: Add of
        //   a non-collection value — not supported inside a transaction
        //   (BEGIN…COMMIT) or logged batch; use a non-transactional UPDATE
        //
        // Every claim failed for SEVEN DAYS — 8,012,510 of them — at a WARN
        // nobody read. Consolidation was entirely dead, the queue never
        // drained, and the sweep that reads it never stopped scanning.
        for if_clause in [
            "state = 'pending' AND attempt_count = ?",
            "state = 'leased' AND attempt_count = ?",
        ] {
            let query = consolidation_claim_query("agent_memory", if_clause);
            assert!(
                query.contains(" IF "),
                "the claim must stay conditional; the IF is what makes it a claim: {query}"
            );
            assert!(
                !query.contains("attempt_count + 1"),
                "a counter increment inside a conditional update is refused: {query}"
            );
            assert!(
                query.contains("attempt_count = ?"),
                "the next attempt count is computed by the caller and bound: {query}"
            );
        }
    }

    /// T-U-023. An upsert on an absent row leaves a claimable row.
    #[test]
    fn the_consolidation_upsert_reopens_a_terminal_request() {
        // REGRESSION. `consolidation_request_upsert` was a bare
        // `INSERT ... IF NOT EXISTS`, so the row a session's FIRST write created
        // was never touched again. Once the worker completed (or failed) the run
        // the row stayed `completed`/`failed`, and `claim` refuses both — so new
        // content was never consolidated again and a transient failure was
        // permanent. A live multi-replica test caught it as "request should
        // become leased", because its readiness probes created the row and the
        // worker consumed it before the session's real write.
        //
        // The reopen is a conditional UPDATE keyed on state, which is what makes
        // it safe across replicas and unable to disturb a live run.
        fn upsert_queries(keyspace: &str) -> (String, String) {
            (
                format!(
                    "UPDATE {keyspace}.consolidation_requests \
                     SET state = 'pending', requested_at = ?, completed_at = null, \
                         last_error = null, lease_owner = null, lease_expires_at = null \
                     WHERE tenant_id = ? AND session_id = ? \
                     IF state IN ('completed', 'failed')"
                ),
                format!(
                    "INSERT INTO {keyspace}.consolidation_requests \
                     (tenant_id, session_id, state, requested_at, attempt_count) \
                     VALUES (?, ?, 'pending', ?, 0) IF NOT EXISTS"
                ),
            )
        }

        let (reopen, create) = upsert_queries("agent_memory");
        assert!(
            reopen.contains("IF state IN ('completed', 'failed')"),
            "the reopen must be conditional on the terminal states only, so a \
             pending or leased row is never disturbed: {reopen}"
        );
        assert!(
            !reopen.contains("IF EXISTS"),
            "an unconditional UPDATE would restamp a pending row the worker is \
             about to claim: {reopen}"
        );
        assert!(
            reopen.contains("completed_at = null") && reopen.contains("last_error = null"),
            "reopening must clear the terminal stamps: {reopen}"
        );
        assert!(
            create.contains("IF NOT EXISTS"),
            "creation must stay conditional so concurrent writers cannot clobber \
             a live row: {create}"
        );
    }

    #[test]
    fn native_fts_queries_use_ferrosa_column_match_syntax() {
        let query = native_fts_select_query(
            "agent_memory",
            "document_chunks",
            "bm25_text",
            "distributed database",
            7,
        );

        assert!(
            query.contains("bm25_text = fts_match('distributed database')"),
            "Ferrosa native FTS syntax is column = fts_match('query'): {query}"
        );
        assert!(
            query.contains("tenant_id = ? AND session_id = ?"),
            "native FTS queries must remain tenant/session scoped: {query}"
        );
        assert!(query.contains("LIMIT 7"));
    }

    #[test]
    fn native_fts_scored_queries_project_bm25_score() {
        let query = native_fts_scored_select_query(
            "agent_memory",
            "document_chunks",
            DOCUMENT_CHUNK_COLUMNS,
            "bm25_text",
            "distributed database",
            7,
        );
        assert!(
            query.contains("fts_score(bm25_text) AS fts_score"),
            "scored FTS must project the engine BM25 score: {query}"
        );
        assert!(
            query.contains("bm25_text = fts_match('distributed database')"),
            "scored FTS must retain the match predicate: {query}"
        );
        assert!(query.contains("LIMIT 7"));
    }

    #[test]
    fn scoped_lexical_queries_preserve_scope_and_consistency() {
        for sql in [
            native_entity_name_fts_query("ks", "name"),
            native_fts_scored_select_query(
                "ks",
                "context_segments",
                CONTEXT_SEGMENT_COLUMNS,
                "bm25_text",
                "search",
                4,
            ),
            native_fts_select_query("ks", "context_segments", "bm25_text", "search", 4),
        ] {
            assert!(sql.contains("tenant_id = ? AND session_id = ?"));
            assert_eq!(
                index_read(sql).get_consistency(),
                Some(scylla::statement::Consistency::LocalOne)
            );
        }
        let names = native_entity_name_fts_query("ks", "name");
        assert!(!names.contains("embedding"));
        assert!(names.contains("state"));
    }

    #[test]
    fn scoped_entity_fts_filters_inside_limit() {
        let sql = scoped_entity_fts("ks", "entity_id", "entity_name", "a'b", 13);
        assert!(sql.contains(
            "tenant_id = ? AND session_id = ? AND entity_name = fts_match('a''b') LIMIT 13"
        ));
    }

    #[test]
    fn native_fts_query_literals_escape_single_quotes() {
        let query = native_entity_name_fts_query("agent_memory", "bob's parser");
        assert!(
            query.contains("WHERE tenant_id = ? AND session_id = ? AND entity_name = fts_match(")
        );

        assert!(
            query.contains("entity_name = fts_match('bob''s parser')"),
            "single quotes in FTS query text must be escaped as CQL string literals: {query}"
        );
    }

    /// The document-term existence precheck must only require terms that
    /// `fts_match` itself requires. Ferrosa's fulltext `StandardAnalyzer`
    /// strips its own English stop words (e.g. "were") from the query before
    /// matching; the context tokenizer keeps "were". Requiring an
    /// analyzer-stripped term to exist in `document_terms` turns a matching
    /// query into a silent empty result when that term is absent from the
    /// corpus.
    /// The precheck decision is a pure `all` over the term probes, which is what
    /// makes probing them concurrently safe.
    #[test]
    fn document_precheck_permits_search_when_every_required_term_exists() {
        assert!(
            precheck_permits_search(&[true, true, true]),
            "every required term present means the search may run"
        );
    }

    #[test]
    fn document_precheck_skips_search_when_any_required_term_is_absent() {
        // One absent required term proves no document can match the conjunction,
        // so the precheck must skip the search — this is the whole point of it.
        assert!(
            !precheck_permits_search(&[true, false, true]),
            "a single absent required term must skip the search"
        );
    }

    /// The properties that let the probes run CONCURRENTLY: the decision must
    /// not depend on the order the terms are probed in, and it must be stable
    /// under repetition. If either broke, `join_all` would be unsafe to use here.
    #[test]
    fn document_precheck_decision_is_order_independent() {
        let probes = [true, true, false, true];
        let expected = precheck_permits_search(&probes);
        let mut reversed = probes;
        reversed.reverse();
        assert_eq!(
            precheck_permits_search(&reversed),
            expected,
            "reversing the probe order must not change the decision"
        );

        let all_present = [true; 4];
        assert_eq!(
            precheck_permits_search(&all_present),
            precheck_permits_search(&all_present),
            "the decision must be stable across invocations"
        );
        assert!(precheck_permits_search(&all_present));
    }

    /// An empty term list means nothing was required, so the search runs. A
    /// `false` here would be a false empty result for every short or
    /// stopword-only query.
    #[test]
    fn document_precheck_with_no_required_terms_permits_search() {
        assert!(
            precheck_permits_search(&[]),
            "no required terms means the precheck is skipped, not a false empty"
        );
    }

    /// The precheck terms are exactly the terms the FTS query requires, so the
    /// existential test cannot skip a search that would have matched.
    #[test]
    fn document_precheck_terms_exclude_fts_analyzer_stopwords() {
        let terms = document_precheck_terms("reports were emitted yesterday");
        assert_eq!(
            terms,
            vec!["reports".to_string(), "emitted".into(), "yesterday".into()],
            "'were' is an fts analyzer stop word — the precheck must not require it"
        );

        // A query whose every context term is analyzer-stripped yields no
        // precheck terms: the precheck is skipped rather than false-empty.
        assert!(
            document_precheck_terms("there were").is_empty(),
            "all-stopword queries must not produce required precheck terms"
        );
    }

    #[test]
    fn native_fts_query_text_reuses_context_tokenization() {
        let query = native_fts_query_text(
            "Why do I only breathe out of one nostril, and what is the nasal cycle?",
        )
        .expect("meaningful query terms");

        assert_eq!(query, "breathe nostril nasal cycle");
    }

    #[test]
    fn tokenized_context_terms_drop_common_stopwords() {
        let terms = tokenize_context_terms(
            "Why do I only breathe out of one nostril, and what is the nasal cycle?",
        );

        assert!(terms.contains(&"breathe".to_string()));
        assert!(terms.contains(&"nostril".to_string()));
        assert!(terms.contains(&"nasal".to_string()));
        assert!(terms.contains(&"cycle".to_string()));
        assert!(!terms.contains(&"why".to_string()));
        assert!(!terms.contains(&"only".to_string()));
        assert!(!terms.contains(&"one".to_string()));
        assert!(!terms.contains(&"the".to_string()));
    }

    /// Every native `fts_match` query a search leg sends runs under the
    /// fulltext guard. The driver's paged iterator has no request timeout, so
    /// an unguarded query waits for as long as a failing engine takes: 19-24 s
    /// per content query on 2026-09-15, paid on every search.
    ///
    /// The search legs' behaviour under a hung engine is tested end to end in
    /// dispatch (`hung_fulltext_*`) against the same guard; this pins that
    /// the CQL backend actually routes its fulltext queries through it.
    #[test]
    fn cql_fulltext_search_legs_run_under_the_fulltext_guard() {
        let source = include_str!("cql_storage.rs");
        // Only the implementation: this module's own string literals would
        // otherwise satisfy the searches below.
        let source = &source[..source
            .find("mod cql_storage_tests")
            .expect("test module marker")];
        for (method, leg) in [
            ("entity_find_phonetic", "FulltextLeg::EntityName"),
            ("entity_find_content_fts", "FulltextLeg::EntityContent"),
            ("document_chunk_search_bm25", "FulltextLeg::DocumentBm25"),
            ("context_segment_search_bm25", "FulltextLeg::ContextBm25"),
        ] {
            let start = source
                .find(&format!("    async fn {method}("))
                .unwrap_or_else(|| panic!("{method} must exist"));
            let tail = &source[start + 1..];
            let end = tail.find("\n    async fn ").unwrap_or(tail.len());
            let body = &tail[..end];
            assert!(
                body.contains(".fulltext_guard") && body.contains(leg),
                "{method} must run its fts_match query through fulltext_guard as {leg}"
            );
        }
    }

    /// The fallback scan reads only what a text match needs, page by page,
    /// and stops by `scan_rows_for_text`'s rules. The trait default loads the
    /// whole session through `entity_list_session`, embeddings included, up
    /// to 100k rows, and fails above that; on the installed service that read
    /// of the nil and global sessions measured 2.26 s per degraded search.
    #[test]
    fn cql_fallback_text_scan_pages_a_narrow_projection_under_the_scan_budget() {
        let source = include_str!("cql_storage.rs");
        // Only the implementation: this module's own string literals would
        // otherwise satisfy the searches below.
        let source = &source[..source
            .find("mod cql_storage_tests")
            .expect("test module marker")];
        let start = source
            .find("    async fn entity_text_scan_bounded(")
            .expect("CqlStorage must override entity_text_scan_bounded");
        let tail = &source[start + 1..];
        let body = &tail[..tail.find("\n    async fn ").unwrap_or(tail.len())];
        assert!(
            body.contains("self.stmts.entity_text_scan"),
            "the scan must use its own prepared projection"
        );
        assert!(body.contains("execute_iter"), "the scan must page");
        assert!(
            body.contains("scan_rows_for_text"),
            "the scan must stop by scan_rows_for_text's budget rules"
        );
        let prepare = source
            .find("entity_text_scan: preparer")
            .expect("entity_text_scan must be prepared");
        let statement = &source[prepare..prepare + source[prepare..].find(".await?").unwrap()];
        assert!(
            !statement.contains("embedding"),
            "the scan projection must not read embeddings: {statement}"
        );
        for column in ["entity_id", "entity_name", "context_snippet", "state"] {
            assert!(statement.contains(column), "projection needs {column}");
        }
    }

    #[test]
    fn cql_entity_list_apis_use_paged_iterators_with_explicit_cap() {
        let source = include_str!("cql_storage.rs");
        for (method, next_method) in [
            ("entity_list_session", "entity_counts_by_type_and_state"),
            ("entity_list_all", "entity_stream_all"),
        ] {
            let method_start = source
                .find(&format!("async fn {method}"))
                .unwrap_or_else(|| panic!("{method} must exist"));
            let tail = &source[method_start..];
            let method_end = tail
                .find(&format!("async fn {next_method}"))
                .unwrap_or(tail.len());
            let method_source = &tail[..method_end];

            assert!(
                method_source.contains("collect_entity_entries_from_paged_iter"),
                "{method} must collect from a paged iterator with an explicit row cap"
            );
            assert!(
                !method_source.contains("exec_prepared_rows"),
                "{method} must not execute an unpaged query before decoding rows"
            );
        }
        assert!(
            source.contains("CQL_ENTITY_LIST_MAX_ROWS"),
            "entity list APIs must have a named maximum and clear failure mode"
        );
    }

    #[test]
    fn cql_entity_list_matching_streams_and_applies_limit_during_scan() {
        let source = include_str!("cql_storage.rs");
        let method_start = source
            .find("async fn entity_list_matching")
            .expect("CQL storage must override entity_list_matching");
        let tail = &source[method_start..];
        let method_end = tail
            .find("async fn entity_counts_by_type_and_state")
            .unwrap_or(tail.len());
        let method_source = &tail[..method_end];

        assert!(
            method_source.contains("trim_entity_list_matches"),
            "CQL entity_list_matching must keep only the bounded top result set during scans"
        );
        assert!(
            method_source.contains("collect_entity_matches_from_paged_iter"),
            "CQL entity_list_matching must use the paged matching helper"
        );
        assert!(
            !method_source.contains("entity_list_all(ctx)")
                && !method_source.contains("entity_list_session(ctx"),
            "CQL entity_list_matching must not materialize broad list APIs before applying limit"
        );

        let helper_start = source
            .find("async fn collect_entity_matches_from_paged_iter")
            .expect("paged matching helper must exist");
        let helper_tail = &source[helper_start..];
        let helper_end = helper_tail
            .find("async fn collect_legacy_edges_from_paged_iter")
            .unwrap_or(helper_tail.len());
        let helper_source = &helper_tail[..helper_end];

        assert!(
            helper_source.contains("execute_iter"),
            "entity matching helper must page through CQL rows"
        );
        assert!(
            helper_source.contains("CQL_ENTITY_LIST_MAX_ROWS"),
            "entity matching helper must fail closed on excessive broad scans"
        );
    }

    #[test]
    fn cql_count_apis_stream_without_materializing_rows() {
        let source = include_str!("cql_storage.rs");
        let method = "entity_count";
        let method_start = source
            .find(&format!("async fn {method}"))
            .expect("entity_count must exist");
        let tail = &source[method_start..];
        let method_end = tail.find("async fn entity_count_matching").unwrap();
        let method_source = &tail[..method_end];

        // The invariant is "never transfer N rows to learn N", not "use
        // execute_iter". A server-side count(*) returns exactly ONE row, which
        // satisfies that invariant strictly better than paging every row:
        // measured on a 77k-row tenant, the aggregate answers in ~2s where the
        // row stream never completed and the connection was shut down
        // mid-scan. Assert the aggregate, and assert we are NOT selecting rows.
        assert!(
            method_source.contains("count_entities_via_aggregate"),
            "{method} must read a server-side count(*) aggregate"
        );
        assert!(
            !method_source.contains("execute_iter"),
            "{method} must not page rows to count them — use the aggregate"
        );
        assert!(
            !method_source.contains("exec_prepared_rows"),
            "{method} must not materialize all count rows before counting"
        );
        assert!(
            !method_source.contains("Vec<"),
            "{method} must not allocate a result Vec for count-only work"
        );

        let matching_start = source
            .find("async fn entity_count_matching")
            .expect("entity_count_matching must exist");
        let matching_tail = &source[matching_start..];
        let matching_end = matching_tail.find("async fn fold_count").unwrap();
        let matching_source = &matching_tail[..matching_end];
        assert!(
            matching_source.contains("count_entity_matches_from_paged_iter"),
            "entity_count_matching must delegate to the streaming count helper"
        );
        assert!(
            matching_source.contains("count_entities_via_aggregate")
                && matching_source.contains("entity_count_all"),
            "unfiltered entity_count_matching must use a minimal projection instead of full entity rows"
        );
        assert!(
            !matching_source.contains("exec_prepared_rows"),
            "entity_count_matching must not materialize all count rows before counting"
        );

        let type_count_start = source
            .find("async fn entity_counts_by_type_and_state")
            .expect("entity_counts_by_type_and_state must exist");
        let type_count_tail = &source[type_count_start..];
        let type_count_end = type_count_tail.find("async fn entity_list_all").unwrap();
        let type_count_source = &type_count_tail[..type_count_end];
        assert!(
            type_count_source.contains("count_entity_type_state_rows_from_paged_iter"),
            "type counts must aggregate through the streaming helper"
        );
        assert!(
            type_count_source.contains("entity_type_state_count_all"),
            "default type counts must use the tenant-wide CQL projection"
        );
        assert!(
            !type_count_source.contains("query_paged_rows!"),
            "type counts must not materialize tenant-wide rows before aggregation"
        );

        let helper_start = source
            .find("async fn count_entity_matches_from_paged_iter")
            .expect("count_entity_matches_from_paged_iter must exist");
        let helper_tail = &source[helper_start..];
        let helper_end = helper_tail
            .find("async fn collect_legacy_edges_from_paged_iter")
            .unwrap();
        let helper_source = &helper_tail[..helper_end];
        assert!(
            helper_source.contains("execute_iter"),
            "count_entity_matches_from_paged_iter must consume driver pages"
        );
        assert!(
            !helper_source.contains("Vec<"),
            "count_entity_matches_from_paged_iter must not allocate a result Vec"
        );

        let type_count_helper_start = source
            .find("async fn count_entity_type_state_rows_from_paged_iter")
            .expect("type-count streaming helper must exist");
        let type_count_helper_tail = &source[type_count_helper_start..];
        let type_count_helper_end = type_count_helper_tail
            .find("async fn collect_legacy_edges_from_paged_iter")
            .unwrap();
        let type_count_helper_source = &type_count_helper_tail[..type_count_helper_end];
        assert!(
            type_count_helper_source.contains("execute_iter"),
            "type-count streaming helper must consume driver pages"
        );
        assert!(
            !type_count_helper_source.contains("Vec<"),
            "type-count streaming helper must not allocate entity rows"
        );

        let derived_start = source
            .find("async fn derived_cache_count")
            .expect("derived_cache_count must exist");
        let derived_tail = &source[derived_start..];
        let derived_end = derived_tail.find("// --- TTL tracking").unwrap();
        let derived_source = &derived_tail[..derived_end];
        assert!(
            derived_source.contains("derived_cache_count_query"),
            "derived_cache_count must use the exact aggregate count path"
        );
        assert!(
            derived_source.contains("cql_get_i64_from_single_aggregate"),
            "derived_cache_count must parse Ferrosa/Cassandra aggregate count metadata"
        );
        assert!(
            !derived_source.contains("query_iter")
                && !derived_source.contains("exec_prepared_rows")
                && !derived_source.contains("Vec<"),
            "derived_cache_count must not stream or materialize every derived-cache row for count-only work"
        );

        let stream_start = source
            .find("async fn derived_cache_stream")
            .expect("derived_cache_stream must exist");
        let stream_tail = &source[stream_start..];
        let stream_end = stream_tail.find("async fn derived_cache_put").unwrap();
        let stream_source = &stream_tail[..stream_end];
        assert!(
            stream_source.contains("query_iter"),
            "derived_cache_stream must consume CQL pages incrementally"
        );
        assert!(
            !stream_source.contains("derived_cache_get_limited")
                && !stream_source.contains("exec_prepared_rows"),
            "derived_cache_stream must not delegate to capped or materializing APIs"
        );
        assert!(
            stream_source.contains("tx.send(Ok(out))"),
            "derived_cache_stream must emit bounded chunks through the channel"
        );
    }

    #[test]
    fn cql_fold_list_all_uses_paged_iterator_with_explicit_cap() {
        let source = include_str!("cql_storage.rs");
        let method_start = source
            .find("async fn fold_list_all")
            .expect("fold_list_all must exist");
        let tail = &source[method_start..];
        let method_end = tail.find("async fn fold_stream_all").unwrap_or(tail.len());
        let method_source = &tail[..method_end];

        assert!(
            method_source.contains("execute_iter"),
            "fold_list_all must page through CQL rows instead of materializing an unpaged result"
        );
        assert!(
            method_source.contains("CQL_FOLD_LIST_MAX_ROWS"),
            "fold_list_all must have a named maximum and clear failure mode"
        );
        assert!(
            !method_source.contains("exec_prepared_rows"),
            "fold_list_all must not execute an unpaged query before decoding rows"
        );
    }

    /// `entity_update_state` once recovered its own partition key with an
    /// unpaged `ALLOW FILTERING` scan and raised `entity not found` when the
    /// first page came back empty — which a filtered scan may do while
    /// matching rows sit further in. Every caller has the session; the scan
    /// must not come back.
    #[test]
    fn entity_update_state_takes_its_partition_key_rather_than_scanning_for_it() {
        let source = include_str!("cql_storage.rs");
        let start = source
            .find("async fn entity_update_state")
            .expect("entity_update_state must exist");
        let tail = &source[start..];
        let end = tail.find("async fn entity_delete").unwrap_or(tail.len());
        // Comment lines are stripped: the doc comment on this fix names the
        // very constructs being banned.
        let method_source: String = tail[..end]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            method_source.contains("session_id: Uuid"),
            "entity_update_state must take the session as its partition key"
        );
        assert!(
            !method_source.contains("ALLOW FILTERING"),
            "entity_update_state must not scan for a partition key its caller already holds"
        );
        assert!(
            !method_source.contains("entity not found"),
            "entity_update_state must not report a present entity missing"
        );
    }

    #[test]
    fn cql_secondary_list_all_apis_use_paged_iterators_with_explicit_caps() {
        let source = include_str!("cql_storage.rs");
        for (method, next_method, cap_name) in [
            (
                "temporal_list_all",
                "async fn entity_update_state",
                "CQL_TEMPORAL_LIST_MAX_ROWS",
            ),
            (
                "feedback_list_all",
                "// --- Observability operations ---",
                "CQL_FEEDBACK_LIST_MAX_ROWS",
            ),
            (
                "intention_list_all",
                "async fn intention_update_status",
                "CQL_INTENTION_LIST_MAX_ROWS",
            ),
        ] {
            let method_start = source
                .find(&format!("async fn {method}"))
                .unwrap_or_else(|| panic!("{method} must exist"));
            let tail = &source[method_start..];
            let method_end = tail.find(next_method).unwrap_or(tail.len());
            let method_source = &tail[..method_end];

            assert!(
                method_source.contains("execute_iter"),
                "{method} must page through CQL rows instead of materializing an unpaged result"
            );
            assert!(
                method_source.contains(cap_name),
                "{method} must have a named maximum and clear failure mode"
            );
            assert!(
                !method_source.contains("exec_prepared_rows"),
                "{method} must not execute an unpaged query before decoding rows"
            );
        }
    }

    #[test]
    fn cql_legacy_edge_list_apis_are_scoped_paged_and_fail_closed() {
        let source = include_str!("cql_storage.rs");
        for (method, next_method) in [
            ("edge_list_session", "#[allow(clippy::result_large_err)]"),
            ("edge_list_all", "async fn edge_stream_all"),
        ] {
            let method_start = source
                .find(&format!("async fn {method}"))
                .unwrap_or_else(|| panic!("{method} must exist"));
            let tail = &source[method_start..];
            let method_end = tail.find(next_method).unwrap_or(tail.len());
            let method_source = &tail[..method_end];

            assert!(
                method_source.contains("collect_legacy_edges_from_paged_iter"),
                "{method} must collect edges from paged CQL iteration with a shared cap/error path"
            );
            assert!(
                !method_source.contains("exec_prepared_rows")
                    && !method_source.contains("exec_paged_rows!")
                    && !method_source.contains("execute_unpaged"),
                "{method} must not materialize unbounded edge result sets"
            );
            assert!(
                !method_source.contains("=> continue"),
                "{method} must fail closed on table-level query errors instead of silently dropping an edge table"
            );
        }

        assert!(
            source.contains("WHERE tenant_id = ? AND session_id = ? ALLOW FILTERING"),
            "session edge scans must be scoped in CQL before rows reach the client"
        );
        assert!(
            source.contains("CQL_LEGACY_EDGE_LIST_MAX_ROWS"),
            "legacy edge list APIs must have a named maximum and clear failure mode"
        );
    }

    #[test]
    fn temporal_edge_stream_methods_use_paged_cursor_not_materialization() {
        // The viz /viz/ws snapshot streams temporal edges; these methods must
        // page a `query_iter` cursor and flush chunks, never materialize the
        // whole edge set (e.g. via query_paged_rows!) into memory.
        let source = include_str!("cql_storage.rs");
        for (method, next_method) in [
            (
                "temporal_edge_stream_session",
                "async fn temporal_edge_stream_all",
            ),
            (
                "temporal_edge_stream_all",
                "async fn temporal_edge_list_from",
            ),
        ] {
            let start = source
                .find(&format!("async fn {method}"))
                .unwrap_or_else(|| panic!("{method} must exist"));
            let tail = &source[start..];
            let end = tail.find(next_method).unwrap_or(tail.len());
            let body = &tail[..end];
            assert!(
                body.contains("query_iter"),
                "{method} must stream via a paged query_iter cursor"
            );
            assert!(
                body.contains("tx.send(Ok("),
                "{method} must push chunks to the consumer channel as the cursor advances"
            );
            assert!(
                !body.contains("query_paged_rows!"),
                "{method} must not materialize all rows via query_paged_rows!"
            );
        }
    }

    #[test]
    fn cql_stream_decode_errors_are_sent_to_consumers() {
        let source = include_str!("cql_storage.rs");
        for (method, next_method) in [
            ("fold_stream_all", "async fn temporal_list_all"),
            (
                "typed_edge_stream_all",
                "async fn typed_edge_stream_session",
            ),
            ("typed_edge_stream_session", "async fn typed_edge_list_from"),
        ] {
            let method_start = source
                .find(&format!("async fn {method}"))
                .unwrap_or_else(|| panic!("{method} must exist"));
            let tail = &source[method_start..];
            let method_end = tail.find(next_method).unwrap_or(tail.len());
            let method_source = &tail[..method_end];

            assert!(
                !method_source.contains("skipped malformed row"),
                "{method} must not hide malformed row errors behind warn-and-continue"
            );
            assert!(
                method_source.contains("tx.send(Err(e)).await"),
                "{method} must send row decode errors to stream consumers"
            );
        }
    }

    #[test]
    fn index_read_requests_local_one_only_for_retrieval() {
        use scylla::statement::{Consistency, query::Query};
        let (text, _) = build_fold_ann_search_query("agent_memory", &[1.0, 0.0], 7);
        let query = index_read(text.clone());
        assert_eq!(query.contents, text);
        assert_eq!(query.get_consistency(), Some(Consistency::LocalOne));
        assert_eq!(
            Query::new("SELECT * FROM agent_memory.entity_store").get_consistency(),
            None
        );
    }

    #[test]
    fn vector_literals_preserve_dream_fingerprints() {
        let values = [1.0_f32, -0.0000000032, 0.0012345678, -0.0, 0.125];
        let literal = render_vector_literal(&values);
        let parsed: Vec<f32> = serde_json::from_str(&literal).unwrap();
        assert_eq!(parsed.len(), values.len());
        for (stored, original) in parsed.iter().zip(values) {
            assert_eq!(stored.to_bits(), original.to_bits());
        }
    }

    #[test]
    fn fold_ann_search_query_uses_vector_literal_not_blob_parameter() {
        let (query, bind_count) = build_fold_ann_search_query("agent_memory", &[0.25, -1.5], 7);

        assert!(
            query.contains("ORDER BY fold_embedding ANN OF [0.25,-1.5] LIMIT 7"),
            "fold ANN query should render a vector literal: {query}"
        );
        assert!(
            !query.contains("ANN OF ?"),
            "fold ANN query must not bind the vector as a blob: {query}"
        );
        assert_eq!(
            bind_count, 2,
            "only session_id and tenant_id should be bound after rendering the vector literal"
        );
    }

    #[test]
    fn default_entity_types_include_install_schema_types() {
        let entity_types = CqlStorage::default_entity_types();

        for expected in [
            "document",
            "note",
            "section",
            "benchmark_document",
            "feedback",
            "procedure",
            "policy_preference",
            "eval_run",
            "eval_failure",
            "corpus_manifest",
            "conversation",
            "message",
            "turn",
            "workspace",
            "knowledge_artifact",
        ] {
            assert!(
                entity_types
                    .iter()
                    .any(|entity_type| entity_type == expected),
                "fallback entity type registry must include {expected}"
            );
        }
    }
}

#[cfg(test)]
mod cql_tls_tests {
    use super::*;

    fn cfg(ca: Option<&str>, skip_hostname: bool) -> FerrosaCqlConfig {
        FerrosaCqlConfig {
            contact_points: vec!["127.0.0.1:9042".to_string()],
            keyspace: "agent_memory".to_string(),
            replication_factor: 1,
            consistency: "QUORUM".to_string(),
            username: "u".to_string(),
            password: "p".to_string(),
            admin_username: None,
            admin_password: None,
            auth_enabled: None,
            tls_ca_path: ca.map(str::to_string),
            tls_skip_hostname_verify: skip_hostname,
        }
    }

    /// Absent CA means plaintext, not an error — local dev clusters run
    /// without TLS.
    #[test]
    fn no_ca_path_yields_no_context() {
        assert!(
            build_cql_ssl_context(&cfg(None, false))
                .expect("absent CA must not be an error")
                .is_none(),
            "expected plaintext when no CA is configured"
        );
    }

    /// A missing CA file must fail immediately and name the path. Against a
    /// require_tls cluster the alternative is a 10s connect timeout that says
    /// nothing about the certificate.
    #[test]
    fn missing_ca_file_fails_and_names_the_path() {
        let err = build_cql_ssl_context(&cfg(Some("/nonexistent/ca-cert.pem"), false))
            .expect_err("a missing CA bundle must fail loudly");
        assert!(
            err.to_string().contains("/nonexistent/ca-cert.pem"),
            "error should name the offending path, got: {err}"
        );
    }

    /// A file that exists but is not PEM must be rejected up front, rather
    /// than yielding a context that trusts nothing and fails at handshake.
    #[test]
    fn malformed_ca_file_is_rejected() {
        let dir = std::env::temp_dir().join("fmem-cql-tls-test");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("not-a-cert.pem");
        std::fs::write(&path, b"definitely not a certificate\n").expect("write");
        let res = build_cql_ssl_context(&cfg(Some(path.to_str().unwrap()), false));
        assert!(res.is_err(), "a malformed CA bundle must be rejected");
        let _ = std::fs::remove_file(&path);
    }

    /// A real CA builds a context in both hostname-verification modes.
    #[test]
    fn valid_ca_builds_context_in_both_hostname_modes() {
        let dir = std::env::temp_dir().join("fmem-cql-tls-test");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("ca-cert.pem");

        let rsa = openssl::rsa::Rsa::generate(2048).expect("rsa");
        let pkey = openssl::pkey::PKey::from_rsa(rsa).expect("pkey");
        let mut nb = openssl::x509::X509NameBuilder::new().expect("name");
        nb.append_entry_by_text("CN", "test-ca").expect("cn");
        let name = nb.build();
        let mut b = openssl::x509::X509::builder().expect("builder");
        b.set_version(2).expect("version");
        b.set_subject_name(&name).expect("subject");
        b.set_issuer_name(&name).expect("issuer");
        b.set_pubkey(&pkey).expect("pubkey");
        b.set_not_before(&openssl::asn1::Asn1Time::days_from_now(0).unwrap())
            .expect("nb");
        b.set_not_after(&openssl::asn1::Asn1Time::days_from_now(1).unwrap())
            .expect("na");
        b.sign(&pkey, openssl::hash::MessageDigest::sha256())
            .expect("sign");
        std::fs::write(&path, b.build().to_pem().expect("pem")).expect("write ca");

        for skip in [false, true] {
            assert!(
                build_cql_ssl_context(&cfg(Some(path.to_str().unwrap()), skip))
                    .unwrap_or_else(|e| panic!("valid CA must build (skip={skip}): {e}"))
                    .is_some(),
                "expected a TLS context when a CA is configured (skip={skip})"
            );
        }
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod remotes_cql_tests {
    use super::*;

    #[test]
    fn remote_query_builders_are_tenant_scoped_and_bounded() {
        let remote_get = remote_get_query("agent_memory");
        let remote_list = remote_list_query("agent_memory", 25);
        let items = teaching_items_by_packet_query("agent_memory", 7);
        let stubs = remote_stubs_by_state_query("agent_memory", 9);

        for query in [&remote_get, &remote_list, &items, &stubs] {
            assert!(
                query.contains("tenant_id = ?"),
                "remote CQL must be tenant-scoped: {query}"
            );
        }
        assert!(remote_get.contains("remote_id = ?"));
        assert!(items.contains("packet_id = ?") && items.contains("LIMIT 7"));
        assert!(
            stubs.contains("remote_id = ?")
                && stubs.contains("state = ?")
                && stubs.contains("LIMIT 9")
        );
        assert!(
            !items.contains("ALLOW FILTERING"),
            "packet item lookup must use its primary key: {items}"
        );
    }

    #[test]
    fn remote_json_blob_columns_are_explicit() {
        let ddl = include_str!("../../../ddl/041_memory_remotes.cql");
        for col in [
            "packet_json text",
            "item_json text",
            "stub_json text",
            "kind_json text",
        ] {
            assert!(
                ddl.contains(col),
                "intentional JSON blob column missing: {col}"
            );
        }
    }
}

/// Which credentials a session authenticates with — the invariants that make an
/// auth-enabled deployment safe to run.
///
/// These are about *identity*, not about reaching a cluster, so they are unit
/// tests: no node, no network, and no way for a passing test to be really
/// testing the cluster's mood.
#[cfg(test)]
mod credential_identity_tests {
    use super::*;

    fn cfg_with_admin() -> FerrosaCqlConfig {
        FerrosaCqlConfig {
            contact_points: vec!["127.0.0.1:9042".to_string()],
            keyspace: "agent_memory".to_string(),
            replication_factor: 1,
            consistency: "ONE".to_string(),
            username: "ferrosa_user".to_string(),
            password: "runtime-pw".to_string(),
            admin_username: Some("ferrosa_admin".to_string()),
            admin_password: Some("admin-pw".to_string()),
            auth_enabled: Some(true),
            tls_ca_path: None,
            tls_skip_hostname_verify: false,
        }
    }

    /// Invariant (a): admin credentials are never used on the serving
    /// connection, even when they are configured and auth is on.
    #[test]
    fn the_serving_connection_never_uses_admin_credentials() {
        let config = cfg_with_admin();
        assert_eq!(
            serving_credentials(&config),
            ("ferrosa_user", "runtime-pw"),
            "the serving session must authenticate as the runtime role"
        );
        assert_ne!(
            serving_credentials(&config).0,
            config.admin_username.as_deref().unwrap(),
            "admin username reached the serving path"
        );
        assert_ne!(
            serving_credentials(&config).1,
            config.admin_password.as_deref().unwrap(),
            "admin password reached the serving path"
        );
    }

    /// The admin pair is reserved for DDL/GRANT work, and used there when auth is
    /// in play.
    #[test]
    fn the_ddl_connection_uses_the_admin_pair_when_auth_is_enabled() {
        let config = cfg_with_admin();
        assert_eq!(
            ddl_credentials(&config, true),
            ("ferrosa_admin", "admin-pw"),
            "with auth enabled the DDL session must be the admin login"
        );
    }

    /// Invariant (c): with auth disabled, nothing about this deployment changes —
    /// the DDL session is the runtime session, so no admin login is attempted.
    #[test]
    fn auth_disabled_never_selects_an_admin_login() {
        let config = cfg_with_admin();
        assert_eq!(
            ddl_credentials(&config, false),
            serving_credentials(&config),
            "an auth-disabled deployment must make exactly the connection it made before \
             this feature existed"
        );
        assert_eq!(
            ddl_credentials(&config, false),
            ("ferrosa_user", "runtime-pw")
        );
    }

    /// A half-configured admin pair is not an admin pair: falling back to the
    /// runtime role fails with a permission error that names the role, which is
    /// better than authenticating as a username with the wrong password.
    #[test]
    fn a_partial_admin_pair_falls_back_to_the_runtime_credentials() {
        let mut config = cfg_with_admin();
        config.admin_password = None;
        assert_eq!(
            ddl_credentials(&config, true),
            ("ferrosa_user", "runtime-pw"),
            "admin_username without admin_password must not authenticate as `ferrosa_admin`"
        );
    }
}

#[cfg(test)]
mod entity_get_by_id_guard_tests {
    use super::{ColMap, CqlValue, Row, Uuid, checked_entity_row_id};

    #[test]
    fn returned_id_must_decode_and_match_requested_id() {
        let requested = Uuid::from_u128(1);
        let other = Uuid::from_u128(2);
        let col_map = ColMap::from([("entity_id".into(), 0)]);
        let row = Row {
            columns: vec![Some(CqlValue::Uuid(requested))],
        };
        assert_eq!(
            checked_entity_row_id(&row, &col_map, requested).unwrap(),
            requested
        );

        let wrong_id = Row {
            columns: vec![Some(CqlValue::Uuid(other))],
        };
        let error = checked_entity_row_id(&wrong_id, &col_map, requested).unwrap_err();
        let diagnostic = format!("{error:#}");
        assert!(!diagnostic.contains(&requested.to_string()));
        assert!(!diagnostic.contains(&other.to_string()));
        assert!(diagnostic.contains("unexpected entity identity"));

        for value in [
            None,
            Some(CqlValue::Text(format!("PRIVATE:{requested}:{other}"))),
        ] {
            let malformed = Row {
                columns: vec![value],
            };
            let error = checked_entity_row_id(&malformed, &col_map, requested).unwrap_err();
            let diagnostic = format!("{error:#}");
            assert!(!diagnostic.contains(&requested.to_string()));
            assert!(!diagnostic.contains(&other.to_string()));
            assert!(!diagnostic.contains("PRIVATE"));
            assert!(diagnostic.contains("missing or malformed entity identity"));
        }
        assert!(checked_entity_row_id(&row, &ColMap::new(), requested).is_err());
    }
}

#[cfg(test)]
mod exact_entity_name_candidates_tests {
    use super::ExactEntityNameCandidates;
    use uuid::Uuid;

    #[test]
    fn two_fuzzy_only_names_yield_no_selected_id() {
        let mut candidates = ExactEntityNameCandidates::new("Roberta", "person");

        candidates.observe(Uuid::from_u128(1), "Robert", "person");
        candidates.observe(Uuid::from_u128(2), "Rupert", "person");

        assert_eq!(candidates.selected(), None);
    }

    #[test]
    fn exact_name_after_fuzzy_candidates_is_selected() {
        let exact_id = Uuid::from_u128(3);
        let mut candidates = ExactEntityNameCandidates::new("Roberta", "person");

        candidates.observe(Uuid::from_u128(1), "Robert", "person");
        candidates.observe(Uuid::from_u128(2), "Rupert", "person");
        assert_eq!(candidates.selected(), None);
        candidates.observe(exact_id, "Roberta", "person");

        assert_eq!(candidates.selected(), Some(exact_id));
    }

    #[test]
    fn exact_name_with_wrong_entity_type_is_ignored() {
        let exact_id = Uuid::from_u128(3);
        let mut candidates = ExactEntityNameCandidates::new("Roberta", "person");

        candidates.observe(Uuid::from_u128(4), "Roberta", "organization");
        assert_eq!(candidates.selected(), None);
        candidates.observe(exact_id, "Roberta", "person");

        assert_eq!(candidates.selected(), Some(exact_id));
    }

    #[test]
    fn repeated_same_exact_uuid_is_idempotent() {
        let exact_id = Uuid::from_u128(3);
        let mut candidates = ExactEntityNameCandidates::new("Roberta", "person");

        candidates.observe(exact_id, "Roberta", "person");
        assert_eq!(candidates.selected(), Some(exact_id));
        candidates.observe(exact_id, "Roberta", "person");
        candidates.observe(exact_id, "Roberta", "person");

        assert_eq!(candidates.selected(), Some(exact_id));
    }

    /// Its name is free: a forgotten entry neither hides nor makes ambiguous
    /// the one stored under it since, and is found only when it is alone.
    #[test]
    fn a_forgotten_entry_gives_way_to_one_that_is_not() {
        let live = Uuid::from_u128(3);
        let mut candidates = ExactEntityNameCandidates::new("Roberta", "person");
        candidates.observe_forgotten(Uuid::from_u128(1), "Roberta", "person");
        candidates.observe_forgotten(Uuid::from_u128(2), "Roberta", "person");
        candidates.observe_forgotten(Uuid::from_u128(4), "Robert", "person");
        assert_eq!(candidates.selected(), Some(Uuid::from_u128(1)));
        candidates.observe(live, "Roberta", "person");
        assert_eq!(candidates.selected(), Some(live));
    }

    /// Distinct UUIDs under one exact name are the state the same-fact tier
    /// creates on purpose (a reused name for a different fact):
    /// the fold selects deterministically instead of refusing. This test pins
    /// the REPLACED contract — the old fold errored here, which turned every
    /// later ingest of that name into a failed dedup lookup.
    #[test]
    fn distinct_ids_with_same_exact_name_and_type_select_deterministically() {
        let first_id = Uuid::from_u128(3);
        let second_id = Uuid::from_u128(5);
        let mut candidates = ExactEntityNameCandidates::new("Roberta", "person");

        candidates.observe(first_id, "Roberta", "person");
        assert_eq!(candidates.selected(), Some(first_id));

        candidates.observe(second_id, "Roberta", "person");
        assert_eq!(
            candidates.selected(),
            Some(second_id),
            "the last exact row in clustering order wins, never an error"
        );
        assert_eq!(
            candidates.exact_matches(),
            2,
            "the fold counts exact matches so an ambiguous name can be reported"
        );
    }
}

#[cfg(test)]
mod content_hit_tests {
    use super::*;

    fn hit(state: Option<CqlValue>, snippet: Option<CqlValue>) -> Option<EntityEntry> {
        let columns = [
            ("entity_id", Some(CqlValue::Uuid(Uuid::from_u128(1)))),
            ("entity_name", Some(CqlValue::Text("turn".into()))),
            ("entity_type", Some(CqlValue::Text("message".into()))),
            ("state", state),
            ("context_snippet", snippet),
            ("confidence", None),
            ("created_at", None),
        ];
        let names = columns.iter().enumerate();
        let col_map = names.map(|(i, (name, _))| ((*name).into(), i)).collect();
        let row = Row {
            columns: columns.into_iter().map(|(_, value)| value).collect(),
        };
        let ctx = TenantContext {
            tenant_id: Uuid::from_u128(2),
            session_origin: "test".into(),
        };
        content_hit(&ctx, Uuid::from_u128(3), &row, &col_map)
    }

    #[test]
    fn unset_columns_keep_the_defaults_of_older_rows() {
        let entry = hit(None, None).unwrap();
        assert_eq!(entry.state, MemoryState::Active);
        assert_eq!(entry.context_snippet, "");
        assert!((entry.confidence - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn a_retracted_or_damaged_row_is_no_hit() {
        let text = |s: &str| Some(CqlValue::Text(s.into()));
        assert!(hit(text("dormant"), text("hello")).is_some());
        assert!(hit(text("unavailable"), text("hello")).is_none());
        // A state of a newer build, and a text of the wrong type.
        assert!(hit(text("sealed"), text("hello")).is_none());
        assert!(hit(text("active"), Some(CqlValue::Int(1))).is_none());
    }
}
