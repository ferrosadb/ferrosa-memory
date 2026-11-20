//! The CQL [`ControlPlaneGrants`]: this server's reader of the control
//! plane's tenant grant rows (`memory-tenant-grants/v1`, ferrosa-dbaas
//! `specs/memory-tenant-grant-contract.md`).
//!
//! Last revised: 2026-10-30
//! Last changed: The super-admin audit is decided from the caller's standing
//! for every served access, not from the winning basis.
//!
//! It connects as its OWN login, from `[control_plane_grants]`, which holds
//! the `memory_grant_reader` role: SELECT on the nine contract tables and
//! MODIFY on `audit.memory_access_events` only (dbaas migrations 44 and 45).
//! The runtime role's session is never used here, and this session is never
//! used for memory data. The session is opened lazily and re-opened after a
//! connection failure, so a cluster that is briefly unreachable at boot does
//! not take the server down; until it connects every gateway request is
//! refused (`control_plane_grants_unavailable`).
//!
//! Every read is a single-partition read of plain columns
//! ([`ContractQueries`]). Answers are cached per `(account, tenant)` for
//! [`CACHE_TTL`] (30 s), so a revocation reaches this server within 30 s.
//! Only evaluated answers are cached; a refusal (stale or incomplete
//! projection, unknown tenant) is re-read on the next request.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, Utc};
use futures_util::future::BoxFuture;
use uuid::Uuid;

use crate::config::FerrosaCqlConfig;
use crate::control_plane_grants::{
    AccountAccess, ControlPlaneGrants, ControlTenant, ControlTenantKind, ControlTenantStatus,
    GrantsUnavailable, SuperadminAccessEvent, TenantAccessResult,
};
use crate::cql_storage::{ColMap, CqlSession, build_col_map, cql_get};
use crate::grant_contract::{
    ActorStanding, ContractError, ContractGrantRow, ContractTenantRow, GRANT_CONTRACT_NAME,
    OrgRole, evaluate_contract, requires_superadmin_audit,
};

/// How long an evaluated answer is reused.
pub const CACHE_TTL: Duration = Duration::from_secs(30);
/// Most answers held at once; past it, expired entries are dropped first.
pub const CACHE_CAPACITY: usize = 10_000;
/// The event type of the memory server's one write.
pub const SUPERADMIN_ACCESS: &str = "tenant.superadmin_access";

const STATE: &str = "state";

/// The contract's read-only queries, copied exactly from ferrosa-dbaas
/// `ContractQueries` (memory-tenant-grants/v1), plus its one write.
pub struct ContractQueries;

impl ContractQueries {
    pub const TENANT_STATE: &'static str = "SELECT authority_version, revocation_epoch, status, kind, owner_org, owner_account, grant_count \
         FROM control.memory_tenant_authority \
         WHERE tenant_id = ? AND record_kind = ? AND record_id = ?";
    pub const TENANT_GRANTS: &'static str = "SELECT principal_type, principal_id, access_right, expires_at, authority_version \
         FROM control.memory_tenant_grants WHERE tenant_id = ?";
    pub const GROUP_MEMBERSHIPS: &'static str = "SELECT group_id FROM control.actor_group_members_by_principal \
         WHERE tenant_id = ? AND principal_kind = 'user' AND principal_id = ?";
    pub const DOMAIN_MEMBERSHIPS: &'static str = "SELECT domain_id, authority_version FROM control.security_domain_members_by_principal \
         WHERE owner_org = ? AND member_type = ? AND member_id = ?";
    pub const DOMAIN_STATE: &'static str = "SELECT authority_version, status, owner_org FROM control.security_domain_authority \
         WHERE domain_id = ? AND record_kind = ? AND record_id = ?";
    pub const ORG_ROLE: &'static str = "SELECT role, authority_version FROM control.org_authority_by_account \
         WHERE account_id = ? AND org_id = ?";
    pub const ORG_STATE_VERSION: &'static str = "SELECT authority_version FROM control.organization_authority \
         WHERE org_id = ? AND record_kind = ? AND record_id = ?";
    pub const PLATFORM_ADMIN: &'static str =
        "SELECT is_admin FROM control.accounts WHERE account_id = ?";
    pub const AUDIT_EVENT: &'static str = "INSERT INTO audit.memory_access_events \
         (tenant_id, year_month, event_id, event_type, actor, payload) VALUES (?, ?, ?, ?, ?, ?)";
}

/// `(account, tenant) → answer`, valid for [`CACHE_TTL`].
#[derive(Debug, Default)]
pub struct AccessCache {
    entries: HashMap<(Uuid, Uuid), (Instant, AccountAccess)>,
}

impl AccessCache {
    pub fn get(&self, key: (Uuid, Uuid), now: Instant) -> Option<AccountAccess> {
        self.entries
            .get(&key)
            .filter(|(at, _)| now.saturating_duration_since(*at) < CACHE_TTL)
            .map(|(_, access)| *access)
    }

    /// Store an answer. Bounded: when full, expired entries go first, and if
    /// none had expired the cache is emptied (every entry re-read once).
    pub fn put(&mut self, key: (Uuid, Uuid), access: AccountAccess, now: Instant) {
        if self.entries.len() >= CACHE_CAPACITY && !self.entries.contains_key(&key) {
            self.entries
                .retain(|_, (at, _)| now.saturating_duration_since(*at) < CACHE_TTL);
            if self.entries.len() >= CACHE_CAPACITY {
                tracing::warn!(
                    capacity = CACHE_CAPACITY,
                    "grant cache full of live entries; emptying it"
                );
                self.entries.clear();
            }
        }
        self.entries.insert(key, (now, access));
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// The values bound to [`ContractQueries::AUDIT_EVENT`], minus the event id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRow {
    pub tenant_id: Uuid,
    pub year_month: String,
    pub event_type: &'static str,
    pub actor: String,
    pub payload: String,
}

/// Build the `tenant.superadmin_access` row: partitioned by the tenant and
/// the UTC month, `actor = account:<uuid>`, and a payload naming the tenant,
/// the operation and the assertion's `jti` (contract "The one write").
pub fn audit_row(event: &SuperadminAccessEvent, at: DateTime<Utc>) -> AuditRow {
    AuditRow {
        tenant_id: event.tenant_id,
        year_month: format!("{:04}-{:02}", at.year(), at.month()),
        event_type: SUPERADMIN_ACCESS,
        actor: format!("account:{}", event.account_id),
        payload: serde_json::json!({
            "contract": GRANT_CONTRACT_NAME,
            "tenant_id": event.tenant_id,
            "account_id": event.account_id,
            "operation": event.operation,
            "jti": event.jti,
            "device": event.device,
            "source": "ferrosa-memory",
            "occurred_at": at.to_rfc3339(),
        })
        .to_string(),
    }
}

/// Why resolving the caller's standing failed.
enum StandingError {
    Unavailable(String),
    Corrupt(String),
}

impl From<anyhow::Error> for StandingError {
    fn from(error: anyhow::Error) -> Self {
        StandingError::Unavailable(error.to_string())
    }
}

/// The reader. See the module docs.
pub struct CqlControlPlaneGrants {
    /// How to (re)connect; `None` for a reader over an injected session.
    connect: Option<(FerrosaCqlConfig, String, String)>,
    session: tokio::sync::Mutex<Option<Arc<CqlSession>>>,
    cache: std::sync::Mutex<AccessCache>,
    node_id: [u8; 6],
}

impl std::fmt::Debug for CqlControlPlaneGrants {
    /// Never prints the password.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CqlControlPlaneGrants")
            .field(
                "contact_points",
                &self.connect.as_ref().map(|(c, _, _)| &c.contact_points),
            )
            .field("username", &self.connect.as_ref().map(|(_, u, _)| u))
            .finish_non_exhaustive()
    }
}

impl CqlControlPlaneGrants {
    /// A reader connecting as `username` to `config`'s cluster. Does not
    /// connect yet.
    pub fn new(config: FerrosaCqlConfig, username: String, password: String) -> Self {
        Self {
            connect: Some((config, username, password)),
            session: tokio::sync::Mutex::new(None),
            cache: std::sync::Mutex::new(AccessCache::default()),
            node_id: rand::random(),
        }
    }

    /// A reader over an already-open session, which it never replaces.
    pub fn with_session(session: Arc<CqlSession>) -> Self {
        Self {
            connect: None,
            session: tokio::sync::Mutex::new(Some(session)),
            cache: std::sync::Mutex::new(AccessCache::default()),
            node_id: rand::random(),
        }
    }

    async fn session(&self) -> Result<Arc<CqlSession>, GrantsUnavailable> {
        let mut guard = self.session.lock().await;
        if let Some(session) = guard.as_ref() {
            return Ok(Arc::clone(session));
        }
        let Some((config, username, password)) = &self.connect else {
            return Err(GrantsUnavailable(
                "the grant reader's injected session was dropped after a failure".into(),
            ));
        };
        let session = crate::cql_storage::connect_session(config, username, password)
            .await
            .map_err(|error| {
                GrantsUnavailable(format!(
                    "connecting to the control plane as {username}: {error}"
                ))
            })?;
        tracing::info!(%username, "control-plane grant reader connected");
        *guard = Some(Arc::clone(&session));
        Ok(session)
    }

    /// Drop the session after a failed query, so the next call reconnects.
    async fn forget_session(&self) {
        *self.session.lock().await = None;
    }

    fn cached(&self, key: (Uuid, Uuid)) -> Option<AccountAccess> {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(key, Instant::now())
    }

    fn remember(&self, key: (Uuid, Uuid), access: AccountAccess) {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .put(key, access, Instant::now());
    }

    async fn resolve_all(
        &self,
        account_id: Uuid,
        tenants: &[Uuid],
    ) -> Result<HashMap<Uuid, TenantAccessResult>, GrantsUnavailable> {
        let mut out = HashMap::new();
        let mut pending = Vec::new();
        for tenant in tenants {
            match self.cached((account_id, *tenant)) {
                Some(hit) => {
                    out.insert(*tenant, Ok(hit));
                }
                None => pending.push(*tenant),
            }
        }
        if pending.is_empty() {
            return Ok(out);
        }
        let session = self.session().await?;
        let mut standings: HashMap<Option<Uuid>, Result<ActorStanding, ContractError>> =
            HashMap::new();
        for tenant in pending {
            let result = self
                .resolve_one(&session, account_id, tenant, &mut standings)
                .await;
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    self.forget_session().await;
                    return Err(error);
                }
            };
            if let Ok(access) = &result {
                self.remember((account_id, tenant), *access);
            }
            out.insert(tenant, result);
        }
        Ok(out)
    }

    async fn resolve_one(
        &self,
        session: &CqlSession,
        account_id: Uuid,
        tenant: Uuid,
        standings: &mut HashMap<Option<Uuid>, Result<ActorStanding, ContractError>>,
    ) -> Result<TenantAccessResult, GrantsUnavailable> {
        let unavailable = |error: anyhow::Error| {
            GrantsUnavailable(format!("reading tenant {tenant}'s grant rows: {error}"))
        };
        let state = match read_tenant_state(session, tenant).await {
            Ok(state) => state,
            Err(ReadError::Unavailable(error)) => return Err(unavailable(error)),
            Err(ReadError::Corrupt(reason)) => return Ok(Err(ContractError::Corrupt(reason))),
        };
        let Some(state) = state else {
            return Ok(Err(ContractError::TenantNotFound));
        };
        if state.status != "active" {
            return Ok(Err(ContractError::TenantNotActive(state.status.clone())));
        }
        let grants = match read_tenant_grants(session, tenant).await {
            Ok(grants) => grants,
            Err(ReadError::Unavailable(error)) => return Err(unavailable(error)),
            Err(ReadError::Corrupt(reason)) => return Ok(Err(ContractError::Corrupt(reason))),
        };
        let standing = match standings.get(&state.owner_org) {
            Some(standing) => standing.clone(),
            None => {
                let resolved = match resolve_standing(session, account_id, state.owner_org).await {
                    Ok(standing) => Ok(standing),
                    Err(StandingError::Corrupt(reason)) => Err(ContractError::Corrupt(reason)),
                    Err(StandingError::Unavailable(reason)) => {
                        return Err(GrantsUnavailable(format!(
                            "resolving {account_id}'s standing: {reason}"
                        )));
                    }
                };
                standings.insert(state.owner_org, resolved.clone());
                resolved
            }
        };
        let standing = match standing {
            Ok(standing) => standing,
            Err(refusal) => return Ok(Err(refusal)),
        };
        Ok(account_access(&state, &grants, &standing, Utc::now()))
    }
}

/// Evaluate one tenant for one caller, deciding the super-admin audit from
/// the caller's standing whenever the access will be served, whatever basis
/// serves it.
fn account_access(
    state: &ContractTenantRow,
    grants: &[ContractGrantRow],
    standing: &ActorStanding,
    now: DateTime<Utc>,
) -> TenantAccessResult {
    evaluate_contract(Some(state), grants, standing, now).map(|access| AccountAccess {
        audit_required: access.is_some() && requires_superadmin_audit(state, standing),
        access,
    })
}

enum ReadError {
    Unavailable(anyhow::Error),
    Corrupt(String),
}

impl From<anyhow::Error> for ReadError {
    fn from(error: anyhow::Error) -> Self {
        ReadError::Unavailable(error)
    }
}

async fn query(
    session: &CqlSession,
    statement: &str,
    values: impl scylla::serialize::row::SerializeRow,
) -> anyhow::Result<(ColMap, Vec<scylla::frame::response::result::Row>)> {
    #[allow(deprecated)]
    let result = session.query_unpaged(statement, values).await?;
    let col_map = build_col_map(result.col_specs());
    Ok((col_map, result.rows_or_empty()))
}

fn corrupt(what: &str, error: anyhow::Error) -> ReadError {
    ReadError::Corrupt(format!("{what}: {error}"))
}

async fn read_tenant_state(
    session: &CqlSession,
    tenant: Uuid,
) -> Result<Option<ContractTenantRow>, ReadError> {
    let (map, rows) = query(
        session,
        ContractQueries::TENANT_STATE,
        (tenant, STATE, Uuid::nil()),
    )
    .await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let get = |name: &str| -> Result<_, ReadError> {
        cql_get::<Option<String>>(row, &map, name)
            .map_err(|e| corrupt("tenant state", e))?
            .ok_or_else(|| ReadError::Corrupt(format!("tenant state {name} is null")))
    };
    Ok(Some(ContractTenantRow {
        authority_version: cql_get(row, &map, "authority_version")
            .map_err(|e| corrupt("tenant state", e))?,
        revocation_epoch: cql_get::<Option<i64>>(row, &map, "revocation_epoch")
            .map_err(|e| corrupt("tenant state", e))?
            .unwrap_or(0),
        status: get("status")?,
        kind: get("kind")?,
        owner_org: cql_get(row, &map, "owner_org").map_err(|e| corrupt("tenant state", e))?,
        owner_account: cql_get(row, &map, "owner_account")
            .map_err(|e| corrupt("tenant state", e))?,
        grant_count: cql_get::<Option<i32>>(row, &map, "grant_count")
            .map_err(|e| corrupt("tenant state", e))?
            .ok_or_else(|| ReadError::Corrupt("tenant state grant_count is null".into()))?,
    }))
}

async fn read_tenant_grants(
    session: &CqlSession,
    tenant: Uuid,
) -> Result<Vec<ContractGrantRow>, ReadError> {
    let (map, rows) = query(session, ContractQueries::TENANT_GRANTS, (tenant,)).await?;
    rows.iter()
        .map(|row| {
            Ok(ContractGrantRow {
                principal_type: cql_get(row, &map, "principal_type")
                    .map_err(|e| corrupt("grant row", e))?,
                principal_id: cql_get(row, &map, "principal_id")
                    .map_err(|e| corrupt("grant row", e))?,
                access_right: cql_get::<Option<String>>(row, &map, "access_right")
                    .map_err(|e| corrupt("grant row", e))?
                    .unwrap_or_default(),
                expires_at: cql_get(row, &map, "expires_at")
                    .map_err(|e| corrupt("grant row", e))?,
                authority_version: cql_get::<Option<i64>>(row, &map, "authority_version")
                    .map_err(|e| corrupt("grant row", e))?
                    // A row with no version can never match the state row: stale.
                    .unwrap_or(i64::MIN),
            })
        })
        .collect()
}

/// The caller's standing for a tenant owned by `owner_org` (contract
/// "Resolving the caller"). The platform-admin flag is always read; org
/// role, groups and domains only for an org-owned tenant.
async fn resolve_standing(
    session: &CqlSession,
    account_id: Uuid,
    owner_org: Option<Uuid>,
) -> Result<ActorStanding, StandingError> {
    let mut standing = ActorStanding::account(account_id);
    standing.platform_admin = platform_admin(session, account_id).await?;
    let Some(org) = owner_org else {
        return Ok(standing);
    };
    if let Some(role) = org_role(session, account_id, org).await? {
        standing.org_roles = BTreeMap::from([(org, role)]);
    }
    standing.groups = groups(session, account_id, org).await?;
    standing.security_domains = domains(session, account_id, org, &standing.groups).await?;
    Ok(standing)
}

async fn platform_admin(session: &CqlSession, account: Uuid) -> Result<bool, StandingError> {
    let (map, rows) = query(session, ContractQueries::PLATFORM_ADMIN, (account,)).await?;
    match rows.first() {
        None => Ok(false),
        Some(row) => Ok(cql_get::<Option<bool>>(row, &map, "is_admin")
            .map_err(|e| StandingError::Corrupt(format!("accounts.is_admin: {e}")))?
            .unwrap_or(false)),
    }
}

/// The account's role in `org`, accepted only when the projection's version
/// equals the org authority's: a stale projection is no role (deny-safe),
/// logged.
async fn org_role(
    session: &CqlSession,
    account: Uuid,
    org: Uuid,
) -> Result<Option<OrgRole>, StandingError> {
    let (map, rows) = query(session, ContractQueries::ORG_ROLE, (account, org)).await?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let role_text: Option<String> =
        cql_get(row, &map, "role").map_err(|e| StandingError::Corrupt(format!("org role: {e}")))?;
    let projected: Option<i64> = cql_get(row, &map, "authority_version")
        .map_err(|e| StandingError::Corrupt(format!("org role version: {e}")))?;
    let (vmap, vrows) = query(
        session,
        ContractQueries::ORG_STATE_VERSION,
        (org, STATE, Uuid::nil()),
    )
    .await?;
    let current: Option<i64> = match vrows.first() {
        Some(vrow) => cql_get(vrow, &vmap, "authority_version")
            .map_err(|e| StandingError::Corrupt(format!("org version: {e}")))?,
        None => None,
    };
    if projected.is_none() || projected != current {
        tracing::warn!(
            account = %account,
            org = %org,
            projected = ?projected,
            current = ?current,
            "org role projection is stale; treating the account as having no role in the org"
        );
        return Ok(None);
    }
    let Some(role_text) = role_text else {
        return Ok(None);
    };
    OrgRole::parse(&role_text)
        .map(Some)
        .map_err(|e| StandingError::Corrupt(e.to_string()))
}

async fn groups(
    session: &CqlSession,
    account: Uuid,
    org: Uuid,
) -> Result<BTreeSet<Uuid>, StandingError> {
    let (map, rows) = query(session, ContractQueries::GROUP_MEMBERSHIPS, (org, account)).await?;
    rows.iter()
        .map(|row| {
            cql_get::<Uuid>(row, &map, "group_id")
                .map_err(|e| StandingError::Corrupt(format!("group membership: {e}")))
        })
        .collect()
}

/// Domains of the account and of each of its groups, each kept only if its
/// state row is active, belongs to `org`, and has the membership row's version.
async fn domains(
    session: &CqlSession,
    account: Uuid,
    org: Uuid,
    groups: &BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>, StandingError> {
    let mut candidates: Vec<(Uuid, Option<i64>)> = Vec::new();
    let members = std::iter::once(("account", account)).chain(groups.iter().map(|g| ("group", *g)));
    for (member_type, member_id) in members {
        let (map, rows) = query(
            session,
            ContractQueries::DOMAIN_MEMBERSHIPS,
            (org, member_type, member_id),
        )
        .await?;
        for row in &rows {
            let domain: Uuid = cql_get(row, &map, "domain_id")
                .map_err(|e| StandingError::Corrupt(format!("domain membership: {e}")))?;
            let version: Option<i64> = cql_get(row, &map, "authority_version")
                .map_err(|e| StandingError::Corrupt(format!("domain membership: {e}")))?;
            candidates.push((domain, version));
        }
    }
    let mut kept = BTreeSet::new();
    for (domain, version) in candidates {
        if domain_is_current(session, domain, org, version).await? {
            kept.insert(domain);
        }
    }
    Ok(kept)
}

async fn domain_is_current(
    session: &CqlSession,
    domain: Uuid,
    org: Uuid,
    membership_version: Option<i64>,
) -> Result<bool, StandingError> {
    let (map, rows) = query(
        session,
        ContractQueries::DOMAIN_STATE,
        (domain, STATE, Uuid::nil()),
    )
    .await?;
    let Some(row) = rows.first() else {
        return Ok(false);
    };
    let corrupt = |e: anyhow::Error| StandingError::Corrupt(format!("domain state: {e}"));
    let version: Option<i64> = cql_get(row, &map, "authority_version").map_err(corrupt)?;
    let status: Option<String> = cql_get(row, &map, "status").map_err(corrupt)?;
    let owner: Option<Uuid> = cql_get(row, &map, "owner_org").map_err(corrupt)?;
    let current = status.as_deref() == Some("active")
        && owner == Some(org)
        && version.is_some()
        && version == membership_version;
    if !current {
        tracing::warn!(
            domain = %domain,
            org = %org,
            "security-domain membership ignored: domain inactive, foreign, or projection stale"
        );
    }
    Ok(current)
}

fn control_kind(raw: &str) -> Option<ControlTenantKind> {
    match raw {
        "personal" => Some(ControlTenantKind::Personal),
        "org" => Some(ControlTenantKind::Org),
        "group" => Some(ControlTenantKind::Group),
        "security_domain" => Some(ControlTenantKind::SecurityDomain),
        _ => None,
    }
}

fn control_status(raw: &str) -> Option<ControlTenantStatus> {
    match raw {
        "pending" => Some(ControlTenantStatus::Pending),
        "active" => Some(ControlTenantStatus::Active),
        "archived" => Some(ControlTenantStatus::Archived),
        _ => None,
    }
}

impl ControlPlaneGrants for CqlControlPlaneGrants {
    fn account_access<'a>(
        &'a self,
        account_id: Uuid,
        tenants: &'a [Uuid],
    ) -> BoxFuture<'a, Result<HashMap<Uuid, TenantAccessResult>, GrantsUnavailable>> {
        Box::pin(self.resolve_all(account_id, tenants))
    }

    fn tenant_records<'a>(
        &'a self,
        tenants: &'a [Uuid],
    ) -> BoxFuture<'a, Result<HashMap<Uuid, ControlTenant>, GrantsUnavailable>> {
        Box::pin(async move {
            let session = self.session().await?;
            let mut out = HashMap::new();
            for tenant in tenants {
                let state = match read_tenant_state(&session, *tenant).await {
                    Ok(state) => state,
                    Err(ReadError::Unavailable(error)) => {
                        self.forget_session().await;
                        return Err(GrantsUnavailable(format!(
                            "reading tenant {tenant}'s state: {error}"
                        )));
                    }
                    Err(ReadError::Corrupt(reason)) => {
                        tracing::error!(tenant = %tenant, %reason, "tenant state row is corrupt; treated as no record");
                        continue;
                    }
                };
                let Some(state) = state else { continue };
                match (control_kind(&state.kind), control_status(&state.status)) {
                    (Some(kind), Some(status)) => {
                        out.insert(*tenant, ControlTenant { kind, status });
                    }
                    _ => tracing::error!(
                        tenant = %tenant,
                        kind = %state.kind,
                        status = %state.status,
                        "tenant state has a kind or status outside the contract; treated as no record"
                    ),
                }
            }
            Ok(out)
        })
    }

    fn append_superadmin_audit<'a>(
        &'a self,
        event: &'a SuperadminAccessEvent,
    ) -> BoxFuture<'a, Result<(), GrantsUnavailable>> {
        Box::pin(async move {
            let session = self.session().await?;
            let row = audit_row(event, Utc::now());
            let event_id = scylla::frame::value::CqlTimeuuid::from(Uuid::now_v1(&self.node_id));
            #[allow(deprecated)]
            let written = session
                .query_unpaged(
                    ContractQueries::AUDIT_EVENT,
                    (
                        row.tenant_id,
                        row.year_month,
                        event_id,
                        row.event_type,
                        row.actor,
                        row.payload,
                    ),
                )
                .await;
            if let Err(error) = written {
                self.forget_session().await;
                return Err(GrantsUnavailable(format!(
                    "writing audit.memory_access_events: {error}"
                )));
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_plane_grants::TenantRight;
    use crate::grant_contract::{AccessBasis, TenantAccess};

    fn access(right: TenantRight) -> AccountAccess {
        AccountAccess {
            access: Some(TenantAccess {
                right,
                basis: AccessBasis::Grant,
            }),
            audit_required: false,
        }
    }

    #[test]
    fn a_cached_answer_lives_thirty_seconds() {
        let mut cache = AccessCache::default();
        let key = (Uuid::new_v4(), Uuid::new_v4());
        let t0 = Instant::now();
        cache.put(key, access(TenantRight::Read), t0);
        assert_eq!(
            cache.get(key, t0 + Duration::from_secs(29)),
            Some(access(TenantRight::Read))
        );
        assert_eq!(cache.get(key, t0 + CACHE_TTL), None, "30 s is the bound");
        assert_eq!(cache.get((key.0, Uuid::new_v4()), t0), None);
    }

    #[test]
    fn the_cache_is_bounded_and_drops_expired_entries_first() {
        let mut cache = AccessCache::default();
        let t0 = Instant::now();
        for _ in 0..CACHE_CAPACITY {
            cache.put(
                (Uuid::new_v4(), Uuid::new_v4()),
                access(TenantRight::Read),
                t0,
            );
        }
        assert_eq!(cache.len(), CACHE_CAPACITY);
        // All expired: inserting evicts them and keeps the new one.
        let later = t0 + CACHE_TTL + Duration::from_secs(1);
        let key = (Uuid::new_v4(), Uuid::new_v4());
        cache.put(key, access(TenantRight::Write), later);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(key, later), Some(access(TenantRight::Write)));
        // All live: the cache is emptied rather than growing past its bound.
        for _ in 0..CACHE_CAPACITY {
            cache.put(
                (Uuid::new_v4(), Uuid::new_v4()),
                access(TenantRight::Read),
                later,
            );
        }
        cache.put(
            (Uuid::new_v4(), Uuid::new_v4()),
            access(TenantRight::Read),
            later,
        );
        assert!(cache.len() <= CACHE_CAPACITY);
    }

    fn personal_tenant(owner: Uuid, grant_count: i32) -> ContractTenantRow {
        ContractTenantRow {
            authority_version: 1,
            revocation_epoch: 1,
            status: "active".into(),
            kind: "personal".into(),
            owner_org: None,
            owner_account: Some(owner),
            grant_count,
        }
    }

    /// The reader's answer for a super-admin on another account's personal
    /// tenant: the flag alone serves nothing and audits nothing; an explicit
    /// admin grant serves the tenant AND marks it for the audit row that
    /// the gateway writes before serving.
    #[test]
    fn a_superadmin_served_through_a_grant_is_marked_for_audit() {
        let (owner, admin) = (Uuid::new_v4(), Uuid::new_v4());
        let standing = ActorStanding {
            platform_admin: true,
            ..ActorStanding::account(admin)
        };
        let now = Utc::now();
        assert_eq!(
            account_access(&personal_tenant(owner, 0), &[], &standing, now),
            Ok(AccountAccess {
                access: None,
                audit_required: false,
            })
        );
        let grant = ContractGrantRow {
            principal_type: "account".into(),
            principal_id: admin.to_string(),
            access_right: "admin".into(),
            expires_at: None,
            authority_version: 1,
        };
        assert_eq!(
            account_access(&personal_tenant(owner, 1), &[grant], &standing, now),
            Ok(AccountAccess {
                access: Some(TenantAccess {
                    right: TenantRight::Admin,
                    basis: AccessBasis::Grant,
                }),
                audit_required: true,
            })
        );
    }

    #[test]
    fn the_superadmin_audit_row_names_actor_tenant_operation_and_jti() {
        let event = SuperadminAccessEvent {
            tenant_id: Uuid::new_v4(),
            account_id: Uuid::new_v4(),
            operation: "tools/call:search".into(),
            jti: Uuid::new_v4(),
            device: Some("dev-1".into()),
        };
        let at = DateTime::parse_from_rfc3339("2026-10-16T01:02:03Z")
            .unwrap()
            .with_timezone(&Utc);
        let row = audit_row(&event, at);
        assert_eq!(row.tenant_id, event.tenant_id);
        assert_eq!(row.year_month, "2026-10");
        assert_eq!(row.event_type, "tenant.superadmin_access");
        assert_eq!(row.actor, format!("account:{}", event.account_id));
        let payload: serde_json::Value = serde_json::from_str(&row.payload).unwrap();
        assert_eq!(payload["operation"], "tools/call:search");
        assert_eq!(payload["jti"], event.jti.to_string());
        assert_eq!(payload["tenant_id"], event.tenant_id.to_string());
        assert_eq!(payload["contract"], GRANT_CONTRACT_NAME);
    }

    /// The queries are the contract's, character for character where it
    /// matters: the tables and key columns the role is granted on.
    #[test]
    fn queries_read_only_the_contract_tables_and_write_only_the_audit_table() {
        let reads = [
            ContractQueries::TENANT_STATE,
            ContractQueries::TENANT_GRANTS,
            ContractQueries::GROUP_MEMBERSHIPS,
            ContractQueries::DOMAIN_MEMBERSHIPS,
            ContractQueries::DOMAIN_STATE,
            ContractQueries::ORG_ROLE,
            ContractQueries::ORG_STATE_VERSION,
            ContractQueries::PLATFORM_ADMIN,
        ];
        let contract_tables = [
            "control.memory_tenant_authority",
            "control.memory_tenant_grants",
            "control.memory_tenant_grants_by_principal",
            "control.actor_group_members_by_principal",
            "control.security_domain_members_by_principal",
            "control.security_domain_authority",
            "control.org_authority_by_account",
            "control.organization_authority",
            "control.accounts",
        ];
        for q in reads {
            assert!(q.starts_with("SELECT "), "{q}");
            assert!(
                contract_tables
                    .iter()
                    .any(|t| q.contains(&format!("FROM {t} "))),
                "{q} must read a contract table"
            );
        }
        assert!(
            ContractQueries::AUDIT_EVENT.starts_with("INSERT INTO audit.memory_access_events ")
        );
    }
}
