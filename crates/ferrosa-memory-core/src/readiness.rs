//! Probe a published CQL session without creating another connection owner.
//! Correctness: probe results name observed checks, retain typed failures, and
//! finish inside one budget; an unobserved check stays unknown.
//! Last revised: 2026-11-02
//! Last changed: Verify metadata and required serving point reads in one budget.

use crate::config::FerrosaCqlConfig;
use scylla::{Session, transport::errors::QueryError};
use serde::Serialize;
use std::time::Duration;

/// The required boundary currently being observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStage {
    RuntimeSession,
    SchemaMigrations,
    DatabaseTransport,
    Metadata,
    ApplicationRead,
    RegistryRead,
    Ready,
}

/// Unknown is distinct from a completed check that failed.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ProbeChecks {
    pub runtime_session: Option<bool>,
    pub database_transport: Option<bool>,
    pub metadata: Option<bool>,
    pub application_read: Option<bool>,
    pub registry_read: Option<bool>,
}

/// Sanitized public observations. Errors contain classifications, never query
/// text, credentials, server messages, or tenant data.
#[derive(Debug, Clone, Serialize)]
pub struct ReadinessReport {
    pub ready: bool,
    pub generation: u64,
    pub phase: ProbeStage,
    pub phase_elapsed_ms: u64,
    pub checks: ProbeChecks,
    pub schema_migrations_complete: bool,
    pub schema_migrations_in_flight: bool,
    pub failure_class: Option<&'static str>,
    pub retry_after_ms: Option<u64>,
    pub tenant_registry: Option<RegistryCoverage>,
}

/// Latest replica-local poll. Page completion and worker capacity are separate.
/// Pending counts describe this poll only; unvisited pages remain uncounted.
#[derive(Debug, Clone, Serialize)]
pub struct RegistryCoverage {
    pub observed_at: chrono::DateTime<chrono::Utc>,
    pub registry: crate::tenant_registry::RegistryObservation,
    pub workers: WorkerCoverage,
}

/// Actual owned task handles, with claims that have no handle kept separate.
/// Disabled consolidation leaves pending coverage unknown rather than zero.
#[derive(Debug, Clone, Serialize)]
pub struct WorkerCoverage {
    pub enabled: bool,
    pub running_owned_tasks: usize,
    pub claimed_without_task: usize,
    pub eligible_in_poll: usize,
    pub pending_eligible_in_poll: Option<usize>,
    pub max_new_workers_per_poll: usize,
}

/// A typed failure retained internally; public readiness uses only its class.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ProbeError {
    #[error("{0}")]
    Query(#[from] QueryError),
    #[error("CQL readiness probe exceeded its configured budget")]
    Timeout,
}

/// One bounded probe's completed observations, never inferred from an open port.
#[derive(Debug, Clone)]
pub struct ProbeOutcome {
    pub stage: ProbeStage,
    pub checks: ProbeChecks,
    pub error: Option<ProbeError>,
}

impl ProbeOutcome {
    /// Every required serving boundary must have been observed successfully.
    pub fn is_ready(&self) -> bool {
        self.stage == ProbeStage::Ready && self.error.is_none()
    }
}

/// Reuse the serving session. Empty results are valid: the nil keys prove access
/// without scanning tenants or materializing any application payload.
pub async fn probe_cql_readiness(
    session: &Session,
    config: &FerrosaCqlConfig,
    budget: Duration,
) -> ProbeOutcome {
    let mut outcome = ProbeOutcome {
        stage: ProbeStage::DatabaseTransport,
        checks: ProbeChecks {
            runtime_session: Some(true),
            ..ProbeChecks::default()
        },
        error: None,
    };
    let deadline = tokio::time::Instant::now() + budget;
    let result = tokio::time::timeout_at(deadline, async {
        session.query_unpaged("SELECT peer FROM system.local", ()).await?;
        outcome.checks.database_transport = Some(true);
        outcome.stage = ProbeStage::Metadata;
        session.refresh_metadata().await?;
        outcome.checks.metadata = Some(true);
        outcome.stage = ProbeStage::ApplicationRead;
        let nil = uuid::Uuid::nil();
        session.query_unpaged(format!(
            "SELECT entity_id FROM {}.entity_store WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
            config.keyspace,
        ), (nil, nil, nil)).await?;
        outcome.checks.application_read = Some(true);
        outcome.stage = ProbeStage::RegistryRead;
        session.query_unpaged(format!(
            "SELECT tenant_id FROM {}.tenant_registry WHERE tenant_id = ?", config.keyspace,
        ), (nil,)).await?;
        outcome.checks.registry_read = Some(true);
        Ok::<(), QueryError>(())
    }).await;
    match result {
        Ok(Ok(())) => outcome.stage = ProbeStage::Ready,
        failed => {
            let check = match outcome.stage {
                ProbeStage::DatabaseTransport => &mut outcome.checks.database_transport,
                ProbeStage::Metadata => &mut outcome.checks.metadata,
                ProbeStage::ApplicationRead => &mut outcome.checks.application_read,
                ProbeStage::RegistryRead => &mut outcome.checks.registry_read,
                ProbeStage::Ready => {
                    unreachable!("ready is published only after the probe finishes")
                }
                ProbeStage::RuntimeSession | ProbeStage::SchemaMigrations => {
                    unreachable!("probe owns an established session")
                }
            };
            *check = Some(false);
            outcome.error = Some(match failed {
                Ok(Err(error)) => ProbeError::Query(error),
                Err(_) => ProbeError::Timeout,
                Ok(Ok(())) => unreachable!("success handled above"),
            });
        }
    }
    outcome
}
