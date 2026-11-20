//! `memory-tenant-grants/v1` resolver parity (t_351e4719).
//!
//! Every case of the shared fixture (`fixtures/memory-tenant-grants-v1.parity.json`,
//! also checked into ferrosa-dbaas) must evaluate to its `expect` under this
//! server's evaluator, so this server's re-check and the gateway's cannot
//! disagree silently. `tests/control_plane_grants_live.rs` runs the same cases
//! through the CQL reader against a real Ferrosa node.

mod grant_contract_fixture;

use ferrosa_memory_core::grant_contract::{evaluate_contract, requires_superadmin_audit};
use grant_contract_fixture as fx;

#[test]
fn every_parity_case_evaluates_to_its_expected_result() {
    let fixture = fx::load();
    let ids = fx::Ids::fixture(&fixture);
    let now = fx::now(&fixture);
    let cases = fixture["cases"].as_array().expect("cases");
    assert!(cases.len() >= 15, "the fixture must cover every rule");
    for case in cases {
        let name = case["name"].as_str().expect("name");
        let tenant = fx::tenant_row(&ids, &case["tenant"]);
        let grants = fx::grant_rows(&ids, &case["grants"]);
        let standing = fx::standing(&ids, &case["standing"]);
        let evaluated = evaluate_contract(tenant.as_ref(), &grants, &standing, now);
        let actual = evaluated
            .clone()
            .map(|access| access.map(|a| (a.right, a.basis)))
            .map_err(|error| error.code().to_string());
        assert_eq!(
            actual,
            fx::expected(&case["expect"]),
            "parity case {name:?}"
        );
        if let (Some(tenant), Ok(Some(_))) = (tenant.as_ref(), &evaluated) {
            assert_eq!(
                requires_superadmin_audit(tenant, &standing),
                fx::expected_audit(&case["expect"]),
                "audit in parity case {name:?}"
            );
        }
    }
}
