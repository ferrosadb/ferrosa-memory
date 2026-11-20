//! The memory server's re-check of a gateway assertion against the control
//! plane's tenant grant rows (enterprise memory tenants, phase M2).
//!
//! Last revised: 2026-10-16
//! Last changed: The interface returns per-tenant access with its basis and
//! the contract's named refusals, and carries the super-admin audit append;
//! the CQL implementation is [`crate::control_plane_cql`].
//!
//! The gateway resolves grants and signs what it resolved. On an enterprise
//! deployment the control plane and the memory keyspace share one Ferrosa
//! cluster, so this server does not have to take the gateway's word for it: it
//! re-reads the control plane's own grant rows and refuses a request whose
//! assertion claims more than they give. That bounds what a buggy gateway, or a
//! stolen signing key, can reach to what the control plane actually granted.
//!
//! ## Failure behaviour
//!
//! Fail CLOSED. When the grant rows cannot be read — the tables are missing,
//! the query fails, or no implementation is wired — every gateway request is
//! refused with `503 control_plane_grants_unavailable`, and the outage is
//! logged on its edges. It is never treated as "no restriction".
//!
//! A server with no gateway principal runs [`UnwiredControlPlaneGrants`],
//! which is exactly that refusal; tenant principals are untouched either way.

use std::collections::HashMap;

use futures_util::future::BoxFuture;
use uuid::Uuid;

/// A right on a tenant. Ordered: `Read < Write < Admin`, so the effective
/// right over several grants is their maximum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TenantRight {
    Read,
    Write,
    Admin,
}

impl TenantRight {
    pub fn as_str(self) -> &'static str {
        match self {
            TenantRight::Read => "read",
            TenantRight::Write => "write",
            TenantRight::Admin => "admin",
        }
    }

    /// The contract's `access_right` text. Unknown text is an error.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "read" => Some(TenantRight::Read),
            "write" => Some(TenantRight::Write),
            "admin" => Some(TenantRight::Admin),
            _ => None,
        }
    }
}

/// A tenant's kind in the control plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ControlTenantKind {
    Personal,
    Org,
    Group,
    SecurityDomain,
}

/// A tenant's lifecycle status in the control plane. `Pending` is a record
/// committed but not yet registered on its memory cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ControlTenantStatus {
    Pending,
    Active,
    Archived,
}

/// The part of `control.memory_tenant_authority` this server needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlTenant {
    pub kind: ControlTenantKind,
    pub status: ControlTenantStatus,
}

/// The grant rows could not be read. Always refuses the request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("control-plane grants unavailable: {0}")]
pub struct GrantsUnavailable(pub String);

/// An account's resolved access to one tenant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountAccess {
    /// `None` is "no access".
    pub access: Option<crate::grant_contract::TenantAccess>,
    /// A caller with super-admin standing reaching a personal tenant that is
    /// not their own, by whatever basis: the access must be audited BEFORE it
    /// is served (contract §3.4, Q-AUTHZ-01).
    pub audit_required: bool,
}

/// Per tenant: the access, or the contract's named refusal.
pub type TenantAccessResult = Result<AccountAccess, crate::grant_contract::ContractError>;

/// One `tenant.superadmin_access` audit row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuperadminAccessEvent {
    pub tenant_id: Uuid,
    pub account_id: Uuid,
    /// What was done, e.g. `tools/call:search`.
    pub operation: String,
    pub jti: Uuid,
    pub device: Option<String>,
}

/// Read access to the control plane's tenant records and grant rows, and the
/// memory server's one write: its own super-admin access audit.
pub trait ControlPlaneGrants: Send + Sync + std::fmt::Debug {
    /// `account_id`'s access on each of `tenants`, by the contract's rules
    /// (`memory-tenant-grants/v1`): its own grants, its groups' and security
    /// domains', its org role, personal ownership, and the platform
    /// super-admin flag. Every tenant asked about is in the map.
    fn account_access<'a>(
        &'a self,
        account_id: Uuid,
        tenants: &'a [Uuid],
    ) -> BoxFuture<'a, Result<HashMap<Uuid, TenantAccessResult>, GrantsUnavailable>>;

    /// The control-plane record of each of `tenants`. A tenant missing from
    /// the map has no record.
    fn tenant_records<'a>(
        &'a self,
        tenants: &'a [Uuid],
    ) -> BoxFuture<'a, Result<HashMap<Uuid, ControlTenant>, GrantsUnavailable>>;

    /// Append a `tenant.superadmin_access` row. An `Err` means the access
    /// must not be served.
    fn append_superadmin_audit<'a>(
        &'a self,
        event: &'a SuperadminAccessEvent,
    ) -> BoxFuture<'a, Result<(), GrantsUnavailable>>;
}

/// The implementation when this server has no gateway principal, and so no
/// grant-reader credentials: every call is unavailable, so a gateway request
/// that somehow arrives is refused.
#[derive(Debug, Default)]
pub struct UnwiredControlPlaneGrants;

const UNWIRED: &str = "this memory server has no control-plane grant reader configured \
                       ([control_plane_grants] in the server config), so gateway assertions \
                       cannot be re-checked and are refused";

impl ControlPlaneGrants for UnwiredControlPlaneGrants {
    fn account_access<'a>(
        &'a self,
        _account_id: Uuid,
        _tenants: &'a [Uuid],
    ) -> BoxFuture<'a, Result<HashMap<Uuid, TenantAccessResult>, GrantsUnavailable>> {
        Box::pin(async { Err(GrantsUnavailable(UNWIRED.into())) })
    }

    fn tenant_records<'a>(
        &'a self,
        _tenants: &'a [Uuid],
    ) -> BoxFuture<'a, Result<HashMap<Uuid, ControlTenant>, GrantsUnavailable>> {
        Box::pin(async { Err(GrantsUnavailable(UNWIRED.into())) })
    }

    fn append_superadmin_audit<'a>(
        &'a self,
        _event: &'a SuperadminAccessEvent,
    ) -> BoxFuture<'a, Result<(), GrantsUnavailable>> {
        Box::pin(async { Err(GrantsUnavailable(UNWIRED.into())) })
    }
}

/// Test double: fixed access and records, a forced outage, and a log of the
/// audit rows appended.
#[cfg(any(test, feature = "mock-storage"))]
#[derive(Debug, Default)]
pub struct StaticControlPlaneGrants {
    pub access: std::sync::Mutex<HashMap<(Uuid, Uuid), TenantAccessResult>>,
    pub records: std::sync::Mutex<HashMap<Uuid, ControlTenant>>,
    pub unavailable: std::sync::Mutex<Option<String>>,
    pub audits: std::sync::Mutex<Vec<SuperadminAccessEvent>>,
    pub audit_unavailable: std::sync::Mutex<Option<String>>,
}

#[cfg(any(test, feature = "mock-storage"))]
impl StaticControlPlaneGrants {
    /// `account` holds `right` on `tenant` through a grant.
    pub fn grant(&self, account: Uuid, tenant: Uuid, right: TenantRight) {
        self.set_access(
            account,
            tenant,
            Ok(AccountAccess {
                access: Some(crate::grant_contract::TenantAccess {
                    right,
                    basis: crate::grant_contract::AccessBasis::Grant,
                }),
                audit_required: false,
            }),
        );
    }

    pub fn set_access(&self, account: Uuid, tenant: Uuid, result: TenantAccessResult) {
        self.access
            .lock()
            .expect("access lock")
            .insert((account, tenant), result);
    }

    pub fn record(&self, tenant: Uuid, kind: ControlTenantKind, status: ControlTenantStatus) {
        self.records
            .lock()
            .expect("records lock")
            .insert(tenant, ControlTenant { kind, status });
    }

    pub fn set_unavailable(&self, reason: Option<&str>) {
        *self.unavailable.lock().expect("unavailable lock") = reason.map(str::to_string);
    }

    pub fn set_audit_unavailable(&self, reason: Option<&str>) {
        *self.audit_unavailable.lock().expect("audit lock") = reason.map(str::to_string);
    }

    pub fn audited(&self) -> Vec<SuperadminAccessEvent> {
        self.audits.lock().expect("audits lock").clone()
    }

    fn outage(&self) -> Result<(), GrantsUnavailable> {
        match self.unavailable.lock().expect("unavailable lock").as_ref() {
            Some(reason) => Err(GrantsUnavailable(reason.clone())),
            None => Ok(()),
        }
    }
}

#[cfg(any(test, feature = "mock-storage"))]
impl ControlPlaneGrants for StaticControlPlaneGrants {
    fn account_access<'a>(
        &'a self,
        account_id: Uuid,
        tenants: &'a [Uuid],
    ) -> BoxFuture<'a, Result<HashMap<Uuid, TenantAccessResult>, GrantsUnavailable>> {
        Box::pin(async move {
            self.outage()?;
            let access = self.access.lock().expect("access lock");
            Ok(tenants
                .iter()
                .map(|t| {
                    let result =
                        access
                            .get(&(account_id, *t))
                            .cloned()
                            .unwrap_or(Ok(AccountAccess {
                                access: None,
                                audit_required: false,
                            }));
                    (*t, result)
                })
                .collect())
        })
    }

    fn tenant_records<'a>(
        &'a self,
        tenants: &'a [Uuid],
    ) -> BoxFuture<'a, Result<HashMap<Uuid, ControlTenant>, GrantsUnavailable>> {
        Box::pin(async move {
            self.outage()?;
            let records = self.records.lock().expect("records lock");
            Ok(tenants
                .iter()
                .filter_map(|t| records.get(t).map(|r| (*t, *r)))
                .collect())
        })
    }

    fn append_superadmin_audit<'a>(
        &'a self,
        event: &'a SuperadminAccessEvent,
    ) -> BoxFuture<'a, Result<(), GrantsUnavailable>> {
        Box::pin(async move {
            if let Some(reason) = self.audit_unavailable.lock().expect("audit lock").clone() {
                return Err(GrantsUnavailable(reason));
            }
            self.audits.lock().expect("audits lock").push(event.clone());
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rights_are_ordered_read_write_admin() {
        assert!(TenantRight::Read < TenantRight::Write);
        assert!(TenantRight::Write < TenantRight::Admin);
    }

    /// Without a configured reader, nothing is served to the gateway.
    #[tokio::test]
    async fn the_unwired_reader_refuses_every_call() {
        let unwired = UnwiredControlPlaneGrants;
        let tenant = [Uuid::new_v4()];
        let access = unwired.account_access(Uuid::new_v4(), &tenant).await;
        assert!(
            matches!(access, Err(GrantsUnavailable(ref m)) if m.contains("control_plane_grants"))
        );
        assert!(unwired.tenant_records(&tenant).await.is_err());
        let event = SuperadminAccessEvent {
            tenant_id: tenant[0],
            account_id: Uuid::new_v4(),
            operation: "tools/list".into(),
            jti: Uuid::new_v4(),
            device: None,
        };
        assert!(unwired.append_superadmin_audit(&event).await.is_err());
    }
}
