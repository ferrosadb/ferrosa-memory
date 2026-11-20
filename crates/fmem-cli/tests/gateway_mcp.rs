//! An enrolled console's memory gateway as an MCP endpoint (t_628ba07f).
//!
//! What this pins: an enrollment id resolves to that enrollment's recorded
//! gateway `/mcp` and to nothing else; every request is device-signed exactly
//! as the gateway's v1 verifier checks it (proved by a fake gateway that
//! verifies, not by inspecting our own headers), names itself in
//! `User-Agent`, and carries `Fmem-Tenant` only as a full tenant UUID; and
//! each refusal the gateway can give is reported as that refusal, with
//! `503 engine_principal_unresolved` named as a gateway-side gap.
//!
//! Correctness: Correct when only recorded gateways are reachable, the fake
//! gateway's verifier accepts every request we sign, and no refusal reads as
//! an empty answer.
//! Last revised: 2026-10-16
//! Last changed: Created.

mod support;

use fmem_cli::gateway_mcp::{self, GatewayMcpError};
use support::{
    configure_system, devices_dir, enroll_with_gateway, fake_gateway, make_key, rpc_result,
};
use tempfile::TempDir;

const PORT: u16 = 43971;
const CONSOLE: &str = "https://console.ent.example";
const TENANT: &str = "5f0c6a1e-8a51-4c1b-9d0e-2f6f7f1d2a3b";

fn client() -> reqwest::Client {
    fmem_cli::http_client().build().expect("client")
}

fn ping() -> Vec<u8> {
    br#"{"jsonrpc":"2.0","id":"1","method":"tools/list","params":{}}"#.to_vec()
}

fn home_with_key() -> (TempDir, String) {
    let home = TempDir::new().expect("home");
    configure_system(&home, PORT);
    let fingerprint = make_key(&home, PORT);
    (home, fingerprint)
}

#[tokio::test]
async fn a_signed_call_verifies_at_the_gateway_with_tenant_and_user_agent() {
    let (home, fingerprint) = home_with_key();
    let (gateway, log) = fake_gateway(&devices_dir(&home).join("43971.json"), |r| {
        (200, rpc_result(&r.body, serde_json::json!({"tools": []})))
    });
    let id = enroll_with_gateway(&home, PORT, &fingerprint, CONSOLE, Some(&gateway));

    let resolved = gateway_mcp::resolve(home.path(), &id).expect("resolves");
    assert_eq!(resolved.server_id(), id);
    assert_eq!(resolved.mcp_url(), format!("{gateway}/mcp"));
    let tenant = gateway_mcp::tenant_uuid(Some(TENANT)).expect("a full uuid");
    let body = gateway_mcp::post(&client(), &resolved, ping(), tenant)
        .await
        .expect("the gateway answers");
    assert!(String::from_utf8_lossy(&body).contains("\"tools\""));

    let log = log.lock().expect("log");
    assert_eq!(log.len(), 1);
    let (request, verdict) = &log[0];
    assert_eq!(
        verdict,
        &Ok(()),
        "the gateway's verifier refused our signature"
    );
    assert_eq!(
        (request.method.as_str(), request.path.as_str()),
        ("POST", "/mcp")
    );
    assert_eq!(request.header("fmem-tenant"), Some(TENANT));
    assert_eq!(request.header("user-agent"), Some(fmem_cli::USER_AGENT));
}

/// A gateway mounted under a path is signed over the path actually sent.
#[tokio::test]
async fn a_gateway_under_a_path_prefix_is_signed_over_that_path() {
    let (home, fingerprint) = home_with_key();
    let (gateway, log) = fake_gateway(&devices_dir(&home).join("43971.json"), |r| {
        (200, rpc_result(&r.body, serde_json::json!({})))
    });
    let id = enroll_with_gateway(
        &home,
        PORT,
        &fingerprint,
        CONSOLE,
        Some(&format!("{gateway}/memory")),
    );
    let resolved = gateway_mcp::resolve(home.path(), &id).expect("resolves");
    gateway_mcp::post(&client(), &resolved, ping(), None)
        .await
        .expect("answers");
    let log = log.lock().expect("log");
    assert_eq!(log[0].0.path, "/memory/mcp");
    assert_eq!(log[0].1, Ok(()));
    assert_eq!(log[0].0.header("fmem-tenant"), None, "no tenant, no header");
}

#[test]
fn only_a_recorded_enrollment_resolves() {
    let (home, fingerprint) = home_with_key();
    let id = enroll_with_gateway(
        &home,
        PORT,
        &fingerprint,
        CONSOLE,
        Some("https://gw.example"),
    );
    match gateway_mcp::resolve(home.path(), "console.other.example@43971") {
        Err(GatewayMcpError::NotEnrolled { id: asked, known }) => {
            assert_eq!(asked, "console.other.example@43971");
            assert_eq!(known, vec![id]);
        }
        other => panic!("expected NotEnrolled, got {other:?}"),
    }
}

#[test]
fn an_enrollment_without_a_gateway_names_the_fix() {
    let (home, fingerprint) = home_with_key();
    let id = enroll_with_gateway(&home, PORT, &fingerprint, CONSOLE, None);
    let error = gateway_mcp::resolve(home.path(), &id).expect_err("no gateway");
    assert!(
        matches!(error, GatewayMcpError::NoGateway { .. }),
        "{error:?}"
    );
    assert!(error.to_string().contains("fmem set gateway"), "{error}");
}

#[test]
fn an_enrollment_whose_key_changed_is_refused() {
    let (home, _) = home_with_key();
    let id = enroll_with_gateway(&home, PORT, "00ff", CONSOLE, Some("https://gw.example"));
    let error = gateway_mcp::resolve(home.path(), &id).expect_err("diverged key");
    assert!(error.to_string().contains("diverged"), "{error}");
}

#[test]
fn the_tenant_header_takes_only_a_full_uuid() {
    assert_eq!(gateway_mcp::tenant_uuid(None).expect("none"), None);
    assert_eq!(
        gateway_mcp::tenant_uuid(Some(TENANT))
            .expect("uuid")
            .map(|u| u.to_string()),
        Some(TENANT.to_string())
    );
    for bad in ["acme", "5f0c6a1e", ""] {
        let error = gateway_mcp::tenant_uuid(Some(bad)).expect_err(bad);
        assert!(error.to_string().contains("full tenant UUID"), "{error}");
    }
}

/// The enterprise gateway's answer until per-user tenants land (dbaas D2):
/// the device authenticated, but its tenant has no engine principal.
#[tokio::test]
async fn engine_principal_unresolved_is_named_as_a_gateway_side_gap() {
    let (home, fingerprint) = home_with_key();
    let (gateway, _log) = fake_gateway(&devices_dir(&home).join("43971.json"), |_| {
        (
            503,
            "{\"error\":\"engine_principal_unresolved\"}".to_string(),
        )
    });
    let id = enroll_with_gateway(&home, PORT, &fingerprint, CONSOLE, Some(&gateway));
    let resolved = gateway_mcp::resolve(home.path(), &id).expect("resolves");
    let error = gateway_mcp::post(&client(), &resolved, ping(), None)
        .await
        .expect_err("503");
    let message = error.to_string();
    assert!(message.contains("engine_principal_unresolved"), "{message}");
    assert!(message.contains("gateway-side"), "{message}");
    assert!(message.contains(&id), "{message}");
}

#[tokio::test]
async fn a_refused_signature_is_reported_as_one() {
    let (home, fingerprint) = home_with_key();
    // The gateway "registered" a different key than the one that signs.
    let other = TempDir::new().expect("other");
    configure_system(&other, PORT);
    make_key(&other, PORT);
    let (gateway, _log) = fake_gateway(&devices_dir(&other).join("43971.json"), |_| {
        (200, "{}".to_string())
    });
    let id = enroll_with_gateway(&home, PORT, &fingerprint, CONSOLE, Some(&gateway));
    let resolved = gateway_mcp::resolve(home.path(), &id).expect("resolves");
    let error = gateway_mcp::post(&client(), &resolved, ping(), None)
        .await
        .expect_err("401");
    let message = error.to_string();
    assert!(
        message.contains("device_authentication_failed"),
        "{message}"
    );
    assert!(message.contains("device signature"), "{message}");
}

#[tokio::test]
async fn an_unreachable_gateway_is_an_error_naming_it() {
    let (home, fingerprint) = home_with_key();
    // Bound then dropped: nothing listens there.
    let dead = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let origin = format!("http://{}", dead.local_addr().expect("addr"));
    drop(dead);
    let id = enroll_with_gateway(&home, PORT, &fingerprint, CONSOLE, Some(&origin));
    let resolved = gateway_mcp::resolve(home.path(), &id).expect("resolves");
    let error = gateway_mcp::post(&client(), &resolved, ping(), None)
        .await
        .expect_err("unreachable");
    assert!(
        matches!(error, GatewayMcpError::Unreachable { .. }),
        "{error:?}"
    );
    assert!(error.to_string().contains(&origin), "{error}");
}
