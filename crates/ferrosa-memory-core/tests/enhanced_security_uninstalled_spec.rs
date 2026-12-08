//! GAP-10: reading the enhanced-security mode before startup installed it.
//!
//! Every server binary resolves and installs the mode before it serves. A
//! process that never did is misconfigured, and it does not know whether one
//! approval or two authorizes a rule. It used to read the single-approver
//! default silently, so one approval activated a rule the operator may have
//! configured to need two. Now the read refuses: authorization fails closed
//! and an approval is refused by name.
//!
//! This file is its own test binary, so nothing in this process installs the
//! mode. Do not add a test here that calls `install_for_tests`.

use ferrosa_memory_core::enhanced_security;
use ferrosa_memory_core::expert_system::{self, ApprovalTarget, HumanApprover};
use ferrosa_memory_core::storage::Storage;
use ferrosa_memory_core::storage::mock::MockStorage;
use ferrosa_memory_core::types::{
    ApprovalDecision, ArtifactKind, RuleEntry, RuleState, TenantContext,
};
use uuid::Uuid;

const RULE_ID: &str = "uninstalled-mode-rule";

fn agent_ctx(tenant_id: Uuid) -> TenantContext {
    TenantContext {
        tenant_id,
        session_origin: "http:agent-7".into(),
    }
}

/// An active rule at version 1 with an agent's proposal on the ledger,
/// written straight to storage: neither write reads the mode.
async fn proposed_rule(store: &MockStorage, ctx: &TenantContext) {
    let now = jiff::Timestamp::now();
    let rule = RuleEntry {
        tenant_id: ctx.tenant_id,
        rule_id: RULE_ID.into(),
        version: 1,
        name: RULE_ID.into(),
        family: "reachable".into(),
        state: RuleState::Active,
        rule_body: r#"reachable(X, Z) :- edge(X, "shortcut", Z)."#.into(),
        rule_weight: 1.0,
        incremental: false,
        created_at: now,
        updated_at: now,
    };
    store.rule_put(ctx, &rule).await.expect("rule stored");
    expert_system::record_approval(
        store,
        ctx,
        ArtifactKind::Rule,
        RULE_ID,
        ApprovalDecision::Proposed,
        None,
        "workspace".into(),
        None,
        None,
    )
    .await
    .expect("an agent may propose");
}

#[tokio::test]
async fn reading_the_mode_before_install_refuses() {
    let error = enhanced_security::settings().expect_err("nothing installed the mode");
    assert!(error.to_string().contains("not_installed"), "{error}");
    assert!(enhanced_security::enabled().is_err());
}

#[tokio::test]
async fn an_uninstalled_process_refuses_to_authorize() {
    let store = MockStorage::new();
    let ctx = agent_ctx(Uuid::new_v4());
    proposed_rule(&store, &ctx).await;

    let error = expert_system::record_human_approval(
        &store,
        &ctx,
        &HumanApprover::control_device(Uuid::new_v4()),
        ApprovalTarget::Rule {
            rule_id: RULE_ID,
            version: 1,
        },
        ApprovalDecision::Approved,
        "reviewed",
    )
    .await
    .expect_err("an approval needs the mode to be known");
    assert!(
        format!("{error:#}").contains("not_installed"),
        "refused by name: {error:#}"
    );

    let authorized =
        expert_system::is_artifact_approved(&store, &ctx, ArtifactKind::Rule, RULE_ID).await;
    assert!(
        authorized.is_err(),
        "authorization must fail closed, not read the default: {authorized:?}"
    );
}
