//! `memory-tenant-grants/v1`: this server's port of the control plane's grant
//! evaluator (enterprise memory tenants; contract
//! `ferrosa-dbaas/specs/memory-tenant-grant-contract.md`).
//!
//! Last revised: 2026-10-30
//! Last changed: The platform-admin flag no longer yields content, and the
//! super-admin audit follows the caller's standing, not the winning basis.
//!
//! The control plane owns tenants and grants; this server re-checks every
//! gateway request against the same rows (design decision D-Q3). The rules
//! here must give the control plane's answer on every case of the shared
//! parity fixture (`tests/fixtures/memory-tenant-grants-v1.parity.json`, also
//! checked into ferrosa-dbaas); `tests/grant_contract_parity.rs` enforces it.
//!
//! Evaluation fails CLOSED with a named error on any row it cannot trust:
//! a grant row built from another `authority_version` than the state row
//! (`grant_projection_stale`), a row count that differs from `grant_count`
//! (`grant_projection_incomplete`), or a value outside the contract's
//! vocabulary (`grant_contract_corrupt`). A partial grant set is never
//! evaluated.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::control_plane_grants::TenantRight;

/// The contract this server speaks. A breaking change on the control-plane
/// side ships as `/v2`; this constant moves only with a code change here.
pub const GRANT_CONTRACT_NAME: &str = "memory-tenant-grants/v1";

/// The plain columns of a tenant's state row in
/// `control.memory_tenant_authority` (`record_kind = 'state'`, nil `record_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractTenantRow {
    pub authority_version: i64,
    pub revocation_epoch: i64,
    pub status: String,
    pub kind: String,
    pub owner_org: Option<Uuid>,
    pub owner_account: Option<Uuid>,
    pub grant_count: i32,
}

/// One `control.memory_tenant_grants` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractGrantRow {
    pub principal_type: String,
    /// Account/group/domain UUID text, or `<owner org uuid>/<role>`.
    pub principal_id: String,
    pub access_right: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub authority_version: i64,
}

/// An organization role, ordered `viewer < operator < admin < owner`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OrgRole {
    Viewer,
    Operator,
    Admin,
    Owner,
}

impl OrgRole {
    pub fn parse(raw: &str) -> Result<Self, ContractError> {
        match raw {
            "viewer" => Ok(OrgRole::Viewer),
            "operator" => Ok(OrgRole::Operator),
            "admin" => Ok(OrgRole::Admin),
            "owner" => Ok(OrgRole::Owner),
            other => Err(ContractError::Corrupt(format!(
                "unknown organization role {other:?}"
            ))),
        }
    }
}

/// Server-resolved facts about the acting account, read from the contract's
/// principal tables. Never client input.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ActorStanding {
    pub account_id: Uuid,
    pub org_roles: BTreeMap<Uuid, OrgRole>,
    pub groups: BTreeSet<Uuid>,
    pub security_domains: BTreeSet<Uuid>,
    /// `control.accounts.is_admin`, the dbaas platform-admin flag. It grants
    /// NO content right (metadata only, Q-CONTRA-09); it is the only
    /// super-admin standing these rows express, so it triggers the audit of
    /// any access to another account's personal tenant
    /// ([`requires_superadmin_audit`]).
    pub platform_admin: bool,
}

impl ActorStanding {
    pub fn account(account_id: Uuid) -> Self {
        Self {
            account_id,
            ..Self::default()
        }
    }
}

/// Why an actor holds its right.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AccessBasis {
    PersonalOwner,
    Grant,
    OrgManager,
}

impl AccessBasis {
    pub fn as_str(self) -> &'static str {
        match self {
            AccessBasis::PersonalOwner => "personal_owner",
            AccessBasis::Grant => "grant",
            AccessBasis::OrgManager => "org_manager",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "personal_owner" => Some(AccessBasis::PersonalOwner),
            "grant" => Some(AccessBasis::Grant),
            "org_manager" => Some(AccessBasis::OrgManager),
            _ => None,
        }
    }
}

/// An actor's effective right on a tenant and the basis it rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TenantAccess {
    pub right: TenantRight,
    pub basis: AccessBasis,
}

/// Why the contract refused to evaluate. Every variant denies.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ContractError {
    #[error("tenant is not registered in the control plane")]
    TenantNotFound,
    #[error("tenant is {0}, not active")]
    TenantNotActive(String),
    #[error("grant projection is stale: state version {expected}, row version {found}")]
    ProjectionStale { expected: i64, found: i64 },
    #[error("grant projection is incomplete: expected {expected} rows, found {found}")]
    ProjectionIncomplete { expected: i32, found: usize },
    #[error("contract row is corrupt: {0}")]
    Corrupt(String),
}

impl ContractError {
    /// The stable code the contract names for this refusal.
    pub fn code(&self) -> &'static str {
        match self {
            ContractError::TenantNotFound => "tenant_not_found",
            ContractError::TenantNotActive(_) => "tenant_not_active",
            ContractError::ProjectionStale { .. } => "grant_projection_stale",
            ContractError::ProjectionIncomplete { .. } => "grant_projection_incomplete",
            ContractError::Corrupt(_) => "grant_contract_corrupt",
        }
    }
}

/// Evaluate the caller's access to one tenant from contract rows.
/// `Ok(None)` is "no access".
pub fn evaluate_contract(
    tenant: Option<&ContractTenantRow>,
    grants: &[ContractGrantRow],
    standing: &ActorStanding,
    now: DateTime<Utc>,
) -> Result<Option<TenantAccess>, ContractError> {
    let tenant = tenant.ok_or(ContractError::TenantNotFound)?;
    if tenant.status != "active" {
        return Err(ContractError::TenantNotActive(tenant.status.clone()));
    }
    if let Some(row) = grants
        .iter()
        .find(|row| row.authority_version != tenant.authority_version)
    {
        return Err(ContractError::ProjectionStale {
            expected: tenant.authority_version,
            found: row.authority_version,
        });
    }
    if usize::try_from(tenant.grant_count).ok() != Some(grants.len()) {
        return Err(ContractError::ProjectionIncomplete {
            expected: tenant.grant_count,
            found: grants.len(),
        });
    }
    let kind = TenantKindText::parse(&tenant.kind)?;
    let parsed = grants
        .iter()
        .map(|row| parse_grant(row, tenant.owner_org))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(fold_access(kind, tenant, &parsed, standing, now))
}

/// Whether serving `tenant` to `standing` must be audited first: a caller
/// with super-admin standing reaching a personal tenant that is not their
/// own (D-Q4, Q-AUTHZ-01). It depends on the caller and the tenant only,
/// never on the grants or on which basis served the access, so an explicit
/// grant can never switch the audit off (GAP-110). Ask it only of an access
/// that will be served.
pub fn requires_superadmin_audit(tenant: &ContractTenantRow, standing: &ActorStanding) -> bool {
    tenant.kind == "personal"
        && standing.platform_admin
        && tenant.owner_account != Some(standing.account_id)
}

/// The contract's tenant kinds; only "personal or not" affects access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TenantKindText {
    Personal,
    Shared,
}

impl TenantKindText {
    fn parse(raw: &str) -> Result<Self, ContractError> {
        match raw {
            "personal" => Ok(TenantKindText::Personal),
            "org" | "group" | "security_domain" => Ok(TenantKindText::Shared),
            other => Err(ContractError::Corrupt(format!("unknown kind {other:?}"))),
        }
    }
}

/// Who a grant row is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Principal {
    Account(Uuid),
    Group(Uuid),
    SecurityDomain(Uuid),
    /// That role or higher in the tenant's owning org.
    OrgRole(OrgRole),
}

type ParsedGrant = (Principal, TenantRight, Option<DateTime<Utc>>);

fn parse_grant(
    row: &ContractGrantRow,
    owner_org: Option<Uuid>,
) -> Result<ParsedGrant, ContractError> {
    let uuid = || {
        Uuid::parse_str(&row.principal_id).map_err(|e| {
            ContractError::Corrupt(format!(
                "{} principal id {:?}: {e}",
                row.principal_type, row.principal_id
            ))
        })
    };
    let principal = match row.principal_type.as_str() {
        "account" => Principal::Account(uuid()?),
        "group" => Principal::Group(uuid()?),
        "security_domain" => Principal::SecurityDomain(uuid()?),
        "org_role" => {
            let (org, role) = row.principal_id.split_once('/').ok_or_else(|| {
                ContractError::Corrupt(format!("org_role id {:?}", row.principal_id))
            })?;
            if owner_org.map(|o| o.to_string()).as_deref() != Some(org) {
                return Err(ContractError::Corrupt(format!(
                    "org_role row {:?} does not belong to the owning org",
                    row.principal_id
                )));
            }
            Principal::OrgRole(OrgRole::parse(role)?)
        }
        other => {
            return Err(ContractError::Corrupt(format!(
                "unknown principal type {other:?}"
            )));
        }
    };
    let right = TenantRight::parse(&row.access_right).ok_or_else(|| {
        ContractError::Corrupt(format!("unknown access right {:?}", row.access_right))
    })?;
    Ok((principal, right, row.expires_at))
}

fn matches(standing: &ActorStanding, principal: &Principal, owner_org: Option<Uuid>) -> bool {
    match principal {
        Principal::Account(id) => *id == standing.account_id,
        Principal::Group(id) => standing.groups.contains(id),
        Principal::SecurityDomain(id) => standing.security_domains.contains(id),
        Principal::OrgRole(required) => owner_org
            .and_then(|org| standing.org_roles.get(&org))
            .is_some_and(|held| held >= required),
    }
}

/// The control plane's `fold_access`, rule for rule (contract §Evaluating 3).
///
/// The platform-admin flag is deliberately not a basis: a platform admin
/// sees metadata only (Q-CONTRA-09). The decided enterprise super-admin
/// basis (audited admin on its OWN enterprise's tenants) is not granted
/// either, and fails closed: the contract rows name no enterprise on a
/// tenant and no "super-admin of enterprise E" standing on an account, so
/// nothing here can scope it.
fn fold_access(
    kind: TenantKindText,
    tenant: &ContractTenantRow,
    grants: &[ParsedGrant],
    standing: &ActorStanding,
    now: DateTime<Utc>,
) -> Option<TenantAccess> {
    let personal = kind == TenantKindText::Personal;
    let admin = |basis| {
        Some(TenantAccess {
            right: TenantRight::Admin,
            basis,
        })
    };
    if personal && tenant.owner_account == Some(standing.account_id) {
        return admin(AccessBasis::PersonalOwner);
    }
    let granted = grants
        .iter()
        .filter(|(_, _, expires_at)| expires_at.is_none_or(|at| at > now))
        .filter(|(principal, _, _)| matches(standing, principal, tenant.owner_org))
        .map(|(_, right, _)| *right)
        .max();
    if granted == Some(TenantRight::Admin) {
        return admin(AccessBasis::Grant);
    }
    let manages_owner_org = tenant.owner_org.is_some_and(|org| {
        matches!(
            standing.org_roles.get(&org),
            Some(OrgRole::Owner | OrgRole::Admin)
        )
    });
    if !personal && manages_owner_org {
        return admin(AccessBasis::OrgManager);
    }
    granted.map(|right| TenantAccess {
        right,
        basis: AccessBasis::Grant,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn personal(owner: Uuid) -> ContractTenantRow {
        ContractTenantRow {
            authority_version: 1,
            revocation_epoch: 1,
            status: "active".into(),
            kind: "personal".into(),
            owner_org: None,
            owner_account: Some(owner),
            grant_count: 0,
        }
    }

    /// Only a caller with super-admin standing on someone ELSE's personal
    /// tenant is audited; the decision reads the caller and the tenant only.
    #[test]
    fn superadmin_audit_is_required_only_on_anothers_personal_tenant() {
        let (owner, admin) = (Uuid::new_v4(), Uuid::new_v4());
        assert!(requires_superadmin_audit(
            &personal(owner),
            &platform_admin(admin)
        ));
        assert!(!requires_superadmin_audit(
            &personal(owner),
            &platform_admin(owner)
        ));
        let mut org = personal(owner);
        org.kind = "org".into();
        assert!(!requires_superadmin_audit(&org, &platform_admin(admin)));
        assert!(!requires_superadmin_audit(
            &personal(owner),
            &ActorStanding::account(admin)
        ));
    }

    fn platform_admin(account: Uuid) -> ActorStanding {
        ActorStanding {
            platform_admin: true,
            ..ActorStanding::account(account)
        }
    }

    fn account_grant(account: Uuid, right: &str) -> ContractGrantRow {
        ContractGrantRow {
            principal_type: "account".into(),
            principal_id: account.to_string(),
            access_right: right.into(),
            expires_at: None,
            authority_version: 1,
        }
    }

    /// The platform-admin flag alone is metadata only: no content right on
    /// an org tenant it holds no role or grant in (Q-CONTRA-09).
    #[test]
    fn platform_admin_flag_gives_no_content_on_an_unrelated_org_tenant() {
        let mut tenant = personal(Uuid::new_v4());
        tenant.kind = "org".into();
        tenant.owner_account = None;
        tenant.owner_org = Some(Uuid::new_v4());
        let access = evaluate_contract(
            Some(&tenant),
            &[],
            &platform_admin(Uuid::new_v4()),
            Utc::now(),
        );
        assert_eq!(access, Ok(None));
    }

    /// Nor on another account's personal tenant.
    #[test]
    fn platform_admin_flag_gives_no_content_on_anothers_personal_tenant() {
        let access = evaluate_contract(
            Some(&personal(Uuid::new_v4())),
            &[],
            &platform_admin(Uuid::new_v4()),
            Utc::now(),
        );
        assert_eq!(access, Ok(None));
    }

    /// A super-admin served another account's personal tenant through an
    /// explicit admin grant is still audited: the grant never switches the
    /// audit off (GAP-110).
    #[test]
    fn superadmin_with_an_admin_grant_on_anothers_personal_tenant_is_audited() {
        let (owner, admin) = (Uuid::new_v4(), Uuid::new_v4());
        let mut tenant = personal(owner);
        tenant.grant_count = 1;
        let access = evaluate_contract(
            Some(&tenant),
            &[account_grant(admin, "admin")],
            &platform_admin(admin),
            Utc::now(),
        )
        .unwrap()
        .expect("the grant serves the tenant");
        assert_eq!(
            access,
            TenantAccess {
                right: TenantRight::Admin,
                basis: AccessBasis::Grant,
            }
        );
        assert!(requires_superadmin_audit(&tenant, &platform_admin(admin)));
    }

    /// A value outside the contract's vocabulary is refused, never guessed at.
    #[test]
    fn rows_outside_the_vocabulary_are_corrupt() {
        let org = Uuid::new_v4();
        let user = Uuid::new_v4();
        let tenant = ContractTenantRow {
            authority_version: 2,
            revocation_epoch: 1,
            status: "active".into(),
            kind: "org".into(),
            owner_org: Some(org),
            owner_account: None,
            grant_count: 1,
        };
        let grant = |principal_type: &str, principal_id: String, right: &str| ContractGrantRow {
            principal_type: principal_type.into(),
            principal_id,
            access_right: right.into(),
            expires_at: None,
            authority_version: 2,
        };
        let standing = ActorStanding::account(user);
        let now = Utc::now();
        for (row, needle) in [
            (
                grant("account", user.to_string(), "superuser"),
                "access right",
            ),
            (grant("team", user.to_string(), "read"), "principal type"),
            (
                grant("account", "not-a-uuid".into(), "read"),
                "principal id",
            ),
            (
                grant("org_role", format!("{}/admin", Uuid::new_v4()), "read"),
                "owning org",
            ),
            (
                grant("org_role", format!("{org}/emperor"), "read"),
                "organization role",
            ),
        ] {
            let error = evaluate_contract(Some(&tenant), &[row], &standing, now).unwrap_err();
            assert_eq!(error.code(), "grant_contract_corrupt");
            assert!(error.to_string().contains(needle), "{needle}: {error}");
        }
        let mut odd = tenant.clone();
        odd.kind = "team".into();
        odd.grant_count = 0;
        assert_eq!(
            evaluate_contract(Some(&odd), &[], &standing, now)
                .unwrap_err()
                .code(),
            "grant_contract_corrupt"
        );
    }
}
