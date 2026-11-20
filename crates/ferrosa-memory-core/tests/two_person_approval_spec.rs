//! Two-person approval under enhanced security mode (U45, t_c2347ba2).
//!
//! D10 (specs/unacorn/decisions.md): single-approver authorization is the
//! default mode and must not regress. When the operator enables
//! `enhanced_security_mode` at startup, a rule or claim authorizes only after
//! TWO distinct human approvals of the same artifact kind, reference and
//! version, from two different approved controller devices, each with a
//! required review note. The same device approving twice is refused. Both
//! approvals are ledgered. While the second approval is pending the artifact
//! stays unauthorized — fail closed, matching PR #100's checked evaluator.
//!
//! These tests drive the real MockStorage and the real control-channel
//! approval path. The mode is flipped with the crate's test-only settings
//! hook, which is what the server binaries replace with their once-read
//! startup resolution (`config::install_enhanced_security_mode`).

use ferrosa_memory_core::datalog;
use ferrosa_memory_core::enhanced_security;
use ferrosa_memory_core::expert_system::{self, ApprovalTarget, HumanApprover};
use ferrosa_memory_core::storage::mock::MockStorage;
use ferrosa_memory_core::types::{ApprovalDecision, TenantContext};
use serde_json::json;
use serial_test::serial;
use uuid::Uuid;

/// Pin the mode the way a server binary does at startup: first, before any
/// submission or read touches it. Reading it uninstalled refuses (GAP-10).
fn enhanced_mode(enabled: bool) {
    enhanced_security::install_for_tests(enhanced_security::Settings {
        enabled,
        source: enhanced_security::Source::Test,
    });
}

fn agent_ctx(tenant_id: Uuid) -> TenantContext {
    TenantContext {
        tenant_id,
        session_origin: "http:agent-7".into(),
    }
}

async fn agent_submits_rule(store: &MockStorage, ctx: &TenantContext, rule_id: &str) -> i64 {
    use ferrosa_memory_core::dispatch::{SessionState, dispatch};
    let session = SessionState::default();
    let result = dispatch(
        "tools/call",
        serde_json::json!({
            "name": "manage_rules",
            "arguments": {
                "action": "put",
                "rule_id": rule_id,
                "rule_body": r#"reachable(X, Z) :- edge(X, "shortcut", Z)."#,
            }
        }),
        store,
        ctx,
        &session,
    )
    .await
    .expect("rule put succeeds");
    let item = result
        .get("content")
        .and_then(|v| v.as_array())
        .and_then(|items| items.first())
        .and_then(|item| item.get("text"))
        .and_then(|text| text.as_str())
        .map(|text| serde_json::from_str::<serde_json::Value>(text).expect("json"))
        .expect("tool result");
    item["version"].as_i64().expect("version present")
}

/// The loader only surfaces a registry rule once it is authorized.
async fn registry_rule_loaded(store: &MockStorage, ctx: &TenantContext, rule_id: &str) -> bool {
    datalog::load_effective_rule_entries(store, ctx, Some("reachable"))
        .await
        .expect("effective rules load")
        .iter()
        .any(|rule| rule.entry.rule_id == rule_id)
}

/// Record a person's decision on the control-channel approval path.
async fn record(
    store: &MockStorage,
    ctx: &TenantContext,
    device: Uuid,
    target: ApprovalTarget<'_>,
    decision: ApprovalDecision,
) -> Result<(), String> {
    let approver = HumanApprover::control_device(device);
    expert_system::record_human_approval(store, ctx, &approver, target, decision, "reviewed")
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

async fn approve_rule(
    store: &MockStorage,
    tenant_id: Uuid,
    device: Uuid,
    rule_id: &str,
    version: i64,
) -> Result<(), String> {
    let ctx = agent_ctx(tenant_id);
    record(
        store,
        &ctx,
        device,
        ApprovalTarget::Rule { rule_id, version },
        ApprovalDecision::Approved,
    )
    .await
}

#[tokio::test]
#[serial]
async fn single_approval_does_not_activate_a_rule_in_enhanced_mode() {
    enhanced_mode(true);
    let store = MockStorage::new();
    let tenant = Uuid::new_v4();
    let ctx = agent_ctx(tenant);
    let version = agent_submits_rule(&store, &ctx, "two-person-rule").await;
    assert!(!registry_rule_loaded(&store, &ctx, "two-person-rule").await);

    let first_device = Uuid::new_v4();

    // One approval from one device. The artifact stays unauthorized: this is
    // the hole U45 closes, and this assertion goes red if the guard is ever
    // reverted.
    approve_rule(&store, tenant, first_device, "two-person-rule", version)
        .await
        .expect("first approval is recorded");
    assert!(
        !registry_rule_loaded(&store, &ctx, "two-person-rule").await,
        "a single approval must not activate a rule while enhanced security mode is on"
    );

    // The same device approving again is refused, by name.
    let error = approve_rule(&store, tenant, first_device, "two-person-rule", version)
        .await
        .expect_err("the same device cannot approve twice");
    assert!(
        error.contains("duplicate_device_approval"),
        "same-device second approval must be refused by name: {error}"
    );
    assert!(!registry_rule_loaded(&store, &ctx, "two-person-rule").await);

    // A second, different device completes authorization.
    approve_rule(&store, tenant, Uuid::new_v4(), "two-person-rule", version)
        .await
        .expect("second approval from a different device");
    assert!(
        registry_rule_loaded(&store, &ctx, "two-person-rule").await,
        "two distinct approvals must complete authorization"
    );
}

#[tokio::test]
#[serial]
async fn default_mode_still_activates_on_a_single_approval() {
    enhanced_mode(false);
    let store = MockStorage::new();
    let tenant = Uuid::new_v4();
    let ctx = agent_ctx(tenant);
    let version = agent_submits_rule(&store, &ctx, "single-approver-rule").await;

    approve_rule(
        &store,
        tenant,
        Uuid::new_v4(),
        "single-approver-rule",
        version,
    )
    .await
    .expect("one person may approve in default mode");
    assert!(
        registry_rule_loaded(&store, &ctx, "single-approver-rule").await,
        "single-approver authorization is the default mode and must not regress"
    );
}

#[tokio::test]
#[serial]
async fn enhanced_mode_counts_authorizations_per_reviewed_version() {
    enhanced_mode(true);
    let store = MockStorage::new();
    let tenant = Uuid::new_v4();
    let ctx = agent_ctx(tenant);
    let first = agent_submits_rule(&store, &ctx, "moving-rule").await;
    assert!(first == 1);

    // The first approval names v1 while v1 is the current version.
    approve_rule(&store, tenant, Uuid::new_v4(), "moving-rule", first)
        .await
        .expect("a device approves v1 while v1 is current");
    assert!(
        !registry_rule_loaded(&store, &ctx, "moving-rule").await,
        "one approval is one signature of two"
    );

    // A new version is submitted. The second person reviews AND approves the
    // version that is current NOW, v2, so the two recorded approvals
    // disagree on the reviewed version.
    let second = agent_submits_rule(&store, &ctx, "moving-rule").await;
    assert!(second > first);
    approve_rule(&store, tenant, Uuid::new_v4(), "moving-rule", second)
        .await
        .expect("another device approves v2");
    assert!(
        !registry_rule_loaded(&store, &ctx, "moving-rule").await,
        "approvals of two DIFFERENT versions must not compose: v1 was \
         approved once, v2 once"
    );

    // A third approval, also of v2, pairs with the earlier v2 approval and
    // completes authorization of the current version.
    approve_rule(&store, tenant, Uuid::new_v4(), "moving-rule", second)
        .await
        .expect("a third device also approves v2");
    assert!(
        registry_rule_loaded(&store, &ctx, "moving-rule").await,
        "two approvals of the SAME current version complete authorization"
    );
}

#[tokio::test]
#[serial]
async fn claims_also_require_two_distinct_devices_in_enhanced_mode() {
    enhanced_mode(true);
    let store = MockStorage::new();
    let tenant = Uuid::new_v4();
    let ctx = agent_ctx(tenant);
    let session_id = Uuid::new_v4();
    let session = ferrosa_memory_core::dispatch::SessionState::default();

    ferrosa_memory_core::dispatch::dispatch(
        "tools/call",
        json!({
            "name": "manage_claims",
            "arguments": {
                "action": "put",
                "claim_id": "claim-twoperson",
                "claim_text": "the console is owned by alice",
                "domain": "ownership",
                "session_id": session_id,
            }
        }),
        &store,
        &ctx,
        &session,
    )
    .await
    .expect("claim put succeeds");

    let target = ApprovalTarget::Claim {
        claim_id: "claim-twoperson",
        session_id,
    };
    record(
        &store,
        &ctx,
        Uuid::new_v4(),
        target,
        ApprovalDecision::Approved,
    )
    .await
    .expect("first approval of the claim");

    let listed = ferrosa_memory_core::dispatch::dispatch(
        "tools/call",
        json!({ "name": "manage_claims", "arguments": { "action": "list", "session_id": session_id, "include_unapproved": true } }),
        &store,
        &ctx,
        &session,
    )
    .await
    .unwrap();
    let text = listed["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("proposed"),
        "one approval must leave the claim unactivated under enhanced mode: {text}"
    );

    record(
        &store,
        &ctx,
        Uuid::new_v4(),
        target,
        ApprovalDecision::Approved,
    )
    .await
    .expect("second approval from a different device");

    let listed = ferrosa_memory_core::dispatch::dispatch(
        "tools/call",
        json!({ "name": "manage_claims", "arguments": { "action": "list", "session_id": session_id, "include_unapproved": true } }),
        &store,
        &ctx,
        &session,
    )
    .await
    .unwrap();
    let text = listed["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("approved"),
        "two distinct approvals must activate the claim: {text}"
    );
}

/// Negative control for t_209b0ad3. Default mode lets a solo user approve the
/// rule they wrote in the phone editor; enhanced mode never counts the
/// submitter (Approvals.lean `enhanced_excludes_submitter`), so the same
/// device approving its own submission is refused and nothing activates.
#[tokio::test]
#[serial]
async fn enhanced_mode_refuses_the_submitter_approving_their_own_rule() {
    enhanced_mode(true);
    let store = MockStorage::new();
    let tenant = Uuid::new_v4();
    let device = Uuid::new_v4();
    let editor = TenantContext {
        tenant_id: tenant,
        session_origin: format!(
            "mobile-rule-editor:{}",
            HumanApprover::control_device(device).id()
        ),
    };
    let version = agent_submits_rule(&store, &editor, "own-enhanced").await;

    let error = record(
        &store,
        &editor,
        device,
        ApprovalTarget::Rule {
            rule_id: "own-enhanced",
            version,
        },
        ApprovalDecision::Approved,
    )
    .await
    .expect_err("enhanced mode never counts the submitter");
    assert!(error.contains("self_approval"), "{error}");
    assert!(!registry_rule_loaded(&store, &editor, "own-enhanced").await);
}

#[tokio::test]
#[serial]
async fn rejections_do_not_count_toward_two_person() {
    enhanced_mode(true);
    let store = MockStorage::new();
    let tenant = Uuid::new_v4();
    let ctx = agent_ctx(tenant);
    let version = agent_submits_rule(&store, &ctx, "rejected-rule").await;

    let target = ApprovalTarget::Rule {
        rule_id: "rejected-rule",
        version,
    };
    record(
        &store,
        &ctx,
        Uuid::new_v4(),
        target,
        ApprovalDecision::Approved,
    )
    .await
    .expect("first approval recorded");

    // Rejections by other devices never compose into an authorization.
    for device in [Uuid::new_v4(), Uuid::new_v4()] {
        record(&store, &ctx, device, target, ApprovalDecision::Rejected)
            .await
            .expect("a person may reject");
    }
    assert!(
        !registry_rule_loaded(&store, &ctx, "rejected-rule").await,
        "rejections must not activate anything"
    );
}
