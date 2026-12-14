//! The memory server's tenant registry.
//!
//! Last revised: 2026-10-15
//! Last changed: Introduced (enterprise memory tenants, phase M1).
//!
//! Before this module a tenant was implicit: "the auth principals ARE the
//! tenant list", and a consolidation worker started only for a tenant some
//! `[[principal]]` in the auth file named. Onboarding a tenant meant editing the
//! auth file on EVERY replica and sending each a SIGHUP; a replica that missed
//! the edit served the tenant without consolidating it, and removing a tenant
//! was impossible without a restart.
//!
//! The registry is a table in the memory keyspace (`ddl/073_tenant_registry.cql`),
//! so a tenant comes into existence by registration and every replica sees it.
//! Each replica polls the registry ([`RegistrySync`]) and starts a worker for
//! every active tenant; two replicas starting a worker for the same tenant is
//! safe, because the workers coordinate through the consolidation lease queue
//! (`ddl/049_consolidation_lease_queue.cql`, ADR-007).
//!
//! ## Adoption of the auth file
//!
//! Every tenant an auth-file principal names is registered as
//! [`TenantKind::Legacy`] / [`TenantStatus::Active`] with `INSERT … IF NOT
//! EXISTS`, so adoption never overwrites a registration made by the control
//! plane (a later `kind`, or an `archived` status). Adoption runs on every
//! replica, on every start and after every auth-file reload, and is idempotent;
//! the `tenant_registry_adoption` marker row records that it ran. Nothing is
//! moved or re-keyed: a tenant's data is found by `tenant_id` exactly as before.
//!
//! Auth-file tenants keep a worker even when the registry cannot be read, which
//! is today's behaviour; that fallback is logged on its edges (one ERROR when the
//! registry becomes unreadable, one INFO when it recovers), never silently.

use anyhow::Context;
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use uuid::Uuid;

use crate::cql_storage::{CqlSession, build_col_map, cql_get, cql_ts, cql_ts_value};
use crate::embedding::{FailureEdges, OutcomeEdge};
use crate::storage::Storage;
use scylla::frame::value::CqlTimestamp;

/// Who registered an auth-file tenant during adoption.
pub const ADOPTED_BY_AUTH_FILE: &str = "auth-file-adoption:v1";

/// The adoption marker row's key. A future adoption with different rules gets a
/// new key, so the two are distinguishable in the table.
pub const AUTH_FILE_ADOPTION: &str = "auth-file-v1";

/// How often a replica re-reads the registry.
pub const REGISTRY_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

/// Reconciliation policy defaults, not measured healthy-deployment baselines.
pub const REGISTRY_PAGE_SIZE: usize = 32;
pub const MAX_REGISTRY_PAGE_SIZE: usize = 1024;

/// Opaque backend cursor; cloned cheaply without copying its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryCursor(pub Arc<[u8]>);

/// A single page; the backend must never return more than the requested size.
#[derive(Debug)]
pub struct RegistryPage {
    pub rows: Vec<TenantRegistration>,
    pub next: Option<RegistryCursor>,
}

/// Why a registry value could not be read or written.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RegistryError {
    #[error("unknown tenant kind {0:?} in tenant_registry")]
    UnknownKind(String),
    #[error("unknown tenant status {0:?} in tenant_registry")]
    UnknownStatus(String),
}

/// What kind of tenant a registration is.
///
/// The control plane owns the kind (`personal | org | group | security_domain`).
/// [`TenantKind::Legacy`] marks a tenant adopted from the auth file, whose kind
/// the memory server cannot know; a later registration may replace it with a
/// real kind, and nothing else may change a kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TenantKind {
    Personal,
    Org,
    Group,
    SecurityDomain,
    Legacy,
}

impl TenantKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TenantKind::Personal => "personal",
            TenantKind::Org => "org",
            TenantKind::Group => "group",
            TenantKind::SecurityDomain => "security_domain",
            TenantKind::Legacy => "legacy",
        }
    }

    /// Parse a stored kind. An unknown value is an error, never a default: a
    /// row this build cannot classify must not be served as if it were one it
    /// can.
    pub fn parse(raw: &str) -> Result<Self, RegistryError> {
        match raw {
            "personal" => Ok(TenantKind::Personal),
            "org" => Ok(TenantKind::Org),
            "group" => Ok(TenantKind::Group),
            "security_domain" => Ok(TenantKind::SecurityDomain),
            "legacy" => Ok(TenantKind::Legacy),
            other => Err(RegistryError::UnknownKind(other.to_string())),
        }
    }
}

/// Whether a registered tenant is served.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TenantStatus {
    Active,
    Archived,
}

impl TenantStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TenantStatus::Active => "active",
            TenantStatus::Archived => "archived",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, RegistryError> {
        match raw {
            "active" => Ok(TenantStatus::Active),
            "archived" => Ok(TenantStatus::Archived),
            other => Err(RegistryError::UnknownStatus(other.to_string())),
        }
    }
}

/// One row of `tenant_registry`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantRegistration {
    pub tenant_id: Uuid,
    pub kind: TenantKind,
    pub status: TenantStatus,
    pub registered_at: jiff::Timestamp,
    pub registered_by: String,
}

impl TenantRegistration {
    /// A tenant adopted from the auth file.
    pub fn adopted(tenant_id: Uuid, now: jiff::Timestamp) -> Self {
        Self {
            tenant_id,
            kind: TenantKind::Legacy,
            status: TenantStatus::Active,
            registered_at: now,
            registered_by: ADOPTED_BY_AUTH_FILE.to_string(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.status == TenantStatus::Active
    }

    pub fn short_id(&self) -> String {
        short_id(self.tenant_id)
    }
}

/// The display short id of a tenant: the LAST 8 hex characters of its UUID.
///
/// Last, not first: a UUIDv7's leading characters are a timestamp, so tenants
/// created together would share them. The tail is random for v4 and v7 alike.
pub fn short_id(tenant_id: Uuid) -> String {
    let simple = tenant_id.simple().to_string();
    simple[simple.len() - 8..].to_string()
}

/// The outcome of an insert-if-absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryInsert {
    /// Whether this call created the row.
    pub applied: bool,
    /// The row as stored after the call: the new one, or the one already there.
    pub current: TenantRegistration,
}

/// What one adoption pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AdoptionReport {
    /// Tenants this pass registered.
    pub registered: Vec<Uuid>,
    /// Tenants that already had a registration, left exactly as they were.
    pub already_registered: Vec<Uuid>,
}

/// Register every auth-file tenant that is not registered yet, and record the
/// adoption marker.
///
/// Idempotent and safe to run on two replicas at once: each registration is an
/// insert-if-absent, so a tenant registered by the control plane, or archived,
/// keeps its row.
pub async fn adopt_auth_file_tenants<S: Storage + ?Sized>(
    storage: &S,
    tenants: &[Uuid],
    now: jiff::Timestamp,
) -> anyhow::Result<AdoptionReport> {
    let report = register_auth_file_tenants(storage, tenants, now).await?;
    storage
        .tenant_registry_mark_adoption(
            AUTH_FILE_ADOPTION,
            report.registered.len() + report.already_registered.len(),
            now,
        )
        .await
        .map_err(|error| anyhow::anyhow!("recording the auth-file adoption marker: {error}"))?;
    Ok(report)
}

async fn register_auth_file_tenants<S: Storage + ?Sized>(
    storage: &S,
    tenants: &[Uuid],
    now: jiff::Timestamp,
) -> anyhow::Result<AdoptionReport> {
    let unique: BTreeSet<Uuid> = tenants.iter().copied().collect();
    let mut report = AdoptionReport::default();
    for tenant in &unique {
        let outcome = storage
            .tenant_registry_insert_if_absent(&TenantRegistration::adopted(*tenant, now))
            .await
            .with_context(|| format!("adopting auth-file tenant {tenant}"))?;
        if outcome.current.tenant_id != *tenant {
            anyhow::bail!(
                "tenant registry returned the row for {} when asked to adopt {tenant}",
                outcome.current.tenant_id
            );
        }
        if outcome.applied {
            report.registered.push(*tenant);
        } else {
            report.already_registered.push(*tenant);
        }
    }
    if !report.registered.is_empty() {
        tracing::info!(
            registered = ?report.registered,
            already_registered = report.already_registered.len(),
            "tenant registry: adopted auth-file tenants"
        );
    }
    Ok(report)
}

/// Completed replica-local registry checks. Unknown differs from a failed check;
/// row counts describe the current traversal, never unvisited pages.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct RegistryObservation {
    pub auth_tenants: usize,
    pub auth_registration_pending: usize,
    pub registration_write: Option<bool>,
    pub registration_failure_class: Option<&'static str>,
    pub adoption_marker_write: Option<bool>,
    pub adoption_marker_failure_class: Option<&'static str>,
    pub registry_read: Option<bool>,
    pub registry_read_failure_class: Option<&'static str>,
    pub last_successful_read: Option<jiff::Timestamp>,
    pub last_completed_scan: Option<jiff::Timestamp>,
    pub scan_complete: bool,
    pub observed_active_rows: usize,
    pub last_completed_active_rows: Option<usize>,
}

fn registry_failure_class(error: &anyhow::Error) -> &'static str {
    use scylla::transport::errors::{DbError, NewSessionError, QueryError};
    if error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<QueryError>(),
            Some(QueryError::DbError(DbError::Unauthorized, _))
        )
    }) {
        "permission_denied"
    } else if crate::startup_retry::is_transient_startup_error(error) {
        "transient"
    } else if error
        .chain()
        .any(|cause| cause.is::<QueryError>() || cause.is::<NewSessionError>())
    {
        "permanent"
    } else {
        "unknown"
    }
}

#[derive(Debug, Default)]
/// Reconcile authoritative registrations with auth-file fallback, a page per poll.
pub struct RegistrySync {
    observation: RegistryObservation,
    adopted: HashSet<Uuid>,
    edges: FailureEdges,
    adoption_edges: FailureEdges,
    cursor: Option<RegistryCursor>,
    marked_auth_set: Option<[u8; 32]>,
    observed_auth_set: Option<[u8; 32]>,
    page_size: Option<usize>,
}

impl RegistrySync {
    /// Latest completed observations, not a claim about unvisited pages or live workers.
    pub fn observation(&self) -> RegistryObservation {
        self.observation.clone()
    }
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_page_size(page_size: usize) -> anyhow::Result<Self> {
        anyhow::ensure!(
            (1..=MAX_REGISTRY_PAGE_SIZE).contains(&page_size),
            "invalid registry page size"
        );
        Ok(Self {
            page_size: Some(page_size),
            ..Self::default()
        })
    }

    /// One poll of the registry. Never fails: when the registry cannot be read
    /// or written, the auth-file tenants are returned (today's behaviour) and
    /// the failure is logged on its edges.
    pub async fn tick<S: Storage + ?Sized>(
        &mut self,
        storage: &S,
        auth_tenants: &[Uuid],
        now: jiff::Timestamp,
    ) -> Vec<Uuid> {
        self.tick_with_page(storage, auth_tenants, now, None).await
    }

    /// One restartable page per poll. Returned IDs are this page's active
    /// registrations plus auth-file fallback, rather than an all-registry Vec.
    pub async fn tick_page<S: Storage + ?Sized>(
        &mut self,
        storage: &S,
        auth_tenants: &[Uuid],
        now: jiff::Timestamp,
    ) -> Vec<Uuid> {
        self.tick_with_page(
            storage,
            auth_tenants,
            now,
            Some(self.page_size.unwrap_or(REGISTRY_PAGE_SIZE)),
        )
        .await
    }

    async fn tick_with_page<S: Storage + ?Sized>(
        &mut self,
        storage: &S,
        auth_tenants: &[Uuid],
        now: jiff::Timestamp,
        page_size: Option<usize>,
    ) -> Vec<Uuid> {
        let mut start: BTreeSet<Uuid> = auth_tenants.iter().copied().collect();
        match self.read_registry(storage, &start, now, page_size).await {
            Ok(active) => {
                self.observation.registry_read = Some(true);
                self.observation.registry_read_failure_class = None;
                self.observation.last_successful_read = Some(now);
                if self.edges.record(true) == OutcomeEdge::Recovered {
                    tracing::info!(
                        active_tenants = active.len(),
                        "tenant registry readable again; registered tenants get workers"
                    );
                }
                start.extend(active);
            }
            Err(error) => {
                self.observation.registry_read = Some(false);
                self.observation.registry_read_failure_class = Some(registry_failure_class(&error));
                self.observation.scan_complete = false;
                if self.edges.record(false) == OutcomeEdge::StartedFailing {
                    tracing::error!(
                        error = %format_args!("{error:#}"),
                        auth_file_tenants = auth_tenants.len(),
                        "tenant registry unreadable: only auth-file tenants get consolidation \
                         workers until it recovers; tenants registered by the gateway are NOT \
                         being consolidated on this replica"
                    );
                }
            }
        }
        start.into_iter().collect()
    }

    /// Adopt and read independently: an adoption failure must not hide readable rows.
    async fn read_registry<S: Storage + ?Sized>(
        &mut self,
        storage: &S,
        auth_tenants: &BTreeSet<Uuid>,
        now: jiff::Timestamp,
        page_size: Option<usize>,
    ) -> anyhow::Result<Vec<Uuid>> {
        let adoption_error = self
            .adopt_auth_batch(storage, auth_tenants, now, page_size)
            .await;
        let rows = self
            .read_registry_rows(storage, auth_tenants, page_size)
            .await?;
        self.report_adoption(adoption_error);
        let active: Vec<_> = rows
            .into_iter()
            .filter(TenantRegistration::is_active)
            .map(|row| row.tenant_id)
            .collect();
        self.observation.observed_active_rows = if page_size.is_none() {
            active.len()
        } else {
            self.observation
                .observed_active_rows
                .saturating_add(active.len())
        };
        self.observation.scan_complete = self.cursor.is_none();
        if self.observation.scan_complete {
            self.observation.last_completed_scan = Some(now);
            self.observation.last_completed_active_rows =
                Some(self.observation.observed_active_rows);
        }
        Ok(active)
    }

    fn observe_auth_set(&mut self, auth_tenants: &BTreeSet<Uuid>) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        for tenant in auth_tenants {
            hash.update(tenant.as_bytes());
        }
        let signature: [u8; 32] = hash.finalize().into();
        if self.observed_auth_set != Some(signature) {
            self.observation.adoption_marker_write = None;
            self.observation.adoption_marker_failure_class = None;
            self.observed_auth_set = Some(signature);
        }
        self.adopted.retain(|tenant| auth_tenants.contains(tenant));
        self.observation.auth_tenants = auth_tenants.len();
        signature
    }

    async fn adopt_auth_batch<S: Storage + ?Sized>(
        &mut self,
        storage: &S,
        auth_tenants: &BTreeSet<Uuid>,
        now: jiff::Timestamp,
        page_size: Option<usize>,
    ) -> Option<anyhow::Error> {
        let signature = self.observe_auth_set(auth_tenants);
        let pending: Vec<Uuid> = auth_tenants
            .iter()
            .copied()
            .filter(|tenant| !self.adopted.contains(tenant))
            .take(page_size.unwrap_or(usize::MAX))
            .collect();
        let adoption_error = if pending.is_empty() {
            None
        } else {
            match register_auth_file_tenants(storage, &pending, now).await {
                Ok(_) => {
                    self.observation.registration_write = Some(true);
                    self.observation.registration_failure_class = None;
                    self.adopted.extend(pending);
                    None
                }
                Err(error) => {
                    self.observation.registration_write = Some(false);
                    self.observation.registration_failure_class =
                        Some(registry_failure_class(&error));
                    Some(error)
                }
            }
        };
        self.observation.auth_registration_pending = auth_tenants
            .iter()
            .filter(|tenant| !self.adopted.contains(tenant))
            .count();
        if adoption_error.is_none()
            && !auth_tenants.is_empty()
            && self.observation.auth_registration_pending == 0
        {
            return self
                .mark_auth_set(storage, auth_tenants.len(), signature, now)
                .await
                .err();
        }
        adoption_error
    }

    async fn mark_auth_set<S: Storage + ?Sized>(
        &mut self,
        storage: &S,
        count: usize,
        signature: [u8; 32],
        now: jiff::Timestamp,
    ) -> anyhow::Result<()> {
        if self.marked_auth_set == Some(signature) {
            self.observation.adoption_marker_write = Some(true);
            self.observation.adoption_marker_failure_class = None;
        } else {
            match storage
                .tenant_registry_mark_adoption(AUTH_FILE_ADOPTION, count, now)
                .await
            {
                Ok(()) => {
                    self.observation.adoption_marker_write = Some(true);
                    self.observation.adoption_marker_failure_class = None;
                    self.marked_auth_set = Some(signature);
                }
                Err(error) => {
                    self.observation.adoption_marker_write = Some(false);
                    self.observation.adoption_marker_failure_class =
                        Some(registry_failure_class(&error));
                    return Err(error.context("recording the auth-file adoption marker"));
                }
            }
        }
        Ok(())
    }

    async fn read_registry_rows<S: Storage + ?Sized>(
        &mut self,
        storage: &S,
        auth_tenants: &BTreeSet<Uuid>,
        page_size: Option<usize>,
    ) -> anyhow::Result<Vec<TenantRegistration>> {
        Ok(match page_size {
            Some(size) => {
                if self.cursor.is_none() {
                    self.observation.observed_active_rows = 0;
                }
                self.observation.scan_complete = false;
                let page = match storage
                    .tenant_registry_page(self.cursor.clone(), size)
                    .await
                {
                    Ok(page) => page,
                    Err(error) => {
                        // A backend restart may invalidate its opaque cursor.
                        // Rescanning is safe because worker claims are idempotent.
                        self.cursor = None;
                        return Err(error);
                    }
                };
                if page.rows.len() > size {
                    self.cursor = None;
                    anyhow::bail!("registry backend exceeded requested page size");
                }
                if page.next.is_some() && page.next == self.cursor {
                    self.cursor = None;
                    anyhow::bail!("registry paging cursor did not advance");
                }
                self.cursor = page.next;
                if self.cursor.is_none()
                    && auth_tenants
                        .iter()
                        .all(|tenant| self.adopted.contains(tenant))
                {
                    // Confirm auth registrations again during the next scan.
                    // A cached UUID cannot prove a row survived backend recovery.
                    // Each poll still performs at most one adoption batch.
                    self.adopted.clear();
                }
                page.rows
            }
            None => storage
                .tenant_registry_list()
                .await
                .context("listing the tenant registry")?,
        })
    }

    fn report_adoption(&mut self, adoption_error: Option<anyhow::Error>) {
        match adoption_error {
            Some(error) => {
                if self.adoption_edges.record(false) == OutcomeEdge::StartedFailing {
                    tracing::error!(error = %format_args!("{error:#}"),
                        "tenant registry adoption failed; readable registrations and auth-file fallback remain eligible for workers");
                }
            }
            None => {
                if self.adoption_edges.record(true) == OutcomeEdge::Recovered {
                    tracing::info!("tenant registry adoption recovered");
                }
            }
        }
    }
}

/// `tenant_registry` and `tenant_registry_adoption` over CQL.
pub struct CqlTenantRegistry {
    session: Arc<CqlSession>,
    keyspace: String,
}

impl CqlTenantRegistry {
    pub fn new(session: Arc<CqlSession>, keyspace: impl Into<String>) -> Self {
        Self {
            session,
            keyspace: keyspace.into(),
        }
    }

    /// `INSERT … IF NOT EXISTS`, then the row as it stands. The conditional
    /// insert is what makes adoption on two replicas, and a registration racing
    /// an adoption, safe: exactly one write creates the row and nobody
    /// overwrites it.
    pub async fn insert_if_absent(
        &self,
        entry: &TenantRegistration,
    ) -> anyhow::Result<RegistryInsert> {
        #[allow(deprecated)]
        let result = self
            .session
            .query_unpaged(
                insert_if_absent_query(&self.keyspace),
                (
                    entry.tenant_id,
                    entry.kind.as_str().to_string(),
                    entry.status.as_str().to_string(),
                    CqlTimestamp(entry.registered_at.as_millisecond()),
                    entry.registered_by.clone(),
                ),
            )
            .await?;
        let col_map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        let row = rows.first().ok_or_else(|| {
            anyhow::anyhow!(
                "tenant_registry INSERT IF NOT EXISTS for {} returned no [applied] row",
                entry.tenant_id
            )
        })?;
        let applied: bool = cql_get(row, &col_map, "[applied]")?;
        if applied {
            return Ok(RegistryInsert {
                applied,
                current: entry.clone(),
            });
        }
        let current = self.get(entry.tenant_id).await?.ok_or_else(|| {
            anyhow::anyhow!(
                "tenant_registry refused to insert {} as already present, then had no row for it",
                entry.tenant_id
            )
        })?;
        Ok(RegistryInsert { applied, current })
    }

    /// `UPDATE … SET kind = ? IF kind = 'legacy'`: the only kind change the
    /// registry allows, conditional so it cannot race another registration.
    pub async fn promote_legacy(&self, tenant_id: Uuid, to: TenantKind) -> anyhow::Result<bool> {
        let query = format!(
            "UPDATE {}.tenant_registry SET kind = ? WHERE tenant_id = ? IF kind = 'legacy'",
            self.keyspace
        );
        #[allow(deprecated)]
        let result = self
            .session
            .query_unpaged(query, (to.as_str().to_string(), tenant_id))
            .await?;
        let col_map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        let row = rows.first().ok_or_else(|| {
            anyhow::anyhow!("tenant_registry promotion of {tenant_id} returned no [applied] row")
        })?;
        cql_get(row, &col_map, "[applied]")
    }

    pub async fn get(&self, tenant_id: Uuid) -> anyhow::Result<Option<TenantRegistration>> {
        let query = format!(
            "SELECT {COLUMNS} FROM {}.tenant_registry WHERE tenant_id = ?",
            self.keyspace
        );
        #[allow(deprecated)]
        let result = self.session.query_unpaged(query, (tenant_id,)).await?;
        let col_map = build_col_map(result.col_specs());
        result
            .rows_or_empty()
            .first()
            .map(|row| registration_from_row(row, &col_map))
            .transpose()
    }

    /// Fetch one page using the same serving connection owner.
    pub async fn page(
        &self,
        cursor: Option<RegistryCursor>,
        page_size: usize,
    ) -> anyhow::Result<RegistryPage> {
        use scylla::statement::{PagingState, query::Query};
        anyhow::ensure!(
            (1..=MAX_REGISTRY_PAGE_SIZE).contains(&page_size),
            "invalid registry page size"
        );
        let mut query = Query::new(format!(
            "SELECT {COLUMNS} FROM {}.tenant_registry",
            self.keyspace
        ));
        query.set_page_size(i32::try_from(page_size)?);
        let paging_state = cursor
            .map(|cursor| PagingState::new_from_raw_bytes(cursor.0))
            .unwrap_or_else(PagingState::start);
        let session = crate::cql_storage::share_typed_session(&self.session);
        let (result, response) = session.query_single_page(query, (), paging_state).await?;
        let result = result.into_rows_result()?;
        anyhow::ensure!(
            result.rows_num() <= page_size,
            "registry backend exceeded requested page size"
        );
        let mut rows = Vec::with_capacity(result.rows_num());
        for row in result.rows::<(Uuid, String, String, CqlTimestamp, String)>()? {
            let (tenant_id, kind, status, registered_at, registered_by) = row?;
            rows.push(TenantRegistration {
                tenant_id,
                kind: TenantKind::parse(&kind)?,
                status: TenantStatus::parse(&status)?,
                registered_at: jiff::Timestamp::from_millisecond(registered_at.0)?,
                registered_by,
            });
        }
        let next = match response.into_paging_control_flow() {
            std::ops::ControlFlow::Break(()) => None,
            std::ops::ControlFlow::Continue(state) => {
                Some(RegistryCursor(state.as_bytes_slice().cloned().ok_or_else(
                    || anyhow::anyhow!("registry paging response omitted cursor"),
                )?))
            }
        };
        Ok(RegistryPage { rows, next })
    }

    /// Every registration, read page by page. The table holds one row per
    /// tenant in the deployment, so it is small, but it is still paged rather
    /// than asked for in one unbounded response.
    pub async fn list(&self) -> anyhow::Result<Vec<TenantRegistration>> {
        use futures_util::StreamExt as _;
        let query = format!("SELECT {COLUMNS} FROM {}.tenant_registry", self.keyspace);
        #[allow(deprecated)]
        let mut iter = self.session.query_iter(query, ()).await?;
        let col_map = build_col_map(iter.get_column_specs());
        let mut out = Vec::new();
        while let Some(row) = iter.next().await {
            out.push(registration_from_row(&row?, &col_map)?);
        }
        Ok(out)
    }

    pub async fn mark_adoption(
        &self,
        adoption: &str,
        tenants_seen: usize,
        now: jiff::Timestamp,
    ) -> anyhow::Result<()> {
        let tenants_seen = i32::try_from(tenants_seen)
            .map_err(|_| anyhow::anyhow!("adoption saw {tenants_seen} tenants, beyond int"))?;
        let query = format!(
            "INSERT INTO {}.tenant_registry_adoption (adoption, tenants_seen, last_completed_at) \
             VALUES (?, ?, ?)",
            self.keyspace
        );
        #[allow(deprecated)]
        self.session
            .query_unpaged(
                query,
                (adoption.to_string(), tenants_seen, cql_ts_value(now)),
            )
            .await?;
        Ok(())
    }
}

const COLUMNS: &str = "tenant_id, kind, status, registered_at, registered_by";

fn insert_if_absent_query(keyspace: &str) -> String {
    format!(
        "INSERT INTO {keyspace}.tenant_registry ({COLUMNS}) VALUES (?, ?, ?, ?, ?) IF NOT EXISTS"
    )
}

/// One registry row. A kind or status this build does not know is an error:
/// serving a tenant whose state cannot be read is the silent failure this
/// refuses.
fn registration_from_row(
    row: &scylla::frame::response::result::Row,
    col_map: &crate::cql_storage::ColMap,
) -> anyhow::Result<TenantRegistration> {
    let tenant_id: Uuid = cql_get(row, col_map, "tenant_id")?;
    let kind: String = cql_get(row, col_map, "kind")
        .map_err(|error| anyhow::anyhow!("tenant {tenant_id}: {error}"))?;
    let status: String = cql_get(row, col_map, "status")
        .map_err(|error| anyhow::anyhow!("tenant {tenant_id}: {error}"))?;
    Ok(TenantRegistration {
        tenant_id,
        kind: TenantKind::parse(&kind)?,
        status: TenantStatus::parse(&status)?,
        registered_at: cql_ts(row, col_map, "registered_at")
            .map_err(|error| anyhow::anyhow!("tenant {tenant_id}: {error}"))?,
        registered_by: cql_get(row, col_map, "registered_by")
            .map_err(|error| anyhow::anyhow!("tenant {tenant_id}: {error}"))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::mock::MockStorage;

    fn at(seconds: i64) -> jiff::Timestamp {
        jiff::Timestamp::from_second(1_760_000_000 + seconds).unwrap()
    }

    /// The CQL insert must be conditional: an unconditional upsert would let
    /// adoption overwrite the control plane's kind or an archived status.
    #[test]
    fn the_cql_registration_insert_never_overwrites() {
        let query = insert_if_absent_query("agent_memory");
        assert!(query.ends_with(" IF NOT EXISTS"), "{query}");
        assert!(
            query.contains(
                "agent_memory.tenant_registry (tenant_id, kind, status, registered_at, registered_by)"
            ),
            "{query}"
        );
    }

    #[test]
    fn short_id_is_the_last_eight_hex_of_the_uuid() {
        let tenant = Uuid::parse_str("0192f1c4-7a2b-7c3d-8e4f-5a6b4f9c2a7e").unwrap();
        assert_eq!(short_id(tenant), "4f9c2a7e");
    }

    /// Two UUIDv7s minted in the same millisecond share their leading digits
    /// and must still get different short ids.
    #[test]
    fn short_ids_of_tenants_created_together_differ() {
        let a = Uuid::now_v7();
        let b = Uuid::now_v7();
        assert_eq!(&a.simple().to_string()[..8], &b.simple().to_string()[..8]);
        assert_ne!(short_id(a), short_id(b));
    }

    #[test]
    fn kinds_and_statuses_round_trip_and_unknown_values_are_errors() {
        for kind in [
            TenantKind::Personal,
            TenantKind::Org,
            TenantKind::Group,
            TenantKind::SecurityDomain,
            TenantKind::Legacy,
        ] {
            assert_eq!(TenantKind::parse(kind.as_str()), Ok(kind));
        }
        for status in [TenantStatus::Active, TenantStatus::Archived] {
            assert_eq!(TenantStatus::parse(status.as_str()), Ok(status));
        }
        assert_eq!(
            TenantKind::parse("team"),
            Err(RegistryError::UnknownKind("team".into()))
        );
        assert_eq!(
            TenantStatus::parse("pending"),
            Err(RegistryError::UnknownStatus("pending".into()))
        );
    }

    #[tokio::test]
    async fn adoption_registers_every_auth_file_tenant_as_active_legacy() {
        let storage = MockStorage::new();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();

        let report = adopt_auth_file_tenants(&storage, &[a, b], at(0))
            .await
            .unwrap();

        let mut registered = report.registered.clone();
        registered.sort();
        let mut expected = vec![a, b];
        expected.sort();
        assert_eq!(registered, expected);
        assert!(report.already_registered.is_empty());
        for tenant in [a, b] {
            let row = storage.tenant_registry_get(tenant).await.unwrap().unwrap();
            assert_eq!(row.kind, TenantKind::Legacy);
            assert_eq!(row.status, TenantStatus::Active);
            assert_eq!(row.registered_by, ADOPTED_BY_AUTH_FILE);
            assert_eq!(row.registered_at, at(0));
        }
        let marker = storage
            .tenant_registry_adoptions
            .lock()
            .await
            .get(AUTH_FILE_ADOPTION)
            .cloned()
            .expect("adoption must record its marker row");
        assert_eq!(marker.tenants_seen, 2);
    }

    /// Adoption must never overwrite a registration it did not make: the
    /// control plane's kind and an archived status both survive it.
    #[tokio::test]
    async fn adoption_leaves_an_existing_registration_untouched() {
        let storage = MockStorage::new();
        let org = Uuid::new_v4();
        let archived = Uuid::new_v4();
        for (tenant, kind, status) in [
            (org, TenantKind::Org, TenantStatus::Active),
            (archived, TenantKind::Group, TenantStatus::Archived),
        ] {
            storage
                .tenant_registry_insert_if_absent(&TenantRegistration {
                    tenant_id: tenant,
                    kind,
                    status,
                    registered_at: at(0),
                    registered_by: "gateway:registrar".into(),
                })
                .await
                .unwrap();
        }

        let report = adopt_auth_file_tenants(&storage, &[org, archived], at(60))
            .await
            .unwrap();

        assert!(report.registered.is_empty(), "{report:?}");
        assert_eq!(report.already_registered.len(), 2);
        let org_row = storage.tenant_registry_get(org).await.unwrap().unwrap();
        assert_eq!(org_row.kind, TenantKind::Org);
        assert_eq!(org_row.registered_at, at(0));
        let archived_row = storage
            .tenant_registry_get(archived)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(archived_row.status, TenantStatus::Archived);
    }

    /// Re-running adoption (a restart, a second replica) changes nothing.
    #[tokio::test]
    async fn adoption_is_idempotent() {
        let storage = MockStorage::new();
        let tenant = Uuid::new_v4();
        adopt_auth_file_tenants(&storage, &[tenant], at(0))
            .await
            .unwrap();
        let again = adopt_auth_file_tenants(&storage, &[tenant], at(30))
            .await
            .unwrap();
        assert!(again.registered.is_empty());
        assert_eq!(again.already_registered, vec![tenant]);
        let row = storage.tenant_registry_get(tenant).await.unwrap().unwrap();
        assert_eq!(row.registered_at, at(0), "the first registration stands");
        assert_eq!(storage.tenant_registry_list().await.unwrap().len(), 1);
    }

    /// A tenant registered by anyone, on any replica, gets a worker here; an
    /// archived one does not; an auth-file tenant always does.
    #[tokio::test]
    async fn a_tick_returns_auth_file_tenants_and_active_registered_tenants() {
        let storage = MockStorage::new();
        let auth = Uuid::new_v4();
        let registered = Uuid::new_v4();
        let archived = Uuid::new_v4();
        for (tenant, status) in [
            (registered, TenantStatus::Active),
            (archived, TenantStatus::Archived),
        ] {
            storage
                .tenant_registry_insert_if_absent(&TenantRegistration {
                    tenant_id: tenant,
                    kind: TenantKind::Personal,
                    status,
                    registered_at: at(0),
                    registered_by: "gateway:registrar".into(),
                })
                .await
                .unwrap();
        }

        let mut sync = RegistrySync::new();
        let start = sync.tick(&storage, &[auth], at(5)).await;

        let mut expected = vec![auth, registered];
        expected.sort();
        assert_eq!(start, expected);
        assert!(
            storage.tenant_registry_get(auth).await.unwrap().is_some(),
            "the tick must adopt the auth-file tenant"
        );
    }

    /// A tenant adopted once is not re-adopted on every tick.
    #[tokio::test]
    async fn a_tick_adopts_each_auth_file_tenant_once() {
        let storage = MockStorage::new();
        let auth = Uuid::new_v4();
        let mut sync = RegistrySync::new();
        sync.tick(&storage, &[auth], at(0)).await;
        let inserts_after_first = storage
            .tenant_registry_insert_calls
            .load(std::sync::atomic::Ordering::SeqCst);
        sync.tick(&storage, &[auth], at(15)).await;
        assert_eq!(
            storage
                .tenant_registry_insert_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            inserts_after_first
        );
    }

    #[tokio::test]
    async fn adoption_marker_denial_does_not_hide_readable_gateway_registrations() {
        let storage = MockStorage::new();
        let auth = Uuid::new_v4();
        let registered = Uuid::new_v4();
        storage
            .tenant_registry_insert_if_absent(&TenantRegistration {
                tenant_id: registered,
                kind: TenantKind::Org,
                status: TenantStatus::Active,
                registered_at: at(0),
                registered_by: "gateway:registrar".into(),
            })
            .await
            .unwrap();
        *storage.force_tenant_registry_marker_error.lock().await =
            Some("marker MODIFY denied".into());
        let mut sync = RegistrySync::new();
        let mut expected = vec![auth, registered];
        expected.sort();
        assert_eq!(
            sync.tick(&storage, &[auth], at(0)).await,
            expected,
            "adoption marker failure must not hide independently readable authoritative registrations"
        );
        *storage.force_tenant_registry_marker_error.lock().await = None;
        assert_eq!(sync.tick(&storage, &[auth], at(15)).await, expected);
        assert_eq!(
            storage
                .tenant_registry_get(registered)
                .await
                .unwrap()
                .unwrap()
                .registered_by,
            "gateway:registrar"
        );
    }

    #[tokio::test]
    async fn paged_reconciliation_bounds_adoption_and_marks_only_complete_auth_sets() {
        let storage = MockStorage::new();
        let auth: Vec<_> = (1..=97).map(Uuid::from_u128).collect();
        let mut sync = RegistrySync::new();
        let first = sync.tick_page(&storage, &auth, at(0)).await;
        assert_eq!(sync.observation().auth_tenants, 97);
        assert_eq!(sync.observation().auth_registration_pending, 65);
        assert_eq!(sync.observation().adoption_marker_write, None);
        assert_eq!(
            first.len(),
            auth.len(),
            "auth-file fallback remains complete"
        );
        assert!(
            storage
                .tenant_registry_insert_calls
                .load(std::sync::atomic::Ordering::SeqCst)
                <= REGISTRY_PAGE_SIZE,
            "one poll must not perform every auth-file adoption write"
        );
        assert!(
            !storage
                .tenant_registry_adoptions
                .lock()
                .await
                .contains_key(AUTH_FILE_ADOPTION),
            "a partial adoption batch must not publish a completed marker"
        );
        for turn in 1..4 {
            let before = storage
                .tenant_registry_insert_calls
                .load(std::sync::atomic::Ordering::SeqCst);
            sync.tick_page(&storage, &auth, at(turn * 15)).await;
            let after = storage
                .tenant_registry_insert_calls
                .load(std::sync::atomic::Ordering::SeqCst);
            assert!(after - before <= REGISTRY_PAGE_SIZE);
        }
        assert_eq!(storage.tenant_registry.lock().await.len(), auth.len());
        assert_eq!(sync.observation().auth_registration_pending, 0);
        assert_eq!(sync.observation().adoption_marker_write, Some(true));
        assert_eq!(
            storage.tenant_registry_adoptions.lock().await[AUTH_FILE_ADOPTION].tenants_seen,
            auth.len()
        );
    }

    #[tokio::test]
    async fn a_failed_saved_registry_cursor_restarts_without_losing_later_pages() {
        let storage = MockStorage::new();
        for n in 1..=40 {
            storage
                .tenant_registry_insert_if_absent(&TenantRegistration::adopted(
                    Uuid::from_u128(n),
                    at(0),
                ))
                .await
                .unwrap();
        }
        let mut sync = RegistrySync::new();
        let mut seen: BTreeSet<_> = sync
            .tick_page(&storage, &[], at(0))
            .await
            .into_iter()
            .collect();
        assert_eq!(seen.len(), REGISTRY_PAGE_SIZE);
        *storage.force_tenant_registry_resume_error.lock().await =
            Some("expired backend cursor".into());
        assert!(sync.tick_page(&storage, &[], at(15)).await.is_empty());
        seen.extend(sync.tick_page(&storage, &[], at(30)).await);
        assert!(
            storage
                .tenant_registry_last_page_started
                .load(std::sync::atomic::Ordering::SeqCst),
            "a failed saved cursor must restart traversal rather than retry that cursor forever"
        );
        *storage.force_tenant_registry_resume_error.lock().await = None;
        seen.extend(sync.tick_page(&storage, &[], at(45)).await);
        assert_eq!(seen, (1..=40).map(Uuid::from_u128).collect());
        assert_eq!(
            storage
                .tenant_registry_list_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[tokio::test]
    async fn auth_adoption_keeps_typed_storage_denial_in_the_error_chain() {
        use scylla::transport::errors::{DbError, QueryError};
        let storage = MockStorage::new();
        *storage.force_tenant_registration_query_error.lock().await = Some(QueryError::DbError(
            DbError::Unauthorized,
            "private server detail".into(),
        ));
        let error = adopt_auth_file_tenants(&storage, &[Uuid::from_u128(1)], at(0))
            .await
            .unwrap_err();
        assert!(
            error.chain().any(|cause| cause.is::<QueryError>()),
            "adoption context must retain the typed storage denial for stage policy"
        );
        let mut sync = RegistrySync::new();
        sync.tick_page(&storage, &[Uuid::from_u128(1)], at(0)).await;
        let observation = sync.observation();
        assert_eq!(observation.registration_write, Some(false));
        assert_eq!(
            observation.registration_failure_class,
            Some("permission_denied")
        );
        assert_eq!(observation.registry_read, Some(true));
        assert!(
            !serde_json::to_string(&observation)
                .unwrap()
                .contains("private server detail")
        );
    }

    #[tokio::test]
    async fn registry_observations_keep_independent_stages_and_recover_without_latching() {
        let storage = MockStorage::new();
        let tenant = Uuid::from_u128(1);
        *storage.force_tenant_registry_marker_error.lock().await =
            Some("Unauthorized private detail".into());
        let mut sync = RegistrySync::new();
        assert_eq!(sync.observation().registry_read, None);
        assert_eq!(
            sync.tick_page(&storage, &[tenant], at(0)).await,
            vec![tenant]
        );
        let failed_marker = sync.observation();
        assert_eq!(failed_marker.registration_write, Some(true));
        assert_eq!(failed_marker.adoption_marker_write, Some(false));
        assert_eq!(
            failed_marker.adoption_marker_failure_class,
            Some("unknown"),
            "a human message cannot be classified as a typed denial"
        );
        assert_eq!(failed_marker.registry_read, Some(true));
        assert_eq!(failed_marker.last_completed_active_rows, Some(1));
        *storage.force_tenant_registry_marker_error.lock().await = None;
        sync.tick_page(&storage, &[tenant], at(15)).await;
        assert_eq!(sync.observation().adoption_marker_write, Some(true));
        assert_eq!(sync.observation().adoption_marker_failure_class, None);
        *storage.force_tenant_registry_error.lock().await = Some("read unavailable".into());
        sync.tick_page(&storage, &[tenant], at(30)).await;
        let failed_read = sync.observation();
        assert_eq!(failed_read.registry_read, Some(false));
        assert!(!failed_read.scan_complete);
        assert_eq!(failed_read.last_successful_read, Some(at(15)));
        assert_eq!(failed_read.last_completed_active_rows, Some(1));
        *storage.force_tenant_registry_error.lock().await = None;
        sync.tick_page(&storage, &[tenant], at(45)).await;
        assert_eq!(sync.observation().registry_read, Some(true));
        assert_eq!(sync.observation().registry_read_failure_class, None);
        assert_eq!(sync.observation().last_successful_read, Some(at(45)));
    }

    #[tokio::test]
    async fn completed_registry_scan_reconfirms_auth_registration_after_rows_disappear() {
        let storage = MockStorage::new();
        let tenant = Uuid::from_u128(1);
        let mut sync = RegistrySync::new();
        assert_eq!(
            sync.tick_page(&storage, &[tenant], at(0)).await,
            vec![tenant]
        );
        storage.tenant_registry.lock().await.clear();
        // The auth-file fallback alone cannot prove that the registration was
        // restored. Inspect the actual durable write through the storage API.
        assert_eq!(
            sync.tick_page(&storage, &[tenant], at(15)).await,
            vec![tenant]
        );
        assert!(
            storage.tenant_registry_get(tenant).await.unwrap().is_some(),
            "a completed traversal must recheck cached adoption after registry recovery"
        );
    }

    #[tokio::test]
    async fn configured_registry_page_size_is_applied_to_actual_poll() {
        let storage = MockStorage::new();
        for n in 1..=20 {
            storage
                .tenant_registry_insert_if_absent(&TenantRegistration::adopted(
                    Uuid::from_u128(n),
                    at(0),
                ))
                .await
                .unwrap();
        }
        let mut sync = RegistrySync::with_page_size(7).unwrap();
        assert_eq!(sync.tick_page(&storage, &[], at(0)).await.len(), 7);
        assert_eq!(
            storage
                .tenant_registry_list_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(RegistrySync::with_page_size(0).is_err());
        assert!(RegistrySync::with_page_size(MAX_REGISTRY_PAGE_SIZE + 1).is_err());
    }

    /// The registry being unreadable must not stop the auth-file tenants from
    /// being consolidated (today's behaviour), and must be loud exactly on its
    /// edges: one ERROR when it starts, one INFO when it recovers.
    #[tokio::test]
    async fn an_unreadable_registry_falls_back_to_the_auth_file_loudly_on_its_edges() {
        let storage = MockStorage::new();
        let auth = Uuid::new_v4();
        let registered = Uuid::new_v4();
        storage
            .tenant_registry_insert_if_absent(&TenantRegistration {
                tenant_id: registered,
                kind: TenantKind::Org,
                status: TenantStatus::Active,
                registered_at: at(0),
                registered_by: "gateway:registrar".into(),
            })
            .await
            .unwrap();
        *storage.force_tenant_registry_error.lock().await =
            Some("Keyspace agent_memory has no table tenant_registry".into());
        let (log, _guard) = crate::test_log::capture();

        let mut sync = RegistrySync::new();
        assert_eq!(sync.tick(&storage, &[auth], at(0)).await, vec![auth]);
        assert_eq!(sync.tick(&storage, &[auth], at(15)).await, vec![auth]);
        let errors = log.at("ERROR", "tenant registry");
        assert_eq!(errors.len(), 1, "one ERROR per outage: {:?}", log.lines());
        assert!(
            errors[0].contains("no table tenant_registry"),
            "{}",
            errors[0]
        );

        *storage.force_tenant_registry_error.lock().await = None;
        let mut expected = vec![auth, registered];
        expected.sort();
        assert_eq!(sync.tick(&storage, &[auth], at(30)).await, expected);
        assert_eq!(log.at("INFO", "tenant registry readable again").len(), 1);
        assert!(
            storage.tenant_registry_get(auth).await.unwrap().is_some(),
            "adoption must be retried after the outage"
        );
    }
}
