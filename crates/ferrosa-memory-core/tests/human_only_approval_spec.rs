//! Only a person approves rules and claims (t_1e3244f0).
//!
//! An agent reaches this server through MCP tool calls. Before this contract,
//! `manage_approvals record` and `manage_claims put status=approved` were
//! ordinary tools, so an agent could submit a rule and approve it itself, and
//! the runtime would load it. These tests pin the refusal on the agent path,
//! the refusal of self-approval on the human path, and that the runtime loads
//! only what a person approved.

use ferrosa_memory_core::datalog;
use ferrosa_memory_core::dispatch::{HUMAN_APPROVAL_REQUIRED, SessionState, dispatch};
use ferrosa_memory_core::expert_system::{self, ApprovalTarget, HumanApprover};
use ferrosa_memory_core::storage::Storage;
use ferrosa_memory_core::storage::mock::MockStorage;
use ferrosa_memory_core::types::{ApprovalDecision, ArtifactKind, TenantContext};
use serde_json::{Value, json};
use uuid::Uuid;

/// A request reaching a running server, which installed the single-approver
/// default at startup before it served anything.
fn agent_ctx(tenant_id: Uuid) -> TenantContext {
    ferrosa_memory_core::enhanced_security::install_single_approver_for_tests();
    TenantContext {
        tenant_id,
        session_origin: "http:agent-7".into(),
    }
}

fn unwrap_tool_result(result: Value) -> Value {
    result
        .get("content")
        .and_then(|v| v.as_array())
        .and_then(|items| items.first())
        .and_then(|item| item.get("text"))
        .and_then(|text| text.as_str())
        .map(|text| serde_json::from_str(text).expect("tool result is valid json"))
        .expect("tool result present")
}

async fn call(store: &MockStorage, ctx: &TenantContext, name: &str, args: Value) -> Value {
    let session = SessionState::default();
    let result = dispatch(
        "tools/call",
        json!({ "name": name, "arguments": args }),
        store,
        ctx,
        &session,
    )
    .await
    .unwrap_or_else(|(code, message)| panic!("{name} failed: {code} {message}"));
    unwrap_tool_result(result)
}

async fn call_err(
    store: &MockStorage,
    ctx: &TenantContext,
    name: &str,
    args: Value,
) -> (i32, String) {
    let session = SessionState::default();
    match dispatch(
        "tools/call",
        json!({ "name": name, "arguments": args }),
        store,
        ctx,
        &session,
    )
    .await
    {
        Ok(value) => panic!("{name} was expected to be refused, got {value}"),
        Err(error) => error,
    }
}

async fn agent_submits_rule(store: &MockStorage, ctx: &TenantContext, rule_id: &str) -> i64 {
    let put = call(
        store,
        ctx,
        "manage_rules",
        json!({
            "action": "put",
            "rule_id": rule_id,
            "rule_body": r#"reachable(X, Z) :- edge(X, "shortcut", Z)."#,
        }),
    )
    .await;
    put["version"].as_i64().expect("version")
}

async fn registry_rule_loaded(store: &MockStorage, ctx: &TenantContext, rule_id: &str) -> bool {
    datalog::load_effective_rule_entries(store, ctx, Some("reachable"))
        .await
        .expect("effective rules load")
        .iter()
        .any(|rule| rule.entry.rule_id == rule_id)
}

/// An agent that submits a rule cannot approve it through `manage_approvals`,
/// and the rule it tried to approve never reaches the runtime.
#[tokio::test]
async fn agent_cannot_approve_a_rule_through_manage_approvals() {
    let store = MockStorage::new();
    let ctx = agent_ctx(Uuid::new_v4());
    agent_submits_rule(&store, &ctx, "agent-rule").await;

    let (code, message) = call_err(
        &store,
        &ctx,
        "manage_approvals",
        json!({
            "action": "record",
            "artifact_kind": "rule",
            "artifact_ref": "agent-rule",
            "decision": "approved",
            "review_note": "looks good to me",
        }),
    )
    .await;
    assert_eq!(code, HUMAN_APPROVAL_REQUIRED);
    assert!(message.contains("human_approval_required"), "{message}");

    let latest = store
        .approval_latest(&ctx, "rule", "agent-rule")
        .await
        .unwrap()
        .expect("the proposal is still recorded");
    assert_eq!(latest.decision, ApprovalDecision::Proposed);
    assert!(!registry_rule_loaded(&store, &ctx, "agent-rule").await);
}

/// `manage_claims put status=approved` was a second way for an agent to approve.
/// Refused before anything is written, so no approved claim exists afterwards.
#[tokio::test]
async fn agent_cannot_create_an_approved_claim() {
    let store = MockStorage::new();
    let ctx = agent_ctx(Uuid::new_v4());
    let session_id = Uuid::new_v4();

    let (code, message) = call_err(
        &store,
        &ctx,
        "manage_claims",
        json!({
            "action": "put",
            "claim_id": "claim-self",
            "claim_text": "the agent says so",
            "status": "approved",
            "session_id": session_id,
        }),
    )
    .await;
    assert_eq!(code, HUMAN_APPROVAL_REQUIRED);
    assert!(message.contains("human_approval_required"), "{message}");

    let claim = store
        .entity_get_by_id(
            &ctx,
            session_id,
            expert_system::claim_entity_id("claim-self"),
        )
        .await
        .unwrap();
    assert!(claim.is_none(), "a refused approval must write nothing");
    assert!(
        store
            .approval_latest(&ctx, "claim", "claim-self")
            .await
            .unwrap()
            .is_none()
    );
}

/// The claim path through `manage_approvals` is refused too.
#[tokio::test]
async fn agent_cannot_approve_a_claim_through_manage_approvals() {
    let store = MockStorage::new();
    let ctx = agent_ctx(Uuid::new_v4());
    let session_id = Uuid::new_v4();
    call(
        &store,
        &ctx,
        "manage_claims",
        json!({
            "action": "put",
            "claim_id": "claim-1",
            "claim_text": "proposed by an agent",
            "session_id": session_id,
        }),
    )
    .await;

    let (code, _) = call_err(
        &store,
        &ctx,
        "manage_approvals",
        json!({
            "action": "record",
            "artifact_kind": "claim",
            "artifact_ref": "claim-1",
            "decision": "approved",
            "session_scope": session_id,
        }),
    )
    .await;
    assert_eq!(code, HUMAN_APPROVAL_REQUIRED);

    let listed = call(
        &store,
        &ctx,
        "manage_claims",
        json!({ "action": "list", "session_id": session_id }),
    )
    .await;
    assert_eq!(listed["count"], 0, "no approved claim may exist: {listed}");
}

/// The library entry point refuses too, not only the tool handlers: a new
/// caller that reaches for `record_approval` cannot approve with it.
#[tokio::test]
async fn record_approval_refuses_an_approved_decision() {
    let store = MockStorage::new();
    let ctx = agent_ctx(Uuid::new_v4());
    let error = expert_system::record_approval(
        &store,
        &ctx,
        ArtifactKind::Rule,
        "direct",
        ApprovalDecision::Approved,
        None,
        "rule".into(),
        None,
        None,
    )
    .await
    .expect_err("an approval without a human approver must be refused");
    assert!(
        error.to_string().contains("human_approval_required"),
        "{error}"
    );
    assert!(
        store
            .approval_latest(&ctx, "rule", "direct")
            .await
            .unwrap()
            .is_none()
    );
}

/// A person on the control channel approves; the approval records who and
/// why, and the runtime then loads the rule.
#[tokio::test]
async fn human_approval_is_recorded_with_who_and_why_and_the_rule_loads() {
    let store = MockStorage::new();
    let ctx = agent_ctx(Uuid::new_v4());
    let version = agent_submits_rule(&store, &ctx, "reviewed-rule").await;
    assert!(!registry_rule_loaded(&store, &ctx, "reviewed-rule").await);

    let device = Uuid::new_v4();
    let approver = HumanApprover::control_device(device);
    let entry = expert_system::record_human_approval(
        &store,
        &ctx,
        &approver,
        ApprovalTarget::Rule {
            rule_id: "reviewed-rule",
            version,
        },
        ApprovalDecision::Approved,
        "checked the shortcut edges",
    )
    .await
    .expect("a person may approve an agent's rule");
    assert_eq!(entry.reviewer, format!("device:{device}"));
    assert_eq!(
        entry.review_note.as_deref(),
        Some("checked the shortcut edges")
    );
    assert_eq!(entry.decision, ApprovalDecision::Approved);
    assert!(registry_rule_loaded(&store, &ctx, "reviewed-rule").await);
}

/// The person who submitted a rule cannot approve it.
/// Default single-approver mode: a person may approve the rule they submitted
/// (t_209b0ad3), so a solo user can activate their own work. Enhanced mode
/// refuses it; that control is `enhanced_mode_refuses_the_submitter_approving_
/// their_own_rule` in two_person_approval_spec.rs, which may switch modes.
#[tokio::test]
async fn human_may_approve_their_own_rule_in_default_mode() {
    ferrosa_memory_core::enhanced_security::install_single_approver_for_tests();
    let store = MockStorage::new();
    let device = Uuid::new_v4();
    let approver = HumanApprover::control_device(device);
    // Submitted from the phone editor: the proposal is stamped with the
    // submitting device, exactly as the approver is.
    let submit_ctx = TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: format!("mobile-rule-editor:{}", approver.id()),
    };
    let version = agent_submits_rule(&store, &submit_ctx, "own-rule").await;

    let entry = expert_system::record_human_approval(
        &store,
        &submit_ctx,
        &approver,
        ApprovalTarget::Rule {
            rule_id: "own-rule",
            version,
        },
        ApprovalDecision::Approved,
        "mine",
    )
    .await
    .expect("default mode lets the submitter approve");
    assert_eq!(entry.reviewer, approver.id());
    assert!(registry_rule_loaded(&store, &submit_ctx, "own-rule").await);
}

/// An approval names the version the person read. A newer version submitted in
/// between is not approved by it.
#[tokio::test]
async fn human_approval_of_a_stale_rule_version_is_refused() {
    let store = MockStorage::new();
    let ctx = agent_ctx(Uuid::new_v4());
    let first = agent_submits_rule(&store, &ctx, "moving-rule").await;
    let second = agent_submits_rule(&store, &ctx, "moving-rule").await;
    assert!(second > first);

    let error = expert_system::record_human_approval(
        &store,
        &ctx,
        &HumanApprover::control_device(Uuid::new_v4()),
        ApprovalTarget::Rule {
            rule_id: "moving-rule",
            version: first,
        },
        ApprovalDecision::Approved,
        "read v1",
    )
    .await
    .expect_err("approving a version nobody submitted last must be refused");
    assert!(error.to_string().contains("stale_version"), "{error}");
    assert!(!registry_rule_loaded(&store, &ctx, "moving-rule").await);
}

/// A claim approved by a person is listed as approved, and records who did it.
#[tokio::test]
async fn human_approval_of_a_claim_updates_the_claim() {
    let store = MockStorage::new();
    let ctx = agent_ctx(Uuid::new_v4());
    let session_id = Uuid::new_v4();
    call(
        &store,
        &ctx,
        "manage_claims",
        json!({
            "action": "put",
            "claim_id": "claim-h",
            "claim_text": "the console is owned by alice",
            "session_id": session_id,
        }),
    )
    .await;

    let device = Uuid::new_v4();
    let entry = expert_system::record_human_approval(
        &store,
        &ctx,
        &HumanApprover::control_device(device),
        ApprovalTarget::Claim {
            claim_id: "claim-h",
            session_id,
        },
        ApprovalDecision::Approved,
        "confirmed with alice",
    )
    .await
    .expect("a person may approve an agent's claim");
    assert_eq!(entry.reviewer, format!("device:{device}"));

    let listed = call(
        &store,
        &ctx,
        "manage_claims",
        json!({ "action": "list", "session_id": session_id }),
    )
    .await;
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["claims"][0]["status"], "approved");
}

/// An approval must say why. The note is what a later reader audits.
#[tokio::test]
async fn human_approval_without_a_reason_is_refused() {
    let store = MockStorage::new();
    let ctx = agent_ctx(Uuid::new_v4());
    let version = agent_submits_rule(&store, &ctx, "why-rule").await;
    let error = expert_system::record_human_approval(
        &store,
        &ctx,
        &HumanApprover::control_device(Uuid::new_v4()),
        ApprovalTarget::Rule {
            rule_id: "why-rule",
            version,
        },
        ApprovalDecision::Approved,
        "   ",
    )
    .await
    .expect_err("an approval with no reason must be refused");
    assert!(
        error.to_string().contains("review_note_required"),
        "{error}"
    );
}

/// Nothing can be approved that nobody submitted.
#[tokio::test]
async fn human_approval_needs_a_recorded_submission() {
    let store = MockStorage::new();
    let ctx = agent_ctx(Uuid::new_v4());
    let error = expert_system::record_human_approval(
        &store,
        &ctx,
        &HumanApprover::control_device(Uuid::new_v4()),
        ApprovalTarget::Rule {
            rule_id: "ghost",
            version: 1,
        },
        ApprovalDecision::Approved,
        "approving nothing",
    )
    .await
    .expect_err("an unknown rule cannot be approved");
    assert!(error.to_string().contains("unknown_artifact"), "{error}");
}
