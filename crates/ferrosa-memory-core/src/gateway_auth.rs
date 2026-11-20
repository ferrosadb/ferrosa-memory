//! Serving a request from the memory gateway (enterprise memory tenants,
//! phase M2).
//!
//! Last revised: 2026-10-30
//! Last changed: The super-admin audit covers access served through an
//! explicit grant too, not only the platform flag.
//!
//! A `kind = "gateway"` principal has no tenant of its own. Each of its
//! requests is served only after, in order, each failure a named error:
//!
//! 1. the `Fmem-Assertion` header verifies ([`crate::gateway_assertion`]) —
//!    else `401 gateway_assertion_invalid`, or `400 read_set_too_large`;
//! 2. the read/write shape is one this server serves: until union reads (M3),
//!    `read = [write]`, or one read tenant with `write = null` — else
//!    `400 multi_tenant_read_unsupported`, never a silently narrowed read set;
//! 3. every tenant in `read ∪ {write}` is `active` in the tenant registry —
//!    else `403 tenant_not_registered` (`503 tenant_registry_unavailable` when
//!    the registry cannot be read);
//! 4. the control plane's own grant rows give the actor at least what the
//!    assertion claims ([`crate::control_plane_grants`]) — else
//!    `403 tenant_grant_mismatch`, logged at ERROR with the `jti`, `sub`,
//!    tenant and both rights (`503 control_plane_grants_unavailable` when the
//!    rows cannot be read: fail closed). The contract's own refusals keep
//!    their names: `403 tenant_not_found` / `tenant_not_active`, and
//!    `503 grant_projection_stale` / `grant_projection_incomplete` /
//!    `grant_contract_corrupt` (each an ERROR: the rows are not evaluated).
//!    System actors are allow-listed instead: the indexer writes only active
//!    org tenants;
//! 5. with `write = null`, only read methods and read tools are served — else
//!    `403 no_write_tenant`;
//! 6. a caller with super-admin standing served someone else's personal
//!    tenant, by whatever basis (an explicit grant included), is audited
//!    (`tenant.superadmin_access` in `audit.memory_access_events`) BEFORE the
//!    request runs — else `503 superadmin_audit_unavailable`.
//!
//! The registrar actor registers tenants through `POST /admin/tenants` and
//! nothing else.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::Value;
use uuid::Uuid;

use crate::auth::FileAuthValidator;
use crate::control_plane_grants::{
    ControlPlaneGrants, ControlTenantKind, ControlTenantStatus, GrantsUnavailable, TenantRight,
};
use crate::embedding::{FailureEdges, OutcomeEdge};
use crate::gateway_assertion::{self, Actor, AssertionError, VerifiedAssertion};
use crate::storage::Storage;
use crate::tenant_registry::{TenantKind, TenantRegistration, TenantStatus, short_id};
use crate::types::{AuditActor, TenantContext};

/// A refused gateway request: the HTTP status line, a stable machine code and
/// a human message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayError {
    pub status: &'static str,
    pub code: &'static str,
    pub message: String,
}

impl GatewayError {
    fn new(status: &'static str, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    fn unauthorized(message: impl Into<String>) -> Self {
        Self::new("401 Unauthorized", "gateway_assertion_invalid", message)
    }

    fn forbidden(code: &'static str, message: impl Into<String>) -> Self {
        Self::new("403 Forbidden", code, message)
    }

    fn unavailable(code: &'static str, message: impl Into<String>) -> Self {
        Self::new("503 Service Unavailable", code, message)
    }

    /// The JSON body every gateway refusal carries.
    pub fn body(&self) -> Value {
        serde_json::json!({ "error": { "code": self.code, "message": self.message } })
    }
}

impl From<AssertionError> for GatewayError {
    fn from(error: AssertionError) -> Self {
        match error {
            AssertionError::Invalid(reason) => GatewayError::unauthorized(reason),
            e @ AssertionError::ReadSetTooLarge(_) => {
                GatewayError::new("400 Bad Request", "read_set_too_large", e.to_string())
            }
        }
    }
}

/// What a verified gateway request may do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestContext {
    /// The tenants this request may read. Exactly one until M3.
    pub read: Vec<Uuid>,
    /// The one tenant this request may write, if any.
    pub write: Option<Uuid>,
    pub actor: Actor,
    pub assertion: VerifiedAssertion,
    /// Tenants this request reaches with super-admin standing on someone
    /// else's personal tenant, whatever basis serves them. Each must be audited
    /// ([`GatewayAuth::audit_superadmin_access`]) before the request is served.
    pub superadmin_audit: Vec<Uuid>,
}

impl RequestContext {
    /// The tenant the request is served as. With M2's shape rule this is the
    /// write tenant, or the single read tenant of a read-only request.
    pub fn tenant_context(&self) -> TenantContext {
        TenantContext {
            tenant_id: self.write.unwrap_or(self.read[0]),
            session_origin: "http".into(),
        }
    }

    /// The actor recorded on this request's audit rows.
    pub fn audit_actor(&self) -> AuditActor {
        AuditActor {
            sub: self.assertion.sub.clone(),
            device: self.assertion.dev.clone(),
            act: self.actor.act().to_string(),
            assertion_jti: self.assertion.jti,
            assertion_iss: self.assertion.iss.clone(),
        }
    }
}

/// Verifies and authorizes gateway requests.
#[derive(Debug)]
pub struct GatewayAuth {
    validator: Arc<FileAuthValidator>,
    grants: Arc<dyn ControlPlaneGrants>,
    registry_edges: FailureEdges,
    grants_edges: FailureEdges,
}

impl GatewayAuth {
    pub fn new(validator: Arc<FileAuthValidator>, grants: Arc<dyn ControlPlaneGrants>) -> Self {
        Self {
            validator,
            grants,
            registry_edges: FailureEdges::default(),
            grants_edges: FailureEdges::default(),
        }
    }

    pub fn validator(&self) -> &FileAuthValidator {
        &self.validator
    }

    fn verify(&self, header: Option<&str>, now: i64) -> Result<VerifiedAssertion, GatewayError> {
        let token = header.ok_or_else(|| {
            GatewayError::unauthorized("a gateway principal must send Fmem-Assertion")
        })?;
        let config = self.validator.gateway_assertion().ok_or_else(|| {
            GatewayError::unauthorized("this server has no [gateway_assertion] configuration")
        })?;
        let verified = gateway_assertion::verify(token, &config, now);
        if let Err(error) = &verified {
            tracing::warn!(%error, "refused a gateway assertion");
        }
        Ok(verified?)
    }

    /// Authorize one `/mcp` request from the gateway.
    pub async fn authorize<S: Storage + ?Sized>(
        &self,
        storage: &S,
        assertion_header: Option<&str>,
        now: i64,
    ) -> Result<RequestContext, GatewayError> {
        let assertion = self.verify(assertion_header, now)?;
        if assertion.actor == Actor::Registrar {
            return Err(GatewayError::forbidden(
                "actor_not_permitted",
                "system:registrar may only register tenants (POST /admin/tenants)",
            ));
        }
        check_single_tenant_shape(&assertion)?;
        let tenants = tenants_named(&assertion);
        self.check_registered(storage, &tenants).await?;
        let superadmin_audit = self.recheck_grants(&assertion).await?;
        Ok(RequestContext {
            read: assertion.read.clone(),
            write: assertion.write,
            actor: assertion.actor.clone(),
            assertion,
            superadmin_audit,
        })
    }

    /// Append the `tenant.superadmin_access` row for every tenant the request
    /// reaches with super-admin standing on someone else's personal tenant.
    /// Called after the operation is known and BEFORE it is served; an `Err`
    /// means the request must be refused.
    pub async fn audit_superadmin_access(
        &self,
        request: &RequestContext,
        operation: &str,
    ) -> Result<(), GatewayError> {
        let Actor::User { account_id } = request.actor else {
            return Ok(());
        };
        for tenant in &request.superadmin_audit {
            let event = crate::control_plane_grants::SuperadminAccessEvent {
                tenant_id: *tenant,
                account_id,
                operation: operation.to_string(),
                jti: request.assertion.jti,
                device: request.assertion.dev.clone(),
            };
            if let Err(error) = self.grants.append_superadmin_audit(&event).await {
                tracing::error!(
                    %error,
                    tenant = %tenant,
                    account = %account_id,
                    jti = %request.assertion.jti,
                    operation,
                    "super-admin access to a personal tenant could not be audited; refused"
                );
                return Err(GatewayError::unavailable(
                    "superadmin_audit_unavailable",
                    format!(
                        "super-admin access to tenant {} must be audited before it is served, \
                         and the audit write failed: {error}",
                        short_id(*tenant)
                    ),
                ));
            }
            tracing::warn!(
                tenant = %tenant,
                account = %account_id,
                jti = %request.assertion.jti,
                operation,
                "super-admin access to a personal tenant (audited)"
            );
        }
        Ok(())
    }

    /// Authorize `POST /admin/tenants` registering `tenant` as `kind`: the
    /// registrar actor, an assertion naming exactly that tenant, and a
    /// control-plane record of that kind that is pending or active.
    pub async fn authorize_registration(
        &self,
        assertion_header: Option<&str>,
        now: i64,
        tenant: Uuid,
        kind: TenantKind,
    ) -> Result<VerifiedAssertion, GatewayError> {
        let assertion = self.verify(assertion_header, now)?;
        if assertion.actor != Actor::Registrar {
            return Err(GatewayError::forbidden(
                "actor_not_permitted",
                format!("{} may not register tenants", assertion.actor.act()),
            ));
        }
        if assertion.write != Some(tenant) || assertion.read != [tenant] {
            return Err(GatewayError::new(
                "400 Bad Request",
                "assertion_tenant_mismatch",
                format!("the assertion must name {tenant} as its only read and write tenant"),
            ));
        }
        let wanted = control_kind(kind).ok_or_else(|| {
            GatewayError::new(
                "400 Bad Request",
                "tenant_kind_invalid",
                "kind must be personal, org, group or security_domain",
            )
        })?;
        let records = self.observe_grants(self.grants.tenant_records(&[tenant]).await)?;
        let record = records
            .get(&tenant)
            .filter(|r| r.status != ControlTenantStatus::Archived)
            .ok_or_else(|| {
                GatewayError::forbidden(
                    "tenant_record_missing",
                    format!(
                        "tenant {} has no pending or active control-plane record",
                        short_id(tenant)
                    ),
                )
            })?;
        if record.kind != wanted {
            return Err(GatewayError::new(
                "409 Conflict",
                "tenant_kind_conflict",
                format!(
                    "the control plane records tenant {} as {:?}, not {}",
                    short_id(tenant),
                    record.kind,
                    kind.as_str()
                ),
            ));
        }
        Ok(assertion)
    }

    /// Rule 3: every named tenant is active in the registry.
    async fn check_registered<S: Storage + ?Sized>(
        &self,
        storage: &S,
        tenants: &[Uuid],
    ) -> Result<(), GatewayError> {
        let mut missing = Vec::new();
        for tenant in tenants {
            let row = storage.tenant_registry_get(*tenant).await;
            let row = match row {
                Ok(row) => row,
                Err(error) => {
                    if self.registry_edges.record(false) == OutcomeEdge::StartedFailing {
                        tracing::error!(%error, "tenant registry unreadable: refusing every gateway request until it recovers");
                    }
                    return Err(GatewayError::unavailable(
                        "tenant_registry_unavailable",
                        format!("the tenant registry could not be read: {error}"),
                    ));
                }
            };
            if !row.as_ref().is_some_and(TenantRegistration::is_active) {
                missing.push(short_id(*tenant));
            }
        }
        if self.registry_edges.record(true) == OutcomeEdge::Recovered {
            tracing::info!("tenant registry readable again: gateway requests are served");
        }
        if missing.is_empty() {
            Ok(())
        } else {
            Err(GatewayError::forbidden(
                "tenant_not_registered",
                format!(
                    "not active in this memory cluster's registry: {}",
                    missing.join(", ")
                ),
            ))
        }
    }

    /// Rule 4: the control plane's own grant rows cover the claim.
    /// Returns the tenants whose access must be audited before serving.
    async fn recheck_grants(
        &self,
        assertion: &VerifiedAssertion,
    ) -> Result<Vec<Uuid>, GatewayError> {
        match &assertion.actor {
            Actor::User { account_id } => self.recheck_user(*account_id, assertion).await,
            Actor::Indexer => self.recheck_indexer(assertion).await.map(|()| Vec::new()),
            Actor::Registrar => Err(GatewayError::forbidden(
                "actor_not_permitted",
                "system:registrar may only register tenants",
            )),
        }
    }

    /// A user needs ≥read on every read tenant and ≥write on the write tenant.
    async fn recheck_user(
        &self,
        account_id: Uuid,
        assertion: &VerifiedAssertion,
    ) -> Result<Vec<Uuid>, GatewayError> {
        let tenants = tenants_named(assertion);
        let access = self.observe_grants(self.grants.account_access(account_id, &tenants).await)?;
        let needs = assertion
            .read
            .iter()
            .map(|t| (*t, TenantRight::Read))
            .chain(assertion.write.map(|t| (t, TenantRight::Write)));
        let mut audit = Vec::new();
        for (tenant, asserted) in needs {
            let resolved = match access.get(&tenant) {
                Some(Ok(resolved)) => *resolved,
                Some(Err(refusal)) => return Err(contract_refusal(assertion, tenant, refusal)),
                None => {
                    return Err(contract_refusal(
                        assertion,
                        tenant,
                        &crate::grant_contract::ContractError::Corrupt(
                            "the grant reader returned no answer for this tenant".into(),
                        ),
                    ));
                }
            };
            let held = resolved.access.map(|a| a.right);
            if held.is_none_or(|held| held < asserted) {
                let held = held.map_or("none", TenantRight::as_str);
                return Err(grant_mismatch(assertion, tenant, asserted.as_str(), held));
            }
            if resolved.audit_required && !audit.contains(&tenant) {
                audit.push(tenant);
            }
        }
        Ok(audit)
    }

    /// The indexer is allow-listed to active org tenants only.
    async fn recheck_indexer(&self, assertion: &VerifiedAssertion) -> Result<(), GatewayError> {
        let tenants = tenants_named(assertion);
        let records = self.observe_grants(self.grants.tenant_records(&tenants).await)?;
        for tenant in tenants {
            let record = records.get(&tenant);
            let is_active_org = record.is_some_and(|r| {
                r.kind == ControlTenantKind::Org && r.status == ControlTenantStatus::Active
            });
            if !is_active_org {
                let held = record.map_or("no control-plane record".to_string(), |r| {
                    format!("{:?}/{:?}", r.kind, r.status)
                });
                return Err(grant_mismatch(
                    assertion,
                    tenant,
                    "active org tenant",
                    &held,
                ));
            }
        }
        Ok(())
    }

    /// Map a grant-reader outcome, logging the outage on its edges. An error
    /// is ALWAYS a refusal.
    fn observe_grants<T>(&self, result: Result<T, GrantsUnavailable>) -> Result<T, GatewayError> {
        match result {
            Ok(value) => {
                if self.grants_edges.record(true) == OutcomeEdge::Recovered {
                    tracing::info!(
                        "control-plane grants readable again: gateway requests are served"
                    );
                }
                Ok(value)
            }
            Err(error) => {
                if self.grants_edges.record(false) == OutcomeEdge::StartedFailing {
                    tracing::error!(
                        %error,
                        "control-plane grants unavailable: refusing every gateway request \
                         (fail closed) until they can be read"
                    );
                }
                Err(GatewayError::unavailable(
                    "control_plane_grants_unavailable",
                    error.to_string(),
                ))
            }
        }
    }
}

/// A refusal the contract named for one tenant. A tenant the control plane
/// does not know or does not serve is `403`; a projection that cannot be
/// trusted (stale, incomplete, corrupt) is `503` and an ERROR, because it is
/// a control-plane fault that must be repaired, not a decision about the user.
fn contract_refusal(
    assertion: &VerifiedAssertion,
    tenant: Uuid,
    refusal: &crate::grant_contract::ContractError,
) -> GatewayError {
    use crate::grant_contract::ContractError;
    let code = refusal.code();
    let message = format!("tenant {}: {refusal}", short_id(tenant));
    match refusal {
        ContractError::TenantNotFound | ContractError::TenantNotActive(_) => {
            GatewayError::forbidden(code, message)
        }
        ContractError::ProjectionStale { .. }
        | ContractError::ProjectionIncomplete { .. }
        | ContractError::Corrupt(_) => {
            tracing::error!(
                code,
                jti = %assertion.jti,
                sub = %assertion.sub,
                tenant = %tenant,
                %refusal,
                "control-plane grant rows cannot be trusted; request refused, not evaluated"
            );
            GatewayError::unavailable(code, message)
        }
    }
}

/// `403 tenant_grant_mismatch`, logged at ERROR every time: a mismatch is a
/// gateway bug, a revocation race longer than the gateway's cache, or a
/// compromised gateway, and each must be visible with the assertion that
/// carried it.
fn grant_mismatch(
    assertion: &VerifiedAssertion,
    tenant: Uuid,
    asserted: &str,
    held: &str,
) -> GatewayError {
    tracing::error!(
        jti = %assertion.jti,
        sub = %assertion.sub,
        act = %assertion.actor.act(),
        tenant = %tenant,
        asserted = %asserted,
        held = %held,
        "gateway assertion exceeds the control-plane grants; request refused"
    );
    GatewayError::forbidden(
        "tenant_grant_mismatch",
        format!(
            "the assertion claims {asserted} on tenant {} for {}, the control plane holds {held}",
            short_id(tenant),
            assertion.sub
        ),
    )
}

/// Rule 2 (M2): `read = [write]`, or one read tenant and no write.
fn check_single_tenant_shape(assertion: &VerifiedAssertion) -> Result<(), GatewayError> {
    let served = match assertion.write {
        Some(write) => assertion.read == [write],
        None => assertion.read.len() == 1,
    };
    if served {
        Ok(())
    } else {
        Err(GatewayError::new(
            "400 Bad Request",
            "multi_tenant_read_unsupported",
            "this memory server serves one tenant per request: read must be [write], or a \
             single tenant when write is null (union reads are not implemented yet)",
        ))
    }
}

/// `read ∪ {write}`, deduplicated, in a stable order.
fn tenants_named(assertion: &VerifiedAssertion) -> Vec<Uuid> {
    let set: BTreeSet<Uuid> = assertion
        .read
        .iter()
        .copied()
        .chain(assertion.write)
        .collect();
    set.into_iter().collect()
}

fn control_kind(kind: TenantKind) -> Option<ControlTenantKind> {
    match kind {
        TenantKind::Personal => Some(ControlTenantKind::Personal),
        TenantKind::Org => Some(ControlTenantKind::Org),
        TenantKind::Group => Some(ControlTenantKind::Group),
        TenantKind::SecurityDomain => Some(ControlTenantKind::SecurityDomain),
        TenantKind::Legacy => None,
    }
}

/// What a registration did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationOutcome {
    pub registration: TenantRegistration,
    /// This call created the row.
    pub created: bool,
    /// This call replaced an adopted `legacy` kind with the control plane's.
    pub promoted_from_legacy: bool,
}

/// Register `tenant` as `kind`, idempotently. See [`GatewayAuth`] for who may.
pub async fn register_tenant<S: Storage + ?Sized>(
    storage: &S,
    tenant: Uuid,
    kind: TenantKind,
    registered_by: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<RegistrationOutcome, GatewayError> {
    let registry_down = |error: anyhow::Error| {
        tracing::error!(%error, tenant = %tenant, "tenant registration failed: registry unreadable");
        GatewayError::unavailable(
            "tenant_registry_unavailable",
            format!("the tenant registry could not be written: {error}"),
        )
    };
    if kind == TenantKind::Legacy {
        return Err(GatewayError::new(
            "400 Bad Request",
            "tenant_kind_invalid",
            "legacy is not a registrable kind",
        ));
    }
    let inserted = storage
        .tenant_registry_insert_if_absent(&TenantRegistration {
            tenant_id: tenant,
            kind,
            status: TenantStatus::Active,
            registered_at: now,
            registered_by: registered_by.to_string(),
        })
        .await
        .map_err(registry_down)?;
    let mut current = inserted.current;
    if inserted.applied {
        tracing::info!(tenant = %tenant, kind = kind.as_str(), registered_by, "tenant registered");
        return Ok(RegistrationOutcome {
            registration: current,
            created: true,
            promoted_from_legacy: false,
        });
    }
    if current.status == TenantStatus::Archived {
        return Err(GatewayError::new(
            "409 Conflict",
            "tenant_archived",
            format!(
                "tenant {} is archived in this memory cluster",
                short_id(tenant)
            ),
        ));
    }
    let mut promoted = false;
    if current.kind == TenantKind::Legacy {
        promoted = storage
            .tenant_registry_promote_legacy(tenant, kind)
            .await
            .map_err(registry_down)?;
        current = storage
            .tenant_registry_get(tenant)
            .await
            .map_err(registry_down)?
            .ok_or_else(|| registry_down(anyhow::anyhow!("row for {tenant} vanished")))?;
        if promoted {
            tracing::info!(tenant = %tenant, kind = kind.as_str(), "adopted tenant given its control-plane kind");
        }
    }
    if current.kind != kind {
        return Err(GatewayError::new(
            "409 Conflict",
            "tenant_kind_conflict",
            format!(
                "tenant {} is registered as {}, not {}",
                short_id(tenant),
                current.kind.as_str(),
                kind.as_str()
            ),
        ));
    }
    Ok(RegistrationOutcome {
        registration: current,
        created: false,
        promoted_from_legacy: promoted,
    })
}

/// Whether a JSON-RPC call may be served without a write tenant.
///
/// An allow-list, so a method this list does not know is refused rather than
/// guessed at: the read-only protocol methods, notifications, and `tools/call`
/// of a tool the registry marks as not writing.
pub fn served_without_write_tenant(method: &str, params: &Value) -> bool {
    match method {
        "initialize"
        | "ping"
        | "tools/list"
        | "resources/list"
        | "resources/read"
        | "resources/templates/list"
        | "prompts/list"
        | "prompts/get" => true,
        "tools/call" => params
            .get("name")
            .and_then(Value::as_str)
            .and_then(|name| crate::dispatch::registry::tools().get(name))
            .is_some_and(|meta| !meta.write),
        other => other.starts_with("notifications/"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_plane_grants::StaticControlPlaneGrants;
    use crate::gateway_assertion::{ASSERTION_TYP, sign_for_test};
    use crate::storage::mock::MockStorage;
    use base64::Engine as _;
    use ed25519_dalek::SigningKey;
    use serde_json::json;
    use std::io::Write as _;

    const NOW: i64 = 1_760_000_000;

    pub(crate) struct Harness {
        pub auth: GatewayAuth,
        pub grants: Arc<StaticControlPlaneGrants>,
        pub storage: MockStorage,
        key: SigningKey,
    }

    impl Harness {
        pub(crate) fn new() -> Self {
            let key = SigningKey::from_bytes(&[7; 32]);
            let public = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(key.verifying_key().to_bytes());
            let mut file = tempfile::NamedTempFile::new().unwrap();
            write!(
                file,
                "[[principal]]\nusername = \"gw\"\npassword_sha256 = \"{}\"\nkind = \"gateway\"\n\n\
                 [gateway_assertion]\nissuer = \"gateway:ent-1\"\naudience = \"memory:cluster-a\"\n\n\
                 [[gateway_assertion.keys]]\nkid = \"k1\"\npublic_key = \"{public}\"\n",
                "0".repeat(64)
            )
            .unwrap();
            let path = file.into_temp_path().keep().unwrap();
            let validator = Arc::new(FileAuthValidator::from_path(path.to_str().unwrap()).unwrap());
            let grants = Arc::new(StaticControlPlaneGrants::default());
            Self {
                auth: GatewayAuth::new(validator, grants.clone()),
                grants,
                storage: MockStorage::new(),
                key,
            }
        }

        pub(crate) fn token(&self, claims: serde_json::Value) -> String {
            sign_for_test(
                &self.key,
                &json!({"alg": "EdDSA", "typ": ASSERTION_TYP, "kid": "k1"}),
                &claims,
            )
        }

        pub(crate) async fn register(&self, tenant: Uuid, status: TenantStatus) {
            self.storage
                .tenant_registry_insert_if_absent(&TenantRegistration {
                    tenant_id: tenant,
                    kind: TenantKind::Personal,
                    status,
                    registered_at: chrono::Utc::now(),
                    registered_by: "test".into(),
                })
                .await
                .unwrap();
        }
    }

    pub(crate) fn user_claims(
        account: Uuid,
        read: &[Uuid],
        write: Option<Uuid>,
    ) -> serde_json::Value {
        json!({
            "iss": "gateway:ent-1", "aud": "memory:cluster-a",
            "iat": NOW, "exp": NOW + 60, "jti": Uuid::new_v4().to_string(),
            "sub": format!("account:{account}"), "dev": "dev-1", "act": "user",
            "read": read.iter().map(Uuid::to_string).collect::<Vec<_>>(),
            "write": write.map(|w| w.to_string()),
        })
    }

    fn system_claims(act: &str, read: &[Uuid], write: Option<Uuid>) -> serde_json::Value {
        let mut c = user_claims(Uuid::new_v4(), read, write);
        c["act"] = json!(act);
        c["sub"] = json!(act);
        c["dev"] = json!(null);
        c
    }

    async fn authorize(
        h: &Harness,
        claims: serde_json::Value,
    ) -> Result<RequestContext, GatewayError> {
        let token = h.token(claims);
        h.auth.authorize(&h.storage, Some(&token), NOW).await
    }

    #[tokio::test]
    async fn a_granted_user_write_is_served_as_the_write_tenant() {
        let h = Harness::new();
        let (account, tenant) = (Uuid::new_v4(), Uuid::new_v4());
        h.register(tenant, TenantStatus::Active).await;
        h.grants.grant(account, tenant, TenantRight::Write);

        let ctx = authorize(&h, user_claims(account, &[tenant], Some(tenant)))
            .await
            .unwrap();
        assert_eq!(ctx.tenant_context().tenant_id, tenant);
        assert_eq!(ctx.write, Some(tenant));
        assert_eq!(
            ctx.actor,
            Actor::User {
                account_id: account
            }
        );
        let actor = ctx.audit_actor();
        assert_eq!(actor.sub, format!("account:{account}"));
        assert_eq!(actor.device.as_deref(), Some("dev-1"));
        assert_eq!(actor.act, "user");
    }

    #[tokio::test]
    async fn a_read_only_request_is_served_as_its_one_read_tenant() {
        let h = Harness::new();
        let (account, tenant) = (Uuid::new_v4(), Uuid::new_v4());
        h.register(tenant, TenantStatus::Active).await;
        h.grants.grant(account, tenant, TenantRight::Read);
        let ctx = authorize(&h, user_claims(account, &[tenant], None))
            .await
            .unwrap();
        assert_eq!(ctx.tenant_context().tenant_id, tenant);
        assert_eq!(ctx.write, None);
    }

    #[tokio::test]
    async fn no_assertion_or_a_bad_one_is_401() {
        let h = Harness::new();
        let missing = h.auth.authorize(&h.storage, None, NOW).await.unwrap_err();
        assert_eq!(missing.code, "gateway_assertion_invalid");
        assert!(missing.status.starts_with("401"));
        let expired = h
            .auth
            .authorize(
                &h.storage,
                Some(&h.token(user_claims(Uuid::new_v4(), &[Uuid::new_v4()], None))),
                NOW + 600,
            )
            .await
            .unwrap_err();
        assert_eq!(expired.code, "gateway_assertion_invalid");
    }

    /// Until union reads land (M3), a read set wider than the write tenant is
    /// refused by name, never served as a silently narrower read.
    #[tokio::test]
    async fn a_multi_tenant_read_is_refused_until_union_reads_exist() {
        let h = Harness::new();
        let account = Uuid::new_v4();
        let (personal, org) = (Uuid::new_v4(), Uuid::new_v4());
        for t in [personal, org] {
            h.register(t, TenantStatus::Active).await;
            h.grants.grant(account, t, TenantRight::Write);
        }
        for claims in [
            user_claims(account, &[personal, org], Some(personal)),
            user_claims(account, &[personal, org], None),
            user_claims(account, &[org], Some(personal)),
        ] {
            let error = authorize(&h, claims).await.unwrap_err();
            assert_eq!(error.code, "multi_tenant_read_unsupported", "{error:?}");
            assert!(error.status.starts_with("400"));
        }
    }

    #[tokio::test]
    async fn an_unregistered_or_archived_tenant_is_403_and_never_dropped() {
        let h = Harness::new();
        let account = Uuid::new_v4();
        let (unknown, archived) = (Uuid::new_v4(), Uuid::new_v4());
        h.register(archived, TenantStatus::Archived).await;
        for tenant in [unknown, archived] {
            h.grants.grant(account, tenant, TenantRight::Write);
            let error = authorize(&h, user_claims(account, &[tenant], Some(tenant)))
                .await
                .unwrap_err();
            assert_eq!(error.code, "tenant_not_registered");
            assert!(
                error.message.contains(&short_id(tenant)),
                "{}",
                error.message
            );
        }
    }

    #[tokio::test]
    async fn an_unreadable_registry_is_503_and_logged_once_per_outage() {
        let h = Harness::new();
        let (account, tenant) = (Uuid::new_v4(), Uuid::new_v4());
        h.register(tenant, TenantStatus::Active).await;
        h.grants.grant(account, tenant, TenantRight::Write);
        *h.storage.force_tenant_registry_error.lock().await = Some("no table".into());
        let (log, _guard) = crate::test_log::capture();
        for _ in 0..3 {
            let error = authorize(&h, user_claims(account, &[tenant], Some(tenant)))
                .await
                .unwrap_err();
            assert_eq!(error.code, "tenant_registry_unavailable");
            assert!(error.status.starts_with("503"));
        }
        assert_eq!(
            log.at("ERROR", "tenant registry").len(),
            1,
            "{:?}",
            log.lines()
        );
    }

    /// The re-check: the assertion's claim is bounded by the control plane's
    /// own grant rows.
    #[tokio::test]
    async fn a_claim_beyond_the_control_plane_grants_is_403() {
        let h = Harness::new();
        let (account, tenant) = (Uuid::new_v4(), Uuid::new_v4());
        h.register(tenant, TenantStatus::Active).await;

        let (log, _guard) = crate::test_log::capture();
        let none = authorize(&h, user_claims(account, &[tenant], None))
            .await
            .unwrap_err();
        assert_eq!(none.code, "tenant_grant_mismatch");
        assert!(none.status.starts_with("403"));

        h.grants.grant(account, tenant, TenantRight::Read);
        let write = authorize(&h, user_claims(account, &[tenant], Some(tenant)))
            .await
            .unwrap_err();
        assert_eq!(write.code, "tenant_grant_mismatch");
        assert!(write.message.contains("write"), "{}", write.message);

        // A mismatch is a gateway bug, a revocation race or a compromise: every
        // one is an ERROR naming the jti, sub, tenant and both rights.
        let errors = log.at(
            "ERROR",
            "gateway assertion exceeds the control-plane grants",
        );
        assert_eq!(errors.len(), 2, "{:?}", log.lines());
        let line = &errors[1];
        for needle in [
            "jti=".to_string(),
            format!("sub=account:{account}"),
            format!("tenant={tenant}"),
            "asserted=write".to_string(),
            "held=read".to_string(),
        ] {
            assert!(line.contains(&needle), "{needle}: {line}");
        }
        assert!(errors[0].contains("held=none"), "{}", errors[0]);
        assert!(
            authorize(&h, user_claims(account, &[tenant], None))
                .await
                .is_ok()
        );

        // Another account's grant does not count.
        let other = Uuid::new_v4();
        assert!(
            authorize(&h, user_claims(other, &[tenant], None))
                .await
                .is_err()
        );
    }

    /// Fail closed, never open, and loud on the edges.
    #[tokio::test]
    async fn unavailable_control_plane_grants_refuse_every_request() {
        let h = Harness::new();
        let (account, tenant) = (Uuid::new_v4(), Uuid::new_v4());
        h.register(tenant, TenantStatus::Active).await;
        h.grants.grant(account, tenant, TenantRight::Admin);
        h.grants.set_unavailable(Some(
            "table control.memory_tenant_grants_by_principal missing",
        ));
        let (log, _guard) = crate::test_log::capture();
        for _ in 0..3 {
            let error = authorize(&h, user_claims(account, &[tenant], Some(tenant)))
                .await
                .unwrap_err();
            assert_eq!(error.code, "control_plane_grants_unavailable");
            assert!(error.status.starts_with("503"));
        }
        let errors = log.at("ERROR", "control-plane grants unavailable");
        assert_eq!(errors.len(), 1, "{:?}", log.lines());

        h.grants.set_unavailable(None);
        assert!(
            authorize(&h, user_claims(account, &[tenant], Some(tenant)))
                .await
                .is_ok()
        );
        assert_eq!(
            log.at("INFO", "control-plane grants readable again").len(),
            1
        );
    }

    /// The contract's own refusals reach the caller by name: a tenant the
    /// control plane does not know or does not serve is 403, and a projection
    /// that cannot be trusted is 503 and an ERROR — never evaluated.
    #[tokio::test]
    async fn contract_refusals_are_named_and_untrusted_projections_are_loud() {
        use crate::grant_contract::ContractError;
        let h = Harness::new();
        let account = Uuid::new_v4();
        let cases = [
            (ContractError::TenantNotFound, "403", "tenant_not_found"),
            (
                ContractError::TenantNotActive("archived".into()),
                "403",
                "tenant_not_active",
            ),
            (
                ContractError::ProjectionStale {
                    expected: 3,
                    found: 2,
                },
                "503",
                "grant_projection_stale",
            ),
            (
                ContractError::ProjectionIncomplete {
                    expected: 2,
                    found: 1,
                },
                "503",
                "grant_projection_incomplete",
            ),
            (
                ContractError::Corrupt("unknown kind".into()),
                "503",
                "grant_contract_corrupt",
            ),
        ];
        let (log, _guard) = crate::test_log::capture();
        for (refusal, status, code) in cases {
            let tenant = Uuid::new_v4();
            h.register(tenant, TenantStatus::Active).await;
            h.grants.set_access(account, tenant, Err(refusal));
            let error = authorize(&h, user_claims(account, &[tenant], None))
                .await
                .unwrap_err();
            assert_eq!(error.code, code);
            assert!(error.status.starts_with(status), "{code}: {}", error.status);
        }
        for code in [
            "grant_projection_stale",
            "grant_projection_incomplete",
            "grant_contract_corrupt",
        ] {
            assert_eq!(
                log.at("ERROR", code).len(),
                1,
                "{code} must be logged at ERROR: {:?}",
                log.lines()
            );
        }
    }

    /// A super-admin on someone else's personal tenant is served only after
    /// the access is audited, even when an explicit admin grant serves it;
    /// a failed audit refuses the request.
    #[tokio::test]
    async fn superadmin_access_to_a_personal_tenant_is_audited_before_it_is_served() {
        use crate::control_plane_grants::AccountAccess;
        use crate::grant_contract::{AccessBasis, TenantAccess};
        let h = Harness::new();
        let (admin, tenant) = (Uuid::new_v4(), Uuid::new_v4());
        h.register(tenant, TenantStatus::Active).await;
        h.grants.set_access(
            admin,
            tenant,
            Ok(AccountAccess {
                access: Some(TenantAccess {
                    right: TenantRight::Admin,
                    basis: AccessBasis::Grant,
                }),
                audit_required: true,
            }),
        );

        let request = authorize(&h, user_claims(admin, &[tenant], None))
            .await
            .unwrap();
        assert_eq!(request.superadmin_audit, vec![tenant]);
        assert!(
            h.grants.audited().is_empty(),
            "authorizing alone audits nothing"
        );

        h.auth
            .audit_superadmin_access(&request, "tools/call:search")
            .await
            .unwrap();
        let audited = h.grants.audited();
        assert_eq!(audited.len(), 1);
        assert_eq!(audited[0].tenant_id, tenant);
        assert_eq!(audited[0].account_id, admin);
        assert_eq!(audited[0].operation, "tools/call:search");
        assert_eq!(audited[0].jti, request.assertion.jti);

        h.grants
            .set_audit_unavailable(Some("no MODIFY on audit.memory_access_events"));
        let (log, _guard) = crate::test_log::capture();
        let error = h
            .auth
            .audit_superadmin_access(&request, "tools/call:search")
            .await
            .unwrap_err();
        assert_eq!(error.code, "superadmin_audit_unavailable");
        assert!(error.status.starts_with("503"));
        assert_eq!(
            log.at("ERROR", "super-admin access").len(),
            1,
            "{:?}",
            log.lines()
        );
    }

    /// Ordinary access needs no audit, and auditing it is a no-op.
    #[tokio::test]
    async fn ordinary_access_writes_no_superadmin_audit() {
        let h = Harness::new();
        let (account, tenant) = (Uuid::new_v4(), Uuid::new_v4());
        h.register(tenant, TenantStatus::Active).await;
        h.grants.grant(account, tenant, TenantRight::Write);
        let request = authorize(&h, user_claims(account, &[tenant], Some(tenant)))
            .await
            .unwrap();
        assert!(request.superadmin_audit.is_empty());
        h.auth
            .audit_superadmin_access(&request, "tools/call:ingest")
            .await
            .unwrap();
        assert!(h.grants.audited().is_empty());
    }

    /// Without a configured reader the gateway path is closed.
    #[tokio::test]
    async fn the_unwired_grant_reader_closes_the_gateway_path() {
        let mut h = Harness::new();
        h.auth = GatewayAuth::new(
            h.auth.validator.clone(),
            Arc::new(crate::control_plane_grants::UnwiredControlPlaneGrants),
        );
        let (account, tenant) = (Uuid::new_v4(), Uuid::new_v4());
        h.register(tenant, TenantStatus::Active).await;
        let error = authorize(&h, user_claims(account, &[tenant], Some(tenant)))
            .await
            .unwrap_err();
        assert_eq!(error.code, "control_plane_grants_unavailable");
    }

    /// The indexer writes only into an active org tenant (the adopted
    /// deployment tenant), never a personal one.
    #[tokio::test]
    async fn the_indexer_may_write_only_an_active_org_tenant() {
        let h = Harness::new();
        let (org, personal) = (Uuid::new_v4(), Uuid::new_v4());
        for t in [org, personal] {
            h.register(t, TenantStatus::Active).await;
        }
        h.grants
            .record(org, ControlTenantKind::Org, ControlTenantStatus::Active);
        h.grants.record(
            personal,
            ControlTenantKind::Personal,
            ControlTenantStatus::Active,
        );
        let ctx = authorize(&h, system_claims("system:indexer", &[org], Some(org)))
            .await
            .unwrap();
        assert_eq!(ctx.actor, Actor::Indexer);
        let error = authorize(
            &h,
            system_claims("system:indexer", &[personal], Some(personal)),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "tenant_grant_mismatch");
    }

    #[tokio::test]
    async fn the_registrar_cannot_use_mcp() {
        let h = Harness::new();
        let tenant = Uuid::new_v4();
        h.register(tenant, TenantStatus::Active).await;
        let error = authorize(
            &h,
            system_claims("system:registrar", &[tenant], Some(tenant)),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "actor_not_permitted");
    }

    #[tokio::test]
    async fn registration_requires_the_registrar_and_a_matching_control_plane_record() {
        let h = Harness::new();
        let tenant = Uuid::new_v4();
        let token = |claims| h.token(claims);
        async fn reg_with(
            h: &Harness,
            token: &str,
            tenant: Uuid,
            kind: TenantKind,
        ) -> Result<VerifiedAssertion, GatewayError> {
            h.auth
                .authorize_registration(Some(token), NOW, tenant, kind)
                .await
        }
        let reg = |t: &str, kind| {
            let t = t.to_string();
            let h = &h;
            async move { reg_with(h, &t, tenant, kind).await }
        };

        // Not the registrar.
        let t = token(user_claims(Uuid::new_v4(), &[tenant], Some(tenant)));
        assert_eq!(
            reg(&t, TenantKind::Personal).await.unwrap_err().code,
            "actor_not_permitted"
        );

        // The assertion must name the tenant being registered.
        let t = token(system_claims(
            "system:registrar",
            &[Uuid::new_v4()],
            Some(Uuid::new_v4()),
        ));
        assert_eq!(
            reg(&t, TenantKind::Personal).await.unwrap_err().code,
            "assertion_tenant_mismatch"
        );

        let t = token(system_claims("system:registrar", &[tenant], Some(tenant)));
        // No control-plane record.
        assert_eq!(
            reg(&t, TenantKind::Personal).await.unwrap_err().code,
            "tenant_record_missing"
        );
        // Archived record.
        h.grants.record(
            tenant,
            ControlTenantKind::Personal,
            ControlTenantStatus::Archived,
        );
        assert_eq!(
            reg(&t, TenantKind::Personal).await.unwrap_err().code,
            "tenant_record_missing"
        );
        // Kind differs from the record.
        h.grants.record(
            tenant,
            ControlTenantKind::Personal,
            ControlTenantStatus::Pending,
        );
        assert_eq!(
            reg(&t, TenantKind::Org).await.unwrap_err().code,
            "tenant_kind_conflict"
        );
        // Legacy is the memory side's placeholder, never a requestable kind.
        assert_eq!(
            reg(&t, TenantKind::Legacy).await.unwrap_err().code,
            "tenant_kind_invalid"
        );
        // Pending record of the same kind: allowed.
        assert!(reg(&t, TenantKind::Personal).await.is_ok());

        h.grants.set_unavailable(Some("down"));
        assert_eq!(
            reg(&t, TenantKind::Personal).await.unwrap_err().code,
            "control_plane_grants_unavailable"
        );
    }

    #[tokio::test]
    async fn registering_creates_then_is_idempotent_then_promotes_legacy() {
        let storage = MockStorage::new();
        let now = chrono::Utc::now();
        let tenant = Uuid::new_v4();
        let first = register_tenant(&storage, tenant, TenantKind::Personal, "r", now)
            .await
            .unwrap();
        assert!(first.created);
        assert_eq!(first.registration.status, TenantStatus::Active);
        let again = register_tenant(&storage, tenant, TenantKind::Personal, "r", now)
            .await
            .unwrap();
        assert!(!again.created && !again.promoted_from_legacy);

        let conflict = register_tenant(&storage, tenant, TenantKind::Org, "r", now)
            .await
            .unwrap_err();
        assert_eq!(conflict.code, "tenant_kind_conflict");
        assert!(conflict.status.starts_with("409"));

        // The deployment's adopted auth-file tenant becomes the org tenant.
        let adopted = Uuid::new_v4();
        crate::tenant_registry::adopt_auth_file_tenants(&storage, &[adopted], now)
            .await
            .unwrap();
        let promoted = register_tenant(&storage, adopted, TenantKind::Org, "r", now)
            .await
            .unwrap();
        assert!(promoted.promoted_from_legacy);
        assert_eq!(promoted.registration.kind, TenantKind::Org);

        let archived = Uuid::new_v4();
        storage
            .tenant_registry_insert_if_absent(&TenantRegistration {
                tenant_id: archived,
                kind: TenantKind::Group,
                status: TenantStatus::Archived,
                registered_at: now,
                registered_by: "r".into(),
            })
            .await
            .unwrap();
        let error = register_tenant(&storage, archived, TenantKind::Group, "r", now)
            .await
            .unwrap_err();
        assert_eq!(error.code, "tenant_archived");

        *storage.force_tenant_registry_error.lock().await = Some("down".into());
        let error = register_tenant(&storage, Uuid::new_v4(), TenantKind::Group, "r", now)
            .await
            .unwrap_err();
        assert_eq!(error.code, "tenant_registry_unavailable");
    }

    #[test]
    fn without_a_write_tenant_only_reads_are_served() {
        for method in [
            "initialize",
            "ping",
            "tools/list",
            "resources/list",
            "resources/read",
            "resources/templates/list",
            "prompts/list",
            "prompts/get",
            "notifications/initialized",
        ] {
            assert!(served_without_write_tenant(method, &json!({})), "{method}");
        }
        assert!(served_without_write_tenant(
            "tools/call",
            &json!({"name": "search"})
        ));
        assert!(!served_without_write_tenant(
            "tools/call",
            &json!({"name": "ingest"})
        ));
        assert!(!served_without_write_tenant(
            "tools/call",
            &json!({"name": "no_such_tool"})
        ));
        assert!(!served_without_write_tenant("tools/call", &json!({})));
        assert!(!served_without_write_tenant("tasks/cancel", &json!({})));
        assert!(!served_without_write_tenant("logging/setLevel", &json!({})));
    }
}
