//! HTTP-level tests of the gateway path (enterprise memory tenants, M2):
//! `/mcp` served for a verified assertion, and `POST /admin/tenants`.

use std::io::Write as _;
use std::sync::Arc;

use ed25519_dalek::SigningKey;
use serde_json::{Value, json};
use uuid::Uuid;

use super::*;
use crate::control_plane_grants::{
    ControlTenantKind, ControlTenantStatus, StaticControlPlaneGrants, TenantRight,
};
use crate::gateway_assertion::{ASSERTION_TYP, sign_for_test};
use crate::gateway_auth::GatewayAuth;
use crate::storage::mock::MockStorage;
use crate::tenant_registry::{TenantKind, TenantRegistration, TenantStatus};

struct Gw {
    session: dispatch::SessionState,
    validator: Arc<crate::auth::FileAuthValidator>,
    grants: Arc<StaticControlPlaneGrants>,
    storage: MockStorage,
    key: SigningKey,
    alice_tenant: Uuid,
}

fn sha(input: &str) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(input.as_bytes()))
}

impl Gw {
    fn new() -> Self {
        let key = SigningKey::from_bytes(&[3; 32]);
        let public =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key.verifying_key().to_bytes());
        let alice_tenant = Uuid::new_v4();
        let mut file = tempfile::NamedTempFile::new().unwrap();
        write!(
            file,
            "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{alice_tenant}\"\n\n\
             [[principal]]\nusername = \"gw\"\npassword_sha256 = \"{}\"\nkind = \"gateway\"\n\n\
             [gateway_assertion]\nissuer = \"gateway:ent-1\"\naudience = \"memory:cluster-a\"\n\n\
             [[gateway_assertion.keys]]\nkid = \"k1\"\npublic_key = \"{public}\"\n",
            sha("pa"),
            sha("pg"),
        )
        .unwrap();
        let path = file.into_temp_path().keep().unwrap();
        let validator =
            Arc::new(crate::auth::FileAuthValidator::from_path(path.to_str().unwrap()).unwrap());
        let grants = Arc::new(StaticControlPlaneGrants::default());
        let session = dispatch::SessionState {
            gateway: Some(Arc::new(GatewayAuth::new(
                validator.clone(),
                grants.clone(),
            ))),
            ..dispatch::SessionState::default()
        };
        Self {
            session,
            validator,
            grants,
            storage: MockStorage::new(),
            key,
            alice_tenant,
        }
    }

    fn assertion(&self, act: &str, sub: &str, read: &[Uuid], write: Option<Uuid>) -> String {
        let now = chrono::Utc::now().timestamp();
        sign_for_test(
            &self.key,
            &json!({"alg": "EdDSA", "typ": ASSERTION_TYP, "kid": "k1"}),
            &json!({
                "iss": "gateway:ent-1", "aud": "memory:cluster-a",
                "iat": now, "exp": now + 60, "jti": Uuid::new_v4().to_string(),
                "sub": sub, "dev": if act == "user" { json!("dev-9") } else { json!(null) },
                "act": act,
                "read": read.iter().map(Uuid::to_string).collect::<Vec<_>>(),
                "write": write.map(|w| w.to_string()),
            }),
        )
    }

    fn user_assertion(&self, account: Uuid, read: &[Uuid], write: Option<Uuid>) -> String {
        self.assertion("user", &format!("account:{account}"), read, write)
    }

    async fn register(&self, tenant: Uuid) {
        self.storage
            .tenant_registry_insert_if_absent(&TenantRegistration {
                tenant_id: tenant,
                kind: TenantKind::Personal,
                status: TenantStatus::Active,
                registered_at: chrono::Utc::now(),
                registered_by: "test".into(),
            })
            .await
            .unwrap();
    }

    async fn post(&self, path: &str, user: &str, assertion: Option<&str>, body: &Value) -> String {
        let mut headers = vec![(
            "Authorization".to_string(),
            format!("Basic {}", base64_encode(user.as_bytes())),
        )];
        if let Some(assertion) = assertion {
            headers.push(("Fmem-Assertion".to_string(), assertion.to_string()));
        }
        let metrics = MemoryMetrics::new().unwrap();
        let validator = self.validator.clone();
        handle_http_request_with_session(
            "POST",
            path,
            &headers,
            &body.to_string(),
            &self.storage,
            &metrics,
            &move |u: &str, p: &str| validator.validate(u, p),
            &|| Ok(()),
            &ShellRouteConfig::default(),
            &self.session,
        )
        .await
        .unwrap()
    }
}

fn upsert(session_id: Uuid) -> Value {
    json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "upsert_entity", "arguments": {
            "session_id": session_id.to_string(),
            "entity_name": "GatewayEntity", "entity_type": "concept",
            "context_snippet": "written through the gateway", "confidence": 0.9
        }}
    })
}

fn body_json(response: &str) -> Value {
    let body = response.split("\r\n\r\n").nth(1).unwrap_or("");
    serde_json::from_str(body).unwrap_or(Value::Null)
}

/// A granted write is served as the write tenant, and its audit row names the
/// acting user, device and assertion.
#[tokio::test]
async fn a_gateway_write_is_served_as_the_write_tenant_and_audited_with_its_actor() {
    let gw = Gw::new();
    let (account, tenant) = (Uuid::new_v4(), Uuid::new_v4());
    gw.register(tenant).await;
    gw.grants.grant(account, tenant, TenantRight::Write);

    let assertion = gw.user_assertion(account, &[tenant], Some(tenant));
    let response = gw
        .post("/mcp", "gw:pg", Some(&assertion), &upsert(Uuid::new_v4()))
        .await;
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert!(body_json(&response).get("error").is_none(), "{response}");

    let entities = gw.storage.entities.lock().await;
    assert!(
        entities.iter().any(|e| e.tenant_id == tenant),
        "the write must land in the asserted write tenant"
    );
    assert!(entities.iter().all(|e| e.tenant_id == tenant));
    drop(entities);
    let audits = gw.storage.audit_entries.lock().await;
    let gateway_rows: Vec<_> = audits.iter().filter(|a| a.actor.is_some()).collect();
    assert_eq!(gateway_rows.len(), 1, "{audits:?}");
    let row = gateway_rows[0];
    assert_eq!(row.tenant_id, tenant);
    assert_eq!(row.operation, "gateway:tools/call:upsert_entity");
    let actor = row.actor.as_ref().unwrap();
    assert_eq!(actor.sub, format!("account:{account}"));
    assert_eq!(actor.device.as_deref(), Some("dev-9"));
    assert_eq!(actor.act, "user");
    assert_eq!(actor.assertion_iss, "gateway:ent-1");
}

#[tokio::test]
async fn a_read_only_assertion_serves_reads_and_refuses_writes() {
    let gw = Gw::new();
    let (account, tenant) = (Uuid::new_v4(), Uuid::new_v4());
    gw.register(tenant).await;
    gw.grants.grant(account, tenant, TenantRight::Read);
    let assertion = gw.user_assertion(account, &[tenant], None);

    let list = gw
        .post(
            "/mcp",
            "gw:pg",
            Some(&assertion),
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        )
        .await;
    assert!(list.starts_with("HTTP/1.1 200 OK"), "{list}");

    let write = gw
        .post("/mcp", "gw:pg", Some(&assertion), &upsert(Uuid::new_v4()))
        .await;
    assert!(write.starts_with("HTTP/1.1 403 Forbidden"), "{write}");
    assert_eq!(body_json(&write)["error"]["code"], "no_write_tenant");
    assert!(gw.storage.entities.lock().await.is_empty());
}

#[tokio::test]
async fn refusals_carry_their_status_and_code() {
    let gw = Gw::new();
    let (account, tenant) = (Uuid::new_v4(), Uuid::new_v4());
    gw.register(tenant).await;
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});

    // Gateway principal, no assertion.
    let r = gw.post("/mcp", "gw:pg", None, &list).await;
    assert!(r.starts_with("HTTP/1.1 401"), "{r}");
    assert_eq!(body_json(&r)["error"]["code"], "gateway_assertion_invalid");

    // No grant in the control plane.
    let a = gw.user_assertion(account, &[tenant], Some(tenant));
    let r = gw.post("/mcp", "gw:pg", Some(&a), &list).await;
    assert!(r.starts_with("HTTP/1.1 403"), "{r}");
    assert_eq!(body_json(&r)["error"]["code"], "tenant_grant_mismatch");

    // Control plane down: closed, not open.
    gw.grants.grant(account, tenant, TenantRight::Write);
    gw.grants.set_unavailable(Some("down"));
    let r = gw.post("/mcp", "gw:pg", Some(&a), &list).await;
    assert!(r.starts_with("HTTP/1.1 503"), "{r}");
    assert_eq!(
        body_json(&r)["error"]["code"],
        "control_plane_grants_unavailable"
    );
}

/// A super-admin served someone else's personal tenant (through an explicit
/// admin grant: the platform flag alone serves nothing) is served only
/// after its `tenant.superadmin_access` row is written; if that write fails
/// the request is refused and nothing runs.
#[tokio::test]
async fn superadmin_access_is_audited_before_it_is_served() {
    use crate::control_plane_grants::AccountAccess;
    use crate::grant_contract::{AccessBasis, TenantAccess};
    let gw = Gw::new();
    let (admin, tenant) = (Uuid::new_v4(), Uuid::new_v4());
    gw.register(tenant).await;
    gw.grants.set_access(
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
    let assertion = gw.user_assertion(admin, &[tenant], Some(tenant));

    gw.grants
        .set_audit_unavailable(Some("audit table unwritable"));
    let refused = gw
        .post("/mcp", "gw:pg", Some(&assertion), &upsert(Uuid::new_v4()))
        .await;
    assert!(refused.starts_with("HTTP/1.1 503"), "{refused}");
    assert_eq!(
        body_json(&refused)["error"]["code"],
        "superadmin_audit_unavailable"
    );
    assert!(
        gw.storage.entities.lock().await.is_empty(),
        "nothing may run unaudited"
    );

    gw.grants.set_audit_unavailable(None);
    let served = gw
        .post("/mcp", "gw:pg", Some(&assertion), &upsert(Uuid::new_v4()))
        .await;
    assert!(served.starts_with("HTTP/1.1 200 OK"), "{served}");
    let audited = gw.grants.audited();
    assert_eq!(audited.len(), 1);
    assert_eq!(audited[0].tenant_id, tenant);
    assert_eq!(audited[0].operation, "tools/call:upsert_entity");
}

/// The assertion is only ever trusted from the gateway principal; a tenant
/// principal sending one is a misconfiguration and is refused loudly.
#[tokio::test]
async fn an_assertion_from_a_tenant_principal_is_refused() {
    let gw = Gw::new();
    let assertion = gw.user_assertion(Uuid::new_v4(), &[gw.alice_tenant], Some(gw.alice_tenant));
    let r = gw
        .post(
            "/mcp",
            "alice:pa",
            Some(&assertion),
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        )
        .await;
    assert!(r.starts_with("HTTP/1.1 401"), "{r}");
    assert_eq!(body_json(&r)["error"]["code"], "gateway_assertion_invalid");
}

/// Tenant principals keep working exactly as before.
#[tokio::test]
async fn a_tenant_principal_is_served_as_its_tenant_unchanged() {
    let gw = Gw::new();
    let r = gw
        .post("/mcp", "alice:pa", None, &upsert(Uuid::new_v4()))
        .await;
    assert!(r.starts_with("HTTP/1.1 200 OK"), "{r}");
    assert!(
        gw.storage
            .entities
            .lock()
            .await
            .iter()
            .all(|e| e.tenant_id == gw.alice_tenant)
    );
    assert!(
        gw.storage
            .audit_entries
            .lock()
            .await
            .iter()
            .all(|a| a.actor.is_none())
    );
}

/// The gateway principal is never served as "its tenant" anywhere else.
#[tokio::test]
async fn the_gateway_principal_is_refused_outside_the_gateway_routes() {
    let gw = Gw::new();
    let r = gw
        .post("/workbench/api/judge/config", "gw:pg", None, &json!({}))
        .await;
    assert!(r.starts_with("HTTP/1.1 401"), "{r}");
}

#[tokio::test]
async fn the_registrar_registers_tenants_idempotently() {
    let gw = Gw::new();
    let tenant = Uuid::new_v4();
    gw.grants.record(
        tenant,
        ControlTenantKind::Group,
        ControlTenantStatus::Pending,
    );
    let assertion = gw.assertion(
        "system:registrar",
        "system:registrar",
        &[tenant],
        Some(tenant),
    );
    let body = json!({"tenant_id": tenant.to_string(), "kind": "group"});

    let created = gw
        .post("/admin/tenants", "gw:pg", Some(&assertion), &body)
        .await;
    assert!(created.starts_with("HTTP/1.1 201 Created"), "{created}");
    let reply = body_json(&created);
    assert_eq!(reply["tenant_id"], tenant.to_string());
    assert_eq!(reply["short_id"], crate::tenant_registry::short_id(tenant));
    assert_eq!(reply["kind"], "group");
    assert_eq!(reply["status"], "active");
    assert_eq!(reply["created"], true);
    let row = gw
        .storage
        .tenant_registry_get(tenant)
        .await
        .unwrap()
        .unwrap();
    assert!(
        row.registered_by.starts_with("gateway:system:registrar:"),
        "{}",
        row.registered_by
    );

    let again = gw
        .post("/admin/tenants", "gw:pg", Some(&assertion), &body)
        .await;
    assert!(again.starts_with("HTTP/1.1 200 OK"), "{again}");
    assert_eq!(body_json(&again)["created"], false);

    // A registered tenant is served at once, before any registry poll.
    let account = Uuid::new_v4();
    gw.grants.grant(account, tenant, TenantRight::Write);
    let a = gw.user_assertion(account, &[tenant], Some(tenant));
    let r = gw
        .post(
            "/mcp",
            "gw:pg",
            Some(&a),
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        )
        .await;
    assert!(r.starts_with("HTTP/1.1 200 OK"), "{r}");
}

#[tokio::test]
async fn registration_refusals() {
    let gw = Gw::new();
    let tenant = Uuid::new_v4();
    gw.grants.record(
        tenant,
        ControlTenantKind::Group,
        ControlTenantStatus::Pending,
    );
    let body = json!({"tenant_id": tenant.to_string(), "kind": "group"});

    // A tenant principal cannot register.
    let r = gw.post("/admin/tenants", "alice:pa", None, &body).await;
    assert!(r.starts_with("HTTP/1.1 401"), "{r}");

    // A user assertion cannot register.
    let user = gw.user_assertion(Uuid::new_v4(), &[tenant], Some(tenant));
    let r = gw.post("/admin/tenants", "gw:pg", Some(&user), &body).await;
    assert!(r.starts_with("HTTP/1.1 403"), "{r}");
    assert_eq!(body_json(&r)["error"]["code"], "actor_not_permitted");

    // A malformed body.
    let registrar = gw.assertion(
        "system:registrar",
        "system:registrar",
        &[tenant],
        Some(tenant),
    );
    let r = gw
        .post(
            "/admin/tenants",
            "gw:pg",
            Some(&registrar),
            &json!({"kind": "group"}),
        )
        .await;
    assert!(r.starts_with("HTTP/1.1 400"), "{r}");
    assert_eq!(body_json(&r)["error"]["code"], "invalid_request");
    let r = gw
        .post(
            "/admin/tenants",
            "gw:pg",
            Some(&registrar),
            &json!({"tenant_id": tenant.to_string(), "kind": "team"}),
        )
        .await;
    assert!(r.starts_with("HTTP/1.1 400"), "{r}");
    assert_eq!(body_json(&r)["error"]["code"], "tenant_kind_invalid");
    assert!(
        gw.storage
            .tenant_registry_get(tenant)
            .await
            .unwrap()
            .is_none()
    );
}
