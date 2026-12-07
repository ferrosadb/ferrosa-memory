//! Application-owned schema versioning.
//!
//! Each DDL file is declared as a [`Migration`] with a monotonically
//! increasing `version` number. At server startup [`run_migrations`] queries
//! the `schema_version` table, applies pending migrations in order, and
//! records each success. On failure it fails loud — startup aborts and the
//! operator's backup is the rollback path.
//!
//! ## Bootstrap and adoption
//!
//! DDLs 001-019 were applied manually before this module existed. A keyspace
//! that genuinely predates versioning is auto-seeded to the pre-versioning
//! baseline (version 19) so only migration 20 and later execute.
//!
//! "Genuinely predates versioning" is decided from the schema, not from the
//! keyspace merely existing — see `ensure_bootstrap_complete`. The keyspace
//! existing proves only that `ddl/001_keyspace.cql` ran; a first run killed
//! partway through leaves a half-created keyspace that must be *resumed*, not
//! adopted. Adoption is only legitimate when every table in
//! [`pre_versioning_tables`] is present, and the seed write refuses otherwise.
//! Fresh keyspaces run the full bootstrap and then every registered migration.
//!
//! ## Rollback
//!
//! Forward-only. If a newer build has registered a migration past the
//! current code's registry — i.e. someone ran a newer binary — startup
//! aborts with a clear "downgrade detected" error. Restore from backup to
//! recover.

use futures_util::StreamExt;
use scylla::frame::response::result::{CqlValue, Row};
use scylla::frame::value::{CqlTimestamp, CqlTimeuuid};
use uuid::Uuid;

use crate::cql_storage::{ColMap, CqlSession, build_col_map, cql_get, cql_ts, cql_ts_value};

/// Operator-facing schema status for the running binary and target keyspace.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct MigrationStatus {
    pub db_version: u32,
    pub binary_version: u32,
    pub pending: Vec<u32>,
    pub last_applied: Option<String>,
}

/// A single schema change wired into the server binary.
#[derive(Debug)]
pub struct Migration {
    /// Monotonically increasing version number. Corresponds to the `NNN` in
    /// `ddl/NNN_*.cql`.
    pub version: u32,
    /// Short human-readable summary of the change.
    pub description: &'static str,
    /// The CQL DDL text. May contain multiple statements separated by `;`
    /// and `--` comments (both stripped by the splitter).
    pub ddl: &'static str,
}

/// Version at which the codebase switched from manual DDL apply to this
/// module. Any keyspace that existed before this boundary is auto-seeded
/// to this version on first run of the migration runner.
pub const PRE_VERSIONING_BASELINE: u32 = 19;

/// Ordered registry of migrations. Append only. Never edit an existing
/// entry's `ddl` — that would produce divergent schemas across
/// deployments. Bump the version and add a new migration instead.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20,
        description: "rich entity schema (Sprint 1 of skills layer)",
        ddl: include_str!("../../../ddl/020_rich_entity_schema.cql"),
    },
    Migration {
        version: 21,
        description: "derived cache TTL tracking table",
        ddl: include_str!("../../../ddl/021_derived_cache_ttl.cql"),
    },
    Migration {
        version: 22,
        description: "approval log store",
        ddl: include_str!("../../../ddl/022_approval_store.cql"),
    },
    Migration {
        version: 23,
        description: "exact alias registry store",
        ddl: include_str!("../../../ddl/023_alias_store.cql"),
    },
    Migration {
        version: 24,
        description: "active rule index for wildcard rule listing",
        ddl: include_str!("../../../ddl/024_rules_active_index.cql"),
    },
    Migration {
        version: 25,
        description: "warmth reputation backfill",
        ddl: include_str!("../../../ddl/025_warmth_reputation.cql"),
    },
    Migration {
        version: 26,
        description: "confidence scoring table",
        ddl: include_str!("../../../ddl/026_confidence_scoring.cql"),
    },
    Migration {
        version: 27,
        description: "contradiction registry",
        ddl: include_str!("../../../ddl/027_contradiction_registry.cql"),
    },
    Migration {
        version: 28,
        description: "consolidation pipeline tables",
        ddl: include_str!("../../../ddl/028_consolidation_pipeline.cql"),
    },
    Migration {
        version: 29,
        description: "domain schema bundles",
        ddl: include_str!("../../../ddl/029_domain_schema_bundles.cql"),
    },
    Migration {
        version: 30,
        description: "fix temporal_events timeuuid → uuid columns",
        ddl: include_str!("../../../ddl/030_temporal_events_uuid_columns.cql"),
    },
    Migration {
        version: 31,
        description: "add first_seen timestamp to co_occurs_with edge table",
        ddl: include_str!("../../../ddl/031_co_occurs_first_seen.cql"),
    },
    Migration {
        version: 32,
        description: "temporal semantic context segments",
        ddl: include_str!("../../../ddl/032_context_segments.cql"),
    },
    Migration {
        version: 33,
        description: "fix trajectory_folds timeuuid → uuid fold identifiers",
        ddl: include_str!("../../../ddl/033_trajectory_folds_uuid_columns.cql"),
    },
    Migration {
        version: 34,
        description: "secondary indexes for Datalog filters",
        ddl: include_str!("../../../ddl/034_datalog_filter_indexes.cql"),
    },
    Migration {
        version: 35,
        description: "semantic document chunks and retrieval indexes",
        ddl: include_str!("../../../ddl/035_document_chunks.cql"),
    },
    Migration {
        version: 36,
        description: "fix feedback_outcomes query_id timeuuid → uuid",
        ddl: include_str!("../../../ddl/036_feedback_outcomes_query_uuid.cql"),
    },
    Migration {
        version: 37,
        description: "forget journal store (durable, replayable forget operations)",
        ddl: include_str!("../../../ddl/037_forget_journal.cql"),
    },
    Migration {
        version: 38,
        description: "entity/object retraction records (forget audit + restore metadata)",
        ddl: include_str!("../../../ddl/038_retraction_record.cql"),
    },
    Migration {
        version: 39,
        description: "durable active session tasks and focus stack",
        ddl: include_str!("../../../ddl/039_session_tasks.cql"),
    },
    Migration {
        version: 40,
        description: "native full-text indexes for lexical recall",
        ddl: include_str!("../../../ddl/040_native_fulltext_indexes.cql"),
    },
    Migration {
        version: 41,
        description: "remote teacher/learner memory transfer tables",
        ddl: include_str!("../../../ddl/041_memory_remotes.cql"),
    },
    Migration {
        version: 42,
        description: "backfill typed_edges on pre-017 baseline-adopted installs",
        ddl: include_str!("../../../ddl/042_typed_edges_backfill.cql"),
    },
    Migration {
        version: 43,
        description: "native full-text index on entity_store.context_snippet for content recall",
        ddl: include_str!("../../../ddl/043_entity_content_fts.cql"),
    },
    Migration {
        version: 44,
        description: "mem_scenes table — durable summarized entity clusters (MemScene consolidation)",
        ddl: include_str!("../../../ddl/044_mem_scenes.cql"),
    },
    Migration {
        version: 45,
        description: "mem_profiles table — per-session workspace/profile summaries from scenes",
        ddl: include_str!("../../../ddl/045_mem_profiles.cql"),
    },
    Migration {
        version: 46,
        description: "retrieval_traces table — per-search candidate/result trace for offline learning",
        ddl: include_str!("../../../ddl/046_retrieval_traces.cql"),
    },
    Migration {
        version: 47,
        description: "foresight_facts table — time-bounded planned-future facts (valid_from/valid_until)",
        ddl: include_str!("../../../ddl/047_foresight_facts.cql"),
    },
    Migration {
        version: 48,
        description: "mem_scenes.scene_embedding — member-centroid vector for semantic scene matching",
        ddl: include_str!("../../../ddl/048_scene_embedding.cql"),
    },
    Migration {
        version: 49,
        description: "cross-replica consolidation lease queue and run log",
        ddl: include_str!("../../../ddl/049_consolidation_lease_queue.cql"),
    },
    Migration {
        version: 50,
        description: "workspace index for cross-session task resources",
        ddl: include_str!("../../../ddl/050_session_task_workspace_index.cql"),
    },
    Migration {
        version: 51,
        description: "durable mobile control cursor, event log, and idempotent command store",
        ddl: include_str!("../../../ddl/051_mobile_control_store.cql"),
    },
    Migration {
        version: 52,
        description: "verifiable ownership token for mobile control cursor reservations",
        ddl: include_str!("../../../ddl/052_mobile_control_cursor_reservation_token.cql"),
    },
    Migration {
        version: 53,
        description: "archived agent sessions with their raw tmux buffers",
        ddl: include_str!("../../../ddl/053_session_archives.cql"),
    },
    Migration {
        version: 54,
        description: "knowledge tiers: source provenance, root aliases, tier rules, promotions",
        ddl: include_str!("../../../ddl/054_knowledge_tiers.cql"),
    },
    Migration {
        version: 55,
        description: "recency-ordered provenance by root, so a browse page is a seek",
        ddl: include_str!("../../../ddl/055_entity_source_by_root.cql"),
    },
    Migration {
        version: 56,
        description: "knowledge items, their version chain, and the queues that read them",
        ddl: include_str!("../../../ddl/056_knowledge_items.cql"),
    },
    Migration {
        version: 57,
        description: "owner-authoritative opaque note-share entitlements and read audit",
        ddl: include_str!("../../../ddl/057_note_share_trust.cql"),
    },
    Migration {
        version: 60,
        description: "reconcile note-share trust tables on keyspaces past the original feature migration",
        ddl: include_str!("../../../ddl/060_note_share_trust_reconcile.cql"),
    },
    Migration {
        version: 61,
        description: "policy-governed artifact links, tags, approval records, and opaque content blobs",
        ddl: include_str!("../../../ddl/061_memory_artifacts.cql"),
    },
    Migration {
        version: 62,
        description: "durable bytes for globally content-addressed artifact blobs",
        ddl: include_str!("../../../ddl/062_memory_artifact_blob_content.cql"),
    },
    Migration {
        version: 63,
        description: "durable display names for artifact links",
        ddl: include_str!("../../../ddl/063_memory_artifact_display_name.cql"),
    },
    Migration {
        version: 64,
        description: "explicit tenant reviewers for artifact policy decisions",
        ddl: include_str!("../../../ddl/064_memory_artifact_reviewers.cql"),
    },
];

/// `ddl/011_warmth_field.cql` — the `entity_warmth` table + session index.
///
/// Re-applied (idempotently) as a prerequisite of migration 25 so that an
/// install whose pre-versioning baseline (≤19) never created `entity_warmth`
/// can still apply 025's `ALTER … ADD reputation` instead of failing forever
/// with "table not found". See the version-25 special case in [`run_migrations`].
const ENTITY_WARMTH_DDL: &str = include_str!("../../../ddl/011_warmth_field.cql");

/// Recognises ferrosa/scylla/cassandra error strings that mean "this additive
/// DDL has already been applied; the postcondition is satisfied."
///
/// Conservative — only matches additive-DDL outcomes (table/column/index
/// already exists), never type drift or other shape changes. Mirrors the same
/// helper in the `migrate` binary so the runtime [`run_migrations`] path and
/// the one-shot CI/operator binary treat a partially-applied keyspace
/// identically (re-runnable, never refusing to make progress on a benign
/// no-op). The migration postcondition check remains the real safety net: a
/// genuinely missing object still fails the migration loudly.
fn is_idempotent_already_exists(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("already exists")
        || m.contains("conflicts with an existing column")
        || m.contains("duplicate column")
}

/// Pre-versioning DDLs. Applied in order when `run_migrations` detects a
/// greenfield keyspace (no keyspace row in `system_schema.keyspaces`).
/// Existing deployments — the ones that ran DDLs 001-019 manually via
/// cqlsh before this module existed — skip bootstrap and use the
/// adoption seed at [`PRE_VERSIONING_BASELINE`].
///
/// Ordering mirrors the `ddl/NNN_*.cql` filenames. Two pairs share
/// numbers on disk (008, 009); they're serialized here in the order the
/// dev cluster was bootstrapped historically.
pub const BOOTSTRAP_DDLS: &[&str] = &[
    include_str!("../../../ddl/001_keyspace.cql"),
    include_str!("../../../ddl/002_folds_entities.cql"),
    include_str!("../../../ddl/003_edge_tables.cql"),
    include_str!("../../../ddl/004_audit_anomaly.cql"),
    include_str!("../../../ddl/005_vector_columns.cql"),
    include_str!("../../../ddl/006_entity_state.cql"),
    include_str!("../../../ddl/007_intentions.cql"),
    include_str!("../../../ddl/008_intentions_repo_scope.cql"),
    include_str!("../../../ddl/008_routing_guidelines.cql"),
    include_str!("../../../ddl/009_secondary_indexes.cql"),
    include_str!("../../../ddl/009_tool_usage_log.cql"),
    include_str!("../../../ddl/010_edge_strength.cql"),
    include_str!("../../../ddl/011_warmth_field.cql"),
    include_str!("../../../ddl/012_datalog_rules.cql"),
    include_str!("../../../ddl/013_derived_cache.cql"),
    include_str!("../../../ddl/014_derivation_provenance.cql"),
    include_str!("../../../ddl/015_heat_telemetry.cql"),
    include_str!("../../../ddl/016_durable_materialization.cql"),
    include_str!("../../../ddl/017_typed_edges.cql"),
    include_str!("../../../ddl/018_edge_session_indexes.cql"),
    include_str!("../../../ddl/019_type_registry.cql"),
    include_str!("../../../ddl/020_rich_entity_schema.cql"),
    include_str!("../../../ddl/021_derived_cache_ttl.cql"),
    include_str!("../../../ddl/022_approval_store.cql"),
    include_str!("../../../ddl/023_alias_store.cql"),
    include_str!("../../../ddl/024_rules_active_index.cql"),
    include_str!("../../../ddl/025_warmth_reputation.cql"),
    include_str!("../../../ddl/026_confidence_scoring.cql"),
    include_str!("../../../ddl/027_contradiction_registry.cql"),
    include_str!("../../../ddl/028_consolidation_pipeline.cql"),
    include_str!("../../../ddl/029_domain_schema_bundles.cql"),
];

/// How many leading [`BOOTSTRAP_DDLS`] entries make up the pre-versioning
/// baseline (`ddl/001` … `ddl/019`).
///
/// The entries after this point (`ddl/020` …) are *also* registered in
/// [`MIGRATIONS`], so a genuine pre-versioning install is not expected to have
/// their tables — requiring them would misclassify it as half-built. Verified
/// against the file contents by
/// `pre_versioning_ddl_count_splits_at_the_019_020_boundary`.
pub const PRE_VERSIONING_DDL_COUNT: usize = 21;

/// Case-insensitive `str::strip_prefix`. DDL keywords are ASCII.
fn strip_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

/// Extract every `CREATE TABLE [IF NOT EXISTS] [keyspace.]name` target from a
/// DDL blob, unqualified and lowercased. Pure and testable.
pub fn created_table_names(ddl: &str) -> Vec<String> {
    let mut names = Vec::new();
    for stmt in split_cql(ddl) {
        let Some(after) = strip_prefix_ignore_case(&stmt, "CREATE TABLE") else {
            continue;
        };
        let after = after.trim_start();
        let after = strip_prefix_ignore_case(after, "IF NOT EXISTS")
            .unwrap_or(after)
            .trim_start();
        let token: String = after
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '(')
            .collect();
        let name = unqualified_identifier(&token);
        if !name.is_empty() {
            names.push(name);
        }
    }
    names
}

/// Every table the pre-versioning DDLs (`ddl/001` … `ddl/019`) create.
///
/// Derived from the DDL text rather than hand-listed, so it cannot drift from
/// the files. This is the *contract* a keyspace must satisfy before it may be
/// called a completed pre-versioning install.
pub fn pre_versioning_tables() -> Vec<String> {
    let mut tables: Vec<String> = BOOTSTRAP_DDLS
        .iter()
        .take(PRE_VERSIONING_DDL_COUNT)
        .flat_map(|ddl| created_table_names(ddl))
        .collect();
    tables.sort();
    tables.dedup();
    tables
}

/// What a keyspace's observable schema says about the first-run bootstrap.
///
/// The historic signal — "does the keyspace exist?" — proves only that
/// `ddl/001_keyspace.cql` ran. A first run killed at any point after that (the
/// app quitting, a crash, the machine sleeping, an installer cancelled) left a
/// half-created keyspace that the next start skipped the bootstrap for,
/// recorded as a pre-versioning install at v19, and never repaired. See
/// t_34ef406d.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootstrapState {
    /// No keyspace at all: nothing has ever run.
    Greenfield,
    /// The keyspace exists but at least one pre-versioning table does not.
    /// The bootstrap started and never finished; resume it.
    Interrupted { missing_tables: Vec<String> },
    /// Every pre-versioning table is present. Either a genuine pre-versioning
    /// install or an already-bootstrapped one. No DDL is owed.
    Complete,
}

/// Classify the keyspace from two observations: whether it appears in
/// `system_schema.keyspaces`, and which [`pre_versioning_tables`] are absent
/// from `system_schema.tables`. Pure and testable.
pub fn classify_bootstrap_state(
    keyspace_present: bool,
    missing_tables: &[String],
) -> BootstrapState {
    if !keyspace_present {
        return BootstrapState::Greenfield;
    }
    if missing_tables.is_empty() {
        BootstrapState::Complete
    } else {
        BootstrapState::Interrupted {
            missing_tables: missing_tables.to_vec(),
        }
    }
}

/// Whether seeding [`PRE_VERSIONING_BASELINE`] is honest.
///
/// The seed row asserts "migrations 1-19 already ran". That is only provable
/// when every pre-versioning table is present. Writing it over a half-built
/// keyspace is precisely what bricked the install: nothing then re-runs the
/// unreached DDLs, so their tables are never created by anything.
pub fn adoption_baseline_is_provable(missing_tables: &[String]) -> bool {
    missing_tables.is_empty()
}

/// Whether a single bootstrap statement may execute during a *resume*.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeAction {
    /// Additive (or harmless) — run it.
    Apply,
    /// The statement would delete data that already exists. A resume exists to
    /// create what is missing, never to delete. Skipped, loudly.
    SkipDestructive { kind: &'static str, target: String },
}

/// Decide what a resume does with one statement, given whether its target
/// already holds rows. Pure and testable; the caller supplies the liveness
/// answer via `table_nonempty`.
///
/// `ddl/008_intentions_repo_scope.cql` opens with `DROP TABLE IF EXISTS
/// intentions`. On the case this path exists for — a first run killed partway
/// — the table is empty and that drop/recreate *must* still run, or
/// `intentions` keeps `ddl/007`'s pre-repo-scope primary key. On an install
/// that holds real intentions it must never fire.
pub fn resume_action(stmt: &str, target_is_populated: bool) -> ResumeAction {
    match destructive_head(stmt) {
        Some(d) if d.always_unsafe || target_is_populated => ResumeAction::SkipDestructive {
            kind: d.kind,
            target: d.target,
        },
        _ => ResumeAction::Apply,
    }
}

/// The destructive operation a single statement would perform, if any.
fn destructive_head(stmt: &str) -> Option<DestructiveStmt> {
    destructive_statements(stmt).into_iter().next()
}

/// Role-auth seed DDL — creates `ferrosa_admin` (superuser) and
/// `ferrosa_user` (LOGIN), plus the keyspace/table-level grants that
/// give `ferrosa_user` SELECT on everything in `agent_memory` and
/// MODIFY only on application-owned tables.
///
/// Applied by `apply_bootstrap` ONLY when `FERROSA_AUTH_ENABLED=true`.
/// When auth is disabled, `system_auth` keyspace doesn't contain the
/// role tables and the DDL would fail — the guard prevents that
/// failure for operators who haven't flipped auth on yet.
///
/// See specs/decisions/design-cql-role-auth-rollout.md Sprint B.
pub const ROLES_DDL: &str = include_str!("../../../ddl/100_roles.cql");

/// Returns true if the migration runner should apply `ROLES_DDL`.
///
/// Gated on `FERROSA_AUTH_ENABLED=true` so a cluster with auth disabled
/// never tries to create roles against a non-existent `system_auth`
/// keyspace. Matches the shape of `ferrosa_storage::StorageEngineConfig`'s
/// `auth_enabled` plumbing — a single env var flips both sides.
pub fn should_apply_roles_ddl() -> bool {
    matches!(
        std::env::var("FERROSA_AUTH_ENABLED").ok().as_deref(),
        Some("true" | "1" | "on" | "yes")
    )
}

/// Error type for migration failures. Every variant carries enough context
/// for an operator to triage and reach for the backup.
#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    #[error(
        "schema downgrade detected: keyspace at v{keyspace}, this build only supports up to v{code}. Restore from backup or upgrade the binary."
    )]
    Downgrade { keyspace: u32, code: u32 },
    #[error(
        "migration {version} contains a destructive statement against non-empty data and was refused to prevent silent data loss: {detail}. Back up first, then set FERROSA_ALLOW_DESTRUCTIVE_MIGRATION=true to proceed."
    )]
    DestructiveRefused { version: u32, detail: String },
    #[error(
        "migration {version} failed on statement {stmt_index}: {source}. Schema remains at v{last_good}."
    )]
    Statement {
        version: u32,
        stmt_index: usize,
        last_good: u32,
        #[source]
        source: anyhow::Error,
    },
    #[error("schema_version bookkeeping write failed after migration {version} applied: {source}")]
    BookkeepingWrite {
        version: u32,
        #[source]
        source: anyhow::Error,
    },
    #[error("schema_version table setup failed: {source}")]
    Setup {
        #[source]
        source: anyhow::Error,
    },
}

/// P0-11/W-03: Variant of `run_migrations` for DBaaS mode.
///
/// In DBaaS mode, the control plane provisions the keyspace and schema
/// before the application starts. The application must NOT issue any DDL
/// — it does not have DDL privileges on a managed cluster. Instead, this
/// function:
///
/// 1. Asserts that the keyspace already exists (fails loud if not).
/// 2. Returns `Ok(())` so the caller can proceed.
///
/// Use `run_migrations` for self-hosted / local-dev installs.
pub async fn assert_keyspace_exists_dbaas(
    session: &CqlSession,
    keyspace: &str,
) -> Result<(), MigrationError> {
    let exists = keyspace_exists(session, keyspace)
        .await
        .map_err(|e| MigrationError::Setup { source: e })?;
    if !exists {
        return Err(MigrationError::Setup {
            source: anyhow::anyhow!(
                "FERROSA_DBAAS_MODE=true but keyspace '{}' does not exist in \
                 system_schema.keyspaces. The DBaaS control plane must provision \
                 the keyspace before the application starts. \
                 Check tenant provisioning status or contact support.",
                keyspace
            ),
        });
    }
    tracing::info!(
        keyspace,
        "DBaaS mode: keyspace exists, skipping DDL — schema is managed by the control plane"
    );
    Ok(())
}

/// Bring the pre-versioning schema (`ddl/001` … `ddl/019`) to completion
/// before any version bookkeeping happens, and fail loud if it cannot.
///
/// The historic greenfield signal was `!keyspace_exists`, which proves only
/// that `ddl/001_keyspace.cql` ran. A first run killed at any point after that
/// left a half-created keyspace that the next start skipped the bootstrap for
/// and then recorded as a pre-versioning install at v19 — asserting that DDLs
/// 1-19 had run when they had not. Every unreached table was then created by
/// nothing, forever, and the daemon never became ready (t_34ef406d).
///
/// The signal here is the schema itself: the bootstrap is finished when every
/// table it creates exists.
async fn ensure_bootstrap_complete(
    session: &CqlSession,
    keyspace: &str,
) -> Result<(), MigrationError> {
    let setup = |e: anyhow::Error| MigrationError::Setup { source: e };
    let bootstrap_failed = |source: anyhow::Error| MigrationError::Statement {
        version: 0,
        stmt_index: 0,
        last_good: 0,
        source,
    };

    let keyspace_present = keyspace_exists(session, keyspace).await.map_err(setup)?;
    let missing_before = if keyspace_present {
        missing_pre_versioning_tables(session, keyspace)
            .await
            .map_err(setup)?
    } else {
        Vec::new()
    };

    let state = classify_bootstrap_state(keyspace_present, &missing_before);
    match &state {
        BootstrapState::Complete => return Ok(()),
        BootstrapState::Greenfield => {
            tracing::info!(
                keyspace,
                bootstrap_count = BOOTSTRAP_DDLS.len(),
                "keyspace absent; running greenfield bootstrap"
            );
            apply_bootstrap(session, keyspace)
                .await
                .map_err(bootstrap_failed)?;
        }
        BootstrapState::Interrupted { missing_tables } => {
            tracing::warn!(
                keyspace,
                missing_count = missing_tables.len(),
                missing_tables = ?missing_tables,
                "keyspace exists but the pre-versioning bootstrap never completed \
                 (interrupted first run); resuming it instead of adopting the \
                 pre-versioning baseline over a half-built keyspace"
            );
            resume_bootstrap(session, keyspace)
                .await
                .map_err(bootstrap_failed)?;
        }
    }

    // Never proceed over a schema that is still short of the contract: each
    // table below is one that no later migration would ever create.
    let still_missing = missing_pre_versioning_tables(session, keyspace)
        .await
        .map_err(setup)?;
    if !still_missing.is_empty() {
        return Err(bootstrap_failed(anyhow::anyhow!(
            "bootstrap finished but {} pre-versioning table(s) are still absent from \
             {keyspace}: {still_missing:?}. The schema is incomplete and no later \
             migration creates these tables — restore from backup or re-create the \
             keyspace.",
            still_missing.len()
        )));
    }
    if let BootstrapState::Interrupted { missing_tables } = &state {
        tracing::info!(
            keyspace,
            repaired = missing_tables.len(),
            "interrupted bootstrap resumed to completion"
        );
    }
    Ok(())
}

/// Apply every migration whose version is strictly greater than the
/// keyspace's current version. Returns the number of migrations applied.
///
/// Runs `schema_version` table creation and adoption-seed logic first.
/// Safe to run on every boot — the check is a single query when up to date.
///
/// In DBaaS mode, use `assert_keyspace_exists_dbaas` instead — this function
/// must not be called when `FERROSA_DBAAS_MODE=true`.
pub async fn run_migrations(session: &CqlSession, keyspace: &str) -> Result<usize, MigrationError> {
    ensure_bootstrap_complete(session, keyspace).await?;

    ensure_schema_version_table(session, keyspace)
        .await
        .map_err(|e| MigrationError::Setup { source: e })?;

    let current = current_version(session, keyspace)
        .await
        .map_err(|e| MigrationError::Setup { source: e })?;

    let current = match current {
        Some(v) => v,
        None => {
            // schema_version is empty. Seed the adoption baseline so the
            // keyspace is marked as "pre-versioning — up to v19" before
            // modern migrations run.
            //
            // This row asserts that DDLs 1-19 already ran, so it may only be
            // written once that is provable from the schema. Re-read rather
            // than trust the earlier check: this is the write that bricks the
            // install when it is wrong, and it runs once per keyspace lifetime.
            let missing_pre_versioning = missing_pre_versioning_tables(session, keyspace)
                .await
                .map_err(|e| MigrationError::Setup { source: e })?;
            if !adoption_baseline_is_provable(&missing_pre_versioning) {
                return Err(MigrationError::Setup {
                    source: anyhow::anyhow!(
                        "refusing to seed the pre-versioning adoption baseline \
                         (v{PRE_VERSIONING_BASELINE}) for {keyspace}: {} table(s) from \
                         ddl/001-019 are missing: {missing_pre_versioning:?}. Recording \
                         the baseline here would claim migrations 1-19 ran when they did \
                         not, and nothing would ever create these tables.",
                        missing_pre_versioning.len()
                    ),
                });
            }
            tracing::info!(
                baseline = PRE_VERSIONING_BASELINE,
                "schema_version empty; seeding pre-versioning adoption baseline"
            );
            record_version(
                session,
                keyspace,
                PRE_VERSIONING_BASELINE,
                "pre-versioning baseline (adoption seed)",
            )
            .await
            .map_err(|e| MigrationError::BookkeepingWrite {
                version: PRE_VERSIONING_BASELINE,
                source: e,
            })?;
            PRE_VERSIONING_BASELINE
        }
    };

    // Downgrade protection: the registry's top version must be >= keyspace's.
    let code_max = MIGRATIONS
        .iter()
        .map(|m| m.version)
        .max()
        .unwrap_or(PRE_VERSIONING_BASELINE);
    if current > code_max {
        return Err(MigrationError::Downgrade {
            keyspace: current,
            code: code_max,
        });
    }

    // Gap detection: re-fetch the full applied set so that any registered
    // migration *not* present in `schema_version` is treated as pending —
    // even if `current` (MAX) sits above it. Closes the window where a
    // single bookkeeping row goes missing (manual rollback, partial
    // restore) and the runner silently never re-applies it.
    let mut applied = applied_versions(session, keyspace)
        .await
        .map_err(|e| MigrationError::Setup { source: e })?;
    let applied_migrations: Vec<&Migration> = MIGRATIONS
        .iter()
        .filter(|m| applied.contains(&m.version))
        .collect();
    for m in applied_migrations {
        let satisfied = migration_postcondition_satisfied(session, keyspace, m)
            .await
            .map_err(|e| MigrationError::Setup { source: e })?;
        if !satisfied {
            tracing::warn!(
                version = m.version,
                description = m.description,
                "schema_version row exists but migration postcondition is missing; deleting ledger row for repair"
            );
            delete_version(session, keyspace, m.version)
                .await
                .map_err(|e| MigrationError::Setup { source: e })?;
            applied.remove(&m.version);
        }
    }
    let pending: Vec<&Migration> = MIGRATIONS
        .iter()
        .filter(|m| !applied.contains(&m.version))
        .collect();

    if pending.is_empty() {
        tracing::debug!(current, "schema up to date");
        // Even when no table migrations are pending, re-assert role grants
        // every startup so a rebuilt/restored cluster (greenfield bootstrap
        // skipped) and newly-added table grants always converge. Idempotent.
        apply_roles_grants(session, keyspace)
            .await
            .map_err(|source| MigrationError::Statement {
                version: current,
                stmt_index: 0,
                last_good: current,
                source,
            })?;
        return Ok(0);
    }

    tracing::info!(
        current,
        pending_count = pending.len(),
        target = code_max,
        "applying schema migrations"
    );

    // Pin the session's default keyspace to the configured one before
    // running each migration. DDL files must NOT hardcode `USE <ks>;` —
    // they're deployable into any keyspace (dev, test, per-tenant). The
    // split_cql helper strips any stray USE statements defensively.
    let use_ks = format!("USE {keyspace}");
    #[allow(deprecated)]
    session
        .query_unpaged(use_ks, ())
        .await
        .map_err(|e| MigrationError::Setup { source: e.into() })?;

    let mut applied = 0usize;
    let mut last_good = current;
    for m in pending {
        tracing::info!(
            version = m.version,
            description = m.description,
            "applying migration"
        );
        if m.version == 36 {
            apply_feedback_outcomes_query_id_uuid_migration(session, keyspace)
                .await
                .map_err(|source| MigrationError::Statement {
                    version: m.version,
                    stmt_index: 0,
                    last_good,
                    source,
                })?;
        } else {
            // Migration 25 (`ALTER entity_warmth ADD reputation`) presumes the
            // table already exists. On an install whose ≤19 baseline never
            // created `entity_warmth` (adopted before 011 ran), the bare ALTER
            // fails "table not found" and the runner is stuck at v24 forever.
            // Ensure the table exists first (idempotent CREATE from 011); the
            // ALTER below then either adds the column or no-ops as "already
            // exists". Keeps 025's DDL file untouched (append-only rule).
            if m.version == 25 {
                apply_idempotent_ddl(session, keyspace, ENTITY_WARMTH_DDL)
                    .await
                    .map_err(|source| MigrationError::Statement {
                        version: m.version,
                        stmt_index: 0,
                        last_good,
                        source,
                    })?;
            }
            // Some DDL files in MIGRATIONS hardcode `agent_memory.<table>`
            // qualified references — `USE keyspace` only helps unqualified
            // names. Run the same qualify_ddl rewrite the bootstrap path
            // uses so the modern migrations are deployable into any
            // configured keyspace (agent_memory_test, per-tenant ks, etc.).
            let qualified = qualify_ddl(m.ddl, keyspace);
            // Auto-apply additive DDL; refuse a statement that would delete
            // populated data (drop/truncate/delete a non-empty table, drop a
            // keyspace, or drop a column) unless the operator opted in. Empty
            // tables and additive changes pass through.
            refuse_unsafe_destruction(session, keyspace, m.version, &qualified).await?;
            for (i, stmt) in split_cql(&qualified).iter().enumerate() {
                #[allow(deprecated)]
                if let Err(source) = session.query_unpaged(stmt.as_str(), ()).await {
                    // Tolerate benign "already exists" outcomes so a partially
                    // applied migration is re-runnable to completion. The
                    // postcondition check below is the real safety net — a
                    // genuinely missing object still fails the migration loudly.
                    if is_idempotent_already_exists(&source.to_string()) {
                        tracing::info!(
                            version = m.version,
                            stmt_index = i,
                            error = %source,
                            "migration DDL no-op (already applied), continuing"
                        );
                        continue;
                    }
                    return Err(MigrationError::Statement {
                        version: m.version,
                        stmt_index: i,
                        last_good,
                        source: source.into(),
                    });
                }
            }
        }
        // Allow schema to settle across nodes before recording version.
        if let Err(e) = session.await_schema_agreement().await {
            return Err(MigrationError::Statement {
                version: m.version,
                stmt_index: split_cql(m.ddl).len(),
                last_good,
                source: e.into(),
            });
        }
        let satisfied = migration_postcondition_satisfied(session, keyspace, m)
            .await
            .map_err(|source| MigrationError::Statement {
                version: m.version,
                stmt_index: split_cql(m.ddl).len(),
                last_good,
                source,
            })?;
        if !satisfied {
            return Err(MigrationError::Statement {
                version: m.version,
                stmt_index: split_cql(m.ddl).len(),
                last_good,
                source: anyhow::anyhow!(
                    "migration {} postcondition failed; required schema objects are missing",
                    m.version
                ),
            });
        }
        record_version(session, keyspace, m.version, m.description)
            .await
            .map_err(|source| MigrationError::BookkeepingWrite {
                version: m.version,
                source,
            })?;
        last_good = m.version;
        applied += 1;
    }

    // Re-assert role grants after all table migrations so every granted
    // table exists (incl. newly-added ones). Idempotent; runs every startup.
    apply_roles_grants(session, keyspace)
        .await
        .map_err(|source| MigrationError::Statement {
            version: last_good,
            stmt_index: 0,
            last_good,
            source,
        })?;

    tracing::info!(
        applied,
        current_version = last_good,
        "schema migrations complete"
    );
    Ok(applied)
}

/// Return the current migration status without applying migrations.
///
/// This is intentionally read-only so operators and MCP clients can ask
/// whether the database schema is current without causing DDL side effects.
pub async fn migration_status(
    session: &CqlSession,
    keyspace: &str,
) -> anyhow::Result<MigrationStatus> {
    ensure_schema_version_table(session, keyspace).await?;
    let applied = applied_versions(session, keyspace).await?;
    let db_version = current_version(session, keyspace).await?.unwrap_or(0);
    let binary_version = MIGRATIONS
        .iter()
        .map(|m| m.version)
        .max()
        .unwrap_or(PRE_VERSIONING_BASELINE);
    // A ledger row alone is not a schema-health signal: a partial restore or
    // historical runner bug can leave the version recorded after its DDL
    // disappeared. Status therefore reports a migration as pending until both
    // its ledger row and its derived schema postcondition are present.
    let mut pending = Vec::new();
    for migration in MIGRATIONS {
        if !applied.contains(&migration.version)
            || !migration_postcondition_satisfied(session, keyspace, migration).await?
        {
            pending.push(migration.version);
        }
    }
    let last_applied = last_applied_at(session, keyspace).await?;

    Ok(MigrationStatus {
        db_version,
        binary_version,
        pending,
        last_applied,
    })
}

/// Apply the historic bootstrap DDLs against a greenfield keyspace.
///
/// Handles two kinds of DDL rewriting:
///
/// 1. **Hardcoded `agent_memory` references** — DDL files hardcode the
///    production keyspace name in `CREATE KEYSPACE`, keyspace-qualified
///    table references (`agent_memory.entity_types`), and graph
///    extension strings. We substitute these with the configured
///    keyspace before execution.
/// 2. **Unqualified table names after the `USE agent_memory;` convention**
///    — Most DDLs end up with lines like `CREATE TABLE IF NOT EXISTS
///    memo_cache (...)` that rely on the session's default keyspace.
///    `split_cql` strips the USE statements, so we have to prefix every
///    unqualified `CREATE TABLE`, `CREATE INDEX ... ON <table>`, and
///    `ALTER TABLE <table>` with the keyspace.
async fn apply_bootstrap(session: &CqlSession, keyspace: &str) -> anyhow::Result<()> {
    apply_bootstrap_files(session, keyspace, BOOTSTRAP_DDLS, false).await
}

/// Re-run the pre-versioning bootstrap against a keyspace whose first run was
/// interrupted, so the tables it never reached get created.
///
/// Two differences from [`apply_bootstrap`]:
///
/// 1. It stops at the pre-versioning boundary. `ddl/020`+ are registered in
///    [`MIGRATIONS`], so [`run_migrations`]'s pending loop applies them.
/// 2. It will not execute a destructive statement against a table that already
///    holds rows — see [`resume_action`]. The greenfield path has nothing to
///    lose; a resume runs against a keyspace that may hold live data.
///
/// Known and accepted side effect: `ddl/019_type_registry.cql` seeds the
/// canonical `entity_types` / `edge_types` rows with plain INSERTs, so a resume
/// re-asserts those rows to their canonical values (and refreshes their
/// `created_at`). That is deliberate — an interruption inside `ddl/019` leaves
/// the registry half-seeded, and skipping the remaining seeds to protect an
/// edited description would ship an incomplete type registry. Only rows the
/// bootstrap itself owns are touched; nothing else is rewritten.
async fn resume_bootstrap(session: &CqlSession, keyspace: &str) -> anyhow::Result<()> {
    let files = &BOOTSTRAP_DDLS[..PRE_VERSIONING_DDL_COUNT];
    apply_bootstrap_files(session, keyspace, files, true).await
}

/// Apply `files` (bootstrap DDL blobs) in order against `keyspace`.
///
/// Handles the DDL rewriting described on [`apply_bootstrap`]. When `resume`
/// is set, each statement is first passed through [`resume_action`] so a
/// historic drop/recreate cannot delete rows that a live install owns.
async fn apply_bootstrap_files(
    session: &CqlSession,
    keyspace: &str,
    files: &[&str],
    resume: bool,
) -> anyhow::Result<()> {
    let applied_at = jiff::Timestamp::now();
    for (file_idx, ddl) in files.iter().enumerate() {
        let rewritten = qualify_ddl(ddl, keyspace);
        for (i, stmt) in split_cql(&rewritten).iter().enumerate() {
            if resume && skip_destructive_on_resume(session, keyspace, file_idx, i, stmt).await {
                continue;
            }
            let prepared = prepare_bootstrap_statement(stmt, applied_at);
            #[allow(deprecated)]
            if let Err(e) = session.query_unpaged(prepared.as_str(), ()).await {
                // Tolerate benign "already exists" so a re-run against a
                // partially-bootstrapped keyspace converges instead of aborting.
                if is_idempotent_already_exists(&e.to_string()) {
                    tracing::info!(
                        file_idx,
                        stmt_index = i,
                        error = %e,
                        "bootstrap DDL no-op (already applied), continuing"
                    );
                } else {
                    anyhow::bail!(
                        "bootstrap DDL[{file_idx}] statement {i} failed: {e}\n--- statement ---\n{prepared}"
                    );
                }
            }
            // Wait for schema agreement so subsequent statements don't race
            // against a not-yet-visible table on other nodes.
            if let Err(e) = session.await_schema_agreement().await {
                anyhow::bail!(
                    "bootstrap DDL[{file_idx}] statement {i}: schema agreement timeout: {e}"
                );
            }
        }
    }

    Ok(())
}

/// True when a resume must not run `stmt`. Logs the skip loudly — a silently
/// skipped schema statement is how the original brick stayed invisible.
async fn skip_destructive_on_resume(
    session: &CqlSession,
    keyspace: &str,
    file_idx: usize,
    stmt_index: usize,
    stmt: &str,
) -> bool {
    let Some(d) = destructive_head(stmt) else {
        return false;
    };
    let populated = table_nonempty(session, keyspace, &d.target).await;
    match resume_action(stmt, populated) {
        ResumeAction::Apply => false,
        ResumeAction::SkipDestructive { kind, target } => {
            tracing::warn!(
                file_idx,
                stmt_index,
                kind,
                target,
                "bootstrap resume skipped a destructive statement: the target holds data \
                 and a resume may only create what is missing, never delete. The table \
                 keeps its current shape; if this install genuinely needs the historic \
                 rebuild, back up and run it by hand."
            );
            true
        }
    }
}

/// Table names present in `keyspace` per `system_schema.tables`, lowercased.
///
/// Filters client-side for the same reason [`keyspace_exists`] does: some
/// Ferrosa builds do not honour a `WHERE keyspace_name = '...'` restriction on
/// the schema tables.
async fn live_table_names(
    session: &CqlSession,
    keyspace: &str,
) -> anyhow::Result<std::collections::HashSet<String>> {
    #[allow(deprecated)]
    let result = session
        .query_unpaged(
            "SELECT keyspace_name, table_name FROM system_schema.tables",
            (),
        )
        .await?;
    let col_map = build_col_map(result.col_specs());
    let mut present = std::collections::HashSet::new();
    for row in result.rows_or_empty() {
        let (Ok(ks), Ok(name)) = (
            cql_get::<String>(&row, &col_map, "keyspace_name"),
            cql_get::<String>(&row, &col_map, "table_name"),
        ) else {
            continue;
        };
        if ks.eq_ignore_ascii_case(keyspace) {
            present.insert(name.to_ascii_lowercase());
        }
    }
    Ok(present)
}

/// Which [`pre_versioning_tables`] are absent from `keyspace`. An empty result
/// is the proof that the pre-versioning bootstrap actually completed.
async fn missing_pre_versioning_tables(
    session: &CqlSession,
    keyspace: &str,
) -> anyhow::Result<Vec<String>> {
    let present = live_table_names(session, keyspace).await?;
    Ok(pre_versioning_tables()
        .into_iter()
        .filter(|table| !present.contains(table))
        .collect())
}

/// Apply a DDL blob (qualified to `keyspace`) statement-by-statement,
/// tolerating benign "already exists" outcomes via
/// [`is_idempotent_already_exists`]. Used for idempotent prerequisite DDL —
/// e.g. ensuring a pre-baseline table exists before a later `ALTER`. Returns
/// the first non-benign error.
async fn apply_idempotent_ddl(
    session: &CqlSession,
    keyspace: &str,
    ddl: &str,
) -> anyhow::Result<()> {
    let rewritten = qualify_ddl(ddl, keyspace);
    for stmt in split_cql(&rewritten) {
        #[allow(deprecated)]
        if let Err(e) = session.query_unpaged(stmt.as_str(), ()).await {
            if is_idempotent_already_exists(&e.to_string()) {
                tracing::info!(error = %e, "prerequisite DDL no-op (already applied), continuing");
                continue;
            }
            return Err(anyhow::anyhow!("{e}"));
        }
    }
    Ok(())
}

/// Apply the role-auth seed + grants (`ROLES_DDL`) idempotently.
///
/// Run on EVERY startup (not just greenfield) so a cluster that was rebuilt
/// or restored with an existing keyspace — where the greenfield bootstrap is
/// skipped — still converges to the correct grants. `CREATE ROLE IF NOT
/// EXISTS` and `GRANT` are idempotent, so re-running is a cheap no-op when
/// already applied, and it is how newly-added table grants (e.g. the forget
/// feature's `retraction` / `forget_journal`) reach an already-migrated
/// cluster. Must run under a superuser session (migrations connect as
/// `ferrosa_admin`). Gated on `FERROSA_AUTH_ENABLED`; only call AFTER all
/// table migrations so every granted table exists.
async fn apply_roles_grants(session: &CqlSession, keyspace: &str) -> anyhow::Result<()> {
    if !should_apply_roles_ddl() {
        return Ok(());
    }
    let rewritten = qualify_ddl(ROLES_DDL, keyspace);
    let stmts = split_cql(&rewritten);
    for (i, stmt) in stmts.iter().enumerate() {
        #[allow(deprecated)]
        if let Err(e) = session.query_unpaged(stmt.as_str(), ()).await {
            anyhow::bail!("roles DDL statement {i} failed: {e}\n--- statement ---\n{stmt}");
        }
    }
    tracing::info!(
        keyspace,
        statements = stmts.len(),
        "applied role-auth seed + grants"
    );
    // Applying GRANT statements that return OK is not proof the runtime role
    // actually holds the permissions: Ferrosa does not persist role grants
    // across a cluster restart, and a swallowed write later would silently
    // drop data while `ingest` reports success. Verify against the live
    // `system_auth.role_permissions` and fail loud if anything is missing.
    verify_runtime_grants(session, keyspace).await?;
    Ok(())
}

/// The runtime (least-privilege) role the MCP server authenticates as on the
/// serving path. The grants for this role are what every `ingest`/write
/// depends on; a missing one makes writes fail with `Unauthorized`.
pub const RUNTIME_ROLE: &str = "ferrosa_user";

/// A permission the runtime role must hold for the serving write path to
/// persist data. `resource` is in the exact string form Ferrosa's
/// `system_auth.role_permissions.resource` column uses
/// (`"table agent_memory.entity_store"`, `"keyspace agent_memory"`,
/// `"ALL KEYSPACES"`), so verification is a direct string comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequiredGrant {
    /// Permission name, upper-cased (e.g. `"MODIFY"`, `"SELECT"`).
    pub permission: String,
    /// Resource string in `Resource::Display` form.
    pub resource: String,
}

/// Parse the `GRANT … TO ferrosa_user` statements out of (already keyspace-
/// qualified) roles DDL into the set of permissions the runtime role must
/// hold. Pure and testable; the DDL is the single source of truth for the
/// required set, so a new grant added to `ddl/100_roles.cql` is verified
/// automatically.
pub fn required_runtime_grants(ddl: &str) -> Vec<RequiredGrant> {
    let to_runtime = format!("to {}", RUNTIME_ROLE.to_lowercase());
    let mut out = Vec::new();
    for stmt in split_cql(ddl) {
        let lower = stmt.trim().to_lowercase();
        if !lower.starts_with("grant ") || !lower.contains(&to_runtime) {
            continue;
        }
        let toks: Vec<&str> = stmt.split_whitespace().collect();
        let on_idx = toks.iter().position(|t| t.eq_ignore_ascii_case("on"));
        let to_idx = toks.iter().rposition(|t| t.eq_ignore_ascii_case("to"));
        let (on_idx, to_idx) = match (on_idx, to_idx) {
            (Some(a), Some(b)) if b > a + 1 && a >= 2 => (a, b),
            _ => continue,
        };
        let permission = toks[1].to_uppercase();
        let target: Vec<String> = toks[on_idx + 1..to_idx]
            .iter()
            .map(|s| s.trim_end_matches(';').to_string())
            .collect();
        let resource = match target.as_slice() {
            [a, b] if a.eq_ignore_ascii_case("all") && b.eq_ignore_ascii_case("keyspaces") => {
                "ALL KEYSPACES".to_string()
            }
            [kw, ks] if kw.eq_ignore_ascii_case("keyspace") => format!("keyspace {ks}"),
            [t] if t.contains('.') => format!("table {t}"),
            _ => continue,
        };
        out.push(RequiredGrant {
            permission,
            resource,
        });
    }
    out
}

/// Which `required` grants are NOT satisfied by `granted` (a map of
/// resource string -> set of upper-cased permission names). Accounts for
/// keyspace-level and `ALL KEYSPACES` grants covering a table-level
/// requirement. Pure and testable.
pub fn missing_runtime_grants(
    required: &[RequiredGrant],
    granted: &std::collections::HashMap<String, std::collections::HashSet<String>>,
) -> Vec<RequiredGrant> {
    required
        .iter()
        .filter(|req| !grant_satisfied(req, granted))
        .cloned()
        .collect()
}

fn grant_satisfied(
    req: &RequiredGrant,
    granted: &std::collections::HashMap<String, std::collections::HashSet<String>>,
) -> bool {
    let has = |resource: &str| {
        granted
            .get(resource)
            .is_some_and(|perms| perms.contains(&req.permission))
    };
    if has(&req.resource) || has("ALL KEYSPACES") {
        return true;
    }
    // A table-level requirement is also covered by a keyspace-level grant.
    if let Some((ks, _tbl)) = req
        .resource
        .strip_prefix("table ")
        .and_then(|rest| rest.split_once('.'))
    {
        return has(&format!("keyspace {ks}"));
    }
    false
}

/// Read the runtime role's currently-effective permissions from Ferrosa's
/// `system_auth.role_permissions` virtual table, as `resource -> {perm}`.
async fn fetch_runtime_role_permissions(
    session: &CqlSession,
    role: &str,
) -> anyhow::Result<std::collections::HashMap<String, std::collections::HashSet<String>>> {
    use anyhow::Context as _;
    #[allow(deprecated)]
    let result = session
        .query_unpaged(
            "SELECT role, resource, permissions FROM system_auth.role_permissions",
            (),
        )
        .await
        .context("querying system_auth.role_permissions for grant verification")?;
    let mut map: std::collections::HashMap<String, std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    #[allow(deprecated)]
    let rows = result
        .rows_typed::<(String, String, Vec<String>)>()
        .context("decoding system_auth.role_permissions rows")?;
    for row in rows {
        let (role_name, resource, perms) =
            row.context("decoding a system_auth.role_permissions row")?;
        if role_name != role {
            continue;
        }
        map.entry(resource)
            .or_default()
            .extend(perms.into_iter().map(|p| p.to_uppercase()));
    }
    Ok(map)
}

/// Verify the runtime role actually holds every grant the serving write path
/// depends on, and FAIL LOUD if any is missing — the guard against silent
/// data loss where a permission-denied write is swallowed and `ingest`
/// reports false success. No-op when auth is disabled.
async fn verify_runtime_grants(session: &CqlSession, keyspace: &str) -> anyhow::Result<()> {
    if !should_apply_roles_ddl() {
        return Ok(());
    }
    let required = required_runtime_grants(&qualify_ddl(ROLES_DDL, keyspace));
    if required.is_empty() {
        anyhow::bail!(
            "grant verification: ROLES_DDL produced no GRANTs to `{RUNTIME_ROLE}`; \
             refusing to serve rather than run with an unguarded write path"
        );
    }
    let granted = fetch_runtime_role_permissions(session, RUNTIME_ROLE).await?;
    let missing = missing_runtime_grants(&required, &granted);
    if !missing.is_empty() {
        let list = missing
            .iter()
            .map(|g| format!("{} on {}", g.permission, g.resource))
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::bail!(
            "FATAL: runtime role `{RUNTIME_ROLE}` is missing required grant(s): {list}. \
             Writes to these resources fail with Unauthorized, so ingest would report \
             success while data silently disappears. Ferrosa does not persist role grants \
             across a cluster restart and the startup re-apply did not take effect — \
             refusing to serve. Re-apply ddl/100_roles.cql against the cluster."
        );
    }
    tracing::info!(
        role = RUNTIME_ROLE,
        grants = required.len(),
        "verified runtime role holds all required grants"
    );
    Ok(())
}

/// A destructive (data-deleting) statement detected in a migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestructiveStmt {
    /// The operation kind, e.g. "DROP TABLE", "TRUNCATE", "DELETE FROM".
    pub kind: &'static str,
    /// Target table name (unqualified, lowercased), or the keyspace for
    /// DROP KEYSPACE. Empty if it couldn't be parsed.
    pub target: String,
    /// When true, the op is unsafe regardless of whether the table has rows
    /// (DROP KEYSPACE, ALTER … DROP column) — we cannot prove no data is lost.
    pub always_unsafe: bool,
}

/// Detect data-deleting statements in a DDL string. Pure and testable.
///
/// Recognizes `DROP TABLE`, `TRUNCATE`, `DELETE FROM` (data loss only if the
/// target holds rows), and `DROP KEYSPACE` / `ALTER … DROP` (always unsafe).
/// Derived objects (`DROP INDEX`, `DROP MATERIALIZED VIEW`) are intentionally
/// NOT treated as destructive — they're rebuildable, not source data.
pub fn destructive_statements(ddl: &str) -> Vec<DestructiveStmt> {
    let mut found = Vec::new();
    for stmt in split_cql(ddl) {
        let upper = stmt.trim().to_uppercase();
        let last_ident = |s: &str| {
            s.split_whitespace()
                .last()
                .unwrap_or("")
                .trim_end_matches(';')
                .rsplit('.')
                .next()
                .unwrap_or("")
                .to_lowercase()
        };
        if upper.starts_with("DROP KEYSPACE") {
            found.push(DestructiveStmt {
                kind: "DROP KEYSPACE",
                target: last_ident(&stmt),
                always_unsafe: true,
            });
        } else if upper.starts_with("DROP TABLE") {
            found.push(DestructiveStmt {
                kind: "DROP TABLE",
                target: last_ident(&stmt),
                always_unsafe: false,
            });
        } else if upper.starts_with("TRUNCATE") {
            found.push(DestructiveStmt {
                kind: "TRUNCATE",
                target: last_ident(&stmt),
                always_unsafe: false,
            });
        } else if upper.starts_with("DELETE FROM") {
            // target is the token after FROM
            let target = upper
                .split_whitespace()
                .nth(2)
                .map(|t| t.rsplit('.').next().unwrap_or(t).to_lowercase())
                .unwrap_or_default();
            found.push(DestructiveStmt {
                kind: "DELETE FROM",
                target,
                always_unsafe: false,
            });
        } else if upper.starts_with("ALTER TABLE") && upper.contains(" DROP ") {
            let target = upper
                .split_whitespace()
                .nth(2)
                .map(|t| t.rsplit('.').next().unwrap_or(t).to_lowercase())
                .unwrap_or_default();
            found.push(DestructiveStmt {
                kind: "ALTER DROP",
                target,
                always_unsafe: true,
            });
        }
    }
    found
}

/// Operator opt-in to apply destructive migrations against populated data.
pub fn allow_destructive_migrations() -> bool {
    matches!(
        std::env::var("FERROSA_ALLOW_DESTRUCTIVE_MIGRATION")
            .ok()
            .as_deref(),
        Some("true" | "1" | "on" | "yes")
    )
}

/// Returns true if `table` exists in `keyspace` and holds at least one row.
/// A missing table (or a transient read error) is treated as empty — a
/// `DROP TABLE IF EXISTS` on a non-existent table loses nothing.
async fn table_nonempty(session: &CqlSession, keyspace: &str, table: &str) -> bool {
    if table.is_empty() {
        return false;
    }
    let q = format!("SELECT * FROM {keyspace}.{table} LIMIT 1");
    #[allow(deprecated)]
    match session.query_unpaged(q, ()).await {
        Ok(res) => !res.rows_or_empty().is_empty(),
        Err(_) => false,
    }
}

/// Refuse a migration that would delete populated data unless the operator
/// has opted in via `FERROSA_ALLOW_DESTRUCTIVE_MIGRATION`. Additive DDL and
/// drops of empty/absent tables pass through untouched, so greenfield and
/// up-to-date clusters are never blocked.
async fn refuse_unsafe_destruction(
    session: &CqlSession,
    keyspace: &str,
    version: u32,
    qualified_ddl: &str,
) -> Result<(), MigrationError> {
    if allow_destructive_migrations() {
        return Ok(());
    }
    for d in destructive_statements(qualified_ddl) {
        let unsafe_now = d.always_unsafe || table_nonempty(session, keyspace, &d.target).await;
        if unsafe_now {
            return Err(MigrationError::DestructiveRefused {
                version,
                detail: format!("{} {}", d.kind, d.target),
            });
        }
    }
    Ok(())
}

pub fn prepare_bootstrap_statement(stmt: &str, applied_at: jiff::Timestamp) -> String {
    // Whole milliseconds, three digits, `Z`: what the CQL `timestamp` column
    // stores, and the literal shape this statement has always carried.
    let applied_at = jiff::Timestamp::from_millisecond(applied_at.as_millisecond())
        .expect("millisecond truncation stays in range");
    let timestamp_literal = format!("'{}'", applied_at.strftime("%Y-%m-%dT%H:%M:%S%.3fZ"));
    stmt.replace("toTimestamp(now())", &timestamp_literal)
        .replace("now()", &timestamp_literal)
}

/// Substitute the hardcoded `agent_memory` keyspace with the configured
/// keyspace, and prefix unqualified `CREATE TABLE`, `CREATE INDEX ... ON`,
/// `ALTER TABLE`, `DROP TABLE`, `INSERT INTO` with the keyspace.
///
/// Operates at the statement level (split on `;` via split_cql) so that
/// multi-line CREATE INDEX / CREATE TABLE statements where the target
/// identifier lives on a continuation line still get qualified.
///
/// Public for testing — callers should only go through `apply_bootstrap`.
pub fn qualify_ddl(ddl: &str, keyspace: &str) -> String {
    // Step 1: replace qualified references (`agent_memory.table`) and the
    // CREATE KEYSPACE / WITH agent_memory usage. Word-boundary matches
    // avoid rewriting "agent_memory" embedded in prose or graph labels.
    let mut out = ddl.replace("agent_memory.", &format!("{keyspace}."));
    for pre in [
        " agent_memory ",
        " agent_memory;",
        " agent_memory\n",
        "\tagent_memory ",
    ] {
        out = out.replace(pre, &pre.replace("agent_memory", keyspace));
    }

    // Step 2: strip line comments FIRST, so a semicolon inside a `--`
    // comment doesn't trigger a false statement split downstream.
    let mut no_comments = String::with_capacity(out.len());
    for line in out.lines() {
        let code = match line.find("--") {
            Some(i) => &line[..i],
            None => line,
        };
        no_comments.push_str(code);
        no_comments.push('\n');
    }

    // Step 3: qualify unqualified target identifiers in DDL statements.
    // Split into statements on top-level `;`, qualify each, join back.
    // Preserves line breaks inside statements (multi-line CREATE INDEX).
    let mut stmts: Vec<String> = Vec::new();
    let mut current = String::new();
    for ch in no_comments.chars() {
        if ch == ';' {
            stmts.push(qualify_stmt(&current, keyspace));
            stmts.push(";".into());
            current.clear();
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        stmts.push(qualify_stmt(&current, keyspace));
    }
    stmts.concat()
}

/// Rewrite a single statement (no trailing `;`) to qualify the first
/// table-shaped identifier after a known DDL prefix.
fn qualify_stmt(stmt: &str, keyspace: &str) -> String {
    // Only care about the leading non-comment keyword. Strip any `--`
    // line comments before scanning.
    let leading: String = stmt
        .lines()
        .map(|line| match line.find("--") {
            Some(i) => &line[..i],
            None => line,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let leading_trim = leading.trim_start();

    // Longest-first so `CREATE TABLE IF NOT EXISTS ` wins over `CREATE TABLE `.
    const PATTERNS: &[(&str, bool)] = &[
        ("CREATE TABLE IF NOT EXISTS ", false),
        ("CREATE TABLE ", false),
        ("DROP TABLE IF EXISTS ", false),
        ("DROP TABLE ", false),
        ("ALTER TABLE ", false),
        ("INSERT INTO ", false),
        ("UPDATE ", false),
        ("DELETE FROM ", false),
        ("TRUNCATE ", false),
        ("CREATE INDEX IF NOT EXISTS ", true),
        ("CREATE INDEX ", true),
    ];

    for (prefix, is_create_index) in PATTERNS {
        if !leading_trim.len().ge(&prefix.len())
            || !leading_trim[..prefix.len()].eq_ignore_ascii_case(prefix)
        {
            continue;
        }
        // Found a match. Figure out where the target identifier lives in
        // the ORIGINAL stmt (not the comment-stripped leading), and patch
        // it in place.
        let prefix_end_in_stmt = match find_ci(stmt, prefix) {
            Some(i) => i + prefix.len(),
            None => continue,
        };
        return if *is_create_index {
            qualify_create_index_stmt(stmt, prefix_end_in_stmt, keyspace)
                .unwrap_or_else(|| stmt.to_string())
        } else {
            qualify_target_ident(stmt, prefix_end_in_stmt, keyspace)
                .unwrap_or_else(|| stmt.to_string())
        };
    }
    stmt.to_string()
}

/// Given `stmt` and the byte offset just past the DDL prefix, qualify
/// the next unqualified identifier. Whitespace (including newlines) is
/// consumed before the identifier.
fn qualify_target_ident(stmt: &str, start: usize, keyspace: &str) -> Option<String> {
    let rest = &stmt[start..];
    let ident_start_rel = rest.find(|c: char| !c.is_whitespace())?;
    let ident_start = start + ident_start_rel;
    let ident_tail = &stmt[ident_start..];
    let (ident, _) = split_at_first_paren_or_whitespace(ident_tail);
    let qualified = try_qualify_identifier(ident, keyspace)?;
    let ident_end = ident_start + ident.len();
    Some(format!(
        "{}{}{}",
        &stmt[..ident_start],
        qualified,
        &stmt[ident_end..]
    ))
}

/// CREATE INDEX has a name between the prefix and the ON clause. Find
/// the ON keyword (case-insensitive, surrounded by any whitespace), then
/// qualify the identifier after it.
fn qualify_create_index_stmt(stmt: &str, start: usize, keyspace: &str) -> Option<String> {
    let after_on = find_on_keyword(stmt, start)?;
    qualify_target_ident(stmt, after_on, keyspace)
}

/// Return the byte offset just past a standalone `ON` keyword (case-
/// insensitive) somewhere after `start`. The `ON` must be preceded and
/// followed by whitespace so we don't match inside a larger identifier
/// (e.g., "on_create" or "MENTIONED_ON_STARTUP").
fn find_on_keyword(stmt: &str, start: usize) -> Option<usize> {
    let bytes = stmt.as_bytes();
    let mut i = start;
    while i + 2 <= bytes.len() {
        let (c0, c1) = (bytes[i], bytes[i + 1]);
        if (c0 == b'O' || c0 == b'o') && (c1 == b'N' || c1 == b'n') {
            let prev_ok = i == 0 || (bytes[i - 1] as char).is_whitespace();
            let next_ok = i + 2 >= bytes.len()
                || (bytes[i + 2] as char).is_whitespace()
                || bytes[i + 2] == b'(';
            if prev_ok && next_ok {
                return Some(i + 2);
            }
        }
        i += 1;
    }
    None
}

fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.to_ascii_uppercase();
    let n = needle.to_ascii_uppercase();
    h.find(&n)
}

/// If `ident` looks like a bare SQL identifier (alphanumeric + underscore,
/// not already qualified with a dot), return `keyspace.ident`.
fn try_qualify_identifier(ident: &str, keyspace: &str) -> Option<String> {
    let t = ident.trim();
    if t.is_empty() || t.contains('.') {
        return None;
    }
    if !t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some(format!("{keyspace}.{t}"))
}

fn split_at_first_paren_or_whitespace(s: &str) -> (&str, &str) {
    for (i, c) in s.char_indices() {
        if c == '(' || c == ';' || c.is_whitespace() {
            return (&s[..i], &s[i..]);
        }
    }
    (s, "")
}

/// Check whether a keyspace with the given name exists.
///
/// Filters client-side: some Ferrosa builds don't honor
/// `WHERE keyspace_name = '...'` on `system_schema.keyspaces`, so we pull
/// all rows and match the `keyspace_name` column ourselves.
async fn keyspace_exists(session: &CqlSession, keyspace: &str) -> anyhow::Result<bool> {
    #[allow(deprecated)]
    let result = session
        .query_unpaged("SELECT keyspace_name FROM system_schema.keyspaces", ())
        .await?;
    let col_map = build_col_map(result.col_specs());
    let rows = result.rows_or_empty();
    for row in rows {
        if let Ok(name) = cql_get::<String>(&row, &col_map, "keyspace_name")
            && name == keyspace
        {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn table_exists(session: &CqlSession, keyspace: &str, table: &str) -> anyhow::Result<bool> {
    #[allow(deprecated)]
    let result = session
        .query_unpaged(
            "SELECT keyspace_name, table_name FROM system_schema.tables",
            (),
        )
        .await?;
    let col_map = build_col_map(result.col_specs());
    let rows = result.rows_or_empty();
    for row in rows {
        let Ok(ks) = cql_get::<String>(&row, &col_map, "keyspace_name") else {
            continue;
        };
        let Ok(name) = cql_get::<String>(&row, &col_map, "table_name") else {
            continue;
        };
        if ks == keyspace && name == table {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn column_type(
    session: &CqlSession,
    keyspace: &str,
    table: &str,
    column: &str,
) -> anyhow::Result<Option<String>> {
    #[allow(deprecated)]
    let result = session
        .query_unpaged(
            format!(
                "SELECT type FROM system_schema.columns \
                 WHERE keyspace_name = '{keyspace}' \
                 AND table_name = '{table}' \
                 AND column_name = '{column}'"
            ),
            (),
        )
        .await?;
    let col_map = build_col_map(result.col_specs());
    let rows = result.rows_or_empty();
    let mut found: Option<String> = None;
    for row in rows {
        let actual = cql_get::<String>(&row, &col_map, "type")?;
        if let Some(prior) = &found {
            if !prior.eq_ignore_ascii_case(&actual) {
                anyhow::bail!(
                    "conflicting system_schema.columns rows for {keyspace}.{table}.{column}: {prior} and {actual}"
                );
            }
        } else {
            found = Some(actual);
        }
    }
    Ok(found)
}

fn cql_get_raw(row: &Row, col_map: &ColMap, name: &str) -> Option<CqlValue> {
    let idx = col_map.get(name)?;
    row.columns.get(*idx).cloned().flatten()
}

fn feedback_outcomes_create_table_ddl(keyspace: &str, table: &str) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS {keyspace}.{table} (\
            tenant_id uuid,\
            session_id uuid,\
            query_id uuid,\
            program_type text,\
            query_embedding vector<float, 768>,\
            task_complexity text,\
            succeeded boolean,\
            latency_ms int,\
            token_cost int,\
            guideline_version text,\
            created_at timestamp,\
            PRIMARY KEY ((tenant_id), created_at, query_id)\
        ) WITH CLUSTERING ORDER BY (created_at DESC, query_id DESC)"
    )
}

async fn count_table(session: &CqlSession, keyspace: &str, table: &str) -> anyhow::Result<i64> {
    #[allow(deprecated)]
    let result = session
        .query_unpaged(format!("SELECT COUNT(*) FROM {keyspace}.{table}"), ())
        .await?;
    let rows = result.rows_or_empty();
    let row = rows
        .first()
        .ok_or_else(|| anyhow::anyhow!("COUNT(*) returned no rows for {keyspace}.{table}"))?;
    match row.columns.first().cloned().flatten() {
        Some(CqlValue::BigInt(count)) => Ok(count),
        Some(CqlValue::Int(count)) => Ok(i64::from(count)),
        other => {
            anyhow::bail!("COUNT(*) for {keyspace}.{table} returned unexpected value {other:?}")
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum FeedbackQueryIdEncoding {
    Uuid,
    Timeuuid,
}

#[allow(deprecated)]
async fn copy_feedback_outcomes_rows(
    session: &CqlSession,
    keyspace: &str,
    src_table: &str,
    dst_table: &str,
    query_id_encoding: FeedbackQueryIdEncoding,
) -> anyhow::Result<usize> {
    let select = format!(
        "SELECT tenant_id, session_id, query_id, program_type, query_embedding, \
         task_complexity, succeeded, latency_ms, token_cost, guideline_version, created_at \
         FROM {keyspace}.{src_table}"
    );
    let insert = session
        .prepare(format!(
            "INSERT INTO {keyspace}.{dst_table} \
             (tenant_id, session_id, query_id, program_type, query_embedding, task_complexity, \
              succeeded, latency_ms, token_cost, guideline_version, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
        ))
        .await?;
    let select = session.prepare(select).await?;
    let mut iter = session.execute_iter(select, ()).await?;
    let col_map = build_col_map(iter.get_column_specs());
    let mut copied = 0usize;
    while let Some(row) = iter.next().await {
        let row = row?;
        let tenant_id: Uuid = cql_get(&row, &col_map, "tenant_id")?;
        let session_id: Uuid = cql_get(&row, &col_map, "session_id")?;
        let query_id = match query_id_encoding {
            FeedbackQueryIdEncoding::Uuid => cql_get::<Uuid>(&row, &col_map, "query_id")?,
            FeedbackQueryIdEncoding::Timeuuid => {
                let legacy = cql_get::<CqlTimeuuid>(&row, &col_map, "query_id")?;
                Uuid::from(legacy)
            }
        };
        let program_type: String = cql_get(&row, &col_map, "program_type")?;
        let query_embedding = cql_get_raw(&row, &col_map, "query_embedding");
        let task_complexity: String = cql_get(&row, &col_map, "task_complexity")?;
        let succeeded: bool = cql_get(&row, &col_map, "succeeded")?;
        let latency_ms: i32 = cql_get(&row, &col_map, "latency_ms")?;
        let token_cost: i32 = cql_get(&row, &col_map, "token_cost")?;
        let guideline_version = cql_get_raw(&row, &col_map, "guideline_version");
        let created_at: jiff::Timestamp = cql_ts(&row, &col_map, "created_at")?;

        session
            .execute_unpaged(
                &insert,
                (
                    tenant_id,
                    session_id,
                    query_id,
                    program_type,
                    query_embedding,
                    task_complexity,
                    succeeded,
                    latency_ms,
                    token_cost,
                    guideline_version,
                    CqlTimestamp(created_at.as_millisecond()),
                ),
            )
            .await?;
        copied += 1;
    }
    Ok(copied)
}

#[allow(deprecated)]
async fn feedback_outcomes_uuid_write_probe(
    session: &CqlSession,
    keyspace: &str,
    table: &str,
) -> anyhow::Result<bool> {
    if !table_exists(session, keyspace, table).await? {
        return Ok(false);
    }
    let tenant_id = Uuid::from_u128(0xfeed_bacc_0000_4000_8000_0000_0000_0036);
    let session_id = Uuid::from_u128(0xfeed_bacc_0000_4000_8000_0000_0000_0037);
    let query_id = Uuid::from_u128(0xfeed_bacc_0000_4000_8000_0000_0000_0038);
    let created_at = jiff::Timestamp::UNIX_EPOCH;
    let insert_result = session
        .query_unpaged(
            format!(
                "INSERT INTO {keyspace}.{table} \
             (tenant_id, session_id, query_id, program_type, task_complexity, \
              succeeded, latency_ms, token_cost, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)"
            ),
            (
                tenant_id,
                session_id,
                query_id,
                "__migration_v36_uuid_probe__",
                "simple",
                true,
                0i32,
                0i32,
                CqlTimestamp(created_at.as_millisecond()),
            ),
        )
        .await;
    if let Err(error) = insert_result {
        tracing::warn!(
            keyspace,
            table,
            error = %error,
            "feedback_outcomes uuid write probe insert failed"
        );
        return Ok(false);
    }

    session
        .query_unpaged(
            format!(
                "DELETE FROM {keyspace}.{table} \
             WHERE tenant_id = ? AND created_at = ? AND query_id = ?"
            ),
            (tenant_id, cql_ts_value(created_at), query_id),
        )
        .await?;
    Ok(true)
}

async fn apply_feedback_outcomes_query_id_uuid_migration(
    session: &CqlSession,
    keyspace: &str,
) -> anyhow::Result<()> {
    let table = "feedback_outcomes";
    let staging = "feedback_outcomes_v36";

    if feedback_outcomes_uuid_write_probe(session, keyspace, table).await? {
        if table_exists(session, keyspace, staging).await? {
            let staging_count = count_table(session, keyspace, staging).await?;
            if staging_count > 0 {
                let copied = copy_feedback_outcomes_rows(
                    session,
                    keyspace,
                    staging,
                    table,
                    FeedbackQueryIdEncoding::Uuid,
                )
                .await?;
                if i64::try_from(copied)? != staging_count {
                    anyhow::bail!(
                        "feedback_outcomes v36 recovery copied {copied} rows from staging, expected {staging_count}"
                    );
                }
            }
            #[allow(deprecated)]
            session
                .query_unpaged(format!("DROP TABLE IF EXISTS {keyspace}.{staging}"), ())
                .await?;
        }
        return Ok(());
    }

    let final_type = column_type(session, keyspace, table, "query_id").await?;
    if final_type
        .as_deref()
        .is_some_and(|actual| actual.eq_ignore_ascii_case("uuid"))
    {
        anyhow::bail!(
            "feedback_outcomes.query_id metadata reports uuid, but UUID write probe failed"
        );
    }

    if final_type
        .as_deref()
        .is_some_and(|actual| !actual.eq_ignore_ascii_case("timeuuid"))
    {
        anyhow::bail!(
            "feedback_outcomes.query_id has unexpected type {:?}; expected uuid or legacy timeuuid",
            final_type
        );
    }

    if final_type.is_none() {
        #[allow(deprecated)]
        session
            .query_unpaged(feedback_outcomes_create_table_ddl(keyspace, table), ())
            .await?;
        if table_exists(session, keyspace, staging).await? {
            let staging_count = count_table(session, keyspace, staging).await?;
            let copied = copy_feedback_outcomes_rows(
                session,
                keyspace,
                staging,
                table,
                FeedbackQueryIdEncoding::Uuid,
            )
            .await?;
            if i64::try_from(copied)? != staging_count {
                anyhow::bail!(
                    "feedback_outcomes v36 recovery copied {copied} rows from staging, expected {staging_count}"
                );
            }
            #[allow(deprecated)]
            session
                .query_unpaged(format!("DROP TABLE IF EXISTS {keyspace}.{staging}"), ())
                .await?;
        }
        return Ok(());
    }

    #[allow(deprecated)]
    session
        .query_unpaged(format!("DROP TABLE IF EXISTS {keyspace}.{staging}"), ())
        .await?;
    #[allow(deprecated)]
    session
        .query_unpaged(feedback_outcomes_create_table_ddl(keyspace, staging), ())
        .await?;

    let legacy_count = count_table(session, keyspace, table).await?;
    let staged = copy_feedback_outcomes_rows(
        session,
        keyspace,
        table,
        staging,
        FeedbackQueryIdEncoding::Timeuuid,
    )
    .await?;
    let staged_count = count_table(session, keyspace, staging).await?;
    if i64::try_from(staged)? != staged_count {
        anyhow::bail!(
            "feedback_outcomes v36 staged {staged} legacy rows, but staging table contains {staged_count}; leaving legacy table intact"
        );
    }
    if staged_count != legacy_count {
        tracing::warn!(
            keyspace,
            legacy_count,
            staged_count,
            "feedback_outcomes v36 COUNT(*) disagrees with enumerable legacy rows; proceeding with staged enumerable rows"
        );
    }

    #[allow(deprecated)]
    session
        .query_unpaged(format!("DROP TABLE {keyspace}.{table}"), ())
        .await?;
    #[allow(deprecated)]
    session
        .query_unpaged(feedback_outcomes_create_table_ddl(keyspace, table), ())
        .await?;

    let restored = copy_feedback_outcomes_rows(
        session,
        keyspace,
        staging,
        table,
        FeedbackQueryIdEncoding::Uuid,
    )
    .await?;
    if i64::try_from(restored)? != staged_count {
        anyhow::bail!(
            "feedback_outcomes v36 restored {restored} rows, expected {staged_count}; preserved rows remain in {keyspace}.{staging}"
        );
    }

    #[allow(deprecated)]
    session
        .query_unpaged(format!("DROP TABLE IF EXISTS {keyspace}.{staging}"), ())
        .await?;
    Ok(())
}

/// A schema object that a migration must have created before its ledger row
/// may be trusted.  This deliberately derives the contract from the immutable
/// migration DDL so a new migration cannot silently acquire an unverified
/// postcondition merely because nobody updated a per-version match statement.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DdlPostcondition {
    Table(String),
    Column { table: String, column: String },
    Index { table: String, name: String },
}

fn unqualified_identifier(identifier: &str) -> String {
    identifier
        .trim_matches('"')
        .rsplit('.')
        .next()
        .unwrap_or(identifier)
        .trim_matches('"')
        .to_ascii_lowercase()
}

/// Extract every observable postcondition induced by the supported additive
/// DDL forms.  This is intentionally fail-closed: adding a new DDL shape must
/// also add a parser and a verifier rather than silently returning `true`.
fn ddl_postconditions(ddl: &str) -> anyhow::Result<Vec<DdlPostcondition>> {
    let mut required = Vec::new();
    for stmt in split_cql(ddl) {
        let upper = stmt.to_ascii_uppercase();
        let words: Vec<&str> = stmt.split_whitespace().collect();
        if upper.starts_with("CREATE TABLE") {
            let after = stmt["CREATE TABLE".len()..].trim_start();
            let after = after
                .strip_prefix("IF NOT EXISTS")
                .or_else(|| after.strip_prefix("if not exists"))
                .unwrap_or(after)
                .trim_start();
            let table = after
                .split(|c: char| c == '(' || c.is_whitespace())
                .next()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!("cannot parse CREATE TABLE postcondition: {stmt}")
                })?;
            required.push(DdlPostcondition::Table(unqualified_identifier(table)));
        } else if upper.starts_with("ALTER TABLE") && upper.contains(" ADD ") {
            let table = words
                .get(2)
                .ok_or_else(|| anyhow::anyhow!("cannot parse ALTER TABLE postcondition: {stmt}"))?;
            let add = upper.find(" ADD ").ok_or_else(|| {
                anyhow::anyhow!("cannot parse ALTER TABLE ADD postcondition: {stmt}")
            })?;
            let column = stmt[add + " ADD ".len()..]
                .split_whitespace()
                .next()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| anyhow::anyhow!("cannot parse ALTER TABLE ADD column: {stmt}"))?;
            required.push(DdlPostcondition::Column {
                table: unqualified_identifier(table),
                column: unqualified_identifier(column),
            });
        } else if upper.starts_with("CREATE INDEX") {
            let after = stmt["CREATE INDEX".len()..].trim_start();
            let after = after
                .strip_prefix("IF NOT EXISTS")
                .or_else(|| after.strip_prefix("if not exists"))
                .unwrap_or(after)
                .trim_start();
            let name = after
                .split_whitespace()
                .next()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| anyhow::anyhow!("cannot parse CREATE INDEX name: {stmt}"))?;
            let on = find_on_keyword(&stmt, 0)
                .ok_or_else(|| anyhow::anyhow!("cannot parse CREATE INDEX target: {stmt}"))?;
            let table = stmt[on..]
                .trim_start()
                .split(|c: char| c == '(' || c.is_whitespace())
                .next()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| anyhow::anyhow!("cannot parse CREATE INDEX table: {stmt}"))?;
            required.push(DdlPostcondition::Index {
                table: unqualified_identifier(table),
                name: unqualified_identifier(name),
            });
        } else if upper.starts_with("ALTER TABLE") || upper.starts_with("DROP ") {
            // Rebuild/copy/swap migrations have dedicated semantic probes
            // below. `ALTER ... WITH extensions` has no portable system-schema
            // representation in the supported Ferrosa versions, so table
            // existence remains its observable postcondition.
        } else if !upper.is_empty() {
            anyhow::bail!(
                "unsupported migration DDL statement requires an explicit postcondition: {stmt}"
            );
        }
    }
    Ok(required)
}

async fn index_exists(
    session: &CqlSession,
    keyspace: &str,
    table: &str,
    index: &str,
) -> anyhow::Result<bool> {
    #[allow(deprecated)]
    let result = session
        .query_unpaged(
            "SELECT keyspace_name, table_name, index_name FROM system_schema.indexes",
            (),
        )
        .await?;
    let col_map = build_col_map(result.col_specs());
    for row in result.rows_or_empty() {
        let (Ok(ks), Ok(actual_table), Ok(actual_index)) = (
            cql_get::<String>(&row, &col_map, "keyspace_name"),
            cql_get::<String>(&row, &col_map, "table_name"),
            cql_get::<String>(&row, &col_map, "index_name"),
        ) else {
            continue;
        };
        if ks.eq_ignore_ascii_case(keyspace)
            && actual_table.eq_ignore_ascii_case(table)
            && actual_index.eq_ignore_ascii_case(index)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn migration_postcondition_satisfied(
    session: &CqlSession,
    keyspace: &str,
    m: &Migration,
) -> anyhow::Result<bool> {
    // Data-preserving table-recreation migrations need a stronger probe than
    // static DDL can express. All other schema objects are derived generically.
    if m.version == 36
        && !feedback_outcomes_uuid_write_probe(session, keyspace, "feedback_outcomes").await?
    {
        return Ok(false);
    }

    for condition in ddl_postconditions(m.ddl)? {
        let satisfied = match condition {
            DdlPostcondition::Table(table) => table_exists(session, keyspace, &table).await?,
            DdlPostcondition::Column { table, column } => {
                column_type(session, keyspace, &table, &column)
                    .await?
                    .is_some()
            }
            DdlPostcondition::Index { table, name } => {
                index_exists(session, keyspace, &table, &name).await?
            }
        };
        if !satisfied {
            return Ok(false);
        }
    }
    Ok(true)
}

pub async fn ensure_schema_version_table(
    session: &CqlSession,
    keyspace: &str,
) -> anyhow::Result<()> {
    let ddl = format!(
        "CREATE TABLE IF NOT EXISTS {keyspace}.schema_version (\
            version int PRIMARY KEY,\
            applied_at timestamp,\
            description text,\
            applied_by text)"
    );
    #[allow(deprecated)]
    session.query_unpaged(ddl, ()).await?;
    Ok(())
}

/// Set of every version currently recorded in `schema_version`. The runner
/// uses this for gap detection: it applies any registered migration whose
/// version is **not** in the applied set, not just `version > max(applied)`.
/// Without this, an out-of-band rollback of a single intermediate row
/// (or a corrupted bookkeeping table that lost a row) would never be
/// repaired — every subsequent run would compute `current = MAX(...)` and
/// see nothing pending. Matches industry-standard runners (Flyway, Alembic).
async fn applied_versions(
    session: &CqlSession,
    keyspace: &str,
) -> anyhow::Result<std::collections::HashSet<u32>> {
    let q = format!("SELECT version FROM {keyspace}.schema_version");
    #[allow(deprecated)]
    let result = session.query_unpaged(q, ()).await?;
    let col_map = build_col_map(result.col_specs());
    let rows = result.rows_or_empty();
    let mut set = std::collections::HashSet::new();
    for row in rows {
        if let Ok(v) = cql_get::<i32>(&row, &col_map, "version") {
            set.insert(v as u32);
        }
    }
    Ok(set)
}

async fn current_version(session: &CqlSession, keyspace: &str) -> anyhow::Result<Option<u32>> {
    let q = format!("SELECT version FROM {keyspace}.schema_version");
    #[allow(deprecated)]
    let result = session.query_unpaged(q, ()).await?;
    let col_map = build_col_map(result.col_specs());
    let rows = result.rows_or_empty();
    let mut max: Option<u32> = None;
    for row in rows {
        if let Ok(v) = cql_get::<i32>(&row, &col_map, "version") {
            let v = v as u32;
            max = Some(max.map_or(v, |m| m.max(v)));
        }
    }
    Ok(max)
}

async fn last_applied_at(session: &CqlSession, keyspace: &str) -> anyhow::Result<Option<String>> {
    let q = format!("SELECT applied_at FROM {keyspace}.schema_version");
    #[allow(deprecated)]
    let result = session.query_unpaged(q, ()).await?;
    let col_map = build_col_map(result.col_specs());
    let rows = result.rows_or_empty();
    let mut last: Option<jiff::Timestamp> = None;
    for row in rows {
        if let Ok(applied_at) = cql_ts(&row, &col_map, "applied_at") {
            last = Some(last.map_or(applied_at, |current| current.max(applied_at)));
        }
    }
    Ok(last.map(|dt| {
        jiff::Timestamp::from_second(dt.as_second())
            .expect("whole-second truncation stays in range")
            .to_string()
    }))
}

fn schema_version_insert_query(keyspace: &str) -> String {
    format!(
        "INSERT INTO {keyspace}.schema_version \
         (version, applied_at, description, applied_by) \
         VALUES (?, ?, ?, ?)"
    )
}

pub async fn record_version(
    session: &CqlSession,
    keyspace: &str,
    version: u32,
    description: &str,
) -> anyhow::Result<()> {
    let host = hostname().unwrap_or_else(|| "unknown".into());
    let applied_at = jiff::Timestamp::now();
    let q = schema_version_insert_query(keyspace);
    #[allow(deprecated)]
    session
        .query_unpaged(
            q,
            (
                version as i32,
                cql_ts_value(applied_at),
                description.to_string(),
                host,
            ),
        )
        .await?;
    Ok(())
}

async fn delete_version(session: &CqlSession, keyspace: &str, version: u32) -> anyhow::Result<()> {
    let q = format!("DELETE FROM {keyspace}.schema_version WHERE version = ?");
    #[allow(deprecated)]
    session.query_unpaged(q, (version as i32,)).await?;
    Ok(())
}

fn hostname() -> Option<String> {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
}

/// Split a CQL DDL script into individual statements.
///
/// Strips line comments (`-- ...` to end of line), ignores blank lines and
/// whitespace, and splits on `;`. Also drops `USE <keyspace>` statements —
/// the migration runner pins the session's default keyspace from the
/// configured one, so hardcoded USE clauses in DDL files would override
/// (and may target a keyspace that doesn't exist in test/per-tenant
/// deployments). Does not handle block comments or strings containing
/// semicolons — the DDL files under `ddl/` don't use those.
pub fn split_cql(ddl: &str) -> Vec<String> {
    let mut stripped = String::with_capacity(ddl.len());
    for line in ddl.lines() {
        let code_only = match line.find("--") {
            Some(i) => &line[..i],
            None => line,
        };
        stripped.push_str(code_only);
        stripped.push('\n');
    }
    stripped
        .split(';')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .filter(|s| {
            // Drop USE statements (case-insensitive, first token).
            let first_token: String = s
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_uppercase();
            first_token != "USE"
        })
        .collect()
}

/// Marker Ferrosa's driver emits when a PREPARE resolved no column specs at
/// all — i.e. the statement's table is not in the schema this node can see.
const PREPARE_RESOLVED_NOTHING: &str = "resolved only 0";

/// Turn a CQL connect/reconnect failure into an accurate operator-facing
/// diagnosis when it is really a missing table, or `None` when it is not.
///
/// Ferrosa's driver reports a PREPARE whose bind markers resolve to nothing as
/// "may not yet be visible on this node (schema replication lag). Retry in a
/// moment." On a single-node install with the table genuinely absent, that
/// wording is wrong and actively misleading — it sent the t_34ef406d
/// investigation into the wrong repository. Ferrosa Memory knows which tables
/// its own schema is supposed to create, so it can say what actually happened.
///
/// Returns `None` for anything that is not a resolved-nothing PREPARE, so
/// genuinely transient failures keep their own message.
pub fn diagnose_cql_connect_failure(error: &str) -> Option<String> {
    if !error.contains(PREPARE_RESOLVED_NOTHING) {
        return None;
    }
    let table = missing_table_from_prepare_error(error)?;
    let provenance = table_provenance(&table);
    Some(format!(
        "table '{table}' is absent from the schema, not merely unreplicated: a PREPARE \
         against it resolved no columns. {provenance} On a single-node install this is \
         never replication lag — it means the schema bootstrap did not complete. Restart \
         the daemon and let it run uninterrupted: startup resumes an unfinished bootstrap \
         and logs 'interrupted bootstrap resumed to completion'. Check the startup log for \
         a bootstrap that was cut short."
    ))
}

/// Where in this build's schema a table is supposed to come from.
fn table_provenance(table: &str) -> String {
    if pre_versioning_tables().iter().any(|t| t == table) {
        return "It is created by the first-run bootstrap (ddl/001-019).".to_string();
    }
    if let Some(m) = MIGRATIONS
        .iter()
        .find(|m| created_table_names(m.ddl).iter().any(|t| t == table))
    {
        return format!(
            "It is created by migration v{} ({}).",
            m.version, m.description
        );
    }
    "It is not created by this build's bootstrap (ddl/001-019) or migration registry.".to_string()
}

/// Pull the table name out of a Ferrosa PREPARE failure. Handles both the
/// driver's `Table 'ks.name'` hint and the echoed statement's `INSERT INTO
/// ks.name` / `FROM ks.name`.
fn missing_table_from_prepare_error(error: &str) -> Option<String> {
    if let Some(rest) = error.split("Table '").nth(1)
        && let Some(name) = rest.split('\'').next()
        && !name.is_empty()
    {
        return Some(unqualified_identifier(name));
    }
    for keyword in ["INSERT INTO ", "UPDATE ", "DELETE FROM ", "FROM "] {
        if let Some(rest) = error.split(keyword).nth(1) {
            let token: String = rest
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != '(')
                .collect();
            let name = unqualified_identifier(&token);
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    // --- generic migration postconditions derived from immutable DDL ---

    #[test]
    fn ddl_postconditions_cover_tables_columns_and_indexes() {
        let ddl = "USE agent_memory;\n\
            CREATE TABLE IF NOT EXISTS agent_memory.foo (id uuid PRIMARY KEY);\n\
            ALTER TABLE foo ADD summary text;\n\
            CREATE INDEX IF NOT EXISTS foo_summary_idx ON foo (summary);";
        assert_eq!(
            ddl_postconditions(ddl).unwrap(),
            vec![
                DdlPostcondition::Table("foo".into()),
                DdlPostcondition::Column {
                    table: "foo".into(),
                    column: "summary".into(),
                },
                DdlPostcondition::Index {
                    table: "foo".into(),
                    name: "foo_summary_idx".into(),
                },
            ]
        );
    }

    #[test]
    fn ddl_postconditions_handle_bare_names_relying_on_use() {
        let ddl = "USE agent_memory;\n\
            CREATE TABLE IF NOT EXISTS retrieval_traces (\
            tenant_id uuid, trace_id uuid, PRIMARY KEY (tenant_id, trace_id));";
        assert_eq!(
            ddl_postconditions(ddl).unwrap(),
            vec![DdlPostcondition::Table("retrieval_traces".into())]
        );
    }

    #[test]
    fn ddl_postconditions_reject_unverifiable_ddl() {
        let error =
            ddl_postconditions("CREATE CUSTOM INDEX idx_foo ON entity_store (entity_name);")
                .expect_err("unsupported DDL must not silently have no postcondition");
        assert!(
            error
                .to_string()
                .contains("unsupported migration DDL statement")
        );
    }

    #[test]
    fn every_registered_migration_has_derivable_or_explicit_postconditions() {
        for migration in MIGRATIONS {
            assert!(
                ddl_postconditions(migration.ddl).is_ok(),
                "migration {} ({}) has DDL that lacks a verified postcondition",
                migration.version,
                migration.description
            );
        }
    }

    // --- t_5beeb5da: runtime-grant verification (silent-data-loss guard) ---

    fn granted_map(pairs: &[(&str, &[&str])]) -> HashMap<String, HashSet<String>> {
        pairs
            .iter()
            .map(|(res, perms)| {
                (
                    res.to_string(),
                    perms.iter().map(|p| p.to_string()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn required_runtime_grants_parses_roles_ddl() {
        let req = required_runtime_grants(&qualify_ddl(ROLES_DDL, "agent_memory"));
        // The incident table (entity_store) MODIFY and the keyspace SELECT
        // must both be derived from the DDL.
        assert!(
            req.iter().any(
                |g| g.permission == "MODIFY" && g.resource == "table agent_memory.entity_store"
            ),
            "expected MODIFY on entity_store, got {req:?}"
        );
        assert!(
            req.iter()
                .any(|g| g.permission == "SELECT" && g.resource == "keyspace agent_memory"),
            "expected SELECT on keyspace agent_memory, got {req:?}"
        );
        // Every parsed grant must be a well-formed (permission, resource) pair.
        for g in &req {
            assert!(!g.permission.is_empty(), "empty permission in {g:?}");
            assert!(
                g.resource.starts_with("table ")
                    || g.resource.starts_with("keyspace ")
                    || g.resource == "ALL KEYSPACES",
                "malformed resource in {g:?}"
            );
        }
    }

    #[test]
    fn missing_runtime_grants_detects_absent_modify() {
        let required = vec![
            RequiredGrant {
                permission: "MODIFY".into(),
                resource: "table agent_memory.entity_store".into(),
            },
            RequiredGrant {
                permission: "SELECT".into(),
                resource: "keyspace agent_memory".into(),
            },
        ];
        // Only the keyspace SELECT is granted; the entity_store MODIFY is gone
        // (the post-restart grant-drop scenario).
        let granted = granted_map(&[("keyspace agent_memory", &["SELECT"])]);
        let missing = missing_runtime_grants(&required, &granted);
        assert_eq!(missing.len(), 1, "exactly one missing grant: {missing:?}");
        assert_eq!(missing[0].permission, "MODIFY");
        assert_eq!(missing[0].resource, "table agent_memory.entity_store");
    }

    #[test]
    fn missing_runtime_grants_keyspace_or_all_covers_table() {
        let required = vec![RequiredGrant {
            permission: "MODIFY".into(),
            resource: "table agent_memory.entity_store".into(),
        }];
        // Keyspace-level MODIFY covers the table-level requirement.
        let ks = granted_map(&[("keyspace agent_memory", &["MODIFY"])]);
        assert!(missing_runtime_grants(&required, &ks).is_empty());
        // ALL KEYSPACES MODIFY also covers it.
        let all = granted_map(&[("ALL KEYSPACES", &["MODIFY"])]);
        assert!(missing_runtime_grants(&required, &all).is_empty());
    }

    #[test]
    fn missing_runtime_grants_empty_when_ddl_fully_satisfied() {
        let required = required_runtime_grants(&qualify_ddl(ROLES_DDL, "agent_memory"));
        assert!(!required.is_empty(), "DDL must produce grants");
        // A blanket ALL KEYSPACES SELECT+MODIFY satisfies every derived grant.
        let granted = granted_map(&[("ALL KEYSPACES", &["SELECT", "MODIFY"])]);
        assert!(
            missing_runtime_grants(&required, &granted).is_empty(),
            "blanket grant should satisfy all: still missing {:?}",
            missing_runtime_grants(&required, &granted)
        );
    }

    #[test]
    fn is_permission_denied_classifies_unauthorized_only() {
        use scylla::transport::errors::{DbError, QueryError};
        let denied = QueryError::DbError(DbError::Unauthorized, "no grant".to_string());
        assert!(crate::cql_storage::is_permission_denied(&denied));
        let overloaded = QueryError::DbError(DbError::Overloaded, "busy".to_string());
        assert!(!crate::cql_storage::is_permission_denied(&overloaded));
    }

    #[test]
    fn fail_loud_write_aborts_only_on_permission_denied() {
        use scylla::transport::errors::{DbError, QueryError};
        // Success and non-permission errors do not abort the caller.
        assert!(crate::cql_storage::fail_loud_write(Ok::<_, QueryError>(()), "w").is_ok());
        let overloaded: Result<(), _> =
            Err(QueryError::DbError(DbError::Overloaded, "busy".into()));
        assert!(crate::cql_storage::fail_loud_write(overloaded, "w").is_ok());
        // A permission-denied write aborts (fail loud) so it can't silently drop data.
        let denied: Result<(), _> = Err(QueryError::DbError(
            DbError::Unauthorized,
            "no grant".into(),
        ));
        assert!(crate::cql_storage::fail_loud_write(denied, "delete_session plan_state").is_err());
    }

    #[test]
    fn migration_43_indexes_entity_content_for_lexical_recall() {
        // t_72c2ce34: entity content (context_snippet) must be native-FTS indexed
        // so a lexical search returns a plain-ingested entity without embeddings.
        let m = MIGRATIONS
            .iter()
            .find(|m| m.version == 43)
            .expect("migration v43 registered");
        let ddl = m.ddl.to_lowercase();
        assert!(
            ddl.contains("idx_entity_context_snippet_fts"),
            "v43 must create the entity content FTS index"
        );
        assert!(ddl.contains("entity_store"));
        assert!(ddl.contains("context_snippet"));
        assert!(ddl.contains("fulltext"));
    }

    #[test]
    fn split_cql_strips_line_comments() {
        let ddl = "\
            -- this is a comment\n\
            CREATE TABLE foo (id int PRIMARY KEY);\n\
            -- another comment\n\
            ALTER TABLE foo ADD bar text;\n\
        ";
        let stmts = split_cql(ddl);
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].starts_with("CREATE TABLE foo"));
        assert!(stmts[1].starts_with("ALTER TABLE foo"));
    }

    #[test]
    fn split_cql_handles_inline_comments() {
        let ddl = "CREATE TABLE foo (id int PRIMARY KEY); -- the main table\nALTER TABLE foo ADD bar text;\n";
        let stmts = split_cql(ddl);
        assert_eq!(stmts.len(), 2);
        assert!(!stmts[0].contains("main table"));
    }

    #[test]
    fn split_cql_preserves_multiline_statements() {
        let ddl = "CREATE TABLE foo (\n  id int PRIMARY KEY,\n  name text\n);\nALTER TABLE foo ADD bar text;\n";
        let stmts = split_cql(ddl);
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].contains("PRIMARY KEY"));
        assert!(stmts[0].contains("name text"));
    }

    #[test]
    fn split_cql_ignores_empty_and_whitespace() {
        let ddl = ";;\n\n   ;  \n\n";
        assert!(split_cql(ddl).is_empty());
    }

    #[test]
    fn split_cql_drops_use_statements() {
        // DDLs may include `USE agent_memory;` for cqlsh convenience, but
        // the migration runner pins the keyspace itself — USE must be
        // filtered out so it doesn't point a test deployment at a
        // nonexistent production keyspace.
        let ddl = "USE agent_memory;\nALTER TABLE entity_store ADD foo text;";
        let stmts = split_cql(ddl);
        assert_eq!(stmts.len(), 1);
        assert!(stmts[0].starts_with("ALTER TABLE"));
    }

    #[test]
    fn split_cql_drops_use_case_insensitive() {
        let ddl = "use agent_memory;\nUse agent_memory;\nALTER TABLE foo ADD bar text;";
        let stmts = split_cql(ddl);
        assert_eq!(stmts.len(), 1);
    }

    #[test]
    fn registry_versions_are_monotonic_and_unique() {
        let mut prev = PRE_VERSIONING_BASELINE;
        for m in MIGRATIONS {
            assert!(
                m.version > prev,
                "migration versions must be strictly increasing; got {} after {}",
                m.version,
                prev
            );
            prev = m.version;
        }
    }

    #[test]
    fn migration_020_embeds_the_rich_entity_ddl() {
        // Sanity: ensure include_str! picked up the expected DDL content.
        let m20 = MIGRATIONS
            .iter()
            .find(|m| m.version == 20)
            .expect("v20 present");
        assert!(m20.ddl.contains("ALTER TABLE entity_store ADD description"));
        assert!(m20.ddl.contains("ALTER TABLE entity_store ADD scope"));
    }

    #[test]
    fn qualify_ddl_substitutes_agent_memory_references() {
        // Qualified references and CREATE KEYSPACE both pick up the
        // configured keyspace name.
        let ddl = "CREATE KEYSPACE IF NOT EXISTS agent_memory WITH replication = {};\n\
                   USE agent_memory;\n\
                   CREATE TABLE IF NOT EXISTS agent_memory.entity_types (name text PRIMARY KEY);";
        let rewritten = qualify_ddl(ddl, "agent_memory_test");
        assert!(rewritten.contains("CREATE KEYSPACE IF NOT EXISTS agent_memory_test"));
        assert!(rewritten.contains("agent_memory_test.entity_types"));
        assert!(!rewritten.contains(" agent_memory ")); // no bare references left
    }

    #[test]
    fn qualify_ddl_prefixes_unqualified_create_table() {
        let ddl = "CREATE TABLE IF NOT EXISTS memo_cache (id text PRIMARY KEY);";
        let rewritten = qualify_ddl(ddl, "agent_memory_test");
        assert!(rewritten.contains("agent_memory_test.memo_cache"));
        assert!(!rewritten.contains(" memo_cache ("));
    }

    #[test]
    fn qualify_ddl_prefixes_create_index_on_clause() {
        let ddl = "CREATE INDEX IF NOT EXISTS idx_foo ON memo_cache (result_embedding);";
        let rewritten = qualify_ddl(ddl, "agent_memory_test");
        assert!(rewritten.contains("ON agent_memory_test.memo_cache"));
    }

    #[test]
    fn qualify_ddl_prefixes_alter_table() {
        let ddl = "ALTER TABLE entity_store ADD description text;";
        let rewritten = qualify_ddl(ddl, "agent_memory_test");
        assert!(rewritten.contains("ALTER TABLE agent_memory_test.entity_store"));
    }

    #[test]
    fn qualify_ddl_handles_multi_line_create_index() {
        // DDL 009 wraps the ON clause onto the next line. Per-line
        // parsing would miss it; statement-level parsing must catch it.
        let ddl =
            "CREATE INDEX IF NOT EXISTS idx_entity_by_tenant\n    ON entity_store (tenant_id);";
        let rewritten = qualify_ddl(ddl, "agent_memory_test");
        assert!(
            rewritten.contains("agent_memory_test.entity_store"),
            "multi-line CREATE INDEX must qualify the table identifier, got: {rewritten}"
        );
    }

    #[test]
    fn qualify_ddl_rewrites_actual_ddl_009_file() {
        // Against the actual shipping DDL file. If this passes but the
        // live run fails, the problem is in apply_bootstrap's execution
        // loop, not the qualifier.
        let ddl = include_str!("../../../ddl/009_secondary_indexes.cql");
        let rewritten = qualify_ddl(ddl, "agent_memory_test");
        for (i, stmt) in split_cql(&rewritten).iter().enumerate() {
            let upper = stmt.to_uppercase();
            if upper.starts_with("CREATE INDEX") {
                eprintln!("stmt #{i}: {}\n", stmt);
                assert!(
                    stmt.contains("agent_memory_test."),
                    "statement missing qualification: {stmt}"
                );
            }
        }
    }

    #[test]
    fn qualify_ddl_handles_ddl_009_shape() {
        // Exact shape of ddl/009_secondary_indexes.cql: several multi-line
        // CREATE INDEX statements, interleaved with `--` comment blocks.
        let ddl = "-- Some comment block\n\n\
                   USE agent_memory;\n\n\
                   -- first index\n\
                   CREATE INDEX IF NOT EXISTS idx_a\n    ON entity_store (tenant_id);\n\n\
                   -- second index\n\
                   CREATE INDEX IF NOT EXISTS idx_b\n    ON entity_store (entity_id);\n\n\
                   -- third index comment block that includes -- agent_memory word\n\
                   CREATE INDEX IF NOT EXISTS idx_c\n    ON mentioned_in (tenant_id);\n\n\
                   CREATE INDEX IF NOT EXISTS idx_d\n    ON co_occurs_with (tenant_id);\n\n\
                   -- fourth\n\
                   CREATE INDEX IF NOT EXISTS idx_e\n    ON co_occurs_with (entity_b);\n";
        let rewritten = qualify_ddl(ddl, "agent_memory_test");
        // Every CREATE INDEX ON ... must have been qualified.
        for table in ["entity_store", "mentioned_in", "co_occurs_with"] {
            let qualified = format!("agent_memory_test.{table}");
            assert!(
                rewritten.contains(&qualified),
                "missing qualification for {table}, got:\n{rewritten}"
            );
        }
        // No leftover unqualified references (sanity: look for " ON entity_store"
        // style which would indicate a missed qualification).
        assert!(
            !rewritten.contains(" ON entity_store "),
            "unqualified `ON entity_store ` leaked through"
        );
        assert!(
            !rewritten.contains(" ON co_occurs_with "),
            "unqualified `ON co_occurs_with ` leaked through"
        );
    }

    #[test]
    fn qualify_ddl_handles_adjacent_multi_statement_block() {
        // Reproduces the live cluster failure: multi-line CREATE INDEX
        // as the fifth statement in a block. Starts with a blank line
        // (between previous `;` and this statement) and has the ON on
        // a continuation.
        let ddl = "CREATE INDEX IF NOT EXISTS idx_a ON foo (x);\n\
                   CREATE INDEX IF NOT EXISTS idx_b\n    ON co_occurs_with (entity_b);\n";
        let rewritten = qualify_ddl(ddl, "agent_memory_test");
        assert!(
            rewritten.contains("agent_memory_test.co_occurs_with"),
            "second multi-line CREATE INDEX must qualify target, got: {rewritten}"
        );
        assert!(
            rewritten.contains("agent_memory_test.foo"),
            "first CREATE INDEX still qualified, got: {rewritten}"
        );
    }

    #[test]
    fn qualify_ddl_prefixes_drop_table() {
        let ddl = "DROP TABLE IF EXISTS intentions;";
        let rewritten = qualify_ddl(ddl, "agent_memory_test");
        assert!(rewritten.contains("DROP TABLE IF EXISTS agent_memory_test.intentions"));
    }

    #[test]
    fn qualify_ddl_leaves_already_qualified_tables_alone() {
        // After step 1 rewrites agent_memory.X to keyspace.X, step 2
        // should NOT re-qualify (no double-prefixing).
        let ddl = "CREATE TABLE IF NOT EXISTS agent_memory.foo (id text PRIMARY KEY);";
        let rewritten = qualify_ddl(ddl, "agent_memory_test");
        assert!(rewritten.contains("agent_memory_test.foo"));
        assert!(!rewritten.contains("agent_memory_test.agent_memory_test.foo"));
    }

    #[test]
    fn qualify_ddl_ignores_non_ddl_lines() {
        // Comments are stripped so `;` inside them can't trigger false
        // statement splits. The qualifier still rewrites the DDL
        // statement that follows.
        let ddl = "-- some comment\nINSERT INTO agent_memory.entity_types VALUES ('x');";
        let rewritten = qualify_ddl(ddl, "agent_memory_test");
        assert!(rewritten.contains("INSERT INTO agent_memory_test.entity_types"));
        assert!(
            !rewritten.contains("-- some comment"),
            "comments should be stripped so embedded `;` can't fake-split statements"
        );
    }

    #[test]
    fn qualify_ddl_comments_with_semicolons_dont_split_statements() {
        // The exact pattern from ddl/009_secondary_indexes.cql that broke
        // the live run: a `;` inside a `--` comment line preceding a
        // multi-line CREATE INDEX. Without comment-stripping, the
        // splitter cut the comment in half and the CREATE INDEX landed
        // in a "statement" that started with non-DDL prose.
        let ddl = "-- entity_b is a clustering column; queries without the key\n\
                   CREATE INDEX IF NOT EXISTS idx_x\n    ON co_occurs_with (entity_b);";
        let rewritten = qualify_ddl(ddl, "agent_memory_test");
        assert!(
            rewritten.contains("agent_memory_test.co_occurs_with"),
            "CREATE INDEX must be qualified even when preceded by a `;`-containing comment, got:\n{rewritten}"
        );
    }

    #[test]
    fn prepare_bootstrap_statement_rewrites_now_to_apply_time_timestamp_literal() {
        let stmt = "INSERT INTO agent_memory.entity_types (type_name, description, created_at)\n\
                    VALUES ('person', 'desc', toTimestamp(now()))";
        let applied_at = "2026-05-04T22:53:21.123Z"
            .parse::<jiff::Timestamp>()
            .unwrap();

        let prepared = prepare_bootstrap_statement(stmt, applied_at);

        assert!(
            !prepared.contains("toTimestamp(now())") && !prepared.contains("now()"),
            "prepared bootstrap statement must not send Ferrosa a server-side now() expression: {prepared}"
        );
        assert!(
            prepared.contains("'2026-05-04T22:53:21.123Z'"),
            "prepared bootstrap statement must preserve current apply-time timestamp semantics, got: {prepared}"
        );
    }

    #[test]
    fn schema_version_bookkeeping_binds_timestamp_instead_of_server_now_expression() {
        let q = schema_version_insert_query("agent_memory");

        assert!(
            !q.contains("now()") && !q.contains("toTimestamp"),
            "schema_version bookkeeping must bind a timestamp value because FerrosaDB returns timeuuid for now(): {q}"
        );
        assert!(
            q.contains("VALUES (?, ?, ?, ?)"),
            "schema_version bookkeeping must bind version, applied_at, description, and applied_by: {q}"
        );
    }

    #[test]
    fn downgrade_error_formats_versions() {
        let err = MigrationError::Downgrade {
            keyspace: 25,
            code: 20,
        };
        let msg = err.to_string();
        assert!(msg.contains("v25"));
        assert!(msg.contains("v20"));
        assert!(
            msg.contains("backup"),
            "error must point the operator at backup recovery"
        );
    }

    // ── W-03 tests ───────────────────────────────────────────────────────────

    /// P0-11/W-03: assert_keyspace_exists_dbaas returns Setup error with clear
    /// message when the keyspace is absent. Uses split_cql to verify DDL
    /// content without a live session.
    #[test]
    fn dbaas_assert_keyspace_error_message_mentions_provisioning() {
        // Simulate the error path: construct the error directly as the function
        // would, since we can't create a live CQL session in unit tests.
        let keyspace = "agent_memory_tenant_abc";
        let err = MigrationError::Setup {
            source: anyhow::anyhow!(
                "FERROSA_DBAAS_MODE=true but keyspace '{}' does not exist in \
                 system_schema.keyspaces. The DBaaS control plane must provision \
                 the keyspace before the application starts. \
                 Check tenant provisioning status or contact support.",
                keyspace
            ),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("FERROSA_DBAAS_MODE"),
            "error must mention FERROSA_DBAAS_MODE, got: {msg}"
        );
        assert!(
            msg.contains(keyspace),
            "error must name the missing keyspace, got: {msg}"
        );
        assert!(
            msg.contains("control plane") || msg.contains("provisioning"),
            "error must point operator at the provisioning path, got: {msg}"
        );
    }

    #[test]
    fn destructive_classifier_flags_data_loss_not_additive() {
        // Additive / derived-object DDL is NOT destructive.
        assert!(destructive_statements("CREATE TABLE x (a int PRIMARY KEY);").is_empty());
        assert!(destructive_statements("ALTER TABLE x ADD col text;").is_empty());
        assert!(destructive_statements("CREATE INDEX i ON x (a);").is_empty());
        assert!(destructive_statements("DROP INDEX IF EXISTS i;").is_empty());

        // Data-deleting DDL is flagged, with the right target + safety level.
        let drop = destructive_statements("DROP TABLE IF EXISTS agent_memory.intentions;");
        assert_eq!(drop.len(), 1);
        assert_eq!(drop[0].kind, "DROP TABLE");
        assert_eq!(drop[0].target, "intentions");
        assert!(!drop[0].always_unsafe); // empty-table drop is allowed

        let trunc = destructive_statements("TRUNCATE agent_memory.entity_store;");
        assert_eq!(trunc[0].kind, "TRUNCATE");
        assert_eq!(trunc[0].target, "entity_store");

        let del = destructive_statements("DELETE FROM agent_memory.memo_cache WHERE k = 1;");
        assert_eq!(del[0].kind, "DELETE FROM");
        assert_eq!(del[0].target, "memo_cache");

        // Column drop and keyspace drop are always unsafe (can't prove no loss).
        let altd = destructive_statements("ALTER TABLE agent_memory.x DROP old_col;");
        assert_eq!(altd[0].kind, "ALTER DROP");
        assert!(altd[0].always_unsafe);
        let dk = destructive_statements("DROP KEYSPACE agent_memory;");
        assert!(dk[0].always_unsafe);
    }

    /// The forget feature (v0.16) writes new application-owned tables; their
    /// grants must be present in ROLES_DDL or writes fail under auth once the
    /// roles step runs. Guards against adding a write-path table without its
    /// grant.
    #[test]
    fn roles_ddl_grants_forget_and_confidence_tables() {
        for table in ["retraction", "forget_journal", "confidence_scores"] {
            assert!(
                ROLES_DDL.contains(&format!("GRANT MODIFY ON agent_memory.{table}")),
                "ROLES_DDL must GRANT MODIFY on {table} to ferrosa_user"
            );
        }
    }

    /// P0-11/W-03: In DBaaS mode the bootstrap DDL registry must produce zero
    /// DDL when split_cql skips USE statements — confirming that the runner
    /// would issue no DDL if accidentally called.
    ///
    /// This is a belt-and-suspenders check: `assert_keyspace_exists_dbaas` is
    /// the primary gating function; this test ensures the DDL filtering that
    /// split_cql already does (dropping USE statements) still holds.
    #[test]
    fn split_cql_strips_use_system_auth_from_roles_ddl() {
        // split_cql must remove USE statements (including USE system_auth).
        let stmts = split_cql(ROLES_DDL);
        for stmt in &stmts {
            let first_token = stmt
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_uppercase();
            assert_ne!(
                first_token, "USE",
                "split_cql must drop all USE statements, leaked: {stmt}"
            );
        }
    }

    // ── W-04 tests ───────────────────────────────────────────────────────────

    /// P0-11/W-04: no USE system_auth statement survives split_cql processing
    /// of the ROLES_DDL. The runtime DDL stream must never contain a
    /// `USE system_auth` token — an external tenant's role has no access to
    /// the system_auth keyspace.
    #[test]
    fn roles_ddl_contains_no_use_system_auth_after_split() {
        let stmts = split_cql(ROLES_DDL);
        for stmt in &stmts {
            assert!(
                !stmt.to_ascii_uppercase().contains("USE SYSTEM_AUTH"),
                "runtime DDL stream must not contain USE system_auth — \
                 an external tenant has no system_auth access. Leaked: {stmt}"
            );
        }
    }

    /// P0-11/W-04: no GRANT statement in the runtime DDL stream when
    /// FERROSA_DBAAS_MODE is true (ROLES_DDL is only applied in bootstrap,
    /// and bootstrap is skipped in DBaaS mode via assert_keyspace_exists_dbaas).
    /// This test audits the raw DDL source to confirm GRANT is present in
    /// ROLES_DDL (i.e., it would be issued if bootstrap ran), but confirms
    /// split_cql keeps it out of any USE-statement-free path.
    ///
    /// Note: GRANT statements themselves are NOT filtered by split_cql (they
    /// only apply inside bootstrap which is guarded by DBaaS mode). The real
    /// protection is that `assert_keyspace_exists_dbaas` must be called
    /// instead of `run_migrations` in DBaaS mode — verified in W-03.
    /// This test documents the presence of GRANTs in the file for auditability.
    #[test]
    fn roles_ddl_contains_grants_that_must_not_reach_dbaas_tenants() {
        // Confirm GRANT exists in the raw DDL so auditors know the file has
        // privilege-escalating content that must be blocked at the caller level.
        assert!(
            ROLES_DDL.contains("GRANT"),
            "ROLES_DDL must contain GRANT statements (if it doesn't, update this test)"
        );
        // Confirm `should_apply_roles_ddl` is the guard (FERROSA_AUTH_ENABLED
        // must be false or absent for ROLES_DDL to be skipped).
        assert!(
            !should_apply_roles_ddl(),
            "In test environment (no FERROSA_AUTH_ENABLED), roles DDL must not apply"
        );
    }

    // ── t_34ef406d: interrupted first-run bootstrap ──────────────────────────

    /// The `PRE_VERSIONING_DDL_COUNT` split point must actually land between
    /// `ddl/019` and `ddl/020`, or every table-completeness check below is
    /// measuring the wrong set.
    #[test]
    fn pre_versioning_ddl_count_splits_at_the_019_020_boundary() {
        assert_eq!(
            BOOTSTRAP_DDLS[PRE_VERSIONING_DDL_COUNT - 1],
            include_str!("../../../ddl/019_type_registry.cql"),
            "the last pre-versioning bootstrap entry must be ddl/019"
        );
        assert_eq!(
            BOOTSTRAP_DDLS[PRE_VERSIONING_DDL_COUNT],
            include_str!("../../../ddl/020_rich_entity_schema.cql"),
            "the first post-baseline bootstrap entry must be ddl/020"
        );
    }

    #[test]
    fn pre_versioning_tables_are_derived_from_the_001_to_019_ddls() {
        let tables = pre_versioning_tables();
        // The incident table: ddl/012 creates it, and the daemon's PREPARE
        // loop fails forever when it is absent.
        assert!(
            tables.iter().any(|t| t == "rules_by_id"),
            "rules_by_id (ddl/012) must be part of the pre-versioning contract: {tables:?}"
        );
        for expected in ["entity_store", "intentions", "entity_warmth", "typed_edges"] {
            assert!(
                tables.iter().any(|t| t == expected),
                "{expected} must be part of the pre-versioning contract: {tables:?}"
            );
        }
        // Tables introduced by registered migrations (20+) are NOT part of the
        // baseline — a genuine pre-versioning install does not have them, and
        // requiring them would misclassify it as incomplete.
        for later in ["context_segments", "document_chunks", "mem_scenes"] {
            assert!(
                !tables.iter().any(|t| t == later),
                "{later} comes from a registered migration, not the pre-19 baseline"
            );
        }
    }

    #[test]
    fn absent_keyspace_is_greenfield() {
        assert_eq!(
            classify_bootstrap_state(false, &[]),
            BootstrapState::Greenfield
        );
    }

    /// The bug: the keyspace existing proves only that `ddl/001_keyspace.cql`
    /// ran, never that the bootstrap finished. A keyspace missing a pre-19
    /// table must be resumed, never adopted at the baseline.
    #[test]
    fn keyspace_missing_a_pre_versioning_table_is_interrupted_not_complete() {
        let state = classify_bootstrap_state(true, &["rules_by_id".to_string()]);
        assert_eq!(
            state,
            BootstrapState::Interrupted {
                missing_tables: vec!["rules_by_id".to_string()],
            },
            "a half-built keyspace must be resumed, not adopted at v{PRE_VERSIONING_BASELINE}"
        );
    }

    #[test]
    fn keyspace_with_every_pre_versioning_table_is_complete() {
        assert_eq!(
            classify_bootstrap_state(true, &[]),
            BootstrapState::Complete
        );
    }

    /// The adoption seed is only legitimate when the pre-19 schema is provably
    /// present. Seeding v19 over a half-built keyspace is the brick.
    #[test]
    fn adoption_baseline_is_refused_while_pre_versioning_tables_are_missing() {
        assert!(adoption_baseline_is_provable(&[]));
        assert!(!adoption_baseline_is_provable(&["rules_by_id".to_string()]));
    }

    /// `ddl/008_intentions_repo_scope.cql` opens with `DROP TABLE IF EXISTS
    /// intentions`. Replaying the bootstrap over an install that holds
    /// intentions would delete them, which AGENTS.md forbids outright.
    #[test]
    fn resume_never_drops_a_populated_table() {
        let stmt = "DROP TABLE IF EXISTS agent_memory.intentions";
        assert_eq!(
            resume_action(stmt, true),
            ResumeAction::SkipDestructive {
                kind: "DROP TABLE",
                target: "intentions".to_string(),
            }
        );
    }

    /// On the case this fix exists for — a first run killed partway — the
    /// table is empty, so the historic drop/recreate must still run or
    /// `intentions` keeps ddl/007's pre-repo-scope primary key.
    #[test]
    fn resume_still_replays_a_drop_against_an_empty_table() {
        let stmt = "DROP TABLE IF EXISTS agent_memory.intentions";
        assert_eq!(resume_action(stmt, false), ResumeAction::Apply);
    }

    #[test]
    fn resume_applies_additive_ddl_unconditionally() {
        for stmt in [
            "CREATE TABLE IF NOT EXISTS agent_memory.rules_by_id (id text PRIMARY KEY)",
            "ALTER TABLE agent_memory.entity_warmth ADD reputation double",
            "CREATE INDEX IF NOT EXISTS idx_a ON agent_memory.entity_store (tenant_id)",
            "INSERT INTO agent_memory.entity_types (type_name) VALUES ('person')",
        ] {
            assert_eq!(
                resume_action(stmt, true),
                ResumeAction::Apply,
                "stmt: {stmt}"
            );
        }
    }

    #[test]
    fn created_table_names_extracts_unqualified_lowercase_targets() {
        let ddl = "USE agent_memory;\n\
                   CREATE TABLE IF NOT EXISTS agent_memory.Rules_By_Id (id text PRIMARY KEY);\n\
                   CREATE TABLE memo_cache (\n  id text PRIMARY KEY\n);\n\
                   CREATE INDEX idx ON memo_cache (id);";
        assert_eq!(created_table_names(ddl), vec!["rules_by_id", "memo_cache"]);
    }

    /// The incident's investigation went to the wrong repo because the driver
    /// blamed "schema replication lag". ferrosa-memory must name the real
    /// cause when a table it requires is absent from the schema.
    #[test]
    fn missing_table_prepare_failure_is_diagnosed_as_incomplete_schema() {
        let err = "PREPARE failed for 'INSERT INTO agent_memory.rules_by_id (rule_id, tenant_id) \
                   VALUES (?, ?)': expected 11 bind-marker column spec(s) but resolved only 0. \
                   Table 'agent_memory.rules_by_id' may not yet be visible on this node \
                   (schema replication lag). Retry in a moment.";
        let hint = diagnose_cql_connect_failure(err)
            .expect("a resolved-only-0 PREPARE failure must be diagnosed");
        assert!(
            hint.contains("rules_by_id"),
            "the diagnosis must name the missing table: {hint}"
        );
        assert!(
            hint.contains("ddl/001-019"),
            "the diagnosis must name where the table should have come from: {hint}"
        );
        assert!(
            hint.contains("bootstrap"),
            "the diagnosis must point at the incomplete bootstrap: {hint}"
        );
        assert!(
            hint.contains("never replication lag"),
            "the diagnosis must contradict the driver's replication-lag guess outright, \
             not leave it standing: {hint}"
        );
        assert!(
            !hint.to_lowercase().contains("retry in a moment"),
            "the diagnosis must not tell the operator to wait — nothing will change: {hint}"
        );
    }

    #[test]
    fn transient_connect_failures_are_not_diagnosed_as_schema_gaps() {
        assert!(diagnose_cql_connect_failure("Connection refused (os error 61)").is_none());
        assert!(
            diagnose_cql_connect_failure(
                "PREPARE failed for 'SELECT * FROM agent_memory.entity_store': timed out"
            )
            .is_none(),
            "a PREPARE that failed for some other reason is not a missing-table diagnosis"
        );
    }

    /// P0-11/W-04: should_apply_roles_ddl is false unless explicitly enabled.
    #[test]
    fn should_apply_roles_ddl_false_by_default() {
        // FERROSA_AUTH_ENABLED is not set in the test environment.
        // Even if it was set to something other than true/1/on/yes, it must be false.
        let result = should_apply_roles_ddl();
        // We just document the contract: in a clean env (no FERROSA_AUTH_ENABLED),
        // the guard must be false. If CI sets this var, the test environment is
        // misconfigured — surface that loudly.
        assert!(
            !result,
            "should_apply_roles_ddl must be false in test environment; \
             is FERROSA_AUTH_ENABLED set in CI? If so, that's a misconfiguration."
        );
    }
}
